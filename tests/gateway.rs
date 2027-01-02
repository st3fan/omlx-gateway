mod common;

use std::{convert::Infallible, net::Ipv4Addr, process::Command, sync::Arc, time::Duration};

use async_openai::config::OpenAIConfig;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Redirect},
    routing::{get, post},
};
use common::serve;
use omlx_gateway::{Upstream, UsageConfig, gateway, gateway_with_usage};
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

const KEY: &str = "e45f19ad87c2b671dc6036ac489fb570";
const OPERATOR: &str = "bdfc6333c32a1834a413bc6059e8bb67";
const FIRST: &str = "first-secret";
const SECOND: &str = "second-secret";
const TOOL_DELTA: &str = r#""choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"model\":\"resolved\"}"}}]}}]"#;
const DONE: &str = "data: [DONE]\n\n";
const USAGE_EVENT: &str = concat!(
    r#"data: {"model":"resolved","choices":[],"usage":{"prompt_tokens":17,"completion_tokens":5,"input_tokens":17,"output_tokens":5,"total_tokens":22,"prompt_tokens_details":{"cached_tokens":3}}}"#,
    "\r\n\r\n"
);
const TEXT_REPLY: &str = r#"  {"id":"cmpl-1","created":17,"object":"text_completion", "model":"resolved", "choices":[{"index":0,"text":"  resolved\nπ","finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":3,"input_tokens":4,"output_tokens":3,"total_tokens":7}}"#;
const TEXT_EVENT: &str =
    r#"data: {"model":"resolved","choices":[{"text":" resolved\nπ","finish_reason":null}]}"#;
const TEXT_END: &str = r#"data: {"model":"resolved","choices":[{"text":"","finish_reason":"stop"}]}

data: {"usage":{}}

"#;
const TOOL_REPLY: &str = r#"{ "choices": [{"message":{"role":"assistant","tool_calls":[{"type":"function","id":"abc","function":{"name":"time","arguments":"{}"}}]}}] }"#;
const ALIAS_REPLY: &str = r#"{ "id":"resolved", "model" : "resolved", "choices":[{"message":{"content":"resolved","model":"resolved"}}] }"#;

fn server(endpoint: String, key: &str) -> Upstream {
    Upstream {
        endpoint,
        key: key.into(),
        prefix: None,
        allow_http: false,
    }
}

fn model(id: &str, kind: &str) -> Value {
    json!({"id":id, "object":"model", "created":17, "owned_by":"omlx",
           "model_type":kind, "max_model_len":8192, "extension":true})
}

struct Call {
    server: usize,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
}

const VECTOR_REPLY: &str = r#"  {"object":"list", "model":"resolved","data":[{"object":"embedding","index":0,"embedding":[-1.20e-2,0.500]}],"usage":{"prompt_tokens":3,"total_tokens":3}}"#;
const BASE64_REPLY: &str = r#"{"object":"list","model":"resolved","data":[{"object":"embedding","index":1,"embedding":"AACAPw=="}, {"object":"embedding","index":0,"embedding":"AAAAgA=="}],"usage":{"prompt_tokens":5,"total_tokens":5}}"#;

fn mock_embeddings(request: Value) -> axum::response::Response {
    let body = match request["input"].as_str() {
        Some("failed") => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "private-error").into_response();
        }
        Some("redirect") => return Redirect::temporary("/v1/models").into_response(),
        Some("stream") => {
            return ([("content-type", "text/event-stream")], "private-error").into_response();
        }
        Some("late-error") => " \n {\"error\":{\"message\":\"private-error\"}}".into(),
        Some("bad-base64") => VECTOR_REPLY.replace("[-1.20e-2,0.500]", "\"invalid!\""),
        Some("bad-vector") => VECTOR_REPLY.replace("0.500", "null"),
        Some("bad-index") => VECTOR_REPLY.replace("\"index\":0", "\"index\":1"),
        Some("limit" | "over") => {
            let size = 4 * 1024 * 1024 + usize::from(request["input"] == "over");
            VECTOR_REPLY.to_owned() + &" ".repeat(size - VECTOR_REPLY.len())
        }
        _ if request["encoding_format"] == "base64" => BASE64_REPLY.into(),
        _ if request["input"].is_array() => {
            let mut reply: Value = serde_json::from_str(VECTOR_REPLY).unwrap();
            reply["data"] = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, _)| json!({"object":"embedding", "index": index, "embedding":[0.25]}))
                .collect();
            return Json(reply).into_response();
        }
        _ => VECTOR_REPLY.to_owned(),
    };
    ([("content-type", "application/json")], body).into_response()
}

const RESPONSE: &str = r#"  {"id":"resp_1","object":"response","created_at":17,"status":"completed","error":null,
 "model" : "resolved", "output":[{"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"{\"ranked\":[],\"missing_evidence\":null}","annotations":[]}]}],
 "usage":{"input_tokens":7,"input_tokens_details":{"cached_tokens":0},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":12},"extension":{"model":"resolved"}}"#;
const CREATED: &str = ": keepalive\r\n\r\nevent: response.created\r\ndata: {\"type\":\"response.created\",\r\ndata: \"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"resolved\",\"output\":[]}}\r\n\r\n";

fn mock_responses(request: Value, gate: Arc<Notify>) -> axum::response::Response {
    match request["previous_response_id"].as_str() {
        Some("missing") => return (StatusCode::NOT_FOUND, "private-error").into_response(),
        Some("corrupt") => return (StatusCode::CONFLICT, "private-error").into_response(),
        _ => {}
    }
    if let Some(tail) = request["events"].as_str() {
        let (tx, rx) = mpsc::channel::<Result<String, Infallible>>(1);
        let mut tail = tail.to_owned();
        if let Some(size) = request["event_size"].as_u64() {
            tail.insert_str(6, &" ".repeat(size as usize - tail.len()));
        }
        tokio::spawn(async move {
            let (start, end) = CREATED.split_at(CREATED.find("model").unwrap() + 2);
            tx.send(Ok(start.into())).await.unwrap();
            tx.send(Ok(end.into())).await.unwrap();
            gate.notified().await;
            tx.send(Ok(tail)).await.unwrap();
        });
        return (
            [("content-type", "text/event-stream")],
            Body::from_stream(ReceiverStream::new(rx)),
        )
            .into_response();
    }
    let body = match request["input"].as_str() {
        Some("redirect") => return Redirect::temporary("/v1/models").into_response(),
        Some("late-error") => " \n {\"error\":{\"message\":\"private-error\"}}".into(),
        Some("failed") => RESPONSE.replace("null,", "{\"message\":\"private-error\"},"),
        Some("broken") => RESPONSE.replace("\"resolved\"", "null"),
        Some("incomplete") => RESPONSE.replace("completed", "incomplete"),
        Some("limit" | "over") => {
            let size = 4 * 1024 * 1024 + usize::from(request["input"] == "over");
            RESPONSE.to_owned() + &" ".repeat(size - RESPONSE.len())
        }
        _ => RESPONSE.to_owned(),
    };
    ([("content-type", "application/json")], body).into_response()
}

fn mock_completion(
    request: Value,
    key: &'static str,
    gate: Arc<Notify>,
    text: bool,
) -> axum::response::Response {
    if request["stream"] == true {
        let (tx, rx) = mpsc::channel::<Result<String, Infallible>>(1);
        tokio::spawn(async move {
            let first = if text {
                format!("{TEXT_EVENT}\n\n")
            } else {
                ": keepalive\r\n\r\ndata: {\"model\":\"resolved\",\r\ndata: \"delta\":{\"model\":\"resolved\"}}\r\n\r\n".into()
            };
            let (start, end) = first.split_at(first.find("model").unwrap() + 2);
            tx.send(Ok(start.into())).await.unwrap();
            tx.send(Ok(end.into())).await.unwrap();
            if request["test"] == "cancel" {
                tx.closed().await;
                gate.notify_one();
                return;
            }
            gate.notified().await;
            let bad_event = match request["test"].as_str() {
                Some("late-error") => {
                    Some("data: {\"error\":{\"message\":\"private-error\"}}\n\n".into())
                }
                Some("broken") => Some("data: {\"model\":\"private\"\n\n".to_owned()),
                Some("null") => Some("data: {\"model\":null}\n\n".to_owned()),
                Some("truncated") => Some("data: {\"model\":\"private\"}".to_owned()),
                Some("oversized") => Some(format!(
                    "data: {{\"model\":\"private\"}}{}\n\n",
                    " ".repeat(4 * 1024 * 1024)
                )),
                _ => None,
            };
            if let Some(event) = bad_event {
                tx.send(Ok(event)).await.unwrap();
                return;
            }
            if request["test"] == "omlx" {
                let end = "data: {\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":null}\n\n";
                tx.send(Ok(end.into())).await.unwrap();
                if request["stream_options"]["include_usage"] == true {
                    let (start, rest) = USAGE_EVENT.split_at(USAGE_EVENT.find("tokens").unwrap());
                    tx.send(Ok(start.into())).await.unwrap();
                    tx.send(Ok(rest.into())).await.unwrap();
                }
                tx.send(Ok(DONE.into())).await.unwrap();
                return;
            }
            if request["test"] == "usage" {
                let report =
                    "data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":2}}\r\n\r\n";
                let delta =
                    "data: {\"choices\":[{\"delta\":{\"content\":\"private-output\"}}]}\n\n";
                let empty = "data: {\"choices\":[],\"usage\":{}}\n\n";
                tx.send(Ok(format!("{delta}{report}{report}{empty}{DONE}")))
                    .await
                    .unwrap();
                return;
            }
            if text {
                tx.send(Ok(format!("{TEXT_END}{DONE}"))).await.unwrap();
                return;
            }
            tx.send(Ok(format!(
                "data: {{\"model\":\"resolved\",{TOOL_DELTA}}}\n\n"
            )))
            .await
            .unwrap();
            tx.send(Ok(
                "data: {\"model\":\"resolved\",\"usage\":{}}\n\ndata: {\"choices\":[]}\n\n".into(),
            ))
            .await
            .unwrap();
            tx.send(Ok(DONE.into())).await.unwrap();
        });
        return (
            [
                ("content-type", "text/event-stream; charset=utf-8"),
                ("cache-control", "no-cache"),
            ],
            Body::from_stream(ReceiverStream::new(rx)),
        )
            .into_response();
    }
    match request["test"].as_str() {
        Some("not-found") => (StatusCode::NOT_FOUND, "private-error").into_response(),
        Some("late-error") => ([("content-type", "application/json")], r#"  {"error":{"message":"private-error"}}"#).into_response(),
        Some("alias") => ([("content-type", "application/json")], ALIAS_REPLY).into_response(),
        Some("broken") => ([("content-type", "application/json")], r#"{"model":"private","model":"other"}"#).into_response(),
        Some("oversized") => Json(json!({"model":"private","content":"x".repeat(4 * 1024 * 1024)})).into_response(),
        Some("redirect") => Redirect::temporary("/v1/models").into_response(),
        Some("failure") => (
            StatusCode::INTERNAL_SERVER_ERROR, [("x-private", key)], "private-error"
        ).into_response(),
        Some("tool") => (
            [("content-type", "application/json"), ("x-private", key)], TOOL_REPLY
        ).into_response(),
        _ if text => ([("content-type", "application/json")], TEXT_REPLY).into_response(),
        _ => Json(json!({
            "id": "chatcmpl-1", "model": request["model"], "object": "chat.completion", "created": 17,
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "OK"}}]
        })).into_response(),
    }
}

struct Mock {
    upstream: Upstream,
    catalog: watch::Sender<(StatusCode, Value)>,
    discovery: mpsc::UnboundedReceiver<HeaderMap>,
}

impl Mock {
    fn set_models(&self, models: Vec<Value>) {
        self.catalog
            .send_replace((StatusCode::OK, json!({"object":"list","data":models})));
    }

    fn assert_discovery(&mut self) {
        let headers = self.discovery.try_recv().unwrap();
        assert_eq!(
            headers["authorization"],
            format!("Bearer {}", self.upstream.key)
        );
        assert!(self.discovery.try_recv().is_err());
    }
}

struct Fixture {
    client: Client,
    base: String,
    servers: [Mock; 2],
    calls: mpsc::UnboundedReceiver<Call>,
    finish: Arc<Notify>,
}

impl Fixture {
    async fn mocks(
        host: Ipv4Addr,
        tx: mpsc::UnboundedSender<Call>,
        finish: Arc<Notify>,
    ) -> [Mock; 2] {
        let mut servers = Vec::new();
        for (number, key, models) in [
            (
                1,
                FIRST,
                vec![
                    model("small", "llm"),
                    model("alias\nquoted\"", "vlm"),
                    model("shared", "llm"),
                    model("org/shared", "llm"),
                    model("mixed", "llm"),
                ],
            ),
            (
                2,
                SECOND,
                vec![
                    model("big", "vlm"),
                    model("shared", "vlm"),
                    model("org/shared", "vlm"),
                    model("embed", "embedding"),
                    model("mixed", "reranker"),
                    model("collision/small", "embedding"),
                ],
            ),
        ] {
            let (discovery_tx, discovery) = mpsc::unbounded_channel();
            let (catalog, response) =
                watch::channel((StatusCode::OK, json!({"object":"list","data":models})));
            let completions = tx.clone();
            let gate = finish.clone();
            let list = get(move |headers: HeaderMap| async move {
                discovery_tx.send(headers).unwrap();
                let (status, body) = response.borrow().clone();
                (status, Json(body))
            });
            let complete = post(
                move |headers: HeaderMap, uri: Uri, body: Bytes| async move {
                    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                    completions
                        .send(Call {
                            server: number,
                            headers,
                            uri: uri.clone(),
                            body,
                        })
                        .unwrap();
                    match uri.path() {
                        "/v1/embeddings" => mock_embeddings(request),
                        "/v1/responses" => mock_responses(request, gate),
                        path => mock_completion(request, key, gate, path == "/v1/completions"),
                    }
                },
            );
            let app = Router::new()
                .route("/v1/models", list)
                .route("/v1/chat/completions", complete.clone())
                .route("/v1/completions", complete.clone())
                .route("/v1/responses", complete.clone())
                .route("/v1/embeddings", complete)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024));
            servers.push(Mock {
                upstream: server(common::serve_on(app, host).await, key),
                catalog,
                discovery,
            });
        }
        servers.try_into().unwrap_or_else(|_| unreachable!())
    }

    async fn new() -> Self {
        Self::with_prefixes([None]).await
    }

    async fn single_for(id: &str) -> Self {
        Self::with_prefixes([id.split_once('/').map(|(prefix, _)| prefix)]).await
    }

    async fn with_prefixes<const N: usize>(prefixes: [Option<&str>; N]) -> Self {
        Self::configured(prefixes, None).await
    }

    async fn configured<const N: usize>(
        prefixes: [Option<&str>; N],
        usage: Option<UsageConfig>,
    ) -> Self {
        let (tx, calls) = mpsc::unbounded_channel();
        let finish = Arc::new(Notify::new());
        let mut servers = Self::mocks(Ipv4Addr::LOCALHOST, tx, finish.clone()).await;
        let upstreams = servers.iter().zip(prefixes).map(|(mock, prefix)| Upstream {
            prefix: prefix.map(str::to_owned),
            ..mock.upstream.clone()
        });
        let (app, _) = gateway_with_usage(KEY, upstreams, usage).await.unwrap();
        for mock in &mut servers[..N] {
            mock.assert_discovery();
        }
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            client,
            base: serve(app).await,
            servers,
            calls,
            finish,
        }
    }

    fn models(&self) -> reqwest::RequestBuilder {
        self.client
            .get(format!("{}/v1/models", self.base))
            .bearer_auth(KEY)
    }

    fn chat(&self) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(KEY)
    }

    fn text(&self) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/v1/completions", self.base))
            .bearer_auth(KEY)
    }

    fn embeddings(&self) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/v1/embeddings", self.base))
            .bearer_auth(KEY)
    }

    fn responses(&self) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/v1/responses", self.base))
            .bearer_auth(KEY)
    }
}

async fn dashboard(client: &Client, base: &str) -> Value {
    dashboard_data(client.get(base).basic_auth("operator", Some(OPERATOR))).await
}

async fn dashboard_data(request: reqwest::RequestBuilder) -> Value {
    let reply = request.send().await.unwrap();
    assert_eq!(reply.status(), 200);
    assert!(!reply.headers().contains_key("www-authenticate"));
    assert_eq!(reply.headers()["cache-control"], "no-store");
    assert_eq!(reply.headers()["referrer-policy"], "no-referrer");
    assert!(
        reply.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
    let html = reply.text().await.unwrap();
    for private in [
        KEY,
        FIRST,
        SECOND,
        OPERATOR,
        "127.0.0.1",
        "private-input",
        "private-error",
        "private-output",
        "private-invalid-id",
        "completed_ms",
        "first_token_ms",
        "</script><b>",
    ] {
        assert!(!html.contains(private));
    }
    let (_, data) = html.split_once("id=\"history\">").unwrap();
    serde_json::from_str(data.split_once("</script>").unwrap().0).unwrap()
}

#[tokio::test]
async fn public_dashboard_only_allows_anonymous_reads_of_aggregates() {
    let directory = std::env::temp_dir().join(format!("omlx-{}", rand::random::<u64>()));
    std::fs::create_dir(&directory).unwrap();
    let config = UsageConfig::Public {
        directory: directory.clone(),
    };
    let mut f = Fixture::configured([None], Some(config)).await;
    assert_api_auth(&f).await;
    for request in [f.client.head(&f.base), f.client.post(&f.base)] {
        assert_eq!(request.send().await.unwrap().status(), 405);
    }
    let db_url = format!("{}/usage.db", f.base);
    assert_eq!(f.client.get(db_url).send().await.unwrap().status(), 404);
    // An invalid list must not erase attribution from startup.
    assert!(f.servers[0].discovery.is_empty());
    f.servers[0]
        .catalog
        .send_replace((StatusCode::OK, json!({})));
    assert_eq!(f.models().send().await.unwrap().status(), 502);
    f.servers[0].assert_discovery();
    let reply = f
        .text()
        .json(&json!({"model":"small","prompt":"private-input"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.text().await.unwrap(), TEXT_REPLY);
    let history = dashboard_data(f.client.get(&f.base)).await;
    assert_eq!(history["recent"]["1h"]["59"]["small"]["tokens"], 7);
    for mock in &mut f.servers {
        assert!(mock.discovery.is_empty());
    }
    let db = rusqlite::Connection::open(directory.join("usage.db")).unwrap();
    let calls: i64 = db
        .query_row("SELECT count(*) FROM calls", [], |row| row.get(0))
        .unwrap();
    assert_eq!(calls, 2);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn stream_usage_is_recorded_but_only_returned_when_requested() {
    let directory = std::env::temp_dir().join(format!("omlx-{}", rand::random::<u64>()));
    std::fs::create_dir(&directory).unwrap();
    let config = UsageConfig::Public {
        directory: directory.clone(),
    };
    let mut f = Fixture::configured([Some("Mac"), Some("Studio")], Some(config)).await;
    for (text, model, options, visible) in [
        (
            false,
            "Mac/small",
            r#", "stream_options":{"include_usage":true}"#,
            true,
        ),
        (
            true,
            "Studio/big",
            r#", "stream_options":{"include_usage":true}"#,
            true,
        ),
        (false, "Mac/small", "", false),
        (
            true,
            "Mac/small",
            r#", "stream_options":{"include_usage":false,"other":0.20}"#,
            false,
        ),
        (false, "Studio/big", r#", "stream_options":{ }"#, false),
        (true, "Studio/big", "", false),
    ] {
        let raw = format!(
            r#" {{"model":"{model}","prompt":"private-input","test":"omlx","stream":true{options}}} "#
        );
        let request = if text { f.text() } else { f.chat() };
        let mut reply = request.body(raw.clone()).send().await.unwrap();
        let returned = model;
        let first = if text {
            format!("{}\n\n", TEXT_EVENT.replacen("resolved", returned, 1))
        } else {
            format!(
                ": keepalive\r\n\r\ndata: {{\"model\":\"{returned}\",\r\ndata: \"delta\":{{\"model\":\"resolved\"}}}}\r\n\r\n"
            )
        };
        let mut bytes = Vec::new();
        while bytes.len() < first.len() {
            bytes.extend_from_slice(&reply.chunk().await.unwrap().unwrap());
        }
        assert_eq!(bytes, first.as_bytes());
        f.finish.notify_one();
        let report = if visible {
            USAGE_EVENT.replace("resolved", returned)
        } else {
            String::new()
        };
        assert_eq!(
            reply.text().await.unwrap(),
            format!(
                "data: {{\"choices\":[{{\"finish_reason\":\"stop\"}}],\"usage\":null}}\n\n{report}{DONE}"
            )
        );
        let call = f.calls.try_recv().unwrap();
        let sent = std::str::from_utf8(&call.body).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(sent).unwrap()["stream_options"]["include_usage"],
            true,
            "{sent}"
        );
        if visible || options.contains("false") {
            assert_eq!(
                sent,
                raw.replace("Studio/", "")
                    .replace("Mac/", "")
                    .replace("false", "true")
            );
        }
    }
    let history = dashboard_data(f.client.get(&f.base)).await;
    for model in ["Mac/small", "Studio/big"] {
        assert_eq!(
            history["recent"]["1h"]["59"][model],
            json!({"sessions":1,"requests":3,"tokens":66,"missing":0})
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn private_usage_counts_only_complete_inference_and_recovers_failed_writes() {
    let directory = std::env::temp_dir().join(format!("omlx-{}", rand::random::<u64>()));
    std::fs::create_dir(&directory).unwrap();
    let config = UsageConfig::Private {
        directory: directory.clone(),
        password: OPERATOR.into(),
    };
    let f = Fixture::configured([None], Some(config)).await;
    f.servers[0].set_models(vec![
        model("small", "llm"),
        model("big", "vlm"),
        model("embed", "embedding"),
    ]);
    let db_path = directory.join("usage.db");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    assert_eq!(dashboard(&f.client, &f.base).await["days"], json!({}));
    let home = || f.client.get(&f.base);
    for request in [
        home(),
        home().bearer_auth(KEY),
        home().basic_auth("operator", Some(KEY)),
        home()
            .basic_auth("operator", Some(OPERATOR))
            .header("authorization", "Basic extra"),
    ] {
        let reply = request.send().await.unwrap();
        assert_eq!(reply.status(), 401);
        assert!(
            reply.headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .starts_with("Basic ")
        );
        assert_eq!(reply.headers()["cache-control"], "no-store");
    }
    assert_eq!(
        f.client
            .get(format!("{}/v1/models", f.base))
            .basic_auth("operator", Some(OPERATOR))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(f.models().send().await.unwrap().status(), 200);
    assert_eq!(
        f.chat()
            .body("private-input")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        f.chat()
            .query(&[("secret", "private-query")])
            .json(&json!({"model":"private-invalid-id","test":"not-found"}))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        f.chat()
            .json(&json!({"model":"small","test":"failure"}))
            .send()
            .await
            .unwrap()
            .status(),
        502
    );
    for id in ["small", "big"] {
        let mut stream = f
            .chat()
            .json(&json!({"model":id,"stream":true,"test":"usage"}))
            .send()
            .await
            .unwrap();
        assert!(stream.chunk().await.unwrap().is_some());
        f.finish.notify_one();
        assert!(stream.text().await.unwrap().ends_with(DONE));
    }
    let mut failed = f
        .chat()
        .json(&json!({"model":"small","stream":true,"test":"late-error"}))
        .send()
        .await
        .unwrap();
    assert!(failed.chunk().await.unwrap().is_some());
    f.finish.notify_one();
    assert!(failed.text().await.unwrap().contains("private-error"));
    // Passthrough still relays the full body when it is too large to verify for accounting.
    let large = f
        .chat()
        .json(&json!({"model":"small","test":"oversized"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(large["content"].as_str().unwrap().len(), 4 * 1024 * 1024);
    let object = RESPONSE
        .replace('\n', "")
        .replace("completed", "incomplete");
    let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"private-output\"}\n\n";
    let end =
        format!("{delta}data: {{\"type\":\"response.incomplete\",\"response\":{object}}}\n\n");
    let mut stream = f
        .responses()
        .json(&json!({"model":"small","stream":true,"events":end}))
        .send()
        .await
        .unwrap();
    let mut start = Vec::new();
    while start.len() < CREATED.len() {
        start.extend_from_slice(&stream.chunk().await.unwrap().unwrap());
    }
    assert_eq!(start, CREATED.as_bytes());
    f.finish.notify_one();
    assert_eq!(stream.text().await.unwrap(), end);
    assert_eq!(
        f.text()
            .json(&json!({"model":"small","prompt":"private-input"}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap(),
        TEXT_REPLY
    );
    let id = "org/</script><b>/alias";
    f.servers[0].set_models(vec![model(id, "llm"), model("embed", "embedding")]);
    for unverified in [id, "private-unlisted", "embed"] {
        let reply = f
            .chat()
            .json(&json!({"model":unverified}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
        reply.bytes().await.unwrap();
    }
    assert_eq!(f.models().send().await.unwrap().status(), 200);
    f.chat()
        .json(&json!({"model":id}))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    f.servers[0].set_models(vec![]);
    let before = dashboard(&f.client, &f.base).await;
    let day = before["today"].as_str().unwrap();
    assert_eq!(
        before["days"][day],
        json!({
            "small":{"sessions":1,"requests":3,"tokens":32,"missing":0},
            "big":{"sessions":1,"requests":1,"tokens":13,"missing":0},
            (id):{"sessions":1,"requests":1,"tokens":0,"missing":1}
        })
    );
    for (window, slot) in [("1h", "59"), ("24h", "23"), ("7d", "167")] {
        assert_eq!(before["recent"][window][slot], before["days"][day]);
    }
    // A second SQLite writer can hold a lock without preventing dashboard reads.
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    for unsaved in [true, false] {
        let reply = f
            .embeddings()
            .json(&json!({"model":"embed","input":["private-input","b"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 200);
        let snapshot = dashboard(&f.client, &f.base).await;
        assert_eq!(snapshot["unsaved"], unsaved);
        if unsaved {
            db.execute_batch("ROLLBACK").unwrap();
        }
    }
    assert_eq!(
        dashboard(&f.client, &f.base).await["days"][day]["embed"],
        json!({"sessions":1,"requests":2,"tokens":6,"missing":0})
    );
    let count = |sql| db.query_row(sql, [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM calls"), 17);
    assert_eq!(
        count("SELECT count(*) FROM calls WHERE model IS NULL AND status IN (200,400,404)"),
        7
    );
    assert_eq!(
        count("SELECT count(*) FROM calls WHERE model='small' AND status=502 AND outcome='error'"),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM calls WHERE status=200 AND outcome='error' AND session_start=0"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM calls WHERE status=200 AND outcome='unverified' AND session_start=0"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM calls WHERE streaming AND first_token_ms BETWEEN 0 AND duration_ms AND outcome='success'"
        ),
        3
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM calls WHERE endpoint='/v1/chat/completions' AND input_tokens=11 AND output_tokens=2 AND total_tokens=13"
        ),
        2
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM calls WHERE endpoint='/v1/responses' AND input_tokens=7 AND output_tokens=5 AND total_tokens=12"
        ),
        1
    );
    assert_eq!(
        count(
            "SELECT count(*) FROM calls WHERE endpoint='/v1/embeddings' AND input_tokens=3 AND output_tokens IS NULL AND first_token_ms IS NULL"
        ),
        2
    );
    let mut cancelled = f
        .text()
        .json(&json!({"model":"big","prompt":"private-input","stream":true,"test":"cancel"}))
        .send()
        .await
        .unwrap();
    assert!(cancelled.chunk().await.unwrap().is_some());
    drop(cancelled);
    tokio::time::timeout(Duration::from_secs(3), async {
        f.finish.notified().await;
        while count("SELECT count(*) FROM calls WHERE streaming AND status=200 AND outcome='interrupted' AND session_start=0") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    assert_eq!(count("SELECT count(*) FROM calls"), 18);
    let contents = std::fs::read(db_path).unwrap();
    for private in [
        KEY,
        FIRST,
        SECOND,
        OPERATOR,
        "private-",
        "-1.20e-2",
        "127.0.0.1",
    ] {
        assert!(
            !contents
                .windows(private.len())
                .any(|s| s == private.as_bytes())
        );
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
#[ignore = "requires Linux Docker and the locally built omlx-gateway:ci image"]
async fn docker_smoke() {
    fn docker(args: &[&str]) -> String {
        let output = Command::new("docker").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    struct Container(String);
    impl Drop for Container {
        fn drop(&mut self) {
            let _ = Command::new("docker").args(["rm", "-f", &self.0]).output();
        }
    }

    let bridge = docker(&[
        "network",
        "inspect",
        "bridge",
        "--format",
        "{{(index .IPAM.Config 0).Gateway}}",
    ]);
    let (tx, _calls) = mpsc::unbounded_channel();
    let mut servers = Fixture::mocks(bridge.parse().unwrap(), tx, Arc::new(Notify::new())).await;
    let [one, two] = servers
        .each_ref()
        .map(|mock| mock.upstream.endpoint.clone());
    struct Volume(String);
    impl Drop for Volume {
        fn drop(&mut self) {
            let _ = Command::new("docker")
                .args(["volume", "rm", &self.0])
                .output();
        }
    }
    let volume = Volume(docker(&["volume", "create"]));
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let start = async |access: &str| {
        let container = Container(docker(&[
            "run",
            "--pull=never",
            "--detach",
            "--read-only",
            "--cap-drop=ALL",
            "-v",
            &format!("{}:/usage", volume.0),
            "-e",
            "GATEWAY_USAGE_DIR=/usage",
            "-e",
            access,
            "-p",
            "127.0.0.1::8080",
            "-e",
            &format!("OMLX1_ENDPOINT={one}"),
            "-e",
            &format!("OMLX1_API_KEY={FIRST}"),
            "-e",
            "OMLX1_PREFIX=MacBookPro",
            "-e",
            &format!("OMLX2_ENDPOINT={two}"),
            "-e",
            "OMLX2_PREFIX=Studio",
            "-e",
            &format!("OMLX2_API_KEY={SECOND}"),
            "-e",
            &format!("GATEWAY_API_KEY={KEY}"),
            "omlx-gateway:ci",
        ]));
        let address = docker(&["port", &container.0, "8080/tcp"]);
        let url = format!("http://{address}/v1/models");
        // Docker publishes the port before discovery finishes and the gateway starts listening.
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Ok(response) = client.get(&url).send().await {
                    assert_eq!(response.status(), 401);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("container did not start");
        (container, address, url)
    };
    let (container, address, url) = start("GATEWAY_DASHBOARD_PUBLIC=true").await;
    for mock in &mut servers {
        mock.assert_discovery();
    }
    let listing: Value = client
        .get(&url)
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listing["data"],
        json!([
            model("MacBookPro/small", "llm"),
            model("MacBookPro/alias\nquoted\"", "vlm"),
            model("MacBookPro/shared", "llm"),
            model("MacBookPro/org/shared", "llm"),
            model("MacBookPro/mixed", "llm"),
            model("Studio/big", "vlm"),
            model("Studio/shared", "vlm"),
            model("Studio/org/shared", "vlm")
        ])
    );
    for mock in &mut servers {
        mock.assert_discovery();
    }
    let response = client
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(KEY)
        .json(&json!({"model":"Studio/embed","input":"private-input"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.text().await.unwrap(),
        VECTOR_REPLY.replace("resolved", "Studio/embed")
    );
    let response = client
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"model":"MacBookPro/small","input":"private-input","store":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.text().await.unwrap(),
        RESPONSE.replacen("resolved", "MacBookPro/small", 1)
    );
    let logs = docker(&["logs", &container.0]);
    assert!(logs.starts_with(concat!("oMLX Gateway v", env!("CARGO_PKG_VERSION"))));
    assert_eq!(logs.matches("oMLX Gateway").count(), 1);
    assert_eq!(logs.matches(&bridge).count(), 2);
    assert_eq!(logs.matches("key=…et").count(), 2);
    assert!(logs.contains("Total: models=10  servers=2"));
    assert!(logs.contains("embedding: \"Studio/embed\""));
    for private in [
        KEY,
        FIRST,
        SECOND,
        OPERATOR,
        &one,
        &two,
        "private-input",
        "-1.20e-2",
    ] {
        assert!(!logs.contains(private));
    }
    let homepage = format!("http://{address}/");
    if let Ok(revision) = std::env::var("GITHUB_SHA") {
        let html = client
            .get(&homepage)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let header = html.split_once("</header>").unwrap().0;
        assert!(header.contains(&format!(r#"/commit/{revision}">{}</a>"#, &revision[..7])));
        if std::env::var("GITHUB_EVENT_NAME").as_deref() == Ok("release") {
            let tag = std::env::var("GITHUB_REF_NAME").unwrap();
            let version = tag.trim_start_matches('v');
            assert!(header.contains(&format!(r#"/releases/tag/{tag}">v{version}</a>"#)));
        } else {
            assert!(!header.contains("/releases/tag/"));
        }
    }
    let public = dashboard_data(client.get(&homepage)).await;
    drop(container);
    let (_replacement, address, _) = start(&format!("GATEWAY_DASHBOARD_PASSWORD={OPERATOR}")).await;
    let base = format!("http://{address}");
    assert_eq!(client.get(&base).send().await.unwrap().status(), 401);
    let history = dashboard(&client, &base).await;
    assert_eq!(history["days"], public["days"]);
    let day = history["today"].as_str().unwrap();
    assert_eq!(history["days"][day]["MacBookPro/small"]["tokens"], 12);
    assert_eq!(history["days"][day]["Studio/embed"]["requests"], 1);
    client
        .post(format!("{base}/v1/embeddings"))
        .bearer_auth(KEY)
        .json(&json!({"model":"Studio/embed","input":"private-input"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        dashboard(&client, &base).await["days"][day]["Studio/embed"],
        json!({"sessions":2,"requests":2,"tokens":6,"missing":0})
    );
}

#[tokio::test]
async fn catalog_and_sdk_completions() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    let config = OpenAIConfig::new()
        .with_api_base(format!("{}/v1", f.base))
        .with_api_key(KEY);
    let sdk = async_openai::Client::with_config(config).with_http_client(f.client.clone());
    let models = sdk.models().list().await.unwrap();
    let ids: Vec<_> = models.data.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "Mac/small",
            "Mac/alias\nquoted\"",
            "Mac/shared",
            "Mac/org/shared",
            "Mac/mixed",
            "Studio/big",
            "Studio/shared",
            "Studio/org/shared"
        ]
    );
    let response = f.models().send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let actual: Value = response.json().await.unwrap();
    assert_eq!(
        actual,
        json!({"object":"list","data":[model("Mac/small","llm"),model("Mac/alias\nquoted\"","vlm"),model("Mac/shared","llm"),model("Mac/org/shared","llm"),model("Mac/mixed","llm"),model("Studio/big","vlm"),model("Studio/shared","vlm"),model("Studio/org/shared","vlm")]})
    );
    for (server, id, auth) in [
        (1, "Mac/small", "Bearer first-secret"),
        (2, "Studio/big", "Bearer second-secret"),
    ] {
        let request = serde_json::from_value(
            json!({"model":id,"messages":[{"role":"user","content":"Hello"}]}),
        )
        .unwrap();
        let result = sdk.chat().create(request).await.unwrap();
        assert_eq!(result.model, id);
        assert_eq!(result.choices[0].message.content.as_deref(), Some("OK"));
        let call = f.calls.try_recv().unwrap();
        assert_eq!(call.server, server);
        assert_eq!(call.headers["authorization"], auth);
    }
    let request = serde_json::from_value(json!({"model":"Mac/small","prompt":"Hello"})).unwrap();
    let result = sdk.completions().create(request).await.unwrap();
    assert_eq!(result.choices[0].text, "  resolved\nπ");
    assert_eq!(f.calls.try_recv().unwrap().uri, "/v1/completions");
    let request = serde_json::from_value(json!({"model":"Studio/embed","input":"Hello"})).unwrap();
    let reply = sdk.embeddings().create(request).await.unwrap();
    assert_eq!(reply.model, "Studio/embed");
    assert_eq!(reply.data[0].embedding, [-0.012, 0.5]);
    assert_eq!(reply.usage.prompt_tokens, 3);
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.uri, "/v1/embeddings");
    assert_eq!(call.headers["authorization"], "Bearer second-secret");
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn sdk_responses_preserve_strict_structured_output() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    let config = OpenAIConfig::new()
        .with_api_base(format!("{}/v1", f.base))
        .with_api_key(KEY);
    let sdk = async_openai::Client::with_config(config).with_http_client(f.client.clone());
    let mut request = json!({
        "model":"Studio/big", "instructions":"Rank the candidates.", "input":"No evidence.", "store":false,
        "text":{"format":{"type":"json_schema","name":"ranking","strict":true,"schema":{
            "type":"object", "additionalProperties":false, "required":["ranked","missing_evidence"],
            "properties":{
                "missing_evidence":{"type":["string","null"]},
                "ranked":{"type":"array","maxItems":5,"items":{
                    "type":"object","additionalProperties":false,
                    "required":["id","role","explanation","review_justification"],
                    "properties":{
                        "id":{"type":"integer"},"role":{"type":"string","enum":["primary","alternative","coexisting"]},
                        "explanation":{"type":"string"},"review_justification":{"type":["string","null"]}
                    }
                }}
            }
        }}}
    });
    let reply = sdk
        .responses()
        .create(serde_json::from_value(request.clone()).unwrap())
        .await
        .unwrap();
    assert_eq!(reply.model, "Studio/big");
    assert_eq!(
        reply.output_text().unwrap(),
        r#"{"ranked":[],"missing_evidence":null}"#
    );
    assert_eq!(reply.usage.unwrap().total_tokens, 12);
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.uri, "/v1/responses");
    assert_eq!(call.server, 2);
    assert_eq!(call.headers["authorization"], "Bearer second-secret");
    request["model"] = json!("big");
    assert_eq!(
        serde_json::from_slice::<Value>(&call.body).unwrap(),
        request
    );
}

#[tokio::test]
async fn responses_route_by_current_model_only() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    let raw = r#" { "model":"Mac/org/alias", "instructions":"Mac/org/alias", "input":[{"type":"function_call_output","call_id":"call_1","output":"π"}], "store":true, "extension":{"model":"Mac/org/alias"} } "#;
    let response = f.responses().body(raw).send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        response.text().await.unwrap(),
        RESPONSE.replacen("resolved", "Mac/org/alias", 1)
    );
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.headers["authorization"], "Bearer first-secret");
    assert_eq!(call.body, raw.replacen("Mac/org/alias", "org/alias", 1));
    for (previous, status) in [("resp_1", 200), ("missing", 404), ("corrupt", 409)] {
        let body =
            json!({"model":"Mac/org/alias","input":"continue","previous_response_id":previous});
        let response = f.responses().json(&body).send().await.unwrap();
        assert_eq!(response.status(), status);
        assert!(!response.text().await.unwrap().contains("private-error"));
        let call = f.calls.try_recv().unwrap();
        assert_eq!(call.server, 1);
        assert_eq!(
            call.body,
            body.to_string().replace("Mac/org/alias", "org/alias")
        );
    }
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn responses_validate_replies_even_without_prefixes() {
    for id in ["small", "Studio/big"] {
        let f = Fixture::single_for(id).await;
        let send = |input: &str, stream: bool| {
            f.responses()
                .json(&json!({"model":id,"input":input,"stream":stream}))
                .send()
        };
        for input in ["redirect", "late-error", "broken", "failed", "over"] {
            let reply = send(input, false).await.unwrap();
            assert_eq!(reply.status(), 502);
            assert!(!reply.text().await.unwrap().contains("private"));
        }
        assert_eq!(send("json", true).await.unwrap().status(), 502);
        let full = send("limit", false).await.unwrap();
        assert_eq!(full.status(), if id == "small" { 200 } else { 502 });
        let reply = send("incomplete", false).await.unwrap();
        let model = if id == "small" { "resolved" } else { id };
        assert_eq!(
            reply.text().await.unwrap(),
            RESPONSE
                .replace("completed", "incomplete")
                .replacen("resolved", model, 1)
        );
    }
}

#[tokio::test]
async fn responses_stream_lifecycle_and_tool_arguments_incrementally() {
    let delta = r#"data: {"type":"response.function_call_arguments.delta","delta":"{\"model\":\"resolved\"}","model":"resolved"}

"#;
    for (id, returned, status) in [
        ("small", "resolved", "completed"),
        ("Studio/big", "Studio/big", "incomplete"),
    ] {
        let f = Fixture::single_for(id).await;
        let object = RESPONSE.replace('\n', "").replace("completed", status);
        let end = format!(
            "event: response.{status}\ndata: {{\"type\":\"response.{status}\",\"response\":{object}}}\n\n"
        );
        let mut reply = f
            .responses()
            .json(&json!({"model":id,"stream":true,"events":format!("{delta}{end}")}))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.headers()["cache-control"], "no-store");
        assert_eq!(reply.headers()["content-type"], "text/event-stream");
        let first = CREATED.replace("resolved", returned);
        let mut bytes = Vec::new();
        while bytes.len() < first.len() {
            bytes.extend_from_slice(&reply.chunk().await.unwrap().unwrap());
        }
        assert_eq!(bytes, first.as_bytes());
        f.finish.notify_one();
        assert_eq!(
            reply.text().await.unwrap(),
            format!("{delta}{}", end.replacen("resolved", returned, 1))
        );
    }
}

#[tokio::test]
async fn responses_abort_failed_or_truncated_streams() {
    let tail = format!(
        "data: {{\"type\":\"response.completed\",\"response\":{}}}\n\n",
        RESPONSE.replace('\n', "")
    );
    for id in ["small", "Studio/big"] {
        let f = Fixture::single_for(id).await;
        for invalid in [
            &format!("private-error\n\n{tail}"),
            "data: {\"type\":\"error\",\"message\":\"private-error\"}\n\n",
            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":\"private-error\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"object\":\"response\",\"model\":\"x\",\"status\":\"completed\",\"output\":[],\"error\":\"private-error\"}}\n\n",
            "data: private-error\n\n",
            "data: private-error",
            "",
            DONE,
        ] {
            let mut reply = f
                .responses()
                .json(&json!({"model":id,"stream":true,"events":invalid}))
                .send()
                .await
                .unwrap();
            assert!(reply.chunk().await.unwrap().is_some());
            f.finish.notify_one();
            loop {
                match reply.chunk().await {
                    Ok(Some(bytes)) => {
                        assert!(!String::from_utf8_lossy(&bytes).contains("private"))
                    }
                    Ok(None) => panic!("accepted failed or truncated stream"),
                    Err(e) => {
                        assert!(!e.is_timeout());
                        break;
                    }
                }
            }
        }
    }
    let limit = 4 * 1024 * 1024;
    for (id, size, valid) in [
        ("small", limit, true),
        ("small", limit + 1, false),
        ("Studio/big", limit, false),
    ] {
        let f = Fixture::single_for(id).await;
        let mut reply = f
            .responses()
            .json(&json!({"model":id,"stream":true,"events":tail,"event_size":size}))
            .send()
            .await
            .unwrap();
        assert!(reply.chunk().await.unwrap().is_some());
        f.finish.notify_one();
        assert_eq!(reply.bytes().await.is_ok(), valid);
    }
}

#[tokio::test]
async fn embeddings_route_by_prefix_and_preserve_wire_format() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    let raw = r#" { "model":"Mac/org/alias", "input":["Mac/org/alias", "π"], "dimensions":1,"encoding_format":"base64" }"#;
    for id in ["Mac/", "Other/embed", "missing"] {
        let response = f
            .embeddings()
            .json(&json!({"model":id,"input":"hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
    }
    let response = f.embeddings().body(raw).send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        response.text().await.unwrap(),
        BASE64_REPLY.replace("resolved", "Mac/org/alias")
    );
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.server, 1);
    assert_eq!(call.headers["authorization"], "Bearer first-secret");
    assert_eq!(call.body, raw.replacen("Mac/org/alias", "org/alias", 1));
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn embeddings_preserve_truncation_without_retrying() {
    for (prefix, id) in [(None, "embed"), (Some("Studio"), "Studio/embed")] {
        let mut f = Fixture::with_prefixes([prefix]).await;
        for (fields, status) in [
            (r#""input":"short text""#, 200),
            (r#""input":"short text", "truncation":true"#, 200),
            (r#""input":["Studio/embed","π"], "truncation":false"#, 200),
            (r#""input":"failed", "truncation":false"#, 502),
        ] {
            let raw = format!(r#" {{ "model":"{id}", {fields} }} "#);
            let response = f.embeddings().body(raw).send().await.unwrap();
            assert_eq!(response.status(), status);
            assert!(!response.text().await.unwrap().contains("private-error"));
            let call = f.calls.try_recv().unwrap();
            assert_eq!(call.server, 1);
            assert_eq!(call.body, format!(r#" {{ "model":"embed", {fields} }} "#));
            assert!(f.calls.try_recv().is_err());
        }
    }
}

#[tokio::test]
async fn embeddings_validate_before_forwarding_and_bound_requests() {
    let mut f = Fixture::new().await;
    let send = |body: String| f.embeddings().body(body).send();
    for fields in [
        r#""input":"x","input":"ok""#,
        r#""input":"x","model":"embed""#,
        r#""input":"x","dimensions":1,"dimensions":2"#,
        r#""dimensions":1"#,
        r#""input":[]"#,
        r#""input":[1,2]"#,
        r#""input":["x",null]"#,
        r#""input":null"#,
        r#""input":"x","items":[]"#,
        r#""input":"x","stream":false"#,
        r#""input":"x","max_length":128"#,
        r#""input":"x","truncation":false,"truncation":true"#,
        r#""input":"x","truncation":null"#,
        r#""input":"x","truncation":0"#,
        r#""input":"x","truncation":"false""#,
        r#""input":"x","truncation":[]"#,
        r#""input":"x","truncation":{}"#,
        r#""input":"x","user":"a""#,
        r#""input":"x","dimensions":0"#,
        r#""input":"x","dimensions":1.5"#,
        r#""input":"x","dimensions":null"#,
        r#""input":"x","encoding_format":null"#,
        r#""input":"x","encoding_format":"int8""#,
    ] {
        let body = format!(r#"{{"model":"embed",{fields}}}"#);
        assert_eq!(send(body).await.unwrap().status(), 400, "{fields}");
    }
    let batch = |n| json!({"model":"embed","input":vec!["x"; n]}).to_string();
    assert_eq!(send(batch(65)).await.unwrap().status(), 400);
    let raw = r#"{"model":"embed","input":"Hi","encoding_format":"float"}"#;
    let limit = 4 * 1024 * 1024;
    let full = raw.to_owned() + &" ".repeat(limit - raw.len());
    assert_eq!(send(format!("{full} ")).await.unwrap().status(), 413);
    for mock in &mut f.servers {
        assert!(mock.discovery.try_recv().is_err());
    }
    assert!(f.calls.try_recv().is_err());
    for valid in [full, batch(64)] {
        let response = f.embeddings().body(valid).send().await.unwrap();
        assert_eq!(response.status(), 200);
        for mock in &mut f.servers {
            assert!(mock.discovery.is_empty());
        }
    }
}

#[tokio::test]
async fn embeddings_check_json_even_without_a_prefix() {
    for (prefix, id) in [(None, "embed"), (Some("Studio"), "Studio/embed")] {
        let f = Fixture::with_prefixes([prefix]).await;
        let request = |input| f.embeddings().json(&json!({"model":id,"input":input}));
        for input in [
            "failed",
            "redirect",
            "stream",
            "late-error",
            "bad-vector",
            "bad-index",
            "over",
        ] {
            let response = request(input).send().await.unwrap();
            assert_eq!(response.status(), 502);
            assert!(!response.text().await.unwrap().contains("private-error"));
        }
        let invalid = json!({"model":id,"input":"bad-base64","encoding_format":"base64"});
        let response = f.embeddings().json(&invalid).send().await.unwrap();
        assert_eq!(response.status(), 502);
        let response = request("limit").send().await.unwrap();
        // The longer public ID would make the outgoing JSON exceed 4 MiB.
        assert_eq!(response.status(), if prefix.is_some() { 502 } else { 200 });
        let response = request("hello").send().await.unwrap();
        assert_eq!(
            response.text().await.unwrap(),
            VECTOR_REPLY.replace("resolved", id)
        );
    }
}

#[tokio::test]
async fn live_catalog_updates_list_and_metadata() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    f.servers[1].set_models(vec![model("dup", "llm"), model("dup", "reranker")]);
    for (alias, limit) in [("old", 4096), ("new", 32768)] {
        let mut entry = model("small", "llm");
        entry["max_model_len"] = json!(limit);
        f.servers[0].set_models(vec![entry.clone(), model(alias, "llm")]);
        let listing: Value = f.models().send().await.unwrap().json().await.unwrap();
        entry["id"] = json!("Mac/small");
        assert_eq!(
            listing["data"],
            json!([entry, model(&format!("Mac/{alias}"), "llm")])
        );
        for mock in &mut f.servers {
            mock.assert_discovery();
        }
    }
}

#[tokio::test]
async fn concurrent_inference_never_discovers_even_when_listing_fails() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    f.servers[1].catalog.send_replace((
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":"private-error"}),
    ));
    let (chat, text, embeddings, responses) = tokio::join!(
        f.chat().json(&json!({"model":"Mac/new"})).send(),
        f.text()
            .json(&json!({"model":"Mac/new","prompt":"hi"}))
            .send(),
        f.embeddings()
            .json(&json!({"model":"Mac/small","input":"hi"}))
            .send(),
        f.responses().json(&json!({"model":"Mac/new"})).send(),
    );
    for result in [chat, text, embeddings, responses] {
        assert_eq!(result.unwrap().status(), 200);
        assert_eq!(f.calls.try_recv().unwrap().server, 1);
    }
    assert!(f.servers.iter().all(|s| s.discovery.is_empty()));
    let listing = f.models().send().await.unwrap();
    assert_eq!(listing.status(), 502);
    assert!(!listing.text().await.unwrap().contains("private-error"));
    f.servers[1].assert_discovery();
    let reply = f
        .chat()
        .json(&json!({"model":"Mac/missing","test":"not-found"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status(), 404);
    assert!(!reply.text().await.unwrap().contains("private-error"));
    assert_eq!(f.calls.try_recv().unwrap().server, 1);
    assert!(f.servers[1].discovery.is_empty());
    f.servers[1].set_models(vec![]);
    assert_eq!(f.models().send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn prefixed_models_route_by_exact_prefix() {
    let mut f = Fixture::with_prefixes([Some("MacBookPro"), Some("studio_2.0-a")]).await;
    for (id, original, n, key) in [
        ("MacBookPro/shared", "shared", 1, FIRST),
        ("studio_2.0-a/shared", "shared", 2, SECOND),
        ("studio_2.0-a/org/shared", "org/shared", 2, SECOND),
    ] {
        let reply: Value = f
            .chat()
            .json(&json!({"model":id}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reply["model"], id);
        let call = f.calls.try_recv().unwrap();
        assert_eq!(call.server, n);
        assert_eq!(call.headers["authorization"], format!("Bearer {key}"));
        assert_eq!(call.body, json!({"model":original}).to_string());
    }
    for id in [
        "small",
        "shared",
        "macbookpro/shared",
        "MacBookPro/",
        "studio_2.0-a/ ",
    ] {
        assert_eq!(
            f.chat()
                .json(&json!({"model":id}))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    assert!(f.calls.try_recv().is_err());
    assert!(f.servers.iter().all(|s| s.discovery.is_empty()));
}

#[tokio::test]
async fn translates_only_the_top_level_model_token() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    let raw = r#" { "nested":{"model":"Mac/alias\nquoted\""}, "mod\u0065l" : "Mac\/alias\nquoted\"", "test":"alias" } "#;
    let reply = f
        .chat()
        .body(raw)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        f.calls.try_recv().unwrap().body,
        r#" { "nested":{"model":"Mac/alias\nquoted\""}, "mod\u0065l" : "alias\nquoted\"", "test":"alias" } "#
    );
    assert_eq!(
        reply,
        r#"{ "id":"resolved", "model" : "Mac/alias\nquoted\"", "choices":[{"message":{"content":"resolved","model":"resolved"}}] }"#
    );
}

#[tokio::test]
async fn invalid_prefixed_completions_fail_closed() {
    let f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    for case in ["broken", "oversized", "tool"] {
        let response = f
            .chat()
            .json(&json!({"model":"Mac/small","test":case}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert!(!response.text().await.unwrap().contains("private"));
    }
    for case in ["broken", "oversized", "null", "truncated"] {
        let mut response = f
            .chat()
            .json(&json!({"model":"Mac/small","stream":true,"test":case}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        f.finish.notify_one();
        let mut received = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(bytes)) => received.extend_from_slice(&bytes),
                Ok(None) => panic!("{case}: invalid event should abort the stream"),
                Err(error) => {
                    assert!(!error.is_timeout());
                    break;
                }
            }
        }
        assert!(!String::from_utf8_lossy(&received).contains("private"));
    }
}

#[tokio::test]
async fn text_completions_preserve_prompts_and_translate_only_the_model() {
    let mut f = Fixture::with_prefixes([Some("Mac"), Some("Studio")]).await;
    let raw = r#" {"model":"Studio/org/shared", "prompt":"<before>  π\nStudio/org/shared<after>\t<middle>", "temperature":0.20,"top_p":0.9,"max_tokens":19,"stop":["\n","Studio/org/shared"],"stream":false} "#;
    let response = f.text().body(raw).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(
        response.text().await.unwrap(),
        TEXT_REPLY.replacen("resolved", "Studio/org/shared", 1)
    );
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.server, 2);
    assert_eq!(call.uri, "/v1/completions");
    assert_eq!(call.headers["authorization"], "Bearer second-secret");
    assert_eq!(
        call.body,
        raw.replacen("Studio/org/shared", "org/shared", 1)
    );
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn text_completions_stream_and_cancel() {
    for (prefix, id, returned) in [
        (None, "small", "resolved"),
        (None, "big", "resolved"),
        (Some("Mac"), "Mac/small", "Mac/small"),
    ] {
        let f = Fixture::with_prefixes([prefix]).await;
        let mut response = f
            .text()
            .json(&json!({"model":id,"prompt":"Hello", "stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let first = format!("{TEXT_EVENT}\n\n").replacen("resolved", returned, 1);
        let mut bytes = Vec::new();
        while bytes.len() < first.len() {
            bytes.extend_from_slice(&response.chunk().await.unwrap().unwrap());
        }
        assert_eq!(bytes, first.as_bytes());
        f.finish.notify_one();
        assert_eq!(
            response.text().await.unwrap(),
            format!("{TEXT_END}{DONE}").replacen("resolved", returned, 1)
        );

        let mut cancelled = f
            .text()
            .json(&json!({"model":id,"prompt":"Hello", "stream":true,"test":"cancel"}))
            .send()
            .await
            .unwrap();
        assert!(cancelled.chunk().await.unwrap().is_some());
        drop(cancelled);
        tokio::time::timeout(Duration::from_secs(3), f.finish.notified())
            .await
            .expect("upstream stream still open after client disconnect");
    }
}

#[tokio::test]
async fn text_completions_hide_upstream_errors() {
    for id in ["small", "Studio/org/shared"] {
        let f = Fixture::single_for(id).await;
        for case in ["failure", "redirect", "late-error", "oversized"] {
            let response = f
                .text()
                .json(&json!({"model":id,"prompt":"Hello","test":case}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 502);
            assert!(!response.headers().contains_key("x-private"));
            assert!(!response.text().await.unwrap().contains("private"));
        }
        let mut response = f
            .text()
            .json(&json!({"model":id,"prompt":"Hello","stream":true,"test":"late-error"}))
            .send()
            .await
            .unwrap();
        assert!(response.chunk().await.unwrap().is_some());
        f.finish.notify_one();
        assert!(!response.bytes().await.unwrap_err().is_timeout());
    }
}

#[tokio::test]
async fn raw_routing_and_errors() {
    let mut f = Fixture::new().await;
    let raw = r#" { "model":"alias\nquoted\"", "messages":[{"role":"tool","tool_call_id":"abc","content":"private-payload"}], "chat_template_kwargs":{"model":"nested"}, "test":"tool" } "#;
    let response = f
        .chat()
        .query(&[("private-query", 1)])
        .header("x-private", "private-header")
        .body(raw)
        .send()
        .await
        .unwrap();
    assert!(!response.headers().contains_key("x-private"));
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.text().await.unwrap(), TOOL_REPLY);
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.server, 1);
    assert_eq!(call.headers["authorization"], "Bearer first-secret");
    assert_eq!(call.headers.get_all("authorization").iter().count(), 1);
    assert!(!call.headers.contains_key("x-private"));
    assert!(call.uri.query().is_none());
    assert_eq!(call.body, raw);

    for case in ["failure", "redirect"] {
        let response = f
            .chat()
            .json(&json!({"model":"private-unlisted","test":case}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(!response.headers().contains_key("x-private"));
        let error = response.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["message"], "Upstream failed");
        assert_eq!(f.calls.try_recv().unwrap().server, 1);
    }
    let rejected = f
        .client
        .get(format!("{}/v1/models?private-query", f.base))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 401);
    let unknown = f
        .client
        .get(format!("{}/private-path", f.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
    let raw = r#" { "prompt": "private-prompt", "model":"small" } "#;
    let response = f
        .text()
        .query(&[("private-query", 1)])
        .header("x-private", "private-header")
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), TEXT_REPLY);
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.server, 1);
    assert_eq!(call.uri, "/v1/completions");
    assert!(!call.headers.contains_key("x-private"));
    assert_eq!(call.headers["authorization"], "Bearer first-secret");
    assert_eq!(call.body, raw);
    let response = f
        .embeddings()
        .json(&json!({"model":"embed","input":"private-input"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(f.calls.try_recv().unwrap().server, 1);
    let raw = r#" { "model":"small", "input":"private-input" } "#;
    let response = f
        .responses()
        .query(&[("private-query", 1)])
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), RESPONSE);
    let call = f.calls.try_recv().unwrap();
    assert_eq!(call.uri, "/v1/responses");
    assert_eq!(call.body, raw);
    assert!(f.calls.try_recv().is_err());
}

#[test]
fn stdout_contains_only_request_summaries() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "raw_routing_and_errors", "--nocapture"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for secret in [
        KEY,
        FIRST,
        SECOND,
        "private-",
        "127.0.0.1",
        "http://",
        "nested",
        "resolved",
        "-1.20e-2",
    ] {
        assert!(!stdout.contains(secret));
    }
    let lines: Vec<_> = stdout
        .lines()
        .filter(|line| line.contains("headers_ms="))
        .collect();
    assert_eq!(lines.len(), 8);
    assert!(lines[0].contains("POST /v1/chat/completions status=200 headers_ms="));
    assert!(lines[0].ends_with(r#"model="alias\nquoted\"" backend=omlx1"#));
    assert!(!lines[1].contains("model="));
    assert!(lines[3].contains("GET /v1/models status=401 headers_ms="));
    assert!(lines[4].contains("GET unmatched status=404 headers_ms="));
    assert!(lines[5].contains("POST /v1/completions status=200 headers_ms="));
    assert!(lines[5].ends_with("model=\"small\" backend=omlx1"));
    assert!(lines[6].starts_with("POST /v1/embeddings status=200 headers_ms="));
    assert_eq!(lines[6].split_whitespace().count(), 4);
    assert!(lines[7].starts_with("POST /v1/responses status=200 headers_ms="));
    assert_eq!(lines[7].split_whitespace().count(), 4);
}

#[tokio::test]
async fn streams_before_upstream_finishes() {
    for (prefix, requested, returned) in [
        (None, "big", "resolved"),
        (Some("Studio"), "Studio/big", "Studio/big"),
    ] {
        let f = Fixture::with_prefixes([prefix]).await;
        let mut response = f
            .chat()
            .json(&json!({"model":requested, "stream":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let first = format!(
            ": keepalive\r\n\r\ndata: {{\"model\":\"{returned}\",\r\ndata: \"delta\":{{\"model\":\"resolved\"}}}}\r\n\r\n"
        );
        let mut bytes = Vec::new();
        while bytes.len() < first.len() {
            bytes.extend_from_slice(&response.chunk().await.unwrap().unwrap());
        }
        assert_eq!(bytes, first.as_bytes());
        f.servers[0].set_models(vec![]);
        let next = f
            .chat()
            .json(&json!({"model":requested}))
            .send()
            .await
            .unwrap();
        assert_eq!(next.status(), 200);
        assert!(f.servers[0].discovery.is_empty());
        f.finish.notify_one();
        assert_eq!(
            response.text().await.unwrap(),
            format!(
                "data: {{\"model\":\"{returned}\",{TOOL_DELTA}}}\n\ndata: {{\"model\":\"{returned}\",\"usage\":{{}}}}\n\ndata: {{\"choices\":[]}}\n\n{DONE}"
            )
        );
    }
}

async fn assert_api_auth(f: &Fixture) {
    for request in [
        f.client.get(format!("{}/v1/models", f.base)),
        f.client
            .post(format!("{}/v1/responses", f.base))
            .body(r#"{"model":"small","input":"Hi"}"#),
        f.client
            .post(format!("{}/v1/embeddings", f.base))
            .body(r#"{"model":"embed","input":"Hi"}"#),
        f.client
            .post(format!("{}/v1/completions", f.base))
            .body(r#"{"model":"small","prompt":"Hi"}"#),
        f.client
            .post(format!("{}/v1/chat/completions", f.base))
            .body(r#"{"model":"small"}"#),
    ] {
        for bad in [
            request.try_clone().unwrap(),
            request.try_clone().unwrap().bearer_auth(FIRST),
            request
                .try_clone()
                .unwrap()
                .bearer_auth(KEY)
                .bearer_auth(KEY),
        ] {
            let response = bad.send().await.unwrap();
            assert_eq!(response.status(), 401);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
    }
}

#[tokio::test]
async fn rejects_before_forwarding() {
    let mut f = Fixture::with_prefixes([Some("Mac")]).await;
    assert_eq!(f.client.get(&f.base).send().await.unwrap().status(), 404);
    assert_api_auth(&f).await;
    let models = format!("{}/v1/models", f.base);
    for request in [
        f.client.head(&models),
        f.client.post(&models),
        f.client.get(format!("{}/v1/responses", f.base)),
        f.client.get(format!("{}/v1/embeddings", f.base)),
        f.client.get(format!("{}/v1/completions", f.base)),
        f.client.get(format!("{}/v1/chat/completions", f.base)),
    ] {
        assert_eq!(request.bearer_auth(KEY).send().await.unwrap().status(), 405);
    }
    for body in [
        "{",
        "{}",
        r#"["small"]"#,
        r#"{"model":null}"#,
        r#"{"model":"small","mod\u0065l":"big"}"#,
        r#"{"model":"small"}{}"#,
    ] {
        assert_eq!(f.chat().body(body).send().await.unwrap().status(), 400);
        assert_eq!(f.responses().body(body).send().await.unwrap().status(), 400);
    }
    for fields in [
        r#""stream":null"#,
        r#""stream":"true""#,
        r#""stream":true,"stream":false"#,
    ] {
        let body = format!(r#"{{"model":"small",{fields}}}"#);
        assert_eq!(f.responses().body(body).send().await.unwrap().status(), 400);
    }
    let lookup = format!("{}/v1/responses/resp_1", f.base);
    for request in [f.client.get(&lookup), f.client.delete(&lookup)] {
        assert_eq!(request.bearer_auth(KEY).send().await.unwrap().status(), 404);
    }
    let body = format!(
        r#"{{"model":"small","extra":"{}"}}"#,
        "x".repeat(4 * 1024 * 1024)
    );
    assert_eq!(
        f.responses()
            .body(body.clone())
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(f.chat().body(body).send().await.unwrap().status(), 413);
    for mock in &mut f.servers {
        assert!(mock.discovery.try_recv().is_err());
    }
    for model in ["shared", "mixed", "embed", "missing", "Small"] {
        assert_eq!(
            f.responses()
                .json(&json!({"model":model}))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        assert_eq!(
            f.chat()
                .json(&json!({"model":model}))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
    }
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn text_completions_reject_unsupported_requests_before_forwarding() {
    let mut f = Fixture::with_prefixes([Some("Mac")]).await;
    for body in [
        r#"{"model":"small"}"#,
        r#"{"prompt":"Hi"}"#,
        r#"{"model":"small","model":"small","prompt":"Hi"}"#,
        r#"{"model":"small","prompt":"a","pr\u006fmpt":"b"}"#,
        r#"{"model":"small","prompt":["a","b"]}"#,
        r#"{"model":"small","prompt":[1,2]}"#,
        r#"{"model":"small","prompt":null}"#,
        r#"{"model":"small","prompt":"a","suffix":"b"}"#,
        r#"{"model":"small","prompt":"a","suffix":null}"#,
        r#"{"model":"small","prompt":"a","stream":"true"}"#,
        r#"["small","a"]"#,
    ] {
        assert_eq!(
            f.text().body(body).send().await.unwrap().status(),
            400,
            "{body}"
        );
    }
    let body = json!({"model":"small","prompt":"x".repeat(4 * 1024 * 1024)});
    assert_eq!(f.text().json(&body).send().await.unwrap().status(), 413);
    for mock in &mut f.servers {
        assert!(mock.discovery.try_recv().is_err());
    }
    for model in ["shared", "mixed", "embed", "missing"] {
        let response = f
            .text()
            .json(&json!({"model":model,"prompt":"Hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
    }
    assert!(f.calls.try_recv().is_err());
}

#[tokio::test]
async fn routes_by_server_number_not_discovery_order() {
    for count in [1, 3] {
        let ready = Arc::new(Barrier::new(count));
        let mut servers = Vec::new();
        for n in 1..=count {
            let ready = ready.clone();
            let list = get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], format!("Bearer key-{n}"));
                // All lookups must be in flight before the last server can reply first.
                ready.wait().await;
                if n != count {
                    tokio::task::yield_now().await;
                }
                let mut models = vec![model(&format!("model-{n}"), "llm")];
                if n == 1 || n == 3 {
                    models.push(model("overlap", "vlm"));
                }
                Json(json!({"object":"list", "data":models}))
            });
            let chat = post(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], format!("Bearer key-{n}"));
                Json(json!({"server":n,"model":format!("model-{n}")}))
            });
            let app = Router::new()
                .route("/v1/models", list)
                .route("/v1/chat/completions", chat);
            let mut backend = server(serve(app).await, &format!("key-{n}"));
            backend.prefix = (count > 1).then(|| format!("s{n}"));
            servers.push(backend);
        }
        let (app, _) = tokio::time::timeout(Duration::from_secs(5), gateway(KEY, servers))
            .await
            .expect("discovery did not run concurrently")
            .unwrap();
        let base = serve(app).await;
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let listing: Value = client
            .get(format!("{base}/v1/models"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let expected = if count == 1 {
            vec!["model-1", "overlap"]
        } else {
            vec![
                "s1/model-1",
                "s1/overlap",
                "s2/model-2",
                "s3/model-3",
                "s3/overlap",
            ]
        };
        let ids: Vec<_> = listing["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected);
        let chat = |id: &str| {
            client
                .post(format!("{base}/v1/chat/completions"))
                .bearer_auth(KEY)
                .json(&json!({"model":id}))
        };
        let reply = chat(if count == 1 { "model-1" } else { "s3/model-3" })
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(reply["server"], count);
        if count == 3 {
            assert_eq!(chat("overlap").send().await.unwrap().status(), 404);
        }
    }
}

#[tokio::test]
async fn startup_summary_lists_only_public_routes_and_masks_keys() {
    let (tx, _calls) = mpsc::unbounded_channel();
    let [one, two] = Fixture::mocks(Ipv4Addr::LOCALHOST, tx, Arc::new(Notify::new())).await;
    let mut first = server(one.upstream.endpoint, "private-7x");
    two.set_models(vec![model("dup", "llm"), model("dup", "embedding")]);
    let two = two.upstream.endpoint;
    first.prefix = Some("Mac".into());
    let (_, summary) = gateway(
        KEY,
        [
            first,
            Upstream {
                prefix: Some("B".into()),
                ..server(two.clone(), "xy")
            },
            Upstream {
                prefix: Some("C".into()),
                ..server(two, "z")
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(
        summary,
        format!(
            r#"oMLX Gateway v{}

omlx1  127.0.0.1  key=…7x  prefix=Mac  models=5
  "Mac/small"
  "Mac/alias\nquoted\""
  "Mac/shared"
  "Mac/org/shared"
  "Mac/mixed"

omlx2  127.0.0.1  key=…  prefix=B  models=0

omlx3  127.0.0.1  key=…  prefix=C  models=0

Ambiguous IDs excluded: 2.

Total: models=5  servers=3"#,
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[tokio::test]
async fn failed_discovery_or_bind_never_prints_the_summary() {
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for (status, expected) in [
        (StatusCode::UNAUTHORIZED, "discovery failed"),
        (StatusCode::OK, "cannot listen"),
    ] {
        let endpoint = serve(Router::new().route(
            "/v1/models",
            get(move || async move {
                (
                    status,
                    Json(json!({"object":"list","data":[model("private-model", "llm")]})),
                )
            }),
        ))
        .await;
        let bind = occupied.local_addr().unwrap().to_string();
        let output = tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_omlx-gateway"))
                .env_clear()
                .env("GATEWAY_API_KEY", KEY)
                .env("GATEWAY_BIND_ADDR", bind)
                .env("OMLX1_ENDPOINT", endpoint)
                .env("OMLX1_API_KEY", "private-7x")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected));
        for private in ["127.0.0.1", "7x", KEY, "private"] {
            assert!(!error.contains(private));
        }
    }
}

#[test]
fn binary_rejects_invalid_backend_configuration_before_discovery() {
    let endpoint = "http://127.0.0.1:0";
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_omlx-gateway"));
    cmd.env_clear().env("GATEWAY_API_KEY", KEY);
    let rejects = |cmd: &mut Command, expected: &str| {
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
        for private in [
            KEY,
            FIRST,
            SECOND,
            OPERATOR,
            "third-secret",
            "http://",
            "private",
        ] {
            assert!(!error.contains(private));
        }
    };
    rejects(&mut cmd, "OMLX1_ENDPOINT");
    for name in [
        "OMLX0_API_KEY",
        "OMLX01_ENDPOINT",
        "OMLX999999999999999999999_API_KEY",
    ] {
        cmd.env(name, "private");
        rejects(&mut cmd, name);
        cmd.env_remove(name);
    }
    cmd.env("OMLX1_API_KEY", FIRST);
    rejects(&mut cmd, "OMLX1_ENDPOINT");
    cmd.env("OMLX1_ENDPOINT", endpoint)
        .env("GATEWAY_USAGE_DIR", "private-missing-directory");
    rejects(&mut cmd, "GATEWAY_DASHBOARD_PASSWORD");
    for invalid in ["", KEY, "private", "passwordpasswordpasswordpassword"] {
        cmd.env("GATEWAY_DASHBOARD_PASSWORD", invalid);
        rejects(&mut cmd, "GATEWAY_DASHBOARD_PASSWORD");
    }
    cmd.env("GATEWAY_DASHBOARD_PASSWORD", OPERATOR);
    rejects(&mut cmd, "GATEWAY_USAGE_DIR");
    for invalid in ["", "1", "TRUE", "private"] {
        cmd.env("GATEWAY_DASHBOARD_PUBLIC", invalid);
        rejects(&mut cmd, "GATEWAY_DASHBOARD_PUBLIC");
    }
    cmd.env("GATEWAY_DASHBOARD_PUBLIC", "true");
    rejects(&mut cmd, "GATEWAY_DASHBOARD_PUBLIC");
    cmd.env("GATEWAY_DASHBOARD_PASSWORD", "");
    rejects(&mut cmd, "GATEWAY_DASHBOARD_PASSWORD");
    cmd.env_remove("GATEWAY_DASHBOARD_PASSWORD");
    rejects(&mut cmd, "GATEWAY_USAGE_DIR");
    cmd.env("GATEWAY_DASHBOARD_PUBLIC", "false");
    rejects(&mut cmd, "GATEWAY_DASHBOARD_PASSWORD");
    cmd.env_remove("GATEWAY_USAGE_DIR")
        .env("GATEWAY_DASHBOARD_PUBLIC", "true");
    rejects(&mut cmd, "GATEWAY_USAGE_DIR");
    cmd.env_remove("GATEWAY_DASHBOARD_PUBLIC");
    cmd.env("OMLX1_ENDPOINT", endpoint)
        .env("OMLX3_API_KEY", "third-secret")
        .env("OMLX3_ENDPOINT", endpoint);
    rejects(&mut cmd, "OMLX2_ENDPOINT");
    cmd.env("OMLX2_ENDPOINT", endpoint);
    rejects(&mut cmd, "OMLX2_API_KEY");
    cmd.env("OMLX2_API_KEY", SECOND);
    rejects(&mut cmd, "OMLX1_PREFIX");
    cmd.env("OMLX1_PREFIX", "private");
    rejects(&mut cmd, "OMLX2_PREFIX");
    cmd.env("OMLX2_PREFIX", "private");
    rejects(&mut cmd, "OMLX2_PREFIX");
    for prefix in ["", "private/", "private name", "private\n", "privateß"] {
        cmd.env("OMLX2_PREFIX", prefix);
        rejects(&mut cmd, "OMLX2_PREFIX");
    }
    cmd.env_remove("OMLX2_PREFIX")
        .env("OMLX4_PREFIX", "private");
    rejects(&mut cmd, "OMLX4_PREFIX");
    cmd.env_remove("OMLX4_PREFIX");
    for key in ["", "private key", KEY] {
        cmd.env("OMLX3_API_KEY", key);
        rejects(&mut cmd, "OMLX3_API_KEY");
    }
    cmd.env("OMLX3_API_KEY", "third-secret");
    cmd.env("OMLX1_ALLOW_HTTP", "true")
        .env("OMLX2_ALLOW_HTTP", "private");
    rejects(&mut cmd, "OMLX2_ALLOW_HTTP");
    cmd.env("OMLX2_ALLOW_HTTP", "false")
        .env("OMLX1_ENDPOINT", "http://192.0.2.1")
        .env("OMLX2_ENDPOINT", "http://[2001:db8::1]");
    rejects(&mut cmd, "OMLX2_ENDPOINT");
    cmd.env_remove("OMLX1_ALLOW_HTTP");
    rejects(&mut cmd, "OMLX1_ENDPOINT");
    cmd.env("OMLX1_ENDPOINT", endpoint)
        .env("OMLX2_ENDPOINT", endpoint);
    for invalid in ["", "http://private.invalid/v1"] {
        cmd.env("OMLX3_ENDPOINT", invalid);
        rejects(&mut cmd, "OMLX3_ENDPOINT");
    }
}

#[tokio::test]
async fn rejects_weak_gateway_keys_before_discovery() {
    let (tx, _calls) = mpsc::unbounded_channel();
    let [mut mock, _] = Fixture::mocks(Ipv4Addr::LOCALHOST, tx, Arc::new(Notify::new())).await;
    for bad in [
        &KEY[..31],
        "replace-with-a-strong-independent-key",
        "replace-with-your-gateway-key",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "passwordpasswordpasswordpassword",
        &"aZ49xB27".repeat(6), // Scores 3/4 despite its length and character mix.
        &format!("{KEY},"),
        &format!("{KEY} "),
    ] {
        let error = gateway(bad, [mock.upstream.clone()]).await.unwrap_err();
        assert!(error.contains("GATEWAY_API_KEY"));
        assert!(error.contains("openssl rand -hex 32"));
        assert!(!error.contains(bad));
    }
    assert!(mock.discovery.try_recv().is_err());
}

#[tokio::test]
async fn restarting_with_a_new_gateway_key_revokes_the_old_one() {
    let (tx, _calls) = mpsc::unbounded_channel();
    let [mut mock, _] = Fixture::mocks(Ipv4Addr::LOCALHOST, tx, Arc::new(Notify::new())).await;
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let replacement = "70a3e91dc41868d294bb245c0ef33f479687a36b7e1924bdc948f1b3aee04271";
    for current in [KEY, replacement] {
        let (app, _) = gateway(current, [mock.upstream.clone()]).await.unwrap();
        mock.assert_discovery();
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let url = format!("http://{}/v1/models", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async { stopped.await.unwrap() })
                .await
                .unwrap();
        });
        if current == replacement {
            let old = client.get(&url).bearer_auth(KEY).send().await.unwrap();
            assert_eq!(old.status(), 401);
            assert!(mock.discovery.try_recv().is_err());
        }
        let response = client.get(&url).bearer_auth(current).send().await.unwrap();
        assert_eq!(response.status(), 200);
        mock.assert_discovery();
        stop.send(()).unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn fails_closed_at_startup() {
    let ok = serve(Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"object":"list","data":[]})) }),
    ))
    .await;
    let upstreams = [server(ok.clone(), FIRST), server(ok, SECOND)];
    for bad in ["", " ", FIRST, SECOND] {
        assert!(gateway(bad, upstreams.clone()).await.is_err());
    }
    for invalid in [
        "",
        "file:///",
        "https://example.test/v1",
        "http://user@example.test",
    ] {
        let result = gateway(KEY, [server(invalid.into(), FIRST), upstreams[1].clone()]).await;
        assert!(matches!(
            result.unwrap_err().as_str(),
            "OMLX1_ENDPOINT: invalid oMLX endpoint"
                | "OMLX1_ENDPOINT: expected an oMLX HTTP(S) origin"
        ));
    }
    for response in [
        (StatusCode::OK, "{}"),
        (StatusCode::OK, r#"["list",[]]"#),
        (StatusCode::SERVICE_UNAVAILABLE, "private-error"),
    ] {
        let bad =
            serve(Router::new().route("/v1/models", get(move || async move { response }))).await;
        let result = gateway(
            KEY,
            [
                Upstream {
                    prefix: Some("A".into()),
                    ..upstreams[0].clone()
                },
                Upstream {
                    prefix: Some("B".into()),
                    ..upstreams[1].clone()
                },
                Upstream {
                    prefix: Some("C".into()),
                    ..server(bad, "third-secret")
                },
            ],
        )
        .await;
        assert!(matches!(
            result.unwrap_err().as_str(),
            "omlx3: invalid oMLX catalog" | "omlx3: oMLX discovery failed"
        ));
    }
}
