//! The only writer of `attempts`, `attempt_tokens` and the comparison model.
//!
//! Recording never stops work: whatever goes wrong here, the caller goes on, and
//! its transaction keeps everything else. Only when SQLite ends that transaction,
//! as on a full disk, it fails like after any other write. A row or table that is not there, as
//! after a clear or in an older database, makes a call do nothing.
//!
//! Each way of running owns its rows. Hooks fire inside other workers too, so
//! they get an ID only from [`start_planned`] and [`newest_native`].

use super::{Outcome, Source};
use crate::config::UsageConfig;
use crate::modes;
use crate::pace::Assignment;
use crate::pace::why::Why;
use crate::runner::tokens::{Counts, Coverage, Tokens};
use crate::store::{Store, StoreError, Tx};
use crate::usage::WRITE_PATIENCE;
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};

/// The model that Stats compares with, in `app_state`.
const COMPARISON_KEY: &str = "stats_comparison";
/// Characters of a stored model ID.
const LONGEST_ID: usize = 80;
/// Stands for a model whose ID cannot be stored. It has no price.
const UNNAMED: &str = "unnamed";

/// A row of `attempts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AttemptId(i64);

/// Whose attempt it is. Native and `exec` runs begin as planned ones; see
/// [`create_again`] for a step that `exec` runs again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Plan {
        run: i64,
        agent: i64,
    },
    Swarm {
        run: i64,
        agent: i64,
    },
    /// `job` is the row in `advise_jobs`; `asker` is the agent that asked.
    Advice {
        job: i64,
        run: Option<i64>,
        asker: Option<i64>,
    },
}

/// A choice that is about to be tried.
#[derive(Debug, Clone, Copy)]
pub struct NewAttempt<'a> {
    pub owner: Owner,
    /// From 1.
    pub number: u32,
    /// With its reason in `why`.
    pub chosen: &'a Assignment,
    pub at: Timestamp,
}

/// A planned step that `exec` runs once more, as the run knows its agent.
#[derive(Debug, Clone, Copy)]
pub struct ExecAgain<'a> {
    pub run: i64,
    pub agent: i64,
    pub provider: &'a str,
    /// Its name in the config.
    pub model: &'a str,
    pub cli_model_id: &'a str,
    pub effort: &'a str,
    pub at: Timestamp,
}

/// What can start a planned step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Starter {
    Exec,
    Native,
}

/// The last native row of an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Native {
    pub id: AttemptId,
    pub ended: bool,
}

/// The open rows that one owner may end together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRows {
    Swarm {
        run: i64,
    },
    /// The one of a swarm's worker. A swarm that goes on after a kill knows only
    /// the agent.
    Worker {
        agent: i64,
    },
    Native {
        run: i64,
    },
}

/// Runs `f` in a short transaction of its own, for live counts and hooks. `None`
/// means that nothing was saved, because the database was busy for 250 ms.
pub fn briefly<T>(store: &Store, f: impl FnOnce(&Tx<'_>) -> T) -> Option<T> {
    store
        .write_tx_within(WRITE_PATIENCE, |tx| Ok::<_, StoreError>(f(tx)))
        .ok()
}

/// Adds a row with its reason inside the caller's transaction. `None` means that
/// recording is off or failed. Changes `last_insert_rowid`.
pub fn create(tx: &Tx<'_>, log: &UsageConfig, new: &NewAttempt<'_>) -> Option<AttemptId> {
    if !log.enabled {
        return None;
    }
    let (source, run, agent, advice) = match new.owner {
        Owner::Plan { run, agent } => (Source::Plan, Some(run), Some(agent), None),
        Owner::Swarm { run, agent } => (Source::Swarm, Some(run), Some(agent), None),
        Owner::Advice { job, run, asker } => (Source::Advice, run, asker, Some(job)),
    };
    let chosen = new.chosen;
    let row = Row {
        source,
        run,
        agent,
        advice,
        number: new.number,
        kind: &chosen.kind,
        difficulty: &chosen.difficulty,
        provider: &chosen.provider,
        model: &chosen.model,
        cli_model_id: &chosen.cli_model_id,
        effort: &chosen.effort,
        why_json: &serde_json::to_string(&chosen.why).ok()?,
        at: new.at,
    };
    apart(tx, |conn| insert(conn, &row).map(Some))
}

/// Adds a row for a step that `exec` runs again, when [`start_planned`] found
/// none. The step was chosen once, so its kind, difficulty and reason come from
/// the agent's row before; without one they are empty and not recorded.
pub fn create_again(tx: &Tx<'_>, log: &UsageConfig, again: &ExecAgain<'_>) -> Option<AttemptId> {
    if !log.enabled {
        return None;
    }
    let unrecorded = serde_json::to_string(&Why::default()).ok()?;
    apart(tx, |conn| {
        // An advice row names the agent that asked, not the one that ran.
        let before = conn
            .query_row(
                "SELECT number, kind, difficulty, why_json FROM attempts \
                 WHERE agent_id = ?1 AND source != ?2 ORDER BY id DESC LIMIT 1",
                params![again.agent, Source::Advice.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let (number, kind, difficulty, why_json): (u32, String, String, String) =
            before.unwrap_or((0, String::new(), String::new(), unrecorded));
        let row = Row {
            source: Source::Exec,
            run: Some(again.run),
            agent: Some(again.agent),
            advice: None,
            number: number.saturating_add(1),
            kind: &kind,
            difficulty: &difficulty,
            provider: again.provider,
            model: again.model,
            cli_model_id: again.cli_model_id,
            effort: again.effort,
            why_json: &why_json,
            at: again.at,
        };
        insert(conn, &row).map(Some)
    })
}

/// The columns of a new row.
struct Row<'a> {
    source: Source,
    run: Option<i64>,
    agent: Option<i64>,
    advice: Option<i64>,
    number: u32,
    kind: &'a str,
    difficulty: &'a str,
    provider: &'a str,
    model: &'a str,
    cli_model_id: &'a str,
    effort: &'a str,
    why_json: &'a str,
    at: Timestamp,
}

fn insert(conn: &Connection, row: &Row<'_>) -> rusqlite::Result<AttemptId> {
    let model = storable(row.model).unwrap_or(UNNAMED);
    conn.execute(
        "INSERT INTO attempts(source, run_id, agent_id, advice_id, number, kind, difficulty, \
         provider, model, cli_model_id, effort, why_json, chosen_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            row.source.as_str(),
            row.run,
            row.agent,
            row.advice,
            row.number,
            row.kind,
            row.difficulty,
            row.provider,
            model,
            model_id(row.provider, row.cli_model_id, model),
            row.effort,
            row.why_json,
            row.at.as_millisecond(),
        ],
    )?;
    Ok(AttemptId(conn.last_insert_rowid()))
}

/// Notes that the worker started. Again changes nothing, except that a native
/// agent that had ended is at work again.
pub fn start(tx: &Tx<'_>, id: AttemptId, at: Timestamp) {
    apart(tx, |conn| {
        conn.execute(
            "UPDATE attempts SET started_at = COALESCE(started_at, ?2), ended_at = NULL, \
             outcome = NULL WHERE id = ?1 AND source != ?3 \
             AND (started_at IS NULL AND outcome IS NULL OR source = ?4)",
            params![
                id.0,
                at.as_millisecond(),
                Source::Plan.as_str(),
                Source::Native.as_str()
            ],
        )?;
        Ok(())
    });
}

/// Starts the planned row of an agent, which then belongs to `by`. `None` means
/// that there is none, or that it was started before.
pub fn start_planned(tx: &Tx<'_>, agent: i64, by: Starter, at: Timestamp) -> Option<AttemptId> {
    let source = match by {
        Starter::Exec => Source::Exec,
        Starter::Native => Source::Native,
    };
    apart(tx, |conn| {
        conn.query_row(
            "UPDATE attempts SET source = ?2, started_at = ?3 WHERE id = \
             (SELECT MAX(id) FROM attempts WHERE agent_id = ?1 AND source = ?4 \
              AND outcome IS NULL) RETURNING id",
            params![
                agent,
                source.as_str(),
                at.as_millisecond(),
                Source::Plan.as_str()
            ],
            |r| r.get(0).map(AttemptId),
        )
        .optional()
    })
}

/// The last native row of an agent, for its hooks.
pub fn newest_native(tx: &Tx<'_>, agent: i64) -> Option<Native> {
    let row = tx.conn().query_row(
        "SELECT id, outcome IS NOT NULL FROM attempts WHERE agent_id = ?1 AND source = ?2 \
         ORDER BY id DESC LIMIT 1",
        params![agent, Source::Native.as_str()],
        |r| {
            Ok(Native {
                id: AttemptId(r.get(0)?),
                ended: r.get(1)?,
            })
        },
    );
    row.ok()
}

/// Whether an agent has a row of its own, started or not. An advice row names the
/// agent that asked, so it is none.
pub fn has_row(tx: &Tx<'_>, agent: i64) -> bool {
    let sql = "SELECT EXISTS(SELECT 1 FROM attempts WHERE agent_id = ?1 AND source != ?2)";
    let row = (tx.conn()).query_row(sql, params![agent, Source::Advice.as_str()], |r| r.get(0));
    row.unwrap_or_default()
}

/// The tries of a swarm that failed by themselves, as agent and number. One that
/// was cut off, or whose end is not known, is not among them.
pub fn failed_tries(tx: &Tx<'_>, run: i64) -> HashSet<(i64, u32)> {
    let read = || -> rusqlite::Result<HashSet<(i64, u32)>> {
        let mut stmt = tx.conn().prepare_cached(
            "SELECT agent_id, number FROM attempts \
             WHERE run_id = ?1 AND source = ?2 AND outcome IN (?3, ?4)",
        )?;
        let words = params![
            run,
            Source::Swarm.as_str(),
            Outcome::Failed.as_str(),
            Outcome::TimedOut.as_str(),
        ];
        stmt.query_map(words, |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    };
    read().unwrap_or_default()
}

/// The row of a job of the advisor, by its row in `advise_jobs`.
pub fn of_advice(tx: &Tx<'_>, job: i64) -> Option<AttemptId> {
    let sql = "SELECT id FROM attempts WHERE advice_id = ?1";
    let row = tx.conn().query_row(sql, [job], |r| r.get(0));
    row.ok().map(AttemptId)
}

/// Replaces all token counts of an attempt, open or ended. Unknown counts change
/// nothing, and partial ones never replace complete ones.
pub fn save_tokens(tx: &Tx<'_>, id: AttemptId, tokens: &Tokens, at: Timestamp) {
    if tokens.coverage() == Coverage::Unknown {
        return;
    }
    apart(tx, |conn| {
        let row = conn
            .query_row(
                "SELECT provider, model, tokens FROM attempts WHERE id = ?1",
                [id.0],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((provider, name, saved)) = row else {
            return Ok(());
        };
        if saved == Coverage::Complete.as_str() && tokens.coverage() == Coverage::Partial {
            return Ok(());
        }
        // Two IDs that cannot be stored are one here.
        let mut by_model: BTreeMap<&str, (Counts, Option<u64>)> = BTreeMap::new();
        for (model, counts) in tokens.by_model() {
            let largest = tokens.largest_prompt(model);
            by_model
                .entry(model_id(&provider, model, &name))
                .and_modify(|(sum, of_all)| {
                    *sum += *counts;
                    *of_all = of_all.zip(largest).map(|(a, b)| a.max(b));
                })
                .or_insert((*counts, largest));
        }
        conn.execute("DELETE FROM attempt_tokens WHERE attempt_id = ?1", [id.0])?;
        let mut insert = conn.prepare_cached(
            "INSERT INTO attempt_tokens(attempt_id, model_id, input, cache_read, cache_write, \
             cache_write_long, output, largest_prompt) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        for (model, (c, largest)) in by_model {
            insert.execute(params![
                id.0,
                model,
                count(c.input),
                count(c.cache_read),
                count(c.cache_write),
                count(c.cache_write_long),
                count(c.output),
                largest.map(count),
            ])?;
        }
        conn.execute(
            "UPDATE attempts SET tokens = ?2, tokens_at = ?3 WHERE id = ?1",
            params![id.0, tokens.coverage().as_str(), at.as_millisecond()],
        )?;
        Ok(())
    });
}

/// Ends an open attempt, also while recording is off. The first outcome stays.
pub fn end(tx: &Tx<'_>, id: AttemptId, outcome: Outcome, at: Timestamp) {
    apart(tx, |conn| {
        conn.execute(
            "UPDATE attempts SET outcome = ?2, ended_at = ?3 WHERE id = ?1 AND outcome IS NULL",
            params![id.0, outcome.as_str(), at.as_millisecond()],
        )?;
        Ok(())
    });
}

/// Ends every open row of a swarm or of one of its workers, or every open native
/// row of a run.
pub fn end_open(tx: &Tx<'_>, rows: OpenRows, outcome: Outcome, at: Timestamp) {
    let (source, run, agent) = match rows {
        OpenRows::Swarm { run } => (Source::Swarm, Some(run), None),
        OpenRows::Worker { agent } => (Source::Swarm, None, Some(agent)),
        OpenRows::Native { run } => (Source::Native, Some(run), None),
    };
    apart(tx, |conn| {
        conn.execute(
            "UPDATE attempts SET outcome = ?4, ended_at = ?5 \
             WHERE (run_id = ?1 OR agent_id = ?2) AND source = ?3 AND outcome IS NULL",
            params![
                run,
                agent,
                source.as_str(),
                outcome.as_str(),
                at.as_millisecond()
            ],
        )?;
        Ok(())
    });
}

/// The model that the user compares with; `None` until they pick one.
pub fn comparison_model(tx: &Tx<'_>) -> Option<String> {
    modes::read(tx, COMPARISON_KEY).ok().flatten()
}

/// Saves the user's pick. Unlike the rest it can fail, so that the app can say so.
pub fn set_comparison_model(tx: &Tx<'_>, model: &str) -> Result<(), StoreError> {
    let model = storable(model).ok_or_else(|| StoreError::Invalid("not a model ID".into()))?;
    modes::write(tx, COMPARISON_KEY, &model)
}

/// Runs `f` so that a failure takes back only what `f` did. When SQLite took back
/// everything, the caller's transaction fails as a whole; see `Store::write_tx`.
fn apart<T: Default>(tx: &Tx<'_>, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> T {
    let conn = tx.conn();
    let done = conn.execute_batch("SAVEPOINT stats").and_then(|()| {
        let done = f(conn).and_then(|v| conn.execute_batch("RELEASE stats").map(|()| v));
        if done.is_err() {
            let _ = conn.execute_batch("ROLLBACK TO stats; RELEASE stats");
        }
        done
    });
    done.unwrap_or_default()
}

/// A model ID as it is, if it is short and has no character of a path or a text.
fn storable(id: &str) -> Option<&str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-._:@[]".contains(c);
    (!id.is_empty() && id.len() <= LONGEST_ID && id.chars().all(plain)).then_some(id)
}

/// What to store for a model ID: for a local model, whose ID can be a path, its
/// `name` in the config. Any other ID that cannot be stored gets no name, because
/// that could be the ID of a model with a price.
fn model_id<'a>(provider: &str, id: &'a str, name: &'a str) -> &'a str {
    if crate::providers::is_local(provider) {
        return name;
    }
    storable(id).unwrap_or(UNNAMED)
}

#[cfg(test)]
mod tests;
