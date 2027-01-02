mod store;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::{
    body::Body,
    extract::{MatchedPath, State},
    http::{HeaderMap, StatusCode, header::WWW_AUTHENTICATE},
    response::{Html, IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::stream::try_unfold;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use time::OffsetDateTime;
use tokio::task::{JoinHandle, spawn_blocking};

pub enum UsageConfig {
    Private {
        directory: PathBuf,
        password: String,
    },
    Public {
        directory: PathBuf,
    },
}

pub struct Dashboard {
    credential: Option<String>,
    history: Mutex<store::History>,
}

impl Dashboard {
    pub fn open(config: UsageConfig) -> Result<Self, ()> {
        let (directory, credential) = match config {
            UsageConfig::Private {
                directory,
                password,
            } => (
                directory,
                Some(BASE64_STANDARD.encode(format!("operator:{password}"))),
            ),
            UsageConfig::Public { directory } => (directory, None),
        };
        Ok(Self {
            credential,
            history: Mutex::new(store::History::open(&directory).map_err(|_| ())?),
        })
    }
}

fn build_links(revision: &str, tag: &str) -> String {
    const REPO: &str = "https://github.com/st3fan/omlx-gateway";
    if revision.len() != 40 || !revision.bytes().all(|b| b.is_ascii_hexdigit()) {
        return String::new();
    }
    let short = &revision[..7];
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let release = if version.len() <= 128
        && version.split('.').count() == 3
        && version.split('.').all(|part| {
            !part.is_empty()
                && (part == "0" || !part.starts_with('0'))
                && part.bytes().all(|b| b.is_ascii_digit())
        }) {
        format!(r#"<a href="{REPO}/releases/tag/{tag}">v{version}</a> · "#)
    } else {
        String::new()
    };
    format!(r#"<span class="build">{release}<a href="{REPO}/commit/{revision}">{short}</a></span>"#)
}

#[test]
fn dashboard_links_only_to_valid_build_metadata() {
    let revision = "ee61b38ff1560727f0d8c178a75112d53267f407";
    for tag in ["v0.9.0", "0.9.0"] {
        let links = build_links(revision, tag);
        assert!(links.contains(&format!(r#"/releases/tag/{tag}">v0.9.0</a>"#)));
        assert!(links.contains(&format!(r#"/commit/{revision}">ee61b38</a>"#)));
    }
    let develop = build_links(revision, "");
    assert!(!develop.contains("/releases/"));
    assert_eq!(build_links(revision, "v0.9.0\"><script>"), develop);
    assert!(build_links("", "v0.9.0").is_empty());
    assert!(build_links(&"<".repeat(40), "v0.9.0").is_empty());
}

pub async fn homepage(State(dashboard): State<Arc<Dashboard>>, headers: HeaderMap) -> Response {
    if let Some(credential) = &dashboard.credential
        && !crate::authorized(&headers, "Basic", credential)
    {
        return (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Basic realm=\"oMLX Gateway\"")],
        )
            .into_response();
    }
    let html = spawn_blocking(move || {
        let snapshot = dashboard
            .history
            .lock()
            .unwrap()
            .snapshot(OffsetDateTime::now_utc())?;
        // A model ID can contain HTML, including a closing script tag.
        let data = serde_json::to_string(&snapshot)
            .unwrap()
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026");
        let links = build_links(
            option_env!("GATEWAY_REVISION").unwrap_or_default(),
            option_env!("GATEWAY_RELEASE_TAG").unwrap_or_default(),
        );
        Ok::<_, rusqlite::Error>(
            include_str!("dashboard.html")
                .replace("__BUILD_LINKS__", &links)
                .replace("__USAGE_JSON__", &data),
        )
    })
    .await;
    const POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
    match html {
        Ok(Ok(page)) => (
            [
                ("content-security-policy", POLICY),
                ("referrer-policy", "no-referrer"),
            ],
            Html(page),
        )
            .into_response(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Usage history is unavailable",
        )
            .into_response(),
    }
}

#[derive(Default, Deserialize)]
struct Report {
    total_tokens: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    // oMLX can send both naming conventions together. Serde aliases would
    // reject the whole report as a duplicate field, including the total.
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
}

#[derive(Default)]
struct Call {
    completed_ms: i64,
    endpoint: String,
    model: Option<String>,
    status: Option<u16>,
    outcome: &'static str,
    streaming: bool,
    tokens: Report,
    duration_ms: i64,
    first_token_ms: Option<i64>,
    session_start: bool,
}

// Axum clones extensions. Only one handler can claim the call, even for a stream
// whose body lives longer than the middleware that authenticated it.
#[derive(Clone)]
pub struct Pending(Arc<Mutex<Option<Tracker>>>);

impl Pending {
    pub fn new(dashboard: Arc<Dashboard>, path: MatchedPath) -> Self {
        Self(Arc::new(Mutex::new(Some(Tracker {
            dashboard: Some(dashboard),
            start: Instant::now(),
            private_usage: false,
            call: Call {
                endpoint: path.as_str().to_owned(),
                ..Call::default()
            },
        }))))
    }

    pub fn take(&self) -> Option<Tracker> {
        self.0.lock().unwrap().take()
    }
}

pub struct Tracker {
    dashboard: Option<Arc<Dashboard>>,
    start: Instant,
    call: Call,
    pub private_usage: bool,
}

pub enum Observation {
    Forward,
    PrivateUsage,
    Invalid,
}

impl Tracker {
    pub fn routed(&mut self, model: &str) {
        self.call.model = Some(model.to_owned());
    }

    pub fn body(&mut self, status: StatusCode, streaming: bool) {
        self.call.status = Some(status.as_u16());
        self.call.streaming = streaming;
    }

    // Usage is cumulative, not a delta. Never add repeated stream reports together.
    pub fn observe(&mut self, bytes: &[u8]) -> Observation {
        #[derive(Deserialize)]
        struct Reply<'a> {
            error: Option<serde::de::IgnoredAny>,
            #[serde(borrow)]
            usage: Option<&'a RawValue>,
            #[serde(borrow)]
            choices: Option<&'a RawValue>,
        }
        let Some(reply) = crate::parse_object::<Reply>(bytes) else {
            return Observation::Invalid;
        };
        if let Some(raw) = reply.usage
            && let Some(mut report) = crate::parse_object::<Report>(raw.get().as_bytes())
        {
            report.input_tokens = report
                .input_tokens
                .or(report.prompt_tokens)
                .filter(|n| *n >= 0);
            report.output_tokens = report
                .output_tokens
                .or(report.completion_tokens)
                .filter(|n| *n >= 0);
            report.total_tokens = report
                .total_tokens
                .filter(|n| *n >= 0)
                .or_else(|| report.input_tokens?.checked_add(report.output_tokens?));
            // A subsequent empty or partial frame must not erase a known total.
            if report.total_tokens.is_some() || self.call.tokens.total_tokens.is_none() {
                self.call.tokens = report;
            }
        }
        if self.waiting_for_output()
            && self.call.endpoint != crate::RESPONSES
            && let Some(frame) = crate::parse_object::<Value>(bytes)
            && frame["choices"].as_array().is_some_and(|choices| {
                choices.iter().any(|choice| {
                    let delta = &choice["delta"];
                    [
                        &choice["text"],
                        &delta["content"],
                        &delta["reasoning_content"],
                    ]
                    .iter()
                    .any(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                        || delta["tool_calls"].as_array().is_some_and(|calls| {
                            calls.iter().any(|c| {
                                c["function"]["arguments"]
                                    .as_str()
                                    .is_some_and(|s| !s.is_empty())
                            })
                        })
                })
            })
        {
            self.first_output();
        }
        if reply.error.is_some() {
            Observation::Invalid
        } else if self.private_usage
            && reply.usage.is_some_and(|raw| raw.get().starts_with('{'))
            && reply
                .choices
                .is_some_and(|raw| serde_json::from_str::<[(); 0]>(raw.get()).is_ok())
        {
            Observation::PrivateUsage
        } else {
            Observation::Forward
        }
    }

    pub fn waiting_for_output(&self) -> bool {
        self.call.streaming && self.call.first_token_ms.is_none()
    }

    pub fn first_output(&mut self) {
        self.call
            .first_token_ms
            .get_or_insert_with(|| self.start.elapsed().as_millis() as i64);
    }

    pub async fn finish(mut self, status: StatusCode) {
        self.call.status = Some(status.as_u16());
        self.complete(if status.is_success() {
            "success"
        } else {
            "error"
        })
        .await;
    }

    pub async fn complete(mut self, outcome: &'static str) {
        if let Some(write) = self.submit(outcome) {
            let _ = write.await;
        }
    }

    fn submit(&mut self, outcome: &'static str) -> Option<JoinHandle<()>> {
        let dashboard = self.dashboard.take()?;
        let mut call = std::mem::take(&mut self.call);
        let at = Instant::now();
        call.duration_ms = at.duration_since(self.start).as_millis() as i64;
        call.completed_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        call.outcome = outcome;
        Some(spawn_blocking(move || {
            dashboard.history.lock().unwrap().record(call, at)
        }))
    }

    // Inspect a bounded copy of unprefixed JSON without delaying any upstream chunk.
    pub fn passthrough_json(mut self, response: reqwest::Response) -> Body {
        self.body(response.status(), false);
        let state = (response, self, Some(Vec::new()));
        Body::from_stream(try_unfold(
            state,
            move |(mut response, mut tracker, mut capture)| async move {
                if let Some(chunk) = response.chunk().await? {
                    if let Some(buffer) = &mut capture {
                        if buffer.len() + chunk.len() > crate::translate::LIMIT {
                            capture = None;
                        } else {
                            buffer.extend_from_slice(&chunk);
                        }
                    }
                    return Ok::<_, reqwest::Error>(Some((chunk, (response, tracker, capture))));
                }
                let outcome = match capture {
                    None => "unverified",
                    Some(bytes) if matches!(tracker.observe(&bytes), Observation::Invalid) => {
                        "error"
                    }
                    Some(_) => "success",
                };
                tracker.complete(outcome).await;
                Ok(None)
            },
        ))
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        // Client cancellation, upstream read failures and truncated streams bypass
        // normal EOF. A completed tracker has already surrendered its dashboard.
        self.submit("interrupted");
    }
}
