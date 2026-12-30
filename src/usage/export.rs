//! The log as one file to read or send: JSON Lines, one record per line.
//!
//! The first line is `{"type":"meta", ...}`: the version, the period, whether
//! texts are in, the task kinds of the config and an optional note. Then one
//! line per tool call (`call`), question to the advisor (`advice`), swarm
//! (`swarm`) and attempt to run an agent (`attempt`), oldest first of each type. The home folder reads as `~` everywhere. Without
//! texts, a line holds what was chosen and how it ended, never what was asked
//! or answered.

use super::{or_empty, scrub, since};
use crate::stats::PERIOD_TIME;
use crate::store::{Store, StoreError, Tx};
use jiff::Timestamp;
use rusqlite::params;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::Write;

/// What goes into an export.
pub struct ExportOptions {
    /// The last this many days.
    pub days: u32,
    /// What was asked and answered, as far as the log holds it.
    pub texts: bool,
    /// Replaced with `~` in every text.
    pub home: Option<String>,
    /// Fields of the first line, such as the version, the kinds and a note.
    pub meta: Map<String, Value>,
    pub now: Timestamp,
}

/// How many lines of each type were written.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Exported {
    pub calls: usize,
    pub advice: usize,
    pub swarms: usize,
    pub attempts: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("writing the export failed: {0}")]
    Write(#[from] std::io::Error),
}

fn iso(ms: Option<i64>) -> Value {
    ms.and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .map_or(Value::Null, |t| Value::String(t.to_string()))
}

/// A stored JSON text as JSON, or as the text when it is not JSON.
fn parsed(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

fn mask_home(value: Value, home: Option<&str>) -> Value {
    let Some(home) = home.filter(|h| h.len() > 1) else {
        return value;
    };
    match value {
        Value::String(text) => Value::String(text.replace(home, "~")),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| mask_home(v, Some(home)))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, mask_home(v, Some(home))))
                .collect(),
        ),
        other => other,
    }
}

/// What belongs to a call, by the call's ID.
type ByCall<T> = BTreeMap<i64, Vec<T>>;

fn picks(tx: &Tx<'_>, from: i64) -> Result<ByCall<Value>, StoreError> {
    let mut picks = ByCall::new();
    let mut stmt = tx.conn().prepare(
        "SELECT p.call_id, p.kind, p.difficulty, p.model, p.provider FROM tool_call_picks p \
         JOIN tool_calls c ON c.id = p.call_id WHERE c.at >= ?1",
    )?;
    for row in stmt.query_map(params![from], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            json!({"kind": r.get::<_, String>(1)?, "difficulty": r.get::<_, String>(2)?,
                   "model": r.get::<_, String>(3)?, "provider": r.get::<_, String>(4)?}),
        ))
    })? {
        let (id, pick) = row?;
        picks.entry(id).or_default().push(pick);
    }
    Ok(picks)
}

fn unknown_kinds(tx: &Tx<'_>, from: i64) -> Result<ByCall<Value>, StoreError> {
    let mut kinds = ByCall::new();
    let mut stmt = tx.conn().prepare(
        "SELECT k.call_id, k.kind FROM call_unknown_kinds k \
         JOIN tool_calls c ON c.id = k.call_id WHERE c.at >= ?1",
    )?;
    for row in stmt.query_map(params![from], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, kind) = row?;
        kinds.entry(id).or_default().push(Value::String(kind));
    }
    Ok(kinds)
}

/// What each call asked and answered, by field.
fn texts_of(tx: &Tx<'_>, from: i64) -> Result<ByCall<(&'static str, Value)>, StoreError> {
    let mut texts = ByCall::new();
    let mut stmt = tx.conn().prepare(
        "SELECT t.call_id, t.request, t.answer, t.error FROM call_texts t \
         JOIN tool_calls c ON c.id = t.call_id WHERE c.at >= ?1",
    )?;
    let mut rows = stmt.query(params![from])?;
    while let Some(row) = rows.next()? {
        let fields: &mut Vec<_> = texts.entry(row.get(0)?).or_default();
        for (i, key) in [(1, "request"), (2, "answer"), (3, "error")] {
            let value = parsed(&row.get::<_, String>(i)?);
            if !value.is_null() {
                fields.push((key, value));
            }
        }
    }
    Ok(texts)
}

/// The parts are read one by one: a database that no newer version has written
/// to yet lacks some of their tables, but it has the calls.
fn calls(tx: &Tx<'_>, from: i64, texts: bool) -> Result<Vec<Value>, StoreError> {
    let mut picks = or_empty(picks(tx, from))?;
    let mut kinds = or_empty(unknown_kinds(tx, from))?;
    let mut said = if texts {
        or_empty(texts_of(tx, from))?
    } else {
        ByCall::new()
    };
    let mut stmt = tx.conn().prepare(
        "SELECT id, at, tool, cli, project, run_id, ok, error_kind, duration_ms, op \
         FROM tool_calls WHERE at >= ?1 ORDER BY at, id",
    )?;
    let rows = stmt.query_map(params![from], |r| {
        let id: i64 = r.get(0)?;
        let mut line = json!({
            "type": "call",
            "at": iso(r.get(1)?),
            "tool": r.get::<_, String>(2)?,
            "cli": r.get::<_, String>(3)?,
            "project": r.get::<_, String>(4)?,
            "run_id": r.get::<_, Option<i64>>(5)?,
            "ok": r.get::<_, i64>(6)? != 0,
            "error_kind": r.get::<_, String>(7)?,
            "duration_ms": r.get::<_, i64>(8)?,
        });
        let map = line.as_object_mut().expect("an object");
        let op: String = r.get(9)?;
        if !op.is_empty() {
            map.insert("op".into(), Value::String(op));
        }
        Ok((id, line))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, mut line) = row?;
        let map = line.as_object_mut().expect("an object");
        for (key, value) in said.remove(&id).unwrap_or_default() {
            map.insert(key.into(), value);
        }
        if let Some(p) = picks.remove(&id) {
            map.insert("picks".into(), Value::Array(p));
        }
        if let Some(k) = kinds.remove(&id) {
            map.insert("unknown_kinds".into(), Value::Array(k));
        }
        out.push(line);
    }
    Ok(out)
}

fn advice(tx: &Tx<'_>, from: i64, texts: bool) -> Result<Vec<Value>, StoreError> {
    let mut stmt = tx.conn().prepare(
        "SELECT created_at, started_at, finished_at, run_id, model, provider, effort, state, \
         question, rationale, answer, error FROM advise_jobs WHERE created_at >= ?1 \
         ORDER BY created_at, id",
    )?;
    let rows = stmt.query_map(params![from], |r| {
        let mut line = json!({
            "type": "advice",
            "at": iso(r.get(0)?),
            "started_at": iso(r.get(1)?),
            "finished_at": iso(r.get(2)?),
            "run_id": r.get::<_, Option<i64>>(3)?,
            "model": r.get::<_, String>(4)?,
            "provider": r.get::<_, String>(5)?,
            "effort": r.get::<_, String>(6)?,
            "state": r.get::<_, String>(7)?,
        });
        if texts {
            let map = line.as_object_mut().expect("an object");
            for (i, key) in [
                (8, "question"),
                (9, "rationale"),
                (10, "answer"),
                (11, "error"),
            ] {
                if let Some(text) = r.get::<_, Option<String>>(i)?.filter(|t| !t.is_empty()) {
                    map.insert(key.into(), Value::String(text));
                }
            }
        }
        Ok(line)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The steps of a swarm plan without their prompts.
fn plan_outline(plan: &Value) -> Value {
    let keep = [
        "id",
        "kind",
        "difficulty",
        "returns",
        "after",
        "for_each",
        "model",
        "access",
    ];
    let steps = plan.get("steps").and_then(Value::as_array);
    Value::Array(
        steps
            .into_iter()
            .flatten()
            .map(|step| {
                let fields = keep
                    .iter()
                    .filter_map(|k| Some((k.to_string(), step.get(*k)?.clone())));
                Value::Object(fields.collect())
            })
            .collect(),
    )
}

fn swarms(tx: &Tx<'_>, from: i64, texts: bool) -> Result<Vec<Value>, StoreError> {
    let conn = tx.conn();
    let mut tasks: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT t.run_id, t.step, t.round, t.item, t.state, t.attempt, t.error, a.model \
         FROM swarm_tasks t JOIN swarms s ON s.run_id = t.run_id \
         LEFT JOIN agents a ON a.id = t.agent_id WHERE s.started_at >= ?1 ORDER BY t.id",
    )?;
    for row in stmt.query_map(params![from], |r| {
        let mut task = json!({
            "step": r.get::<_, String>(1)?,
            "round": r.get::<_, i64>(2)?,
            "state": r.get::<_, String>(4)?,
            "attempt": r.get::<_, i64>(5)?,
            "model": r.get::<_, Option<String>>(7)?,
        });
        let map = task.as_object_mut().expect("an object");
        let item: String = r.get(3)?;
        if !item.is_empty() {
            map.insert("item".into(), Value::String(item));
        }
        let error: String = r.get(6)?;
        if texts && !error.is_empty() {
            map.insert("error".into(), Value::String(error));
        }
        Ok((r.get::<_, i64>(0)?, task))
    })? {
        let (id, task) = row?;
        tasks.entry(id).or_default().push(task);
    }
    let mut stmt = conn.prepare(
        "SELECT run_id, started_at, finished_at, state, why, goal, project, plan_json \
         FROM swarms WHERE started_at >= ?1 ORDER BY started_at, run_id",
    )?;
    let rows = stmt.query_map(params![from], |r| {
        let id: i64 = r.get(0)?;
        let plan = parsed(&r.get::<_, String>(7)?);
        let mut line = json!({
            "type": "swarm",
            "run_id": id,
            "at": iso(r.get(1)?),
            "finished_at": iso(r.get(2)?),
            "state": r.get::<_, String>(3)?,
            "project": r.get::<_, String>(6)?,
        });
        let map = line.as_object_mut().expect("an object");
        if texts {
            map.insert("why".into(), Value::String(r.get(4)?));
            map.insert("goal".into(), Value::String(r.get(5)?));
            map.insert("plan".into(), plan);
        } else {
            map.insert("steps".into(), plan_outline(&plan));
        }
        Ok((id, line))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, mut line) = row?;
        if let Some(t) = tasks.remove(&id) {
            line.as_object_mut()
                .expect("an object")
                .insert("tasks".into(), Value::Array(t));
        }
        out.push(line);
    }
    Ok(out)
}

/// The token counts of each attempt, one entry per model.
fn tokens(tx: &Tx<'_>, from: i64) -> Result<BTreeMap<i64, Vec<Value>>, StoreError> {
    let mut tokens: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    let mut stmt = tx.conn().prepare(&format!(
        "SELECT t.attempt_id, t.model_id, t.input, t.cache_read, t.cache_write, \
         t.cache_write_long, t.output, t.largest_prompt FROM attempt_tokens t \
         JOIN attempts a ON a.id = t.attempt_id WHERE {PERIOD_TIME} >= ?1 \
         ORDER BY t.attempt_id, t.model_id"
    ))?;
    for row in stmt.query_map(params![from], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            json!({"model_id": r.get::<_, String>(1)?, "input": r.get::<_, i64>(2)?,
                   "cache_read": r.get::<_, i64>(3)?, "cache_write": r.get::<_, i64>(4)?,
                   "cache_write_long": r.get::<_, i64>(5)?, "output": r.get::<_, i64>(6)?,
                   "largest_prompt": r.get::<_, Option<i64>>(7)?}),
        ))
    })? {
        let (id, counts) = row?;
        tokens.entry(id).or_default().push(counts);
    }
    Ok(tokens)
}

fn attempts(tx: &Tx<'_>, from: i64) -> Result<Vec<Value>, StoreError> {
    let mut tokens = tokens(tx, from)?;
    let mut stmt = tx.conn().prepare(&format!(
        "SELECT id, chosen_at, started_at, ended_at, source, run_id, number, kind, difficulty, \
         provider, model, cli_model_id, effort, outcome, why_json, tokens \
         FROM attempts WHERE {PERIOD_TIME} >= ?1 ORDER BY {PERIOD_TIME}, id"
    ))?;
    let rows = stmt.query_map(params![from], |r| {
        Ok(json!({
            "type": "attempt",
            "at": iso(r.get(1)?),
            "started_at": iso(r.get(2)?),
            "ended_at": iso(r.get(3)?),
            "source": r.get::<_, String>(4)?,
            "run_id": r.get::<_, Option<i64>>(5)?,
            "number": r.get::<_, i64>(6)?,
            "kind": r.get::<_, String>(7)?,
            "difficulty": r.get::<_, String>(8)?,
            "provider": r.get::<_, String>(9)?,
            "model": r.get::<_, String>(10)?,
            "cli_model_id": r.get::<_, String>(11)?,
            "effort": r.get::<_, String>(12)?,
            "outcome": r.get::<_, Option<String>>(13)?,
            "why": parsed(&r.get::<_, String>(14)?),
            "counted": r.get::<_, String>(15)?,
            "tokens": tokens.remove(&r.get(0)?).unwrap_or_default(),
        }))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Writes the log of the last `days` days. Tables a database does not have yet
/// count as empty.
pub fn export(
    store: &Store,
    out: &mut dyn Write,
    opts: &ExportOptions,
) -> Result<Exported, ExportError> {
    let from = since(opts.now, opts.days);
    let texts = opts.texts;
    let (calls, advice, swarms, attempts) =
        store.read_tx(|tx: &Tx<'_>| -> Result<_, StoreError> {
            Ok((
                or_empty(calls(tx, from, texts))?,
                or_empty(advice(tx, from, texts))?,
                or_empty(swarms(tx, from, texts))?,
                or_empty(attempts(tx, from))?,
            ))
        })?;
    let mut meta = Map::new();
    meta.insert("type".into(), json!("meta"));
    meta.insert("format".into(), json!(1));
    meta.insert("exported_at".into(), json!(opts.now.to_string()));
    meta.insert("days".into(), json!(opts.days));
    meta.insert("texts".into(), json!(texts));
    meta.extend(opts.meta.clone());
    let home = opts.home.as_deref();
    // Texts in the log were scrubbed when they were written; this catches
    // tokens in tables that keep them for their own work, such as plans.
    let clean = |line: Value| mask_home(scrub(&line, &[]), home);
    let exported = Exported {
        calls: calls.len(),
        advice: advice.len(),
        swarms: swarms.len(),
        attempts: attempts.len(),
    };
    let lines = std::iter::once(Value::Object(meta))
        .chain(calls)
        .chain(advice)
        .chain(swarms)
        .chain(attempts);
    for line in lines {
        serde_json::to_writer(&mut *out, &clean(line)).map_err(std::io::Error::from)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(exported)
}
