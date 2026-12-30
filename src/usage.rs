//! The local log of Swarmyard's own MCP server, and the view and export of it.
//!
//! Always kept, while the log is on: when, which tool, which CLI and folder, the
//! run or swarm, how it ended (a word from a fixed list), how long it took, for
//! `plan` the kind, difficulty, model and provider of each step, and the task
//! kinds a call named that the config did not have. While texts are kept too
//! (`usage.text`): what the call asked and answered and its error, as JSON. A
//! token never gets in. The log stays in the local database, is kept
//! `usage.keep_days` days, and can be switched off, cleared or exported. The same
//! switch and rules cover the attempts of [`crate::stats`].
//!
//! A record is written after the answer has gone out, on a connection of its
//! own that gives up quickly, so it can never fail or slow the call.

use crate::config::UsageConfig;
use crate::stats::PERIOD_TIME;
use crate::store::{Store, StoreError, Tx};
use crate::trigger::Host;
use jiff::{SignedDuration, Timestamp};
use regex::Regex;
use rusqlite::params;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const DEFAULT_DAYS: u32 = 7;
const MAX_PICKS: usize = 50;
/// A background write that cannot get the database lock in this time is dropped.
pub(crate) const WRITE_PATIENCE: Duration = Duration::from_millis(250);
/// A value from the plan answer is cut here, so nothing long gets in.
const SHORT: usize = 80;
/// Characters of one request, answer or error. A longer one is cut.
const MAX_TEXT: usize = 100_000;
/// What stands where a token was.
const HIDDEN: &str = "[hidden]";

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
    /// Task kinds the call named that the config did not have.
    pub unknown_kinds: Vec<String>,
    /// What was asked and answered; `None` while texts are not kept.
    pub texts: Option<Texts>,
}

/// What one call asked and answered, as JSON without tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texts {
    pub request: String,
    pub answer: String,
    pub error: String,
}

/// A key whose value is a secret wherever it is.
fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "token"
        || key.ends_with("_token")
        || key == "job_id"
        || key == "authorization"
        || ["secret", "password", "api_key", "apikey"]
            .iter()
            .any(|word| key.contains(word))
}

/// `token=...` and `job_id=...` inside a text, such as the header of a prompt.
fn secret_in_text() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b((?:[a-z_]*token|job_id))=[^\s\]\)\x22',;]+").expect("valid regex")
    })
}

fn collect_secrets(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                match v {
                    Value::String(text) if is_secret_key(key) && text.len() >= 6 => {
                        out.push(text.clone());
                    }
                    _ => collect_secrets(v, out),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|v| collect_secrets(v, out)),
        _ => {}
    }
}

fn scrub_text(text: &str, secrets: &[String]) -> String {
    let mut text = secret_in_text()
        .replace_all(text, format!("$1={HIDDEN}"))
        .into_owned();
    for secret in secrets {
        if text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), HIDDEN);
        }
    }
    text
}

fn scrub(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, v)| {
                    let v = if is_secret_key(key) && !v.is_null() {
                        Value::String(HIDDEN.to_string())
                    } else {
                        scrub(v, secrets)
                    };
                    (key.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| scrub(v, secrets)).collect()),
        Value::String(text) => Value::String(scrub_text(text, secrets)),
        other => other.clone(),
    }
}

fn capped(text: String) -> String {
    if text.chars().count() <= MAX_TEXT {
        return text;
    }
    let mut cut: String = text.chars().take(MAX_TEXT).collect();
    cut.push_str(" …[cut]");
    cut
}

/// What a call asked and answered, with every token hidden: values of secret
/// keys, `token=` in texts, and any secret of the request or answer wherever
/// else it appears.
pub fn texts_of(
    request: Option<&Map<String, Value>>,
    answer: Option<&Value>,
    error: Option<&str>,
) -> Texts {
    let request = request.map(|m| Value::Object(m.clone()));
    let mut secrets = Vec::new();
    for value in [request.as_ref(), answer].into_iter().flatten() {
        collect_secrets(value, &mut secrets);
    }
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    let json = |v: Option<&Value>| {
        v.map(|v| capped(scrub(v, &secrets).to_string()))
            .unwrap_or_default()
    };
    Texts {
        request: json(request.as_ref()),
        answer: json(answer),
        error: error
            .map(|e| capped(scrub_text(e, &secrets)))
            .unwrap_or_default(),
    }
}

/// The task kinds a call names: `kind` of each entry of any `steps` list.
pub fn kinds_named(arguments: Option<&Map<String, Value>>) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, v) in map {
                    if key == "steps"
                        && let Value::Array(steps) = v
                    {
                        let kinds = steps.iter().filter_map(|s| s.get("kind")?.as_str());
                        out.extend(kinds.map(cut));
                    }
                    walk(v, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(args) = arguments {
        walk(&Value::Object(args.clone()), &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// The CLI behind an MCP client, from the name it gives itself. Anything else
/// is not kept.
pub fn cli_of(host: Option<Host>) -> &'static str {
    match host {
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
        for kind in &call.unknown_kinds {
            tx.conn().execute(
                "INSERT INTO call_unknown_kinds(call_id, kind) VALUES (?1, ?2)",
                params![id, kind],
            )?;
        }
        if let Some(t) = &call.texts {
            tx.conn().execute(
                "INSERT INTO call_texts(call_id, request, answer, error) VALUES (?1, ?2, ?3, ?4)",
                params![id, t.request, t.answer, t.error],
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

    pub fn summary(&self, settings: &UsageConfig, days: u32, now: Timestamp) -> Summary {
        summary(&self.store, settings, days, now)
    }

    pub fn clear(&self) -> Result<(), StoreError> {
        clear(&self.store)
    }
}

#[cfg(test)]
impl UsageLog {
    /// Every column of every row of the log as `|a|b|` lines, for tests that
    /// look for what must not be there.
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
                let mut kinds = tx
                    .conn()
                    .prepare("SELECT call_id, kind FROM call_unknown_kinds")?;
                for row in kinds.query_map([], |r| line(r, 2))? {
                    out.push_str(&row?);
                }
                let mut texts = tx
                    .conn()
                    .prepare("SELECT call_id, request, answer, error FROM call_texts")?;
                for row in texts.query_map([], |r| line(r, 4))? {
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
pub struct KindCount {
    pub kind: String,
    pub calls: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PickCount {
    pub kind: String,
    pub model: String,
    pub provider: String,
    pub count: i64,
}

/// What the log says over the last `days` days. Whether it is being written is
/// `enabled`; what is there stays visible until it is cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Summary {
    pub enabled: bool,
    /// Whether what calls asked and answered is kept too.
    #[serde(default)]
    pub text: bool,
    /// Days the log is kept.
    #[serde(default)]
    pub keep_days: u32,
    /// Size of the whole local database on disk, its log included.
    #[serde(default)]
    pub db_bytes: u64,
    pub days: u32,
    pub calls: i64,
    pub failed: i64,
    /// Most used first.
    pub tools: Vec<ToolCount>,
    /// The choices of `plan`, most frequent first. The CLI shows up to 50.
    pub picks: Vec<PickCount>,
    /// Calls whose texts are kept.
    #[serde(default)]
    pub texts: i64,
    /// Task kinds that calls named and the config did not have, most frequent first.
    #[serde(default)]
    pub unknown_kinds: Vec<KindCount>,
    pub error: Option<String>,
}

/// Bytes of the database file and its journal files; 0 in memory.
pub fn db_bytes(store: &Store) -> u64 {
    let path = store.path();
    ["", "-wal", "-shm"]
        .iter()
        .filter_map(|suffix| {
            let mut file = path.as_os_str().to_owned();
            file.push(suffix);
            std::fs::metadata(file).ok()
        })
        .map(|m| m.len())
        .sum()
}

/// A database that was never given the table has no records.
pub(crate) fn or_empty<T: Default>(result: Result<T, StoreError>) -> Result<T, StoreError> {
    match result {
        Err(StoreError::Sql(rusqlite::Error::SqliteFailure(_, Some(msg))))
            if msg.contains("no such table") =>
        {
            Ok(T::default())
        }
        other => other,
    }
}

/// The start of the last `days` days, in unix ms: how far back the log is kept.
pub(crate) fn since(now: Timestamp, days: u32) -> i64 {
    (now - SignedDuration::from_hours(24 * i64::from(days))).as_millisecond()
}

pub fn summary(store: &Store, settings: &UsageConfig, days: u32, now: Timestamp) -> Summary {
    counts(store, settings, days, now, MAX_PICKS as i64)
}

/// Activity needs every group to calculate model and task shares.
pub fn activity(store: &Store, settings: &UsageConfig, days: u32, now: Timestamp) -> Summary {
    counts(store, settings, days, now, -1) // SQLite treats a negative LIMIT as unlimited.
}

fn counts(store: &Store, settings: &UsageConfig, days: u32, now: Timestamp, limit: i64) -> Summary {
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
            .query_map(params![from, limit], |r| {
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
    // Tables of a newer version: an older database reads as having none.
    let extra = store.view(|tx: &Tx<'_>| -> Result<_, StoreError> {
        let conn = tx.conn();
        let texts: i64 = conn.query_row(
            "SELECT COUNT(*) FROM call_texts t JOIN tool_calls c ON c.id = t.call_id WHERE c.at >= ?1",
            params![from],
            |r| r.get(0),
        )?;
        let mut kinds = conn.prepare(
            "SELECT k.kind, COUNT(*) FROM call_unknown_kinds k JOIN tool_calls c ON c.id = k.call_id \
             WHERE c.at >= ?1 GROUP BY k.kind ORDER BY COUNT(*) DESC, k.kind LIMIT ?2",
        )?;
        let kinds = kinds
            .query_map(params![from, limit], |r| {
                Ok(KindCount {
                    kind: r.get(0)?,
                    calls: r.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((texts, kinds))
    });
    let mut out = Summary {
        enabled: settings.enabled,
        text: settings.keeps_text(),
        keep_days: settings.days(),
        db_bytes: db_bytes(store),
        days,
        calls: 0,
        failed: 0,
        tools: Vec::new(),
        picks: Vec::new(),
        texts: 0,
        unknown_kinds: Vec::new(),
        error: None,
    };
    match or_empty(read).and_then(|read| Ok((read, or_empty(extra)?))) {
        Ok(((calls, failed, tools, picks), (texts, kinds))) => {
            (out.calls, out.failed, out.tools, out.picks) = (calls, failed, tools, picks);
            (out.texts, out.unknown_kinds) = (texts, kinds);
        }
        Err(err) => out.error = Some(format!("The usage records could not be read: {err}")),
    }
    out
}

/// The tables that hang off `tool_calls`, deleted before it.
const CALL_PARTS: &[&str] = &["tool_call_picks", "call_unknown_kinds", "call_texts"];

/// One deletion. A table the database does not have yet holds nothing, and must
/// not keep the others from being emptied.
fn delete(tx: &Tx<'_>, sql: &str, params: impl rusqlite::Params) -> Result<(), StoreError> {
    or_empty((tx.conn().execute(sql, params)).map_err(StoreError::from))?;
    Ok(())
}

/// Deletes every record of the log.
pub fn clear(store: &Store) -> Result<(), StoreError> {
    store.write_tx(|tx| {
        for table in CALL_PARTS {
            delete(tx, &format!("DELETE FROM {table}"), [])?;
        }
        delete(tx, "DELETE FROM swarm_pressure", [])?;
        delete(tx, "DELETE FROM usage_refusals", [])?;
        // Their token counts go with them.
        delete(tx, "DELETE FROM attempts", [])?;
        delete(tx, "DELETE FROM tool_calls", [])
    })
}

/// Deletes the log older than `keep_days`, and the finished questions to the
/// advisor of that age with it.
pub fn prune(store: &Store, now: Timestamp, keep_days: u32) -> Result<(), StoreError> {
    let cutoff = since(now, keep_days);
    store.write_tx(|tx| {
        for table in CALL_PARTS {
            let sql = format!(
                "DELETE FROM {table} WHERE call_id IN (SELECT id FROM tool_calls WHERE at < ?1)"
            );
            delete(tx, &sql, params![cutoff])?;
        }
        delete(tx, "DELETE FROM tool_calls WHERE at < ?1", params![cutoff])?;
        delete(
            tx,
            "DELETE FROM usage_refusals WHERE at < ?1",
            params![cutoff],
        )?;
        delete(
            tx,
            "DELETE FROM swarm_pressure WHERE minute < ?1",
            params![crate::swarm::pressure::oldest(now, keep_days)],
        )?;
        // Their token counts go with them.
        delete(
            tx,
            &format!("DELETE FROM attempts WHERE {PERIOD_TIME} < ?1"),
            params![cutoff],
        )?;
        delete(
            tx,
            "DELETE FROM advise_jobs WHERE state IN ('done', 'failed') AND created_at < ?1",
            params![cutoff],
        )
    })
}

/// The summary in plain words, for `swarmyard usage`.
pub fn describe(s: &Summary) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let state = match (s.enabled, s.text) {
        (false, _) => "off; what it holds",
        (true, true) => "on, with what calls asked and answered, and",
        (true, false) => "on, without what calls asked and answered, and",
    };
    let _ = writeln!(
        out,
        "The log is {state} is kept {} days. The database takes {} on this Mac.",
        s.keep_days,
        size_text(s.db_bytes),
    );
    let _ = writeln!(
        out,
        "Last {} days: {} tool calls, {} failed, {} with texts.",
        s.days, s.calls, s.failed, s.texts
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
    if !s.unknown_kinds.is_empty() {
        let _ = writeln!(
            out,
            "\nTask kinds that calls named and the config does not have:"
        );
        for k in &s.unknown_kinds {
            let _ = writeln!(out, "  {:<32} {:>6} calls", k.kind, k.calls);
        }
    }
    out
}

/// A size as people read it, such as `12.3 MB`.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

pub mod export;
#[cfg(test)]
mod tests;
