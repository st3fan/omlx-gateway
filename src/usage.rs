use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header::WWW_AUTHENTICATE},
    response::{Html, IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::stream::try_unfold;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use time::{Date, OffsetDateTime, format_description::well_known::Iso8601};
use tokio::task::spawn_blocking;

pub struct UsageConfig {
    pub directory: PathBuf,
    pub password: String,
}

pub struct Dashboard {
    credential: String,
    history: Mutex<History>,
}

#[derive(Default, Serialize, Deserialize)]
struct Counts {
    sessions: u64,
    requests: u64,
    tokens: u64,
    missing: u64,
}

type Day = BTreeMap<String, Counts>;

struct History {
    directory: PathBuf,
    lock: File,
    days: BTreeMap<String, Day>,
    dirty: BTreeSet<String>,
    last: HashMap<String, Instant>,
}

impl Dashboard {
    pub fn open(config: UsageConfig) -> io::Result<Self> {
        let directory = config.directory;
        let lock = File::open(&directory)?;
        lock.try_lock()?;
        let mut days = BTreeMap::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(date) = name
                .to_str()
                .and_then(|s| s.strip_prefix("usage-"))
                .and_then(|s| s.strip_suffix(".json"))
            else {
                continue;
            };
            if !entry.file_type()?.is_file()
                || !Date::parse(date, &Iso8601::DATE).is_ok_and(|d| d.to_string() == date)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            days.insert(
                date.to_owned(),
                serde_json::from_slice(&fs::read(entry.path())?)?,
            );
        }
        let history = History {
            directory,
            lock,
            days,
            dirty: BTreeSet::new(),
            last: HashMap::new(),
        };
        // Exercise the same write and rename needed by the first inference, even on an empty volume.
        history.save(&OffsetDateTime::now_utc().date().to_string())?;
        Ok(Self {
            credential: BASE64_STANDARD.encode(format!("operator:{}", config.password)),
            history: Mutex::new(history),
        })
    }
}

impl History {
    fn save(&self, date: &str) -> io::Result<()> {
        // The directory lock excludes a second gateway. A crash may leave the staging file behind.
        let staging = self.directory.join(".usage.tmp");
        match fs::remove_file(&staging) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => (),
        }
        let mut options = File::options();
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.create_new(true).write(true).open(&staging)?;
        file.write_all(&serde_json::to_vec(
            self.days.get(date).unwrap_or(&Day::new()),
        )?)?;
        file.sync_all()?;
        fs::rename(staging, self.directory.join(format!("usage-{date}.json")))?;
        self.lock.sync_all()
    }

    fn record(&mut self, model: String, tokens: Option<u64>, date: Date, now: Instant) {
        let day = date.to_string();
        let counts = self
            .days
            .entry(day.clone())
            .or_default()
            .entry(model.clone())
            .or_default();
        let last = self.last.insert(model, now);
        if last.is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(30 * 60)) {
            counts.sessions = counts.sessions.saturating_add(1);
        }
        counts.requests = counts.requests.saturating_add(1);
        if let Some(total) = tokens.and_then(|n| counts.tokens.checked_add(n)) {
            counts.tokens = total;
        } else {
            counts.missing = counts.missing.saturating_add(1);
        }
        self.dirty.insert(day);
        // A later successful write also catches up unsaved counts, even across midnight.
        for day in self.dirty.clone() {
            if self.save(&day).is_ok() {
                self.dirty.remove(&day);
            }
        }
    }
}

pub async fn homepage(State(dashboard): State<Arc<Dashboard>>, headers: HeaderMap) -> Response {
    if !crate::authorized(&headers, "Basic", &dashboard.credential) {
        return (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Basic realm=\"oMLX Gateway\"")],
        )
            .into_response();
    }
    let html = spawn_blocking(move || {
        #[derive(Serialize)]
        struct Snapshot<'a> {
            today: String,
            unsaved: bool,
            days: &'a BTreeMap<String, Day>,
        }
        let history = dashboard.history.lock().unwrap();
        let json = serde_json::to_string(&Snapshot {
            today: OffsetDateTime::now_utc().date().to_string(),
            unsaved: !history.dirty.is_empty(),
            days: &history.days,
        })
        .unwrap();
        drop(history);
        // A model ID can contain HTML, including a closing script tag.
        let data = json
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026");
        include_str!("dashboard.html").replace("__USAGE_JSON__", &data)
    })
    .await;
    const POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
    match html {
        Ok(page) => (
            [
                ("content-security-policy", POLICY),
                ("referrer-policy", "no-referrer"),
            ],
            Html(page),
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Deserialize)]
struct Report {
    total_tokens: Option<u64>,
    #[serde(alias = "prompt_tokens")]
    input_tokens: Option<u64>,
    #[serde(alias = "completion_tokens")]
    output_tokens: Option<u64>,
}

pub struct Tracker {
    dashboard: Arc<Dashboard>,
    model: String,
    tokens: Option<u64>,
}

impl Tracker {
    pub fn new(dashboard: Arc<Dashboard>, model: String) -> Self {
        Self {
            dashboard,
            model,
            tokens: None,
        }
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
        if let Some(raw) = reply.usage {
            self.tokens = crate::parse_object::<Report>(raw.get().as_bytes()).and_then(|r| {
                r.total_tokens
                    .or_else(|| r.input_tokens?.checked_add(r.output_tokens?))
            });
        }
        reply.error.is_none()
    }

    pub async fn finish(self) {
        let _ = spawn_blocking(move || {
            let mut history = self.dashboard.history.lock().unwrap();
            history.record(
                self.model,
                self.tokens,
                OffsetDateTime::now_utc().date(),
                Instant::now(),
            );
        })
        .await;
    }

    // Unprefixed chat bypasses translation. Inspect a bounded copy without delaying or
    // changing a single upstream chunk, even when the upstream sends invalid data.
    pub fn passthrough(self, response: reqwest::Response, stream: bool) -> Body {
        let state = (response, self, ChatCapture::default());
        Body::from_stream(try_unfold(
            state,
            move |(mut response, mut tracker, mut capture)| async move {
                if let Some(chunk) = response.chunk().await? {
                    capture.push(&chunk, stream, &mut tracker);
                    return Ok::<_, reqwest::Error>(Some((chunk, (response, tracker, capture))));
                }
                if capture.failed {
                    return Ok(None);
                }
                let success = if stream {
                    capture.done && capture.buffer.is_empty()
                } else {
                    tracker.observe(&capture.buffer)
                };
                if success {
                    tracker.finish().await;
                }
                Ok(None)
            },
        ))
    }
}

#[derive(Default)]
struct ChatCapture {
    buffer: Vec<u8>,
    failed: bool,
    done: bool,
    cr: bool,
}

impl ChatCapture {
    fn push(&mut self, chunk: &[u8], stream: bool, tracker: &mut Tracker) {
        if self.failed {
            return;
        }
        if !stream {
            if self.buffer.len() + chunk.len() > crate::translate::LIMIT {
                self.failed = true;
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
                    json => self.failed |= !tracker.observe(json),
                }
                self.buffer.clear();
            } else if self.buffer.len() < crate::translate::LIMIT {
                self.buffer.push(if newline { b'\n' } else { byte });
            } else {
                self.failed = true;
                return;
            }
        }
    }
}

#[test]
fn sessions_span_midnight_but_not_thirty_idle_minutes() {
    let directory = std::env::temp_dir().join(format!("omlx-{}", rand::random::<u64>()));
    fs::create_dir(&directory).unwrap();
    let open = || {
        Dashboard::open(UsageConfig {
            directory: directory.clone(),
            password: String::new(),
        })
    };
    let mut history = open().unwrap().history.into_inner().unwrap();
    assert!(open().is_err());
    let day = Date::parse("2024-02-28", &Iso8601::DATE).unwrap();
    let next = day.next_day().unwrap();
    let at = Instant::now();
    history.record("model".into(), Some(11), day, at);
    history.record(
        "model".into(),
        Some(0),
        next,
        at + Duration::from_secs(1799),
    );
    history.record("model".into(), None, next, at + Duration::from_secs(3599));
    drop(history);
    let history = open().unwrap().history.into_inner().unwrap();
    assert_eq!(history.days["2024-02-28"]["model"].sessions, 1);
    let counts = &history.days["2024-02-29"]["model"];
    assert_eq!(
        (
            counts.sessions,
            counts.requests,
            counts.tokens,
            counts.missing
        ),
        (1, 2, 0, 1)
    );
    drop(history);
    fs::remove_dir_all(directory).unwrap();
}
