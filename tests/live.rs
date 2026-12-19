mod common;

use std::{env, time::Duration};

use reqwest::{Client, Response};
use serde_json::{Value, json};

type Server = (String, String);

fn environment() -> [Server; 2] {
    let names = [
        "OMLX1_ENDPOINT",
        "OMLX1_API_KEY",
        "OMLX2_ENDPOINT",
        "OMLX2_API_KEY",
    ];
    let values = names.map(|name| env::var(name).unwrap_or_default());
    let missing: Vec<_> = names
        .into_iter()
        .zip(&values)
        .filter_map(|(name, value)| value.trim().is_empty().then_some(name))
        .collect();
    assert!(missing.is_empty(), "missing: {}", missing.join(", "));
    let [a, first, b, second] = values;
    assert!(
        a.starts_with("https://") && b.starts_with("https://"),
        "live endpoints must use HTTPS"
    );
    [(a, first), (b, second)]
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

async fn stream(mut response: Response, model: &Value) {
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
    let text = std::str::from_utf8(&bytes).expect("non-UTF8 stream");
    let mut events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim));
    assert!(events.next_back() == Some("[DONE]"));
    let mut deltas = 0;
    for data in events {
        let event: Value = serde_json::from_str(data).unwrap_or_else(|_| panic!("invalid event"));
        assert!(event["object"] == "chat.completion.chunk" && event["model"] == *model);
        if event["choices"][0]["delta"].is_object() {
            deltas += 1;
        }
    }
    assert!(chunks > 1 && deltas > 1, "expected incremental chat events");
}

#[tokio::test]
#[ignore = "requires explicit permission to run inference on both oMLX servers"]
async fn two_live_servers() {
    let servers = environment();
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap();
    let key = format!("{:032x}", rand::random::<u128>());
    let upstreams = servers
        .clone()
        .map(|(endpoint, key)| omlx_gateway::Upstream {
            endpoint,
            key,
            prefix: None,
        });
    let (app, _) = omlx_gateway::gateway(&key, upstreams).await.unwrap();
    let gateway = (common::serve(app).await, key);
    let catalogs = [
        models(&client, &servers[0]).await,
        models(&client, &servers[1]).await,
    ];
    let eligible = |m: &&Value| {
        matches!(m["model_type"].as_str(), Some("llm" | "vlm"))
            && catalogs
                .iter()
                .flatten()
                .filter(|other| other["id"] == m["id"])
                .count()
                == 1
    };
    let actual = models(&client, &gateway).await;
    let expected: Vec<_> = catalogs.iter().flatten().filter(eligible).collect();
    assert!(expected.len() == actual.len());
    for advertised in &expected {
        // oMLX generates a fresh `created` timestamp for each discovery request.
        assert!(actual.iter().any(|m| {
            ["id", "model_type", "max_model_len"]
                .iter()
                .all(|&field| m[field] == advertised[field])
        }));
    }

    // Prefer a chat template that honors enable_thinking=false with short output budgets.
    let is_qwen = |m: &&Value| {
        m["id"]
            .as_str()
            .is_some_and(|id| id.to_ascii_lowercase().contains("qwen"))
    };
    for (index, server) in servers.iter().enumerate() {
        let number = index + 1;
        let selected = catalogs[index]
            .iter()
            .filter(eligible)
            .max_by_key(is_qwen)
            .unwrap_or_else(|| panic!("no unique chat model on omlx{number}"));
        let mut request = json!({"model":selected["id"],"messages":[{"role":"user","content":"Count from 1 to 8."}],
            "max_tokens":16,"temperature":0,"chat_template_kwargs":{"enable_thinking":false}});
        eprintln!("omlx{number}: direct and proxied JSON");
        let direct = completion(chat(&client, server, &request).await).await;
        let proxied = completion(chat(&client, &gateway, &request).await).await;
        assert!(direct["model"] == proxied["model"]);
        eprintln!("omlx{number}: direct and proxied SSE");
        request["stream"] = json!(true);
        for target in [server, &gateway] {
            stream(chat(&client, target, &request).await, &direct["model"]).await;
        }
    }
    eprintln!("tool call and synthetic result");
    let tool_model = expected
        .iter()
        .copied()
        .find(is_qwen)
        .unwrap_or(expected[0]);
    tool_round_trip(&client, &gateway, &tool_model["id"]).await;
}

async fn tool_round_trip(client: &Client, gateway: &Server, model: &Value) {
    let mut request = json!({"model":model, "max_tokens":64, "temperature":0,
        "chat_template_kwargs":{"enable_thinking":false},
        "messages":[{"role":"user","content":"Call get_color once to look up the color. Then reply with the color."}],
        "tools":[{"type":"function","function":{"name":"get_color","parameters":{"type":"object","properties":{}}}}],
        "tool_choice":"required"});
    let reply = completion(chat(client, gateway, &request).await).await;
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
    assert!(result["choices"][0]["message"]["content"].is_string());
}
