mod common;

use std::{env, time::Duration};

use reqwest::{Client, Response};
use serde_json::{Value, json};

type Server = (String, String);

fn environment(count: usize) -> Vec<Server> {
    (1..=count)
        .map(|number| {
            let endpoint_name = format!("OMLX{number}_ENDPOINT");
            let key_name = format!("OMLX{number}_API_KEY");
            let endpoint = env::var(&endpoint_name).unwrap_or_default();
            let key = env::var(&key_name).unwrap_or_default();
            assert!(!endpoint.trim().is_empty(), "missing: {endpoint_name}");
            assert!(!key.trim().is_empty(), "missing: {key_name}");
            let valid_endpoint = reqwest::Url::parse(&endpoint).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.path() == "/"
            });
            assert!(valid_endpoint, "invalid {endpoint_name}");
            assert!(
                key.bytes().all(|b| b.is_ascii_graphic() && b != b','),
                "invalid {key_name}"
            );
            (endpoint, key)
        })
        .collect()
}

// Never include reqwest errors, server responses or configuration values in diagnostics.
async fn send(request: reqwest::RequestBuilder) -> Response {
    let response = request
        .send()
        .await
        .unwrap_or_else(|_| panic!("request failed"));
    assert!(
        response.status().is_success(),
        "HTTP {}",
        response.status().as_u16()
    );
    response
}

async fn models(client: &Client, (url, key): &Server) -> Vec<Value> {
    let response = send(
        client
            .get(format!("{}/v1/models", url.trim_end_matches('/')))
            .bearer_auth(key),
    )
    .await;
    let body = response
        .json::<Value>()
        .await
        .unwrap_or_else(|_| panic!("invalid catalog"));
    assert!(body["object"] == "list");
    body["data"].as_array().expect("missing data").clone()
}

async fn chat(client: &Client, (url, key): &Server, body: &Value) -> Response {
    send(
        client
            .post(format!("{}/v1/chat/completions", url.trim_end_matches('/')))
            .bearer_auth(key)
            .json(body),
    )
    .await
}

async fn completion(response: Response) -> Value {
    let reply = response
        .json::<Value>()
        .await
        .unwrap_or_else(|_| panic!("invalid completion"));
    assert!(reply["object"] == "chat.completion" && reply["model"].is_string());
    assert!(reply["choices"][0]["message"]["role"] == "assistant");
    reply
}

async fn read_stream(mut response: Response) -> String {
    assert!(
        response.headers()["content-type"]
            .as_bytes()
            .starts_with(b"text/event-stream")
    );
    let mut bytes = Vec::new();
    let mut chunks = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .unwrap_or_else(|_| panic!("interrupted stream"))
    {
        bytes.extend_from_slice(&chunk);
        chunks += 1;
    }
    assert!(chunks > 1, "expected incremental delivery");
    String::from_utf8(bytes).unwrap_or_else(|_| panic!("non-UTF8 stream"))
}

async fn stream(response: Response, model: &Value) {
    let text = read_stream(response).await;
    let mut events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim));
    assert!(events.next_back() == Some("[DONE]"));
    let mut deltas = 0;
    let mut saw_model = false;
    for data in events {
        let event: Value = serde_json::from_str(data).unwrap_or_else(|_| panic!("invalid event"));
        assert!(event["object"] == "chat.completion.chunk");
        if let Some(id) = event.get("model") {
            assert!(id == model, "unexpected streamed model ID");
            saw_model = true;
        }
        if event["choices"][0]["delta"].is_object() {
            deltas += 1;
        }
    }
    assert!(saw_model, "stream missing model ID");
    assert!(deltas > 1, "expected incremental chat events");
}

#[tokio::test]
#[ignore = "requires explicit permission to run inference on oMLX server 1"]
async fn single_live_server_without_prefix() {
    exercise(&[None]).await;
}

#[tokio::test]
#[ignore = "requires explicit permission to run inference on both oMLX servers with prefixes"]
async fn two_live_servers_with_prefixes() {
    exercise(&prefixes()).await;
}

fn prefixes() -> [Option<String>; 2] {
    let prefixes = ["OMLX1_PREFIX", "OMLX2_PREFIX"].map(|name| {
        let prefix = env::var(name).unwrap_or_default();
        assert!(!prefix.is_empty(), "missing: {name}");
        assert!(
            prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
            "invalid {name}"
        );
        Some(prefix)
    });
    assert!(
        prefixes[0] != prefixes[1],
        "OMLX1_PREFIX and OMLX2_PREFIX must differ"
    );
    prefixes
}

#[derive(Clone)]
struct Advertisement {
    server: usize,
    original: Value,
    public_id: Value,
}

// Prefer a chat template that honors enable_thinking=false with short output budgets.
fn is_qwen(m: &&Advertisement) -> bool {
    m.original["id"]
        .as_str()
        .is_some_and(|id| id.to_ascii_lowercase().contains("qwen"))
}

async fn setup(prefixes: &[Option<String>]) -> (Client, Vec<Server>, Server, Vec<Advertisement>) {
    let servers = environment(prefixes.len());
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap();
    let key = format!("{:032x}", rand::random::<u128>());
    let upstreams = servers
        .iter()
        .zip(prefixes)
        .map(|((endpoint, key), prefix)| omlx_gateway::Upstream {
            endpoint: endpoint.clone(),
            key: key.clone(),
            prefix: prefix.clone(),
            allow_http: false,
        });
    let (app, _) = omlx_gateway::gateway(&key, upstreams)
        .await
        .unwrap_or_else(|_| panic!("gateway startup failed"));
    let gateway = (common::serve(app).await, key);
    let mut advertised = Vec::new();
    for (index, server) in servers.iter().enumerate() {
        for original in models(&client, server).await {
            let id = original["id"].as_str().expect("invalid model ID");
            let public_id = match &prefixes[index] {
                Some(prefix) => json!(format!("{prefix}/{id}")),
                None => json!(id),
            };
            advertised.push(Advertisement {
                server: index,
                original,
                public_id,
            });
        }
    }
    let unique = advertised
        .iter()
        .filter(|m| {
            advertised
                .iter()
                .filter(|other| other.public_id == m.public_id)
                .count()
                == 1
        })
        .cloned()
        .collect();
    (client, servers, gateway, unique)
}

#[tokio::test]
#[ignore = "requires explicit permission to run live embedding inference"]
async fn live_embeddings() {
    let (client, servers, gateway, advertised) = setup(&prefixes()).await;
    let model = advertised
        .iter()
        .find(|m| m.original["model_type"] == "embedding")
        .expect("no unique embedding model");
    // Inference must work before the first gateway list call.
    for (encoding, input, count, truncation) in [
        ("float", json!("hello"), 1, None),
        ("float", json!("hello"), 1, Some(false)),
        ("base64", json!(["hello", "world"]), 2, Some(true)),
        ("base64", json!(["hello", "world"]), 2, Some(false)),
    ] {
        let request = |(url, key): &Server, id: &Value| {
            let mut body =
                json!({"model":id, "input":input, "encoding_format":encoding, "dimensions":16});
            if let Some(flag) = truncation {
                body["truncation"] = json!(flag);
            }
            client
                .post(format!("{}/v1/embeddings", url.trim_end_matches('/')))
                .bearer_auth(key)
                .json(&body)
        };
        let direct = send(request(&servers[model.server], &model.original["id"])).await;
        let routed = send(request(&gateway, &model.public_id)).await;
        assert!(routed.headers()["cache-control"] == "no-store");
        let direct = direct
            .json::<Value>()
            .await
            .unwrap_or_else(|_| panic!("invalid direct embeddings"));
        let body = routed
            .json::<Value>()
            .await
            .unwrap_or_else(|_| panic!("invalid routed embeddings"));
        assert!(body["object"] == "list" && body["model"] == model.public_id);
        assert!(body["data"].as_array().is_some_and(|v| v.len() == count));
        assert!(
            body["data"] == direct["data"] && body["usage"] == direct["usage"],
            "direct and routed embeddings differ"
        );
    }
    assert!(
        models(&client, &gateway)
            .await
            .iter()
            .all(|m| m["id"] != model.public_id)
    );
}

#[tokio::test]
#[ignore = "requires explicit permission to run Responses inference on both oMLX servers"]
async fn live_responses() {
    let (client, servers, gateway, advertised) = setup(&prefixes()).await;
    for (index, server) in servers.iter().enumerate() {
        let model = advertised
            .iter()
            .filter(|m| {
                m.server == index
                    && matches!(m.original["model_type"].as_str(), Some("llm" | "vlm"))
            })
            .max_by_key(is_qwen)
            .expect("no unique chat model");
        for ((url, key), id, route) in [
            (server, &model.original["id"], "direct"),
            (&gateway, &model.public_id, "gateway"),
        ] {
            for stream in [false, true] {
                eprintln!("omlx{}: {route} Responses stream={stream}", index + 1);
                let request = json!({
                    "model":id, "input":"Reply with a JSON object with ok set to true.",
                    "stream":stream, "store":false, "max_output_tokens":64, "temperature":0,
                    "chat_template_kwargs":{"enable_thinking":false},
                    "text":{"format":{"type":"json_schema", "name":"check", "strict":true,
                        "schema":{"type":"object", "properties":{"ok":{"type":"boolean"}},
                                  "required":["ok"], "additionalProperties":false}}}
                });
                let reply = send(
                    client
                        .post(format!("{}/v1/responses", url.trim_end_matches('/')))
                        .bearer_auth(key)
                        .json(&request),
                )
                .await;
                if route == "gateway" {
                    assert!(reply.headers()["cache-control"] == "no-store");
                }
                let body = if stream {
                    let text = read_stream(reply).await;
                    let mut terminal = None;
                    let mut deltas = String::new();
                    for data in text.lines().filter_map(|line| line.strip_prefix("data:")) {
                        if data.trim() == "[DONE]" {
                            continue;
                        }
                        let event: Value =
                            serde_json::from_str(data).unwrap_or_else(|_| panic!("invalid event"));
                        if let Some(response) = event.get("response") {
                            assert!(&response["model"] == id && response["error"].is_null());
                        }
                        if event["type"] == "response.output_text.delta" {
                            deltas.push_str(event["delta"].as_str().expect("missing delta"));
                        } else if event["type"] == "response.completed" {
                            terminal = Some(event["response"].clone());
                        }
                    }
                    assert!(
                        serde_json::from_str::<Value>(&deltas).ok() == Some(json!({"ok":true})),
                        "invalid streamed output"
                    );
                    terminal.expect("missing completed event")
                } else {
                    reply
                        .json::<Value>()
                        .await
                        .unwrap_or_else(|_| panic!("invalid response"))
                };
                assert!(
                    &body["model"] == id
                        && body["status"] == "completed"
                        && body["error"].is_null()
                );
                assert!(
                    body["usage"]["output_tokens"]
                        .as_u64()
                        .is_some_and(|n| n > 0)
                );
                let output = body["output"]
                    .as_array()
                    .expect("missing output")
                    .iter()
                    .find(|item| item["type"] == "message")
                    .expect("missing message");
                let text = output["content"][0]["text"].as_str().expect("missing text");
                assert!(
                    serde_json::from_str::<Value>(text).ok() == Some(json!({"ok":true})),
                    "invalid structured output"
                );
            }
        }
    }
}

async fn exercise(prefixes: &[Option<String>]) {
    let (client, servers, gateway, advertised) = setup(prefixes).await;
    let expected: Vec<_> = advertised
        .iter()
        .filter(|m| matches!(m.original["model_type"].as_str(), Some("llm" | "vlm")))
        .collect();

    // Direct catalogs select safe fixtures, but inference needs no gateway list call.
    for (index, server) in servers.iter().enumerate() {
        let number = index + 1;
        let selected = expected
            .iter()
            .copied()
            .filter(|m| m.server == index)
            .max_by_key(is_qwen)
            .unwrap_or_else(|| panic!("no unique chat model on omlx{number}"));
        let mut request = json!({"model":selected.original["id"],"messages":[{"role":"user","content":"Count from 1 to 8."}],
            "max_tokens":16,"temperature":0,"chat_template_kwargs":{"enable_thinking":false}});
        let mut routed = request.clone();
        routed["model"] = selected.public_id.clone();
        eprintln!("omlx{number}: direct and proxied JSON");
        let direct = completion(chat(&client, server, &request).await).await;
        let proxied = completion(chat(&client, &gateway, &routed).await).await;
        let returned_id = if prefixes[index].is_some() {
            &selected.public_id
        } else {
            &direct["model"]
        };
        assert!(
            proxied["model"] == *returned_id,
            "unexpected completion model ID"
        );
        eprintln!("omlx{number}: direct and proxied SSE");
        request["stream"] = json!(true);
        routed["stream"] = json!(true);
        stream(chat(&client, server, &request).await, &direct["model"]).await;
        stream(chat(&client, &gateway, &routed).await, returned_id).await;
    }
    let actual = models(&client, &gateway).await;
    assert!(expected.len() == actual.len());
    for entry in &expected {
        let model = actual
            .iter()
            .find(|model| model["id"] == entry.public_id)
            .expect("missing public model ID");
        // oMLX generates a fresh `created` timestamp for each discovery request.
        assert!(
            ["model_type", "max_model_len", "owned_by", "object"]
                .iter()
                .all(|&field| model[field] == entry.original[field])
        );
    }
    eprintln!("tool call and synthetic result");
    let tool_model = expected
        .iter()
        .copied()
        .find(is_qwen)
        .unwrap_or(expected[0]);
    tool_round_trip(
        &client,
        &gateway,
        &tool_model.public_id,
        prefixes[tool_model.server].is_some(),
    )
    .await;
}

async fn tool_round_trip(client: &Client, gateway: &Server, model: &Value, prefixed: bool) {
    let mut request = json!({"model":model, "max_tokens":64, "temperature":0,
        "chat_template_kwargs":{"enable_thinking":false},
        "messages":[{"role":"user","content":"Call get_color once to look up the color. Then reply with the color."}],
        "tools":[{"type":"function","function":{"name":"get_color","parameters":{"type":"object","properties":{}}}}],
        "tool_choice":"required"});
    let reply = completion(chat(client, gateway, &request).await).await;
    assert!(
        !prefixed || reply["model"] == *model,
        "unexpected tool-call model ID"
    );
    let message = &reply["choices"][0]["message"];
    let call = &message["tool_calls"][0];
    assert!(
        call["function"]["name"] == "get_color" && call["id"].is_string(),
        "model did not return the requested tool call"
    );
    let messages = request["messages"].as_array_mut().unwrap();
    messages.push(message.clone());
    messages.push(json!({"role":"tool","tool_call_id":call["id"],"content":"blue"}));
    request["tool_choice"] = json!("none");
    let result = completion(chat(client, gateway, &request).await).await;
    assert!(
        !prefixed || result["model"] == *model,
        "unexpected tool-result model ID"
    );
    assert!(result["choices"][0]["message"]["content"].is_string());
}
