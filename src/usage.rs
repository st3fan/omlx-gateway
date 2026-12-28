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
        Ok::<_, rusqlite::Error>(include_str!("dashboard.html").replace("__USAGE_JSON__", &data))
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
    #[serde(alias = "prompt_tokens")]
    input_tokens: Option<i64>,
    #[serde(alias = "completion_tokens")]
    output_tokens: Option<i64>,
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
    pub fn observe(&mut self, bytes: &[u8]) -> bool {
        #[derive(Deserialize)]
        struct Reply<'a> {
            error: Option<serde::de::IgnoredAny>,
            #[serde(borrow)]
            usage: Option<&'a RawValue>,
        }
        let Some(reply) = crate::parse_object::<Reply>(bytes) else {
            return false;
        };
        if let Some(raw) = reply.usage
            && let Some(mut report) = crate::parse_object::<Report>(raw.get().as_bytes())
        {
            report.input_tokens = report.input_tokens.filter(|n| *n >= 0);
            report.output_tokens = report.output_tokens.filter(|n| *n >= 0);
            report.total_tokens = report
                .total_tokens
                .filter(|n| *n >= 0)
                .or_else(|| report.input_tokens?.checked_add(report.output_tokens?));
            self.call.tokens = report;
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
        reply.error.is_none()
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

    // Unprefixed chat bypasses translation. Inspect a bounded copy without delaying or
    // changing a single upstream chunk, even when the upstream sends invalid data.
    pub fn passthrough(mut self, response: reqwest::Response, stream: bool) -> Body {
        self.body(response.status(), stream);
        let state = (response, self, ChatCapture::default());
        Body::from_stream(try_unfold(
            state,
            move |(mut response, mut tracker, mut capture)| async move {
                if let Some(chunk) = response.chunk().await? {
                    capture.push(&chunk, stream, &mut tracker);
                    return Ok::<_, reqwest::Error>(Some((chunk, (response, tracker, capture))));
                }
                if let Some(outcome) = capture.failure {
                    tracker.complete(outcome).await;
                } else if !stream {
                    let success = tracker.observe(&capture.buffer);
                    tracker
                        .complete(if success { "success" } else { "error" })
                        .await;
                } else if capture.done && capture.buffer.is_empty() {
                    tracker.complete("success").await;
                }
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

#[derive(Default)]
struct ChatCapture {
    buffer: Vec<u8>,
    failure: Option<&'static str>,
    done: bool,
    cr: bool,
}

impl ChatCapture {
    fn push(&mut self, chunk: &[u8], stream: bool, tracker: &mut Tracker) {
        if self.failure.is_some() {
            return;
        }
        if !stream {
            if self.buffer.len() + chunk.len() > crate::translate::LIMIT {
                self.failure = Some("unverified");
            } else {
                self.buffer.extend_from_slice(chunk);
            }
            return;
        }
        for &byte in chunk {
            let crlf = self.cr && byte == b'\n';
            self.cr = byte == b'\r';
            if crlf {
                continue;
            }
            let newline = self.cr || byte == b'\n';
            if newline && (self.buffer.is_empty() || self.buffer.ends_with(b"\n")) {
                let mut data = Vec::new();
                let event = self
                    .buffer
                    .strip_prefix(b"\xef\xbb\xbf")
                    .unwrap_or(&self.buffer);
                for line in event.split(|&b| b == b'\n') {
                    if let Some(value) = line.strip_prefix(b"data:") {
                        data.extend_from_slice(value);
                        data.push(b'\n');
                    }
                }
                match data.trim_ascii() {
                    b"" => (),
                    b"[DONE]" => self.done = true,
                    json => {
                        if !tracker.observe(json) {
                            self.failure = Some("error");
                            return;
                        }
                    }
                }
                self.buffer.clear();
            } else if self.buffer.len() < crate::translate::LIMIT {
                self.buffer.push(if newline { b'\n' } else { byte });
            } else {
                self.failure = Some("unverified");
                return;
            }
        }
    }
}
