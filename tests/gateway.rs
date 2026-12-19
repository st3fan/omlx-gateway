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
use omlx_gateway::gateway;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify, mpsc};
use tokio_stream::wrappers::ReceiverStream;

const KEY: &str = "client-secret";
const FIRST: &str = "first-secret";
const SECOND: &str = "second-secret";
const EVENT: &str = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{}\"}}]}}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";
const TOOL_REPLY: &str = r#"{ "choices": [{"message":{"role":"assistant","tool_calls":[{"type":"function","id":"abc","function":{"name":"time","arguments":"{}"}}]}}] }"#;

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

fn mock_chat(request: Value, key: &'static str, gate: Arc<Notify>) -> axum::response::Response {
    if request["stream"] == true {
        let (tx, rx) = mpsc::channel::<Result<_, Infallible>>(1);
        tokio::spawn(async move {
            tx.send(Ok(EVENT)).await.unwrap();
            gate.notified().await;
            tx.send(Ok(DONE)).await.unwrap();
        });
        return (
            [("content-type", "text/event-stream; charset=utf-8")],
            Body::from_stream(ReceiverStream::new(rx)),
        )
            .into_response();
    }
    match request["test"].as_str() {
        Some("redirect") => Redirect::temporary("/v1/models").into_response(),
        Some("failure") => (
            StatusCode::INTERNAL_SERVER_ERROR, [("x-private", key)], "private-error"
        ).into_response(),
        Some("tool") => (
            [("content-type", "application/json"), ("x-private", key)], TOOL_REPLY
        ).into_response(),
        _ => Json(json!({
            "id": "chatcmpl-1", "model": request["model"], "object": "chat.completion", "created": 17,
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "OK"}}]
        })).into_response(),
    }
}

struct Fixture {
    client: Client,
    base: String,
    calls: mpsc::UnboundedReceiver<Call>,
    finish: Arc<Notify>,
}

impl Fixture {
    async fn mocks(
        host: Ipv4Addr,
        tx: mpsc::UnboundedSender<Call>,
        finish: Arc<Notify>,
    ) -> [(String, String); 2] {
        let mut servers = Vec::new();
        for (server, key, models) in [
            (
                1,
                FIRST,
                vec![
                    model("small", "llm"),
                    model("alias\nquoted\"", "vlm"),
                    model("shared", "llm"),
                    model("mixed", "llm"),
                ],
            ),
            (
                2,
                SECOND,
                vec![
                    model("big", "vlm"),
                    model("shared", "vlm"),
                    model("embed", "embedding"),
                    model("mixed", "reranker"),
                ],
            ),
        ] {
            let discovery = tx.clone();
            let chats = tx.clone();
            let gate = finish.clone();
            let list = get(move |headers: HeaderMap, uri: Uri| async move {
                discovery
                    .send(Call {
                        server,
                        headers,
                        uri,
                        body: Bytes::new(),
                    })
                    .unwrap();
                Json(json!({"object":"list","data":models}))
            });
            let chat = post(
                move |headers: HeaderMap, uri: Uri, body: Bytes| async move {
                    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                    chats
                        .send(Call {
                            server,
                            headers,
                            uri,
                            body,
                        })
                        .unwrap();
                    mock_chat(request, key, gate)
                },
            );
            let app = Router::new()
                .route("/v1/models", list)
                .route("/v1/chat/completions", chat);
            servers.push((common::serve_on(app, host).await, key.to_owned()));
        }
        servers.try_into().unwrap()
    }

    async fn new() -> Self {
        let (tx, mut calls) = mpsc::unbounded_channel();
        let finish = Arc::new(Notify::new());
        let servers = Self::mocks(Ipv4Addr::LOCALHOST, tx, finish.clone()).await;
        let app = gateway(KEY, servers).await.unwrap();
        let mut seen = Vec::new();
        for _ in 0..2 {
            let call = calls.try_recv().unwrap();
            seen.push(call.server);
            assert_eq!(
                call.headers["authorization"],
                if call.server == 1 {
                    "Bearer first-secret"
                } else {
                    "Bearer second-secret"
                }
            );
        }
        seen.sort();
        assert_eq!(seen, [1, 2]);
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            client,
            base: serve(app).await,
            calls,
            finish,
        }
    }

    fn chat(&self) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/v1/chat/completions", self.base))
            .bearer_auth(KEY)
    }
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
    let (tx, mut calls) = mpsc::unbounded_channel();
    let [(one, _), (two, _)] =
        Fixture::mocks(bridge.parse().unwrap(), tx, Arc::new(Notify::new())).await;
    let container = Container(docker(&[
        "run",
        "--pull=never",
        "--detach",
        "--read-only",
        "--cap-drop=ALL",
        "-p",
        "127.0.0.1::8080",
        "-e",
        &format!("OMLX1_ENDPOINT={one}"),
        "-e",
        &format!("OMLX1_API_KEY={FIRST}"),
        "-e",
        &format!("OMLX2_ENDPOINT={two}"),
        "-e",
        &format!("OMLX2_API_KEY={SECOND}"),
        "-e",
        &format!("GATEWAY_API_KEY={KEY}"),
        "omlx-gateway:ci",
    ]));
    let address = docker(&["port", &container.0, "8080/tcp"]);
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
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
            model("small", "llm"),
            model("alias\nquoted\"", "vlm"),
            model("big", "vlm")
        ])
    );
    for _ in 0..2 {
        let call = calls.try_recv().unwrap();
        let key = if call.server == 1 { FIRST } else { SECOND };
        assert_eq!(call.headers["authorization"], format!("Bearer {key}"));
    }
}

#[tokio::test]
async fn catalog_and_sdk_chat() {
    let mut f = Fixture::new().await;
    let config = OpenAIConfig::new()
        .with_api_base(format!("{}/v1", f.base))
        .with_api_key(KEY);
    let sdk = async_openai::Client::with_config(config).with_http_client(f.client.clone());
    let models = sdk.models().list().await.unwrap();
    let ids: Vec<_> = models.data.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["small", "alias\nquoted\"", "big"]);
    let actual: Value = f
        .client
        .get(format!("{}/v1/models", f.base))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        actual,
        json!({"object":"list","data":[model("small","llm"),model("alias\nquoted\"","vlm"),model("big","vlm")]})
    );
    for (server, id, auth) in [
        (1, "small", "Bearer first-secret"),
        (2, "big", "Bearer second-secret"),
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
    assert!(f.calls.try_recv().is_err());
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
            .json(&json!({"model":"big","test":case}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        assert!(!response.headers().contains_key("x-private"));
        let error = response.json::<Value>().await.unwrap();
        assert_eq!(error["error"]["message"], "Upstream failed");
        assert_eq!(f.calls.try_recv().unwrap().server, 2);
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
    ] {
        assert!(!stdout.contains(secret));
    }
    let lines: Vec<_> = stdout
        .lines()
        .filter(|line| line.contains("headers_ms="))
        .collect();
    assert_eq!(lines.len(), 5);
    assert!(lines[0].contains("POST /v1/chat/completions status=200 headers_ms="));
    assert!(lines[0].ends_with(r#"model="alias\nquoted\"" backend=omlx1"#));
    assert!(lines[1].ends_with("model=\"big\" backend=omlx2"));
    assert!(lines[3].contains("GET /v1/models status=401 headers_ms="));
    assert!(lines[4].contains("GET unmatched status=404 headers_ms="));
}

#[tokio::test]
async fn streams_before_upstream_finishes() {
    let f = Fixture::new().await;
    let mut response = f
        .chat()
        .json(&json!({"model":"big", "stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut bytes = Vec::new();
    while bytes.len() < EVENT.len() {
        bytes.extend_from_slice(&response.chunk().await.unwrap().unwrap());
    }
    assert_eq!(bytes, EVENT.as_bytes());
    f.finish.notify_one();
    assert_eq!(response.text().await.unwrap(), DONE);
}

#[tokio::test]
async fn rejects_before_forwarding() {
    let mut f = Fixture::new().await;
    for request in [
        f.client.get(format!("{}/v1/models", f.base)),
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
            assert_eq!(bad.send().await.unwrap().status(), 401);
        }
    }
    let models = format!("{}/v1/models", f.base);
    for request in [
        f.client.head(&models),
        f.client.post(&models),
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
    }
    for model in ["shared", "mixed", "embed", "missing", "Small"] {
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
    let body = format!(
        r#"{{"model":"small","extra":"{}"}}"#,
        "x".repeat(4 * 1024 * 1024)
    );
    assert_eq!(f.chat().body(body).send().await.unwrap().status(), 413);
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
                Json(json!({"server":n}))
            });
            let app = Router::new()
                .route("/v1/models", list)
                .route("/v1/chat/completions", chat);
            servers.push((serve(app).await, format!("key-{n}")));
        }
        let app = tokio::time::timeout(Duration::from_secs(5), gateway(KEY, servers))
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
            vec!["model-1", "model-2", "model-3"]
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
        let reply = chat(&format!("model-{count}"))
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
        for private in [KEY, FIRST, SECOND, "third-secret", "http://", "private"] {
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
        .env("OMLX3_API_KEY", "third-secret")
        .env("OMLX3_ENDPOINT", endpoint);
    rejects(&mut cmd, "OMLX2_ENDPOINT");
    cmd.env("OMLX2_ENDPOINT", endpoint);
    rejects(&mut cmd, "OMLX2_API_KEY");
    cmd.env("OMLX2_API_KEY", SECOND);
    for key in ["", "private key", KEY] {
        cmd.env("OMLX3_API_KEY", key);
        rejects(&mut cmd, "OMLX3_API_KEY");
    }
    cmd.env("OMLX3_API_KEY", "third-secret");
    for invalid in ["", "http://private.invalid/v1"] {
        cmd.env("OMLX3_ENDPOINT", invalid);
        rejects(&mut cmd, "OMLX3_ENDPOINT");
    }
}

#[tokio::test]
async fn fails_closed_at_startup() {
    let ok = serve(Router::new().route(
        "/v1/models",
        get(|| async { Json(json!({"object":"list","data":[]})) }),
    ))
    .await;
    let upstreams = [(ok.clone(), FIRST.into()), (ok, SECOND.into())];
    for bad in ["", " ", FIRST, SECOND] {
        assert!(gateway(bad, upstreams.clone()).await.is_err());
    }
    for invalid in [
        "",
        "file:///",
        "https://example.test/v1",
        "http://user@example.test",
    ] {
        let result = gateway(KEY, [(invalid.into(), FIRST.into()), upstreams[1].clone()]).await;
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
                upstreams[0].clone(),
                upstreams[1].clone(),
                (bad, "third-secret".into()),
            ],
        )
        .await;
        assert!(matches!(
            result.unwrap_err().as_str(),
            "omlx3: invalid oMLX catalog" | "omlx3: oMLX discovery failed"
        ));
    }
}
