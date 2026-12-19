mod catalog;

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, MatchedPath, Request, State, rejection::BytesRejection},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use catalog::Backend;
use futures_util::future::try_join_all;
use reqwest::Client;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use subtle::ConstantTimeEq;

struct Gateway {
    key: String,
    client: Client,
    backends: Vec<Backend>,
    models: Bytes,
    routes: HashMap<String, usize>,
}

pub async fn gateway(
    key: &str,
    upstreams: impl IntoIterator<Item = (String, String)>,
) -> Result<Router, String> {
    let valid_key = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic() && b != b',');
    if !valid_key(key) {
        return Err("missing or invalid GATEWAY_API_KEY".into());
    }
    let mut backends = Vec::new();
    for (number, (endpoint, upstream_key)) in (1..).zip(upstreams) {
        if !valid_key(&upstream_key) || key == upstream_key {
            return Err(format!(
                "set a valid OMLX{number}_API_KEY distinct from GATEWAY_API_KEY"
            ));
        }
        let backend = Backend::new(&endpoint, upstream_key)
            .map_err(|error| format!("OMLX{number}_ENDPOINT: {error}"))?;
        backends.push(backend);
    }
    if backends.is_empty() {
        return Err("set OMLX1_ENDPOINT and OMLX1_API_KEY".into());
    }
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(120))
        .build()
        .map_err(|_| "cannot initialize HTTP client")?;
    // Keep catalog indices aligned with the backends even when discovery finishes out of order.
    let catalogs = try_join_all((1..).zip(&backends).map(async |(number, backend)| {
        backend
            .discover(&client)
            .await
            .map_err(|error| format!("omlx{number}: {error}"))
    }))
    .await?;
    let (models, routes) = catalog::merge(catalogs);
    let state = Arc::new(Gateway {
        key: key.into(),
        client,
        backends,
        models,
        routes,
    });
    Ok(Router::new()
        .route("/v1/models", get(models_list).head(method_denied))
        .route("/v1/chat/completions", post(chat))
        .method_not_allowed_fallback(method_denied)
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "Unknown route") })
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(middleware::from_fn(log_request))
        .with_state(state))
}

async fn authenticate(State(gateway): State<Arc<Gateway>>, req: Request, next: Next) -> Response {
    let mut headers = req.headers().get_all(AUTHORIZATION).iter();
    let authorized = headers
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .is_some_and(|(scheme, token)| {
            scheme.eq_ignore_ascii_case("bearer")
                && bool::from(gateway.key.as_bytes().ct_eq(token.as_bytes()))
        });
    if !authorized || headers.next().is_some() {
        return (
            [(WWW_AUTHENTICATE, "Bearer")],
            error(StatusCode::UNAUTHORIZED, "Invalid API key"),
        )
            .into_response();
    }
    next.run(req).await
}

async fn models_list(State(gateway): State<Arc<Gateway>>) -> impl IntoResponse {
    ([(CONTENT_TYPE, "application/json")], gateway.models.clone())
}

#[derive(Deserialize)]
struct Chat {
    model: String,
}

fn parse_object<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    // Serde rejects repeated struct fields, but also accepts positional arrays by default.
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(text).ok()
}

async fn chat(
    State(gateway): State<Arc<Gateway>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(bytes) => bytes,
        Err(e) => return error(e.status(), "Cannot read request body"),
    };
    let Some(request) = parse_object::<Chat>(&body) else {
        return error(
            StatusCode::BAD_REQUEST,
            "Expected a JSON object with one model ID",
        );
    };
    let Some(&index) = gateway.routes.get(&request.model) else {
        return error(StatusCode::NOT_FOUND, "Unknown or ambiguous model");
    };
    let backend = &gateway.backends[index];
    let upstream = gateway
        .client
        .post(backend.chat_url.clone())
        .bearer_auth(&backend.key)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await;
    let mut response = relay(upstream);
    response.extensions_mut().insert(Routed {
        model: request.model,
        backend: index + 1,
    });
    response
}

fn relay(upstream: Result<reqwest::Response, reqwest::Error>) -> Response {
    let response = match upstream {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            return error(StatusCode::GATEWAY_TIMEOUT, "Upstream timed out");
        }
        Err(_) => return error(StatusCode::BAD_GATEWAY, "Upstream unavailable"),
    };
    if response.status().is_client_error() && !matches!(response.status().as_u16(), 401 | 403) {
        return error(response.status(), "Upstream rejected request");
    }
    if !response.status().is_success() {
        return error(StatusCode::BAD_GATEWAY, "Upstream failed");
    }
    let content_type = match media_type(response.headers()) {
        Some("application/json") => "application/json",
        Some("text/event-stream") => "text/event-stream",
        _ => return error(StatusCode::BAD_GATEWAY, "Unexpected upstream response"),
    };
    (
        response.status(),
        [(CONTENT_TYPE, content_type)],
        Body::from_stream(response.bytes_stream()),
    )
        .into_response()
}

fn media_type(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(CONTENT_TYPE)?
        .to_str()
        .ok()?
        .split(';')
        .next()
        .map(str::trim)
}

async fn method_denied() -> Response {
    error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed")
}

fn error(status: StatusCode, message: &str) -> Response {
    let kind = if status.is_server_error() {
        "server_error"
    } else {
        "invalid_request_error"
    };
    (
        status,
        Json(json!({"error": {"message": message, "type": kind, "param": null, "code": null}})),
    )
        .into_response()
}

#[derive(Clone)]
struct Routed {
    model: String,
    backend: usize,
}

async fn log_request(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().clone();
    let method = match method.as_str() {
        "GET" | "POST" | "HEAD" | "PUT" | "DELETE" | "PATCH" | "OPTIONS" | "TRACE" | "CONNECT" => {
            method.as_str()
        }
        _ => "OTHER",
    };
    let route = req.extensions().get::<MatchedPath>().cloned();
    let response = next.run(req).await;
    let path = route.as_ref().map_or("unmatched", MatchedPath::as_str);
    let status = response.status().as_u16();
    let elapsed = start.elapsed().as_millis();
    let details = response
        .extensions()
        .get::<Routed>()
        .map(|r| format!(" model={:?} backend=omlx{}", r.model, r.backend))
        .unwrap_or_default();
    println!("{method} {path} status={status} headers_ms={elapsed}{details}");
    response
}
