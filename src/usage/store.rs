use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::File,
    path::Path,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;
use time::OffsetDateTime;

use super::Call;

pub(super) struct History {
    db: Connection,
    _lock: File,
    last: HashMap<String, Instant>,
    pending: VecDeque<Call>,
    lost: bool,
}

#[derive(Serialize)]
struct Counts {
    sessions: i64,
    requests: i64,
    tokens: i64,
    missing: i64,
}

type Buckets = BTreeMap<String, BTreeMap<String, Counts>>;

#[derive(Serialize)]
pub(super) struct Snapshot {
    today: String,
    now: i64,
    unsaved: bool,
    days: Buckets,
    recent: BTreeMap<&'static str, Buckets>,
}

const INSERT: &str = "INSERT INTO calls
    (completed_ms, endpoint, model, status, outcome, streaming, input_tokens, output_tokens,
     total_tokens, duration_ms, first_token_ms, session_start)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";

impl History {
    pub(super) fn open(directory: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let lock = File::open(directory)?;
        lock.try_lock()?;
        let db = Connection::open_with_flags(
            directory.join("usage.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // Let short-lived readers finish before deferring a write until the next call.
        db.busy_timeout(Duration::from_millis(25))?;
        db.execute_batch(
            "PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS calls (
                completed_ms INTEGER NOT NULL,
                endpoint TEXT NOT NULL,
                model TEXT,
                status INTEGER,
                outcome TEXT NOT NULL,
                streaming INTEGER NOT NULL,
                input_tokens INTEGER,
                output_tokens INTEGER,
                total_tokens INTEGER,
                duration_ms INTEGER NOT NULL,
                first_token_ms INTEGER,
                session_start INTEGER NOT NULL
             ) STRICT;
             CREATE INDEX IF NOT EXISTS usage_time ON calls(completed_ms)
                WHERE outcome = 'success' AND model IS NOT NULL;",
        )?;
        // A pre-existing database can be readable but unable to create a journal.
        db.execute_batch("BEGIN IMMEDIATE;
            INSERT INTO calls (completed_ms, endpoint, status, outcome, streaming, duration_ms, session_start)
            VALUES (0, '', 200, 'success', 0, 0, 0);
            ROLLBACK;")?;
        db.prepare(INSERT)?;
        Ok(Self {
            db,
            _lock: lock,
            last: HashMap::new(),
            pending: VecDeque::new(),
            lost: false,
        })
    }

    pub(super) fn record(&mut self, mut call: Call, at: Instant) {
        if call.outcome == "success"
            && let Some(model) = &call.model
        {
            let last = self.last.get(model).copied();
            call.session_start =
                last.is_none_or(|prev| at.duration_since(prev) >= Duration::from_secs(1800));
            self.last.insert(model.clone(), last.unwrap_or(at).max(at));
        }
        self.pending.push_back(call);
        // Retry a failed batch atomically. Bound memory if the volume stays unavailable.
        if self.flush().is_err() && self.pending.len() > 1024 {
            self.pending.pop_front();
            self.lost = true;
        }
    }

    fn flush(&mut self) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let mut insert = tx.prepare(INSERT)?;
        for c in &self.pending {
            insert.execute(params![
                c.completed_ms,
                c.endpoint,
                c.model,
                c.status,
                c.outcome,
                c.streaming,
                c.tokens.input_tokens,
                c.tokens.output_tokens,
                c.tokens.total_tokens,
                c.duration_ms,
                c.first_token_ms,
                c.session_start
            ])?;
        }
        drop(insert);
        tx.commit()?;
        self.pending.clear();
        Ok(())
    }

    pub(super) fn snapshot(&self, time: OffsetDateTime) -> rusqlite::Result<Snapshot> {
        let now = (time.unix_timestamp_nanos() / 1_000_000) as i64;
        let mut snapshot = Snapshot {
            today: time.date().to_string(),
            now,
            unsaved: self.lost || !self.pending.is_empty(),
            days: Buckets::new(),
            recent: BTreeMap::new(),
        };
        // Slot zero is the oldest. An event exactly one bucket ago belongs to the
        // preceding slot, and one exactly at the window's lower bound is excluded.
        let mut query = self.db.prepare(
            "SELECT CASE WHEN ?1 = 0 THEN date(completed_ms / 1000, 'unixepoch')
                         ELSE CAST(?2 - 1 - (?3 - completed_ms) / ?1 AS TEXT) END AS slot,
                    model, sum(session_start), count(*), cast(total(total_tokens) AS INTEGER),
                    count(*) - count(total_tokens)
             FROM calls WHERE outcome = 'success' AND model IS NOT NULL
             AND completed_ms > ?4 AND completed_ms <= ?3 GROUP BY slot, model",
        )?;
        for (period, width, count) in [
            ("days", 0_i64, 0),
            ("1h", 60_000, 60),
            ("24h", 3_600_000, 24),
            ("7d", 3_600_000, 168),
        ] {
            let (buckets, start) = if period == "days" {
                (&mut snapshot.days, i64::MIN)
            } else {
                (
                    snapshot.recent.entry(period).or_default(),
                    now - width * count,
                )
            };
            let mut rows = query.query(params![width, count, now, start])?;
            while let Some(r) = rows.next()? {
                buckets.entry(r.get(0)?).or_default().insert(
                    r.get(1)?,
                    Counts {
                        sessions: r.get(2)?,
                        requests: r.get(3)?,
                        tokens: r.get(4)?,
                        missing: r.get(5)?,
                    },
                );
            }
        }
        Ok(snapshot)
    }
}

#[test]
fn windows_end_at_snapshot_and_sessions_span_midnight() {
    let dir = std::env::temp_dir().join(format!("omlx-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let mut history = History::open(&dir).unwrap();
    assert!(History::open(&dir).is_err());
    // 00:35 UTC on leap day. Check the exclusive lower and inclusive upper bounds.
    let now = OffsetDateTime::from_unix_timestamp(1_709_166_900).unwrap();
    let end = Instant::now() + Duration::from_secs(604800);
    for (age, tokens) in [
        (604800, Some(100)),
        (604799, Some(101)),
        (86400, Some(102)),
        (86399, Some(103)),
        (3600, Some(104)),
        (3599, Some(11)),
        (1800, Some(0)),
        (0, None),
    ] {
        history.record(
            Call {
                completed_ms: (now.unix_timestamp() - age) * 1000,
                endpoint: "/v1/completions".into(),
                model: Some("model".into()),
                outcome: "success",
                tokens: super::Report {
                    total_tokens: tokens,
                    ..Default::default()
                },
                ..Default::default()
            },
            end - Duration::from_secs(age as u64),
        );
    }
    drop(history);
    let history = History::open(&dir).unwrap();
    let snapshot = history.snapshot(now).unwrap();
    let day = &snapshot.days["2024-02-29"]["model"];
    assert_eq!(
        (day.sessions, day.requests, day.tokens, day.missing),
        (1, 2, 0, 1)
    );
    let hour = &snapshot.recent["1h"];
    assert_eq!(hour.len(), 3);
    assert_eq!(hour["0"]["model"].tokens, 11);
    assert_eq!(hour["29"]["model"].missing, 0);
    assert_eq!(hour["59"]["model"].missing, 1);
    assert_eq!(snapshot.recent["24h"]["0"]["model"].tokens, 103);
    assert_eq!(snapshot.recent["24h"]["22"]["model"].tokens, 104);
    assert_eq!(snapshot.recent["7d"]["0"]["model"].tokens, 101);
    assert_eq!(snapshot.recent["7d"]["167"]["model"].requests, 3);
    drop(history);
    std::fs::remove_dir_all(dir).unwrap();
}
