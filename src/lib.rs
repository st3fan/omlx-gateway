mod catalog;
mod translate;
mod transport;
mod usage;

pub use usage::UsageConfig;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
    time::Instant,
};

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, MatchedPath, Request, State, rejection::BytesRejection},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, WWW_AUTHENTICATE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use catalog::Backend;
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;
use translate::Inference;

const TEXT_COMPLETIONS: &str = "/v1/completions";
const EMBEDDINGS: &str = "/v1/embeddings";
const RESPONSES: &str = "/v1/responses";

#[derive(Default, Clone)]
pub struct Upstream {
    pub endpoint: String,
    pub key: String,
    pub prefix: Option<String>,
    pub allow_http: bool,
}

struct Gateway {
    key: String,
    backends: Vec<Backend>,
    // Only for log and usage attribution. Dispatch never depends on discovery.
    advertised: RwLock<HashMap<String, catalog::Advertisement>>,
    usage: Option<Arc<usage::Dashboard>>,
}

pub async fn gateway(
    key: &str,
    upstreams: impl IntoIterator<Item = Upstream>,
) -> Result<(Router, String), String> {
    gateway_with_usage(key, upstreams, None).await
}

pub async fn gateway_with_usage(
    key: &str,
    upstreams: impl IntoIterator<Item = Upstream>,
    usage: Option<UsageConfig>,
) -> Result<(Router, String), String> {
    let valid_key = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic() && b != b',');
    let strong = |s: &str| {
        valid_key(s)
            && s.len() >= 32
            && s != "replace-with-a-strong-independent-key"
            && zxcvbn::zxcvbn(s, &[]).score() == zxcvbn::Score::Four
    };
    if !strong(key) {
        return Err(
            "set GATEWAY_API_KEY to a strong key of at least 32 characters (generate with openssl rand -hex 32)".into(),
        );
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
        let backend =
            Backend::new(server).map_err(|error| format!("OMLX{number}_ENDPOINT: {error}"))?;
        backends.push(backend);
    }
    if backends.is_empty() {
        return Err("set OMLX1_ENDPOINT and OMLX1_API_KEY".into());
    }
    if backends.len() > 1 {
        let mut prefixes = HashSet::new();
        for (number, backend) in (1..).zip(&backends) {
            if !backend.prefix.as_ref().is_some_and(|p| prefixes.insert(p)) {
                return Err(format!("set a unique OMLX{number}_PREFIX for each server"));
            }
        }
    }
    let usage = if let Some(config) = usage {
        if let UsageConfig::Private { password, .. } = &config
            && (!strong(password) || password == key || backends.iter().any(|b| &b.key == password))
        {
            return Err("set GATEWAY_DASHBOARD_PASSWORD to a strong password distinct from all API keys (generate with openssl rand -hex 32)".into());
        }
        let dashboard = tokio::task::spawn_blocking(move || usage::Dashboard::open(config))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(
                "cannot open GATEWAY_USAGE_DIR: check permissions, exclusive access and usage.db",
            )?;
        Some(Arc::new(dashboard))
    } else {
        None
    };
    let snapshot = catalog::discover(&backends).await?;
    let summary = catalog::startup_summary(&backends, &snapshot);
    let state = Arc::new(Gateway {
        key: key.into(),
        backends,
        advertised: RwLock::new(snapshot.advertised),
        usage,
    });
    let mut app = Router::new()
        .route("/v1/models", get(models_list).head(method_denied))
        .route("/v1/chat/completions", post(infer))
        .route(TEXT_COMPLETIONS, post(infer))
        .route(EMBEDDINGS, post(infer))
        .route(RESPONSES, post(infer))
        .method_not_allowed_fallback(method_denied)
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));
    if let Some(dashboard) = &state.usage {
        app = app.route(
            "/",
            get(usage::homepage)
                .head(method_denied)
                .with_state(dashboard.clone()),
        );
    }
    let app = app
        .fallback(|| async { error(StatusCode::NOT_FOUND, "Unknown route") })
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(middleware::map_response(async |response: Response| {
            ([(CACHE_CONTROL, "no-store")], response)
        }))
        .layer(middleware::from_fn(log_request))
        .with_state(state);
    Ok((app, summary))
}

fn authorized(headers: &HeaderMap, scheme: &str, expected: &str) -> bool {
    let mut headers = headers.get_all(AUTHORIZATION).iter();
    headers
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split_once(' '))
        .is_some_and(|(name, token)| {
            scheme.eq_ignore_ascii_case(name)
                && bool::from(expected.as_bytes().ct_eq(token.as_bytes()))
        })
        && headers.next().is_none()
}

async fn authenticate(
    State(gateway): State<Arc<Gateway>>,
    path: MatchedPath,
    mut req: Request,
    next: Next,
) -> Response {
    if !authorized(req.headers(), "Bearer", &gateway.key) {
        return (
            [(WWW_AUTHENTICATE, "Bearer")],
            error(StatusCode::UNAUTHORIZED, "Invalid API key"),
        )
            .into_response();
    }
    let Some(dashboard) = &gateway.usage else {
        return next.run(req).await;
    };
    // A routed inference takes ownership through the end of its body. Discovery and
    // early rejections finish here, without ever recording a client-supplied model.
    let pending = usage::Pending::new(dashboard.clone(), path);
    req.extensions_mut().insert(pending.clone());
    let response = next.run(req).await;
    if let Some(tracker) = pending.take() {
        tracker.finish(response.status()).await;
    }
    response
}

async fn models_list(
    State(gateway): State<Arc<Gateway>>,
) -> Result<Json<catalog::Catalog>, Response> {
    let snapshot = catalog::discover(&gateway.backends)
        .await
        .map_err(|_| error(StatusCode::BAD_GATEWAY, "Model catalog unavailable"))?;
    let (models, advertised) = snapshot.into_chat_models();
    *gateway.advertised.write().unwrap() = advertised;
    Ok(Json(models))
}

fn parse_object<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Option<T> {
    // Serde rejects repeated struct fields, but also accepts positional arrays by default.
    let text = std::str::from_utf8(bytes).ok()?;
    if !text.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(text).ok()
}

async fn infer(
    State(gateway): State<Arc<Gateway>>,
    path: MatchedPath,
    pending: Option<Extension<usage::Pending>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(bytes) => bytes,
        Err(e) => return error(e.status(), "Cannot read request body"),
    };
    let Some((model, range, kind)) = translate::request_model(&body, path.as_str()) else {
        let message = match path.as_str() {
            TEXT_COMPLETIONS => {
                "Expected one model ID, one string prompt, no suffix and an optional boolean stream"
            }
            EMBEDDINGS => {
                "Expected model and 1 to 64 text inputs. Optional fields: encoding_format, dimensions, truncation (boolean)"
            }
            RESPONSES => "Expected one model ID and an optional boolean stream",
            _ => "Expected a JSON object with one model ID",
        };
        return error(StatusCode::BAD_REQUEST, message);
    };
    let (index, original) = if gateway.backends[0].prefix.is_none() {
        (0, model.as_str())
    } else {
        let Some((prefix, original)) = model.split_once('/') else {
            return error(StatusCode::NOT_FOUND, "Missing model prefix");
        };
        let Some(index) = gateway
            .backends
            .iter()
            .position(|b| b.prefix.as_deref() == Some(prefix))
        else {
            return error(StatusCode::NOT_FOUND, "Unknown model prefix");
        };
        (index, original)
    };
    if original.trim().is_empty() {
        return error(StatusCode::NOT_FOUND, "Missing model ID");
    }
    let embedding = matches!(kind, Inference::Embeddings { .. });
    let verified = gateway
        .advertised
        .read()
        .unwrap()
        .get(&model)
        .is_some_and(|ad| ad.embedding == embedding);
    let mut tracker = pending.and_then(|p| p.take());
    if verified && let Some(t) = &mut tracker {
        t.routed(&model);
    }
    let backend = &gateway.backends[index];
    let mut url = backend.origin.clone();
    url.set_path(path.as_str());
    let mut body = if backend.prefix.is_some() {
        translate::replace(&body, range, original)
    } else {
        body
    };
    if let Some(tracker) = &mut tracker
        && matches!(kind, Inference::Chat | Inference::Text)
        && let Some(updated) = translate::request_usage(&body)
    {
        body = updated;
        tracker.private_usage = true;
    }
    let upstream = backend
        .client
        .post(url)
        .bearer_auth(&backend.key)
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await;
    let public_id = (embedding || backend.prefix.is_some()).then_some(model.as_str());
    let mut response = relay(upstream, public_id, kind, &mut tracker).await;
    if let Some(tracker) = tracker {
        tracker.finish(response.status()).await;
    }
    if verified && matches!(kind, Inference::Chat | Inference::Text) {
        response.extensions_mut().insert(Routed {
            model,
            backend: index + 1,
        });
    }
    response
}

async fn relay(
    upstream: Result<reqwest::Response, reqwest::Error>,
    public_id: Option<&str>,
    kind: Inference,
    tracker: &mut Option<usage::Tracker>,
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
    let content_type = match (kind, media_type(response.headers())) {
        (Inference::Responses { stream: true }, Some("text/event-stream")) => "text/event-stream",
        (Inference::Responses { stream: true }, _) => {
            return error(StatusCode::BAD_GATEWAY, "Expected upstream stream");
        }
        (_, Some("application/json")) => "application/json",
        (Inference::Chat | Inference::Text, Some("text/event-stream")) => "text/event-stream",
        _ => return error(StatusCode::BAD_GATEWAY, "Unexpected upstream response"),
    };
    let stream = content_type == "text/event-stream";
    let plain_chat = matches!(kind, Inference::Chat) && public_id.is_none();
    // Even unprefixed requests can fail after an HTTP 200 keepalive.
    let body = if stream && (!plain_chat || tracker.is_some()) {
        translate::stream(response, public_id, kind, tracker.take())
    } else if plain_chat {
        match tracker.take() {
            Some(tracker) => tracker.passthrough_json(response),
            None => Body::from_stream(response.bytes_stream()),
        }
    } else {
        match translate::json_response(response, public_id, kind).await {
            Some(bytes) => {
                if let Some(tracker) = tracker {
                    tracker.observe(&bytes);
                }
                Body::from(bytes)
            }
            None if matches!(kind, Inference::Embeddings { .. }) => {
                return error(StatusCode::BAD_GATEWAY, "Invalid upstream embeddings");
            }
            None if matches!(kind, Inference::Responses { .. }) => {
                return error(StatusCode::BAD_GATEWAY, "Invalid upstream response");
            }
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
