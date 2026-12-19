mod catalog;
mod translate;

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
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;

const TEXT_COMPLETIONS: &str = "/v1/completions";

#[derive(Default, Clone)]
pub struct Upstream {
    pub endpoint: String,
    pub key: String,
    pub prefix: Option<String>,
}

struct Gateway {
    key: String,
    client: Client,
    backends: Vec<Backend>,
    models: Bytes,
    routes: HashMap<String, catalog::Route>,
}

pub async fn gateway(
    key: &str,
    upstreams: impl IntoIterator<Item = Upstream>,
) -> Result<(Router, String), String> {
    let valid_key = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic() && b != b',');
    if !valid_key(key) {
        return Err("missing or invalid GATEWAY_API_KEY".into());
    }
    let mut backends = Vec::new();
    for (number, server) in (1..).zip(upstreams) {
        if let Some(prefix) = &server.prefix {
            if server.endpoint.is_empty() && server.key.is_empty() {
                return Err(format!(
                    "OMLX{number}_PREFIX requires an endpoint and API key"
                ));
            }
            if prefix.is_empty()
                || !prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            {
                return Err(format!("invalid OMLX{number}_PREFIX"));
            }
        }
        if !valid_key(&server.key) || key == server.key {
            return Err(format!(
                "set a valid OMLX{number}_API_KEY distinct from GATEWAY_API_KEY"
            ));
        }
        let backend = Backend::new(&server.endpoint, server.key, server.prefix)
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
    let (models, routes, summary) = catalog::merge(catalogs, &backends);
    let state = Arc::new(Gateway {
        key: key.into(),
        client,
        backends,
        models,
        routes,
    });
    let app = Router::new()
        .route("/v1/models", get(models_list).head(method_denied))
        .route("/v1/chat/completions", post(complete))
        .route(TEXT_COMPLETIONS, post(complete))
        .method_not_allowed_fallback(method_denied)
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .fallback(|| async { error(StatusCode::NOT_FOUND, "Unknown route") })
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(middleware::from_fn(log_request))
        .with_state(state);
    Ok((app, summary))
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

fn parse_object<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Option<T> {
    // Serde rejects repeated struct fields, but also accepts positional arrays by default.
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(text).ok()
}

async fn complete(
    State(gateway): State<Arc<Gateway>>,
    path: MatchedPath,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(bytes) => bytes,
        Err(e) => return error(e.status(), "Cannot read request body"),
    };
    let text = path.as_str() == TEXT_COMPLETIONS;
    let Some((model, range)) = translate::request_model(&body, text) else {
        let message = if text {
            "Expected one model ID, one string prompt, no suffix and an optional boolean stream"
        } else {
            "Expected a JSON object with one model ID"
        };
        return error(StatusCode::BAD_REQUEST, message);
    };
    let Some(route) = gateway
        .routes
        .get(&model)
        .filter(|r| !text || r.supports_text)
    else {
        return error(StatusCode::NOT_FOUND, "Unknown or ambiguous model");
    };
    let backend = &gateway.backends[route.index];
    let mut url = backend.origin.clone();
    url.set_path(path.as_str());
    let body = match &route.original {
        Some(original) => translate::replace(&body, range, original),
        None => body,
    };
    let upstream = gateway
        .client
        .post(url)
        .bearer_auth(&backend.key)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await;
    let public_id = route.original.as_ref().map(|_| model.as_str());
    let mut response = relay(upstream, public_id, text).await;
    response.extensions_mut().insert(Routed {
        model,
        backend: route.index + 1,
    });
    response
}

async fn relay(
    upstream: Result<reqwest::Response, reqwest::Error>,
    public_id: Option<&str>,
    text: bool,
) -> Response {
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
    let status = response.status();
    let content_type = match media_type(response.headers()) {
        Some("application/json") => "application/json",
        Some("text/event-stream") => "text/event-stream",
        _ => return error(StatusCode::BAD_GATEWAY, "Unexpected upstream response"),
    };
    // oMLX can send an error inside a successful text response after a keepalive.
    let body = if !text && public_id.is_none() {
        Body::from_stream(response.bytes_stream())
    } else if content_type == "text/event-stream" {
        translate::stream(response, public_id)
    } else {
        match translate::completion(response, public_id).await {
            Some(body) => body,
            None => return error(StatusCode::BAD_GATEWAY, "Invalid upstream completion"),
        }
    };
    (status, [(CONTENT_TYPE, content_type)], body).into_response()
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
