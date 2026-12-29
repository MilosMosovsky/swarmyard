//! What the groups on the live card used so far.

use super::Source;
use super::report::{IS_RUN, JOB_ENDED, counts_at, coverage_at};
use crate::providers::CODEX;
use crate::runner::tokens::Coverage;
use crate::store::{StoreError, Tx};
use crate::usage::or_empty;
use serde::Serialize;
use std::collections::HashMap;
use std::ops::AddAssign;

/// The tokens of a group, all kinds and all tries together. Nothing known and
/// nothing to come is `None` of it, never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "known", rename_all = "snake_case")]
pub enum SoFar {
    Exactly {
        tokens: u64,
    },
    /// Something is still at work, or was counted only in part or not at all.
    AtLeast {
        tokens: u64,
    },
    /// Nothing is known yet, and a worker that is at work tells it at its end.
    AtEnd,
}

/// What the tries of one run used. Several runs of a group add up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RunUse {
    tokens: u64,
    incomplete: bool,
    to_come: bool,
}

impl AddAssign for RunUse {
    fn add_assign(&mut self, other: Self) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.incomplete |= other.incomplete;
        self.to_come |= other.to_come;
    }
}

impl RunUse {
    /// `at_work` says that the group goes on, so that more can come.
    pub(crate) fn so_far(self, at_work: bool) -> Option<SoFar> {
        let tokens = self.tokens;
        match tokens {
            0 => self.to_come.then_some(SoFar::AtEnd),
            _ if at_work || self.incomplete => Some(SoFar::AtLeast { tokens }),
            _ => Some(SoFar::Exactly { tokens }),
        }
    }
}

/// What each of `runs` used, read at once. Runs without a record are left out. Advice
/// counts when a worker of the run asked for it, not when its coordinator did.
pub(crate) fn by_run(tx: &Tx<'_>, runs: &[i64]) -> Result<HashMap<i64, RunUse>, StoreError> {
    or_empty(read(tx, runs))
}

fn read(tx: &Tx<'_>, runs: &[i64]) -> Result<HashMap<i64, RunUse>, StoreError> {
    // One row for each model of a try, and one for a try without counts.
    let mut stmt = tx.conn().prepare_cached(&format!(
        "SELECT a.run_id, a.source, a.provider, a.outcome IS NULL AND NOT {JOB_ENDED}, \
                a.started_at IS NOT NULL, a.tokens, COALESCE(t.input, 0), \
                COALESCE(t.cache_read, 0), COALESCE(t.cache_write, 0), \
                COALESCE(t.cache_write_long, 0), COALESCE(t.output, 0) \
         FROM attempts a LEFT JOIN attempt_tokens t ON t.attempt_id = a.id \
         WHERE a.run_id IN (SELECT value FROM json_each(?1)) AND {IS_RUN} \
           AND (a.source != 'advice' OR EXISTS \
             (SELECT 1 FROM agents g WHERE g.id = a.agent_id AND g.role = 'worker'))"
    ))?;
    let rows = stmt.query_map([serde_json::json!(runs).to_string()], |r| {
        let source = Source::from_word(&r.get::<_, String>(1)?);
        let provider: String = r.get(2)?;
        let (open, started): (bool, bool) = (r.get(3)?, r.get(4)?);
        let coverage = coverage_at(r, 5)?;
        let row = RunUse {
            tokens: counts_at(r, 6)?.total(),
            // One that failed before its start used nothing.
            incomplete: open || (started && coverage != Coverage::Complete),
            to_come: open && tells_at_end(source, &provider),
        };
        Ok((r.get::<_, i64>(0)?, row))
    })?;
    let mut out: HashMap<i64, RunUse> = HashMap::new();
    for row in rows {
        let (run, used) = row?;
        *out.entry(run).or_default() += used;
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
