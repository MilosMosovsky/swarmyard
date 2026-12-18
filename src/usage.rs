//! Records of the tool calls of Swarmyard's own MCP server, and the view of them.
//!
//! What is kept: when, which tool, which CLI and folder, the run or swarm, how
//! it ended (a word from a fixed list), how long it took, and for `plan` the
//! kind, difficulty, model and provider of each step. What is never kept: what
//! was asked or answered, tokens, file contents, error texts. The records stay
//! in the local database, are kept 90 days, and can be switched off or cleared.
//!
//! A record is written after the answer has gone out, on a connection of its
//! own that gives up quickly, so it can never fail or slow the call.

use crate::store::{Store, StoreError, Tx};
use crate::trigger::Host;
use jiff::{SignedDuration, Timestamp};
use rusqlite::params;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long records are kept.
pub const KEEP_DAYS: i64 = 90;
pub const DEFAULT_DAYS: u32 = 7;
const MAX_PICKS: usize = 50;
/// A background write that cannot get the database lock in this time is dropped.
const WRITE_PATIENCE: Duration = Duration::from_millis(250);
/// A value from the plan answer is cut here, so nothing long gets in.
const SHORT: usize = 80;

/// How a call can end badly. A call never records anything else, whatever the
/// error said.
pub const ERROR_KINDS: &[&str] = &[
    "bad_input",
    "unknown_tool",
    "refused",
    "config",
    "store",
    "pace",
    "hub",
    "advisor",
    "swarm",
    "other",
];

/// What `plan` chose for one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub kind: String,
    pub difficulty: String,
    pub model: String,
    pub provider: String,
}

/// One call of one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub at: Timestamp,
    /// A tool of this server; the server names the ones it has.
    pub tool: String,
    /// `claude`, `codex` or `antigravity`, else empty.
    pub cli: &'static str,
    pub project: String,
    pub run_id: Option<i64>,
    /// `None` when the call worked.
    pub error: Option<&'static str>,
    pub took: Duration,
    /// Which kind of change a `config_change` made.
    pub op: String,
    pub picks: Vec<Pick>,
}

/// The CLI behind an MCP client, from the name it gives itself. Anything else
/// is not kept.
pub fn cli_of(client_name: &str) -> &'static str {
    match Host::of_client(client_name) {
        Some(Host::Claude) => "claude",
        Some(Host::Codex) => "codex",
        Some(Host::Agy) => "antigravity",
        None => "",
    }
}

/// The error kind to record, from the vocabulary only.
pub fn error_kind(kind: &str) -> &'static str {
    ERROR_KINDS
        .iter()
        .find(|k| **k == kind)
        .copied()
        .unwrap_or("other")
}

fn cut(text: &str) -> String {
    text.chars().take(SHORT).collect()
}

/// The run or swarm an answer belongs to.
pub fn run_id_of(answer: &Value) -> Option<i64> {
    ["run_id", "swarm_id", "id"]
        .iter()
        .find_map(|key| answer.get(key)?.as_i64())
        .filter(|id| *id > 0)
}

/// Only these four fields of each step of a `plan` answer. The rest of the
/// answer holds tokens and reasons, which never get in.
pub fn picks_of(answer: &Value) -> Vec<Pick> {
    let field = |step: &Value, key: &str| step.get(key).and_then(Value::as_str).map(cut);
    answer
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|step| {
            Some(Pick {
                kind: field(step, "kind")?,
                difficulty: field(step, "difficulty")?,
                model: field(step, "model").filter(|m| !m.is_empty())?,
                provider: field(step, "provider")?,
            })
        })
        .collect()
}

/// Which kind of change a `config_change` asked for. Only a name from the list
/// of changes counts, so what the change said stays out.
pub fn op_of(arguments: Option<&Map<String, Value>>) -> String {
    let op = arguments
        .and_then(|a| a.get("edit"))
        .and_then(|e| e.get("op"))
        .and_then(Value::as_str);
    op.filter(|op| crate::settings::CHANGES.iter().any(|c| c.op == *op))
        .unwrap_or_default()
        .to_string()
}

fn write(store: &Store, call: &Call) -> Result<(), StoreError> {
    store.write_tx(|tx| {
        tx.conn().execute(
            "INSERT INTO tool_calls(at, tool, cli, project, run_id, ok, error_kind, duration_ms, op) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                call.at.as_millisecond(),
                call.tool,
                call.cli,
                call.project,
                call.run_id,
                i32::from(call.error.is_none()),
                call.error.unwrap_or_default(),
                i64::try_from(call.took.as_millis()).unwrap_or(i64::MAX),
                call.op,
            ],
        )?;
        let id = tx.conn().last_insert_rowid();
        for pick in &call.picks {
            tx.conn().execute(
                "INSERT INTO tool_call_picks(call_id, kind, difficulty, model, provider) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, pick.kind, pick.difficulty, pick.model, pick.provider],
            )?;
        }
        Ok(())
    })
}

enum Message {
    Record(Box<Call>),
    /// Answered once everything before it is written; for tests.
    Flush(SyncSender<()>),
}

enum Writer {
    /// Written at once on the caller's own connection.
    Inline,
    Background(Mutex<Sender<Message>>),
}

/// The records of one database: how they are written and how they are read.
#[derive(Clone)]
pub struct UsageLog {
    store: Store,
    writer: Arc<Writer>,
}

impl UsageLog {
    /// Writes from a thread of its own, on its own connection that waits only
    /// a moment for the database. The server uses this one.
    pub fn background(store: Store) -> Self {
        let (tx, rx) = mpsc::channel();
        let path = store.path().to_path_buf();
        // An in-memory database cannot be reached from a second connection.
        if path != Path::new(":memory:") {
            std::thread::spawn(move || run_writer(&path, rx));
        }
        Self {
            store,
            writer: Arc::new(Writer::Background(Mutex::new(tx))),
        }
    }

    /// Writes before `record` returns. For tests.
    pub fn inline(store: Store) -> Self {
        Self {
            store,
            writer: Arc::new(Writer::Inline),
        }
    }

    /// Never fails and never waits for the database.
    pub fn record(&self, call: Call) {
        match &*self.writer {
            Writer::Inline => {
                let _ = write(&self.store, &call);
            }
            Writer::Background(tx) => {
                let tx = tx.lock().unwrap_or_else(|e| e.into_inner());
                let _ = tx.send(Message::Record(Box::new(call)));
            }
        }
    }

    /// Waits until what was recorded so far is written. For tests.
    pub fn flush(&self) {
        if let Writer::Background(tx) = &*self.writer {
            let (done, wait) = mpsc::sync_channel(1);
            let sent = tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(Message::Flush(done));
            if sent.is_ok() {
                let _ = wait.recv_timeout(Duration::from_secs(10));
            }
        }
    }

    pub fn summary(&self, enabled: bool, days: u32, now: Timestamp) -> Summary {
        summary(&self.store, enabled, days, now)
    }

    pub fn clear(&self) -> Result<(), StoreError> {
        clear(&self.store)
    }
}

#[cfg(test)]
impl UsageLog {
    /// Every column of every row as `|a|b|` lines, for tests that look for
    /// what must not be there.
    pub(crate) fn store_dump(&self) -> String {
        use rusqlite::types::Value as Cell;
        self.flush();
        let line = |r: &rusqlite::Row<'_>, width: usize| -> rusqlite::Result<String> {
            let mut cells = Vec::new();
            for i in 0..width {
                cells.push(match r.get::<_, Cell>(i)? {
                    Cell::Text(t) => t,
                    Cell::Integer(n) => n.to_string(),
                    other => format!("{other:?}"),
                });
            }
            Ok(format!("|{}|\n", cells.join("|")))
        };
        self.store
            .view::<_, _, StoreError>(|tx| {
                let mut out = String::new();
                let mut calls = tx.conn().prepare(
                    "SELECT at, tool, cli, project, COALESCE(run_id, ''), ok, error_kind, duration_ms, op FROM tool_calls",
                )?;
                for row in calls.query_map([], |r| line(r, 9))? {
                    out.push_str(&row?);
                }
                let mut picks = tx
                    .conn()
                    .prepare("SELECT call_id, kind, difficulty, model, provider FROM tool_call_picks")?;
                for row in picks.query_map([], |r| line(r, 5))? {
                    out.push_str(&row?);
                }
                Ok(out)
            })
            .unwrap_or_default()
    }

    /// Takes the tables away, as a damaged database would.
    pub(crate) fn break_tables(&self) {
        self.store
            .write_tx(|tx| {
                tx.conn()
                    .execute_batch("DROP TABLE tool_call_picks; DROP TABLE tool_calls;")?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
    }
}

fn run_writer(path: &Path, rx: Receiver<Message>) {
    let mut store: Option<Store> = None;
    for message in rx {
        match message {
            Message::Record(call) => {
                if store.is_none() {
                    store = Store::open_existing_with_wait(path, WRITE_PATIENCE).ok();
                }
                if let Some(open) = &store
                    && write(open, &call).is_err()
                {
                    // Start again from a fresh connection next time.
                    store = None;
                }
            }
            Message::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCount {
    pub tool: String,
    pub calls: i64,
    pub failed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PickCount {
    pub kind: String,
    pub model: String,
    pub provider: String,
    pub count: i64,
}

/// What the records say over the last `days` days. Whether they are being
/// written is `enabled`; what is there stays visible until it is cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Summary {
    pub enabled: bool,
    pub days: u32,
    pub calls: i64,
    pub failed: i64,
    /// Most used first.
    pub tools: Vec<ToolCount>,
    /// The choices of `plan`, most frequent first, at most 50.
    pub picks: Vec<PickCount>,
    pub error: Option<String>,
}

/// A database that was never given the table has no records.
fn or_empty<T: Default>(result: Result<T, StoreError>) -> Result<T, StoreError> {
    match result {
        Err(StoreError::Sql(rusqlite::Error::SqliteFailure(_, Some(msg))))
            if msg.contains("no such table") =>
        {
            Ok(T::default())
        }
        other => other,
    }
}

fn since(now: Timestamp, days: u32) -> i64 {
    (now - SignedDuration::from_hours(24 * i64::from(days))).as_millisecond()
}

pub fn summary(store: &Store, enabled: bool, days: u32, now: Timestamp) -> Summary {
    let from = since(now, days);
    let read = store.view(|tx: &Tx<'_>| -> Result<_, StoreError> {
        let conn = tx.conn();
        let (calls, failed): (i64, Option<i64>) = conn.query_row(
            "SELECT COUNT(*), SUM(ok = 0) FROM tool_calls WHERE at >= ?1",
            params![from],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut tools = conn.prepare(
            "SELECT tool, COUNT(*), COALESCE(SUM(ok = 0), 0) FROM tool_calls WHERE at >= ?1 \
             GROUP BY tool ORDER BY COUNT(*) DESC, tool",
        )?;
        let tools = tools
            .query_map(params![from], |r| {
                Ok(ToolCount {
                    tool: r.get(0)?,
                    calls: r.get(1)?,
                    failed: r.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut picks = conn.prepare(
            "SELECT p.kind, p.model, p.provider, COUNT(*) FROM tool_call_picks p \
             JOIN tool_calls c ON c.id = p.call_id WHERE c.at >= ?1 \
             GROUP BY p.kind, p.model, p.provider \
             ORDER BY COUNT(*) DESC, p.kind, p.model LIMIT ?2",
        )?;
        let picks = picks
            .query_map(params![from, MAX_PICKS as i64], |r| {
                Ok(PickCount {
                    kind: r.get(0)?,
                    model: r.get(1)?,
                    provider: r.get(2)?,
                    count: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((calls, failed.unwrap_or(0), tools, picks))
    });
    let mut out = Summary {
        enabled,
        days,
        calls: 0,
        failed: 0,
        tools: Vec::new(),
        picks: Vec::new(),
        error: None,
    };
    match or_empty(read) {
        Ok((calls, failed, tools, picks)) => {
            (out.calls, out.failed, out.tools, out.picks) = (calls, failed, tools, picks);
        }
        Err(err) => out.error = Some(format!("The usage records could not be read: {err}")),
    }
    out
}

/// Deletes every record.
pub fn clear(store: &Store) -> Result<(), StoreError> {
    or_empty(store.write_tx(|tx| {
        tx.conn().execute("DELETE FROM tool_call_picks", [])?;
        tx.conn().execute("DELETE FROM tool_calls", [])?;
        Ok(())
    }))
}

/// Deletes the records older than [`KEEP_DAYS`].
pub fn prune(store: &Store, now: Timestamp) -> Result<(), StoreError> {
    let cutoff = since(now, u32::try_from(KEEP_DAYS).unwrap_or(90));
    or_empty(store.write_tx(|tx| {
        tx.conn().execute(
            "DELETE FROM tool_call_picks WHERE call_id IN (SELECT id FROM tool_calls WHERE at < ?1)",
            params![cutoff],
        )?;
        tx.conn()
            .execute("DELETE FROM tool_calls WHERE at < ?1", params![cutoff])?;
        Ok(())
    }))
}

/// The summary in plain words, for `swarmyard usage`.
pub fn describe(s: &Summary) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Usage records are {}. Last {} days: {} tool calls, {} failed.",
        if s.enabled { "on" } else { "off" },
        s.days,
        s.calls,
        s.failed
    );
    if let Some(err) = &s.error {
        let _ = writeln!(out, "{err}");
    }
    if !s.tools.is_empty() {
        let _ = writeln!(out, "\nTools, most used first:");
        for t in &s.tools {
            let _ = writeln!(
                out,
                "  {:<16} {:>6} calls, {} failed",
                t.tool, t.calls, t.failed
            );
        }
    }
    if !s.picks.is_empty() {
        let _ = writeln!(out, "\nWhat plan chose, most often first:");
        for p in &s.picks {
            let _ = writeln!(
                out,
                "  {:<16} {:<16} {:<12} {:>6}",
                p.kind, p.model, p.provider, p.count
            );
        }
    }
    out
}

#[cfg(test)]
mod tests;
