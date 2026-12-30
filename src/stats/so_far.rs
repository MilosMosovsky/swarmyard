//! What the groups on the live card used so far.

use super::Source;
use super::report::{ENDED, IS_RUN, counts_at, coverage_at};
use crate::providers::CODEX;
use crate::runner::tokens::Coverage;
use crate::store::{StoreError, Tx};
use crate::usage::or_empty;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// The tokens of a group, all kinds and all tries together. Nothing known and
/// nothing to come is `None` of it, never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "known", rename_all = "snake_case")]
pub enum SoFar {
    Exactly {
        tokens: u64,
    },
    /// Something is still at work, or nobody can say that every try was counted.
    AtLeast {
        tokens: u64,
    },
    /// Nothing is known yet, and a worker that is at work tells it at its end.
    AtEnd,
}

/// What the tries of one run used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunUse {
    tokens: u64,
    to_come: bool,
    /// The tries that ended and whose use is known in full.
    counted: HashSet<i64>,
    /// How many tries there were. `None` when nobody counts them.
    tries: Option<i64>,
}

impl RunUse {
    /// The one rule for an exact number. The engine counts the tries of a swarm,
    /// apart from what Stats records, so one that was never recorded, or cleared, is
    /// missed here. Nobody counts how often a planned step was tried.
    fn is_exact(&self) -> bool {
        self.tries == i64::try_from(self.counted.len()).ok()
    }
}

/// The tokens of the group that `runs` make up, by what [`by_run`] found. `at_work`
/// says that the group goes on, so that more can come.
pub(crate) fn of_group(used: &HashMap<i64, RunUse>, runs: &[i64], at_work: bool) -> Option<SoFar> {
    let known = || runs.iter().filter_map(|run| used.get(run));
    let tokens = known().fold(0, |sum: u64, run| sum.saturating_add(run.tokens));
    if tokens == 0 {
        return known().any(|run| run.to_come).then_some(SoFar::AtEnd);
    }
    let exact = !at_work && (runs.iter()).all(|run| used.get(run).is_some_and(RunUse::is_exact));
    Some(if exact {
        SoFar::Exactly { tokens }
    } else {
        SoFar::AtLeast { tokens }
    })
}

/// What each of `runs` used, read at once. Advice counts when a worker of the run
/// asked for it, not when its coordinator did.
pub(crate) fn by_run(tx: &Tx<'_>, runs: &[i64]) -> Result<HashMap<i64, RunUse>, StoreError> {
    or_empty(read(tx, runs))
}

fn read(tx: &Tx<'_>, runs: &[i64]) -> Result<HashMap<i64, RunUse>, StoreError> {
    let runs = serde_json::json!(runs).to_string();
    // No task is no swarm, and then the sum is NULL.
    let mut stmt = tx.conn().prepare_cached(
        "SELECT value, (SELECT SUM(attempt) FROM swarm_tasks WHERE run_id = value) \
           + (SELECT COUNT(*) FROM advise_jobs j JOIN agents g ON g.id = j.requester \
              WHERE j.run_id = value AND g.role = 'worker') \
         FROM json_each(?1)",
    )?;
    let tries = stmt.query_map([&runs], |r| {
        let used = RunUse {
            tries: r.get(1)?,
            ..RunUse::default()
        };
        Ok((r.get(0)?, used))
    })?;
    let mut out: HashMap<i64, RunUse> = tries.collect::<Result<_, _>>()?;
    // One row for each model of a try, and one for a try without counts.
    let mut stmt = tx.conn().prepare_cached(&format!(
        "SELECT a.run_id, a.source, a.provider, {ENDED}, \
                a.started_at IS NOT NULL, a.tokens, COALESCE(t.input, 0), \
                COALESCE(t.cache_read, 0), COALESCE(t.cache_write, 0), \
                COALESCE(t.cache_write_long, 0), COALESCE(t.output, 0), a.id \
         FROM attempts a LEFT JOIN attempt_tokens t ON t.attempt_id = a.id \
         WHERE a.run_id IN (SELECT value FROM json_each(?1)) AND {IS_RUN} \
           AND (a.source != 'advice' OR EXISTS \
             (SELECT 1 FROM agents g WHERE g.id = a.agent_id AND g.role = 'worker'))"
    ))?;
    let mut rows = stmt.query([&runs])?;
    while let Some(r) = rows.next()? {
        let source = Source::from_word(&r.get::<_, String>(1)?);
        let provider: String = r.get(2)?;
        let (ended, started): (bool, bool) = (r.get(3)?, r.get(4)?);
        let run = out.entry(r.get(0)?).or_default();
        run.tokens = run.tokens.saturating_add(counts_at(r, 6)?.total());
        run.to_come |= !ended && tells_at_end(source, &provider);
        // One that failed before its start used nothing.
        if ended && (!started || coverage_at(r, 5)? == Coverage::Complete) {
            run.counted.insert(r.get(11)?);
        }
    }
    Ok(out)
}

/// Whether a worker without counts yet normally has them when it ends. Agents of
/// a session never do, and Codex through `exec` only if its caller asked for
/// events, which nobody notes.
fn tells_at_end(source: Option<Source>, provider: &str) -> bool {
    match source {
        Some(Source::Swarm | Source::Advice) => true,
        Some(Source::Exec) => provider != CODEX.name,
        Some(Source::Plan | Source::Native) | None => false,
    }
}
