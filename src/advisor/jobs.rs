//! Durable advisor job state transitions, supervision reconciliation, and lookup.

use crate::BoxFuture;
use crate::advisor::{AdvisorError, Prepared, evidence};
use crate::config::provider_origin;
use crate::hub::{Participant, post_advice_tx};
use crate::pace::Assignment;
use crate::runner::tokens::{Coverage, Tokens};
use crate::stats::Outcome;
use crate::stats::record::{self, AttemptId, NewAttempt, Owner};
use crate::store::{Store, StoreError, Tx};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use rand::TryRng;
use rand::rngs::SysRng;
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

pub const JOB_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AdvisorResult {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub answer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// What the reader must know about who answered.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl AdvisorResult {
    pub fn is_terminal(&self) -> bool {
        self.state == "done" || self.state == "failed"
    }
}

/// The note of a job row selected with `*`. Only `Store::open` adds the column,
/// and a reader or a worker can meet the database before that.
pub(crate) fn note_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    match row.get("note") {
        Err(rusqlite::Error::InvalidColumnName(_)) => Ok(String::new()),
        note => note,
    }
}

pub(crate) fn insert_job(
    tx: &Tx<'_>,
    now: Timestamp,
    p: &Prepared,
    a: &Assignment,
) -> Result<AdvisorResult, AdvisorError> {
    insert_job_with_note(tx, now, p, a, "")
}

pub(crate) fn insert_job_with_note(
    tx: &Tx<'_>,
    now: Timestamp,
    p: &Prepared,
    a: &Assignment,
    note: &str,
) -> Result<AdvisorResult, AdvisorError> {
    let mut random = [0u8; 20];
    SysRng
        .try_fill_bytes(&mut random)
        .map_err(|e| AdvisorError::Execution(format!("generate job key: {e}")))?;
    let job_id = URL_SAFE_NO_PAD.encode(random);
    let run_id = p.agent.as_ref().map_or(0, |ag| ag.run_id);
    let requester = p.agent.as_ref().map_or(0, |ag| ag.id);

    let row: i64 = tx
        .conn()
        .query_row(
            "INSERT INTO advise_jobs(\
                job_key, run_id, requester, model, cli_model_id, effort, wrapper, provider, \
                state, question, rationale, evidence, created_at, note\
            ) VALUES (?1, NULLIF(?2, 0), NULLIF(?3, 0), ?4, ?5, ?6, ?7, ?8, 'queued', ?9, ?10, ?11, ?12, ?13) \
             RETURNING id",
            params![
                job_id,
                run_id,
                requester,
                a.model,
                a.cli_model_id,
                a.effort,
                a.wrapper,
                a.provider,
                p.question,
                p.rationale,
                p.evidence,
                now.as_millisecond(),
                note,
            ],
            |r| r.get(0),
        )
        .map_err(|e| AdvisorError::Execution(format!("queue advisor: {e}")))?;
    let asked = NewAttempt {
        owner: Owner::Advice {
            job: row,
            run: p.agent.as_ref().map(|a| a.run_id),
            asker: p.agent.as_ref().map(|a| a.id),
        },
        number: 1,
        chosen: a,
        at: now,
    };
    record::create(tx, &p.log, &asked);

    Ok(AdvisorResult {
        job_id,
        model: a.model.clone(),
        state: String::new(),
        answer: String::new(),
        error: String::new(),
        note: note.to_string(),
    })
}

pub(crate) struct ClaimedJob {
    pub(crate) row_id: i64,
    pub(crate) run_id: Option<i64>,
    pub(crate) requester: Option<i64>,
    pub(crate) assignment: Assignment,
    pub(crate) question: String,
    pub(crate) rationale: String,
    pub(crate) evidence: String,
    pub(crate) note: String,
}

/// The row in Stats of a job whose advisor surely ran, because it answered or
/// used something. Its start could not be saved if the database was busy then.
fn attempt_that_ran(tx: &Tx<'_>, job: i64) -> Option<AttemptId> {
    let attempt = record::of_advice(tx, job)?;
    let sql = "SELECT started_at FROM advise_jobs WHERE id = ?1";
    let claimed = tx.conn().query_row(sql, [job], |r| r.get(0)).ok()?;
    record::start(tx, attempt, Timestamp::from_millisecond(claimed).ok()?);
    Some(attempt)
}

/// The row of a job by its key.
fn row_of(tx: &Tx<'_>, id: &str) -> Option<i64> {
    let sql = "SELECT id FROM advise_jobs WHERE job_key = ?1";
    tx.conn().query_row(sql, [id], |r| r.get(0)).ok()
}

fn end_attempt(tx: &Tx<'_>, job: Option<i64>, outcome: Outcome, now: Timestamp) {
    if let Some(attempt) = job.and_then(|job| record::of_advice(tx, job)) {
        record::end(tx, attempt, outcome, now);
    }
}

pub(crate) fn fail_job_tx(
    tx: &Tx<'_>,
    now: Timestamp,
    id: &str,
    from_state: &str,
    outcome: Outcome,
    cause: &str,
) -> Result<(), AdvisorError> {
    let failed = tx
        .conn()
        .query_row(
            "UPDATE advise_jobs SET state = 'failed', error = ?1, finished_at = ?2 \
             WHERE job_key = ?3 AND state = ?4 RETURNING id",
            params![cause, now.as_millisecond(), id, from_state],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    end_attempt(tx, failed, outcome, now);
    Ok(())
}

pub(crate) fn worker_exited_tx(
    tx: &Tx<'_>,
    now: Timestamp,
    id: &str,
    pid: i32,
    outcome: Outcome,
    cause: &str,
) -> Result<(), AdvisorError> {
    let failed = tx
        .conn()
        .query_row(
            "UPDATE advise_jobs SET state = 'failed', error = ?1, finished_at = ?2 \
             WHERE job_key = ?3 AND (state = 'queued' OR (state = 'running' AND worker_pid = ?4)) \
             RETURNING id",
            params![cause, now.as_millisecond(), id, pid],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    end_attempt(tx, failed, outcome, now);
    Ok(())
}

pub(crate) fn claim_job_tx(
    tx: &Tx<'_>,
    now: Timestamp,
    pid: i64,
    id: &str,
) -> Result<ClaimedJob, AdvisorError> {
    tx.conn()
        .query_row(
            "UPDATE advise_jobs SET state = 'running', started_at = ?1, worker_pid = ?2 \
             WHERE job_key = ?3 AND state = 'queued' \
             RETURNING *",
            params![now.as_millisecond(), pid, id],
            |row| {
                let model: String = row.get("model")?;
                let cli_model_id: String = row.get("cli_model_id")?;
                let effort: String = row.get("effort")?;
                let wrapper: String = row.get("wrapper")?;
                let provider: String = row.get("provider")?;
                Ok(ClaimedJob {
                    row_id: row.get("id")?,
                    run_id: row.get("run_id")?,
                    requester: row.get("requester")?,
                    assignment: Assignment {
                        kind: "advise".to_string(),
                        difficulty: String::new(),
                        cell: String::new(),
                        model,
                        cli_model_id,
                        effort,
                        wrapper,
                        provider,
                        reason: String::new(),
                        warning: String::new(),
                        fallback: false,
                        unavailable: false,
                        why: Default::default(),
                    },
                    question: row.get("question")?,
                    rationale: row.get("rationale")?,
                    evidence: row.get("evidence")?,
                    note: note_of(row)?,
                })
            },
        )
        .map_err(|e| AdvisorError::Execution(format!("claim queued advisor job: {e}")))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_job_tx(
    tx: &Tx<'_>,
    now: Timestamp,
    id: &str,
    claimed: &ClaimedJob,
    origin: &str,
    answer: &str,
) -> Result<(), AdvisorError> {
    let n = tx
        .conn()
        .execute(
            "UPDATE advise_jobs SET state = 'done', answer = ?1, finished_at = ?2 \
             WHERE job_key = ?3 AND state = 'running'",
            params![answer, now.as_millisecond(), id],
        )
        .map_err(StoreError::from)?;
    if n != 1 {
        return Err(AdvisorError::Execution(
            "advisor job is no longer running".to_string(),
        ));
    }
    if let Some(attempt) = attempt_that_ran(tx, claimed.row_id) {
        record::end(tx, attempt, Outcome::Done, now);
    }
    if let (Some(run_id), Some(requester)) = (claimed.run_id, claimed.requester) {
        post_advice_tx(
            tx,
            now,
            run_id,
            requester,
            claimed.row_id,
            &Participant {
                cli_model_id: String::new(),
                model: claimed.assignment.model.clone(),
                origin: origin.to_string(),
            },
            &claimed.note,
            answer,
            id,
        )?;
    }
    Ok(())
}

pub(crate) struct RawLookup {
    pub(crate) result: AdvisorResult,
    pub(crate) since_ms: i64,
    pub(crate) worker_pid: Option<i64>,
}

pub(crate) fn lookup_raw_tx(tx: &Tx<'_>, id: &str) -> Result<RawLookup, AdvisorError> {
    tx.conn()
        .query_row(
            "SELECT *, COALESCE(started_at, created_at) AS since_ms FROM advise_jobs WHERE job_key = ?1",
            params![id],
            |row| {
                Ok(RawLookup {
                    result: AdvisorResult {
                        job_id: id.to_string(),
                        model: row.get("model")?,
                        state: row.get("state")?,
                        answer: row.get::<_, Option<_>>("answer")?.unwrap_or_default(),
                        error: row.get::<_, Option<_>>("error")?.unwrap_or_default(),
                        note: note_of(row)?,
                    },
                    since_ms: row.get("since_ms")?,
                    worker_pid: row.get("worker_pid")?,
                })
            },
        )
        .map_err(|e| AdvisorError::Execution(format!("look up advisor job: {e}")))
}

/// Past this age no answer is coming any more.
fn past_deadline(since_ms: i64, now: Timestamp) -> bool {
    let deadline_ms = (JOB_TIMEOUT + Duration::from_secs(60)).as_millis() as i64;
    now.as_millisecond() - since_ms > deadline_ms
}

/// Whether somebody is at `target`: a process by its ID, a group by minus its ID.
#[cfg(unix)]
fn process_exists(target: libc::pid_t) -> std::io::Result<bool> {
    // SAFETY: signal 0 sends nothing, it only asks whether there is a receiver.
    if unsafe { libc::kill(target, 0) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EPERM) => Ok(true),
        Some(libc::ESRCH) => Ok(false),
        _ => Err(err),
    }
}

/// Checks if a non-terminal job is abandoned past `JOB_TIMEOUT + 1 minute`.
/// Returns `Ok(true)` if it should be marked failed, `Ok(false)` if still alive or within deadline.
pub(crate) fn should_reap_abandoned(raw: &RawLookup, now: Timestamp) -> Result<bool, AdvisorError> {
    if raw.result.is_terminal() || !past_deadline(raw.since_ms, now) {
        return Ok(false);
    }
    #[cfg(unix)]
    if let Some(pid) = raw.worker_pid
        && pid > 0
    {
        let alive = process_exists(-(pid as libc::pid_t))
            .map_err(|e| AdvisorError::Execution(format!("check advisor process group: {e}")))?;
        return Ok(!alive);
    }
    Ok(true)
}

/// Whether a running job can still be answered, for those who only look and
/// change nothing: within the deadline of `should_reap_abandoned`, and its worker
/// process is there. The worker does not lead its process group, so only the
/// process itself can tell.
pub(crate) fn still_working(since_ms: i64, worker_pid: Option<i64>, now: Timestamp) -> bool {
    if past_deadline(since_ms, now) {
        return false;
    }
    #[cfg(unix)]
    if let Some(pid) = worker_pid
        && pid > 0
    {
        return process_exists(pid as libc::pid_t).unwrap_or(true);
    }
    #[cfg(not(unix))]
    let _ = worker_pid;
    true
}

#[derive(Clone)]
pub struct Jobs {
    pub store: Store,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
}

impl Jobs {
    pub fn new(store: Store, now: Arc<dyn Fn() -> Timestamp + Send + Sync>) -> Self {
        Self { store, now }
    }

    pub fn launch(
        &self,
        id: &str,
        start: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), AdvisorError> {
        if let Err(err) = start(id) {
            let failure = format!("start advisor worker: {err}");
            let now = (self.now)();
            if let Err(db_err) = self
                .store
                .write_tx(|tx| fail_job_tx(tx, now, id, "queued", Outcome::Failed, &failure))
            {
                return Err(AdvisorError::Execution(format!("{failure}; {db_err}")));
            }
            return Err(AdvisorError::Execution(failure));
        }
        Ok(())
    }

    /// The worker ended without saying so itself. `outcome` is how.
    pub fn worker_exited(
        &self,
        id: &str,
        pid: i32,
        outcome: Outcome,
        cause: &str,
    ) -> Result<(), AdvisorError> {
        let now = (self.now)();
        self.store
            .write_tx(|tx| worker_exited_tx(tx, now, id, pid, outcome, cause))
    }

    /// Notes for Stats that the advisor's process runs.
    pub fn note_started(&self, id: &str) {
        let now = (self.now)();
        record::briefly(&self.store, |tx| {
            if let Some(attempt) = row_of(tx, id).and_then(|job| record::of_advice(tx, job)) {
                record::start(tx, attempt, now);
            }
        });
    }

    /// Saves for Stats what the advisor used, however it ended.
    pub fn save_tokens(&self, id: &str, tokens: &Tokens) {
        if tokens.coverage() == Coverage::Unknown {
            return;
        }
        let now = (self.now)();
        let _ = self.store.write_tx(|tx| {
            if let Some(attempt) = row_of(tx, id).and_then(|job| attempt_that_ran(tx, job)) {
                record::save_tokens(tx, attempt, tokens, now);
            }
            Ok::<_, StoreError>(())
        });
    }

    pub async fn run(
        &self,
        id: &str,
        exec: impl FnOnce(Assignment, String) -> BoxFuture<'static, Result<String, String>> + Send,
    ) -> Result<(), AdvisorError> {
        let now = (self.now)();
        let pid = std::process::id() as i64;
        let claimed = self.store.write_tx(|tx| claim_job_tx(tx, now, pid, id))?;

        let prompt =
            evidence::build_prompt(&claimed.question, &claimed.rationale, &claimed.evidence);
        let exec_res =
            match tokio::time::timeout(JOB_TIMEOUT, exec(claimed.assignment.clone(), prompt)).await
            {
                Ok(res) => res.map_err(|e| (Outcome::Failed, AdvisorError::Execution(e))),
                Err(_) => Err((
                    Outcome::TimedOut,
                    AdvisorError::Execution("advisor job deadline exceeded".to_string()),
                )),
            };

        let result = match exec_res {
            Ok(answer) => {
                let finish_now = (self.now)();
                let origin = provider_origin(&claimed.assignment.provider).unwrap_or("");
                self.store
                    .write_tx(|tx| complete_job_tx(tx, finish_now, id, &claimed, origin, &answer))
                    .map_err(|e| (Outcome::Failed, e))
            }
            Err(e) => Err(e),
        };

        if let Err((outcome, err)) = result {
            let err_str = err.to_string();
            let finish_now = (self.now)();
            let fail_res = self
                .store
                .write_tx(|tx| fail_job_tx(tx, finish_now, id, "running", outcome, &err_str));
            return match fail_res {
                Ok(()) => Err(AdvisorError::Execution(format!(
                    "complete advisor job: {err_str}"
                ))),
                Err(db_err) => Err(AdvisorError::Execution(format!(
                    "complete advisor job: {err_str}; {db_err}"
                ))),
            };
        }
        Ok(())
    }

    pub fn lookup(&self, id: &str) -> Result<AdvisorResult, AdvisorError> {
        let raw = self.store.view(|tx| lookup_raw_tx(tx, id))?;
        let now = (self.now)();
        if should_reap_abandoned(&raw, now)? {
            self.store.write_tx(|tx| {
                fail_job_tx(
                    tx,
                    now,
                    id,
                    &raw.result.state,
                    Outcome::Interrupted,
                    "advisor worker did not finish before its deadline",
                )
            })?;
            return self.store.view(|tx| Ok(lookup_raw_tx(tx, id)?.result));
        }
        Ok(raw.result)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::advisor::JobAudit;
    use crate::advisor::audit::for_run_tx;
    use crate::advisor::request::test_support::fake_provider_origin;
    use crate::hub::test_support::TestDb;

    #[derive(Clone)]
    pub(crate) struct TestJobs {
        pub(crate) db: Arc<TestDb>,
        pub(crate) now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    }

    impl TestJobs {
        pub(crate) fn launch(
            &self,
            id: &str,
            start: impl FnOnce(&str) -> Result<(), String>,
        ) -> Result<(), AdvisorError> {
            if let Err(err) = start(id) {
                let failure = format!("start advisor worker: {err}");
                let now = (self.now)();
                let _ = self
                    .db
                    .write_tx(|tx| fail_job_tx(tx, now, id, "queued", Outcome::Failed, &failure));
                return Err(AdvisorError::Execution(failure));
            }
            Ok(())
        }

        pub(crate) fn worker_exited(
            &self,
            id: &str,
            pid: i32,
            outcome: Outcome,
            cause: &str,
        ) -> Result<(), AdvisorError> {
            let now = (self.now)();
            self.db
                .write_tx(|tx| worker_exited_tx(tx, now, id, pid, outcome, cause))
        }

        pub(crate) async fn run_with_timeout(
            &self,
            id: &str,
            timeout: Duration,
            exec: impl FnOnce(Assignment, String) -> BoxFuture<'static, Result<String, String>> + Send,
        ) -> Result<(), AdvisorError> {
            let now = (self.now)();
            let pid = std::process::id() as i64;
            let claimed = self.db.write_tx(|tx| claim_job_tx(tx, now, pid, id))?;

            let prompt =
                evidence::build_prompt(&claimed.question, &claimed.rationale, &claimed.evidence);
            let exec_res =
                match tokio::time::timeout(timeout, exec(claimed.assignment.clone(), prompt)).await
                {
                    Ok(res) => res.map_err(|e| (Outcome::Failed, AdvisorError::Execution(e))),
                    Err(_) => Err((
                        Outcome::TimedOut,
                        AdvisorError::Execution("advisor job deadline exceeded".to_string()),
                    )),
                };

            let result = match exec_res {
                Ok(answer) => {
                    let finish_now = (self.now)();
                    let origin = fake_provider_origin(&claimed.assignment.provider).unwrap_or("");
                    self.db
                        .write_tx(|tx| {
                            complete_job_tx(tx, finish_now, id, &claimed, origin, &answer)
                        })
                        .map_err(|e| (Outcome::Failed, e))
                }
                Err(e) => Err(e),
            };

            if let Err((outcome, err)) = result {
                let err_str = err.to_string();
                let finish_now = (self.now)();
                let _ = self
                    .db
                    .write_tx(|tx| fail_job_tx(tx, finish_now, id, "running", outcome, &err_str));
                return Err(AdvisorError::Execution(format!(
                    "complete advisor job: {err_str}"
                )));
            }
            Ok(())
        }

        pub(crate) fn lookup(&self, id: &str) -> Result<AdvisorResult, AdvisorError> {
            let raw = self.db.view(|tx| lookup_raw_tx(tx, id))?;
            let now = (self.now)();
            if should_reap_abandoned(&raw, now)? {
                self.db.write_tx(|tx| {
                    fail_job_tx(
                        tx,
                        now,
                        id,
                        &raw.result.state,
                        Outcome::Interrupted,
                        "advisor worker did not finish before its deadline",
                    )
                })?;
                return self.db.view(|tx| Ok(lookup_raw_tx(tx, id)?.result));
            }
            Ok(raw.result)
        }

        pub(crate) fn for_run(&self, run_id: i64) -> Result<Vec<JobAudit>, AdvisorError> {
            self.db.view(|tx| for_run_tx(tx, run_id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestJobs;
    use super::*;
    use crate::config::Cell;
    use crate::hub::test_support::TestDb;
    use crate::hub::{ALL, Agent, Hub, HubError, Participant};
    use crate::pace::Step;
    use std::sync::Mutex;

    fn base_time() -> Timestamp {
        "2026-12-10T12:00:00Z".parse().unwrap()
    }

    fn make_jobs() -> (TestJobs, Arc<Mutex<Timestamp>>) {
        let db = TestDb::open_memory();
        let clock = Arc::new(Mutex::new(base_time()));
        let now_fn = {
            let c = Arc::clone(&clock);
            Arc::new(move || *c.lock().unwrap())
        };
        (TestJobs { db, now: now_fn }, clock)
    }

    fn job(agent: Option<Agent>) -> (Prepared, Assignment) {
        let p = Prepared {
            cell: Cell {
                source: Default::default(),
                stand_in: false,
                key: "advise/openai/medium".to_string(),
                entries: vec![],
            },
            step: Step {
                kind: "advise".to_string(),
                difficulty: "medium".to_string(),
                ..Step::default()
            },
            agent,
            question: "Which option?".to_string(),
            rationale: "Compare costs.".to_string(),
            evidence: "file contents".to_string(),
            log: Default::default(),
        };
        let a = Assignment {
            kind: "advise".to_string(),
            difficulty: "medium".to_string(),
            cell: "advise/openai/medium".to_string(),
            model: "opus".to_string(),
            cli_model_id: "opus".to_string(),
            effort: "high".to_string(),
            wrapper: "claude-agent".to_string(),
            provider: "claude".to_string(),
            reason: String::new(),
            warning: String::new(),
            fallback: false,
            unavailable: false,
            why: Default::default(),
        };
        (p, a)
    }

    fn queue_job(j: &TestJobs, agent: Option<Agent>) -> AdvisorResult {
        let now = (j.now)();
        let (p, a) = job(agent);
        j.db.write_tx(|tx| p.enqueue(tx, now, &a)).unwrap()
    }

    #[tokio::test]
    async fn advisor_answer_and_mailbox_commit_together() {
        for reject in [false, true] {
            let (j, _) = make_jobs();
            let h = Hub::new_test(Arc::clone(&j.db), Arc::clone(&j.now));
            let run = h
                .create_run(
                    &Participant::default(),
                    &[Participant {
                        cli_model_id: String::new(),
                        model: "astra".to_string(),
                        origin: "openai".to_string(),
                    }],
                )
                .unwrap();
            let a = h.resolve(&run.step_tokens[0]).unwrap();
            let job = queue_job(&j, Some(a.clone()));

            if reject {
                // Fail on the second chunk, after both the done update and first INSERT ran.
                j.db.write_tx::<_, _, StoreError>(|tx| {
                    tx.conn().execute_batch(
                        "CREATE TRIGGER reject_advice BEFORE INSERT ON messages \
                         WHEN EXISTS(SELECT 1 FROM messages) \
                         BEGIN SELECT RAISE(ABORT, 'mailbox unavailable'); END;",
                    )?;
                    Ok(())
                })
                .unwrap();
            }

            let answer = format!("{}€ useful conclusion", "x".repeat(4095));
            let j_lookup = j.clone();
            let job_id = job.job_id.clone();
            let answer_clone = answer.clone();

            let run_res = j
                .run_with_timeout(&job.job_id, JOB_TIMEOUT, move |pick, prompt| {
                    Box::pin(async move {
                        let r = j_lookup.lookup(&job_id).unwrap();
                        assert_eq!(r.state, "running");
                        assert_eq!(pick.cli_model_id, "opus");
                        assert_eq!(pick.effort, "high");
                        assert!(prompt.contains("second opinion"));
                        assert!(prompt.contains("see only"));
                        assert!(prompt.contains("file contents"));
                        Ok(answer_clone)
                    })
                })
                .await;

            assert_eq!(run_res.is_err(), reject, "reject={reject}, res={run_res:?}");

            let res = j.lookup(&job.job_id).unwrap();
            let mail = h.inbox(&run.step_tokens[0], 0, 0).unwrap();

            if reject {
                assert_eq!(res.state, "failed");
                assert!(res.answer.is_empty());
                assert!(res.error.contains("mailbox unavailable"));
                assert!(mail.is_empty());
            } else {
                assert_eq!(res.state, "done");
                assert_eq!(res.answer, answer);
                assert_eq!(mail.len(), 2);
                assert_eq!(format!("{}{}", mail[0].body, mail[1].body), answer);
                for m in &mail {
                    assert_eq!(m.topic, "advice");
                    assert_eq!(m.to_agent, Some(a.id()));
                    assert_ne!(m.from_agent, a.id());
                    assert!(m.from_step.starts_with("advisor-"));
                }
                // Audit omits job_id (redacts job_key)
                let audits = j.for_run(run.run_id).unwrap();
                assert_eq!(audits.len(), 1);
                assert!(audits[0].result.job_id.is_empty());
                assert_eq!(audits[0].requester, "1");
                assert_eq!(audits[0].result.answer, answer);
            }

            // Re-running a terminal job must fail without executing closure
            let second_run = j
                .run_with_timeout(&job.job_id, JOB_TIMEOUT, |_, _| {
                    panic!("reran claimed job");
                })
                .await;
            assert!(second_run.is_err());
        }
    }

    #[tokio::test]
    async fn an_answer_is_saved_as_a_whole_or_not_at_all() {
        let store = Store::open_memory().unwrap();
        let now: Arc<dyn Fn() -> Timestamp + Send + Sync> = Arc::new(base_time);
        let hub = Hub::new(store.clone(), Arc::clone(&now));
        let asker = Participant {
            model: "astra".to_string(),
            origin: "openai".to_string(),
            ..Participant::default()
        };
        let run = hub.create_run(&Participant::default(), &[asker]).unwrap();
        let agent = hub.resolve(&run.step_tokens[0]).unwrap();
        let (p, a) = job(Some(agent));
        let queued = store
            .write_tx(|tx| {
                let queued = p.enqueue(tx, base_time(), &a)?;
                tx.conn()
                    .execute_batch(
                        "CREATE TRIGGER broken BEFORE UPDATE OF outcome ON attempts \
                         BEGIN SELECT RAISE(ROLLBACK, 'disk full'); END",
                    )
                    .map_err(StoreError::from)?;
                Ok::<_, AdvisorError>(queued)
            })
            .unwrap();
        let count = |table: &str| {
            let sql = format!("SELECT COUNT(*) FROM {table}");
            let count = store.view::<_, i64, StoreError>(|tx| {
                Ok(tx.conn().query_row(&sql, [], |r| r.get(0))?)
            });
            count.unwrap()
        };
        let agents = count("agents");
        let ran = Jobs::new(store.clone(), now)
            .run(&queued.job_id, |_, _| {
                Box::pin(async { Ok("an answer".to_string()) })
            })
            .await;
        assert!(ran.is_err());
        // Its state, its answer, its place in the run and the message go together.
        let raw = (store.view(|tx| lookup_raw_tx(tx, &queued.job_id))).unwrap();
        assert_eq!(raw.result.state, "running");
        assert!(raw.result.answer.is_empty());
        assert_eq!((count("agents"), count("messages")), (agents, 0));
    }

    #[test]
    fn advisor_spawn_failure_and_abandoned_jobs() {
        for state in ["spawn error", "queued", "running"] {
            let (j, clock) = make_jobs();
            let job = queue_job(&j, None);
            match state {
                "spawn error" => {
                    let err = j
                        .launch(&job.job_id, |_| Err("cannot start".to_string()))
                        .expect_err("spawn error must be returned");
                    assert!(err.to_string().contains("cannot start"));
                }
                "running" => {
                    let now_ms = (j.now)().as_millisecond();
                    j.db.write_tx::<_, _, StoreError>(|tx| {
                        tx.conn().execute(
                            "UPDATE advise_jobs SET state = 'running', started_at = ?1 WHERE job_key = ?2",
                            params![now_ms, job.job_id],
                        )?;
                        Ok(())
                    })
                    .unwrap();
                }
                _ => {}
            }
            // Advance 12 minutes
            *clock.lock().unwrap() =
                Timestamp::from_millisecond(base_time().as_millisecond() + 12 * 60 * 1000).unwrap();
            let r = j.lookup(&job.job_id).unwrap();
            assert_eq!(r.state, "failed", "state={state}");
            assert!(!r.error.is_empty(), "state={state}");
        }
    }

    #[tokio::test]
    async fn advisor_timeout_marks_failed() {
        let (j, _) = make_jobs();
        let job = queue_job(&j, None);
        let err = j
            .run_with_timeout(&job.job_id, Duration::from_millis(50), |_, _| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Ok("too late".to_string())
                })
            })
            .await
            .expect_err("timeout should fail");
        assert!(err.to_string().contains("deadline exceeded"));
        let r = j.lookup(&job.job_id).unwrap();
        assert_eq!(r.state, "failed");
        assert!(r.error.contains("deadline exceeded"));
    }

    #[test]
    fn worker_exited_reconciles_queued_and_matching_pid() {
        let (j, _) = make_jobs();
        let job = queue_job(&j, None);
        j.worker_exited(&job.job_id, 12345, Outcome::Interrupted, "signal killed")
            .unwrap();
        let r = j.lookup(&job.job_id).unwrap();
        assert_eq!(r.state, "failed");
        assert_eq!(r.error, "signal killed");
    }

    #[tokio::test]
    async fn each_end_of_an_advisor_is_the_outcome_of_its_row() {
        use crate::hub::test_support::attempts;
        for (how, outcome, started) in [
            ("finished", "done", true),
            ("failed", "failed", false),
            ("timed out", "timed_out", false),
            ("not started", "failed", false),
            ("stopped", "stopped", false),
            ("lost", "interrupted", false),
        ] {
            let (j, clock) = make_jobs();
            let id = queue_job(&j, None).job_id;
            let row = || j.db.view(attempts).unwrap().remove(0);
            let open = row();
            assert_eq!(
                (open.source.as_str(), open.kind.as_str()),
                ("advice", "advise")
            );
            assert_eq!((open.started, open.outcome.as_str()), (None, ""));
            let answer = |after: u64, answer: Result<&str, &str>| {
                let answer = answer.map(String::from).map_err(String::from);
                j.run_with_timeout(&id, Duration::from_millis(50), move |_, _| {
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(after)).await;
                        answer
                    })
                })
            };
            match how {
                "finished" => answer(0, Ok("yes")).await.unwrap(),
                "failed" => drop(answer(0, Err("no")).await.unwrap_err()),
                "timed out" => drop(answer(5000, Ok("late")).await.unwrap_err()),
                "not started" => drop(j.launch(&id, |_| Err("x".into())).unwrap_err()),
                "stopped" => (j.worker_exited(&id, 1, Outcome::Stopped, "signal")).unwrap(),
                _ => {
                    let later = base_time() + jiff::SignedDuration::from_mins(12);
                    *clock.lock().unwrap() = later;
                    assert_eq!(j.lookup(&id).unwrap().state, "failed");
                }
            }
            let ended = row();
            assert_eq!(ended.outcome, outcome, "{how}");
            assert_eq!(ended.started.is_some(), started, "{how}");
            assert!(ended.ended.is_some());
            // What comes later changes nothing.
            j.worker_exited(&id, 1, Outcome::TimedOut, "late").unwrap();
            assert_eq!(row(), ended);
        }
    }

    #[tokio::test]
    async fn an_advisor_that_failed_keeps_its_start_and_what_it_used() {
        use crate::hub::test_support::attempts;
        use crate::runner::tokens::Counts;
        for busy_at_start in [false, true] {
            let clock = Arc::new(Mutex::new(base_time()));
            let turned = Arc::clone(&clock);
            let now = Arc::new(move || *turned.lock().unwrap());
            let jobs = Jobs::new(Store::open_memory().unwrap(), now);
            let (p, a) = job(None);
            let id = jobs
                .store
                .write_tx(|tx| p.enqueue(tx, base_time(), &a))
                .unwrap()
                .job_id;
            let (watch, key) = (jobs.clone(), id.clone());
            jobs.run(&id, move |_, _| {
                Box::pin(async move {
                    if !busy_at_start {
                        watch.note_started(&key);
                    }
                    *clock.lock().unwrap() = base_time() + jiff::SignedDuration::from_secs(9);
                    let used = Counts {
                        input: 3,
                        ..Counts::default()
                    };
                    let used = Tokens::complete([("opus".to_string(), used)].into());
                    watch.save_tokens(&key, &used);
                    Err("over quota".to_string())
                })
            })
            .await
            .unwrap_err();
            let row = jobs.store.view(attempts).unwrap().remove(0);
            let zero = base_time().as_millisecond();
            assert_eq!((row.started, row.ended), (Some(zero), Some(zero + 9000)));
            assert_eq!(
                (row.outcome.as_str(), row.tokens.as_str()),
                ("failed", "complete")
            );
        }
    }

    #[tokio::test]
    async fn long_answer_fits_mailbox_and_retains_full_text() {
        let (j, _) = make_jobs();
        let h = Hub::new_test(Arc::clone(&j.db), Arc::clone(&j.now));
        let run = h
            .create_run(
                &Participant::default(),
                &[Participant {
                    cli_model_id: String::new(),
                    model: "astra".to_string(),
                    origin: "openai".to_string(),
                }],
            )
            .unwrap();
        let a = h.resolve(&run.step_tokens[0]).unwrap();
        let job = queue_job(&j, Some(a));
        let full = "€".repeat(7000);
        let full_clone = full.clone();
        j.run_with_timeout(&job.job_id, JOB_TIMEOUT, move |_, _| {
            Box::pin(async move { Ok(full_clone) })
        })
        .await
        .unwrap();

        let res = j.lookup(&job.job_id).unwrap();
        assert_eq!(res.answer, full);
        let mail = h.inbox(&run.step_tokens[0], 0, 0).unwrap();
        assert_eq!(mail.len(), 4);
        assert!(mail[3].body.contains(&job.job_id));
        for m in &mail {
            assert!(m.body.len() <= 4096);
        }
    }

    #[tokio::test]
    async fn advisor_reservation_at_run_limit() {
        let (j, _) = make_jobs();
        let h = Hub::new_test(Arc::clone(&j.db), Arc::clone(&j.now));
        let run = h
            .create_run(&Participant::default(), &vec![Participant::default(); 8])
            .unwrap();
        let a = h.resolve(&run.step_tokens[0]).unwrap();
        let job = queue_job(&j, Some(a.clone()));

        for i in 0..149 {
            h.post(&run.step_tokens[i % 8], ALL, "", "post", None)
                .unwrap();
        }
        assert!(matches!(
            h.post(&run.step_tokens[7], ALL, "", "post", None),
            Err(HubError::RunLimit)
        ));
        assert!(matches!(h.can_advise(Some(&a)), Err(HubError::RunLimit)));

        let answer = "opinion ".repeat(1000);
        let answer_clone = answer.clone();
        j.run_with_timeout(&job.job_id, JOB_TIMEOUT, move |_, _| {
            Box::pin(async move { Ok(answer_clone) })
        })
        .await
        .unwrap();

        let got = j.lookup(&job.job_id).unwrap();
        assert_eq!(got.state, "done");
        assert_eq!(got.answer, answer);

        let mail = h.inbox(&run.step_tokens[0], 0, 0).unwrap();
        assert!(mail.last().unwrap().body.contains(&job.job_id));
    }

    #[tokio::test]
    async fn a_note_is_kept_and_leads_the_mailbox_message() {
        const NOTE: &str = "Same-company second opinion (Anthropic).";
        for (note, answer) in [("", "short".to_string()), (NOTE, "€".repeat(7000))] {
            let (j, _) = make_jobs();
            let h = Hub::new_test(Arc::clone(&j.db), Arc::clone(&j.now));
            let run = h
                .create_run(&Participant::default(), &[Participant::default()])
                .unwrap();
            let agent = h.resolve(&run.step_tokens[0]).unwrap();
            let (p, a) = job(Some(agent));
            let now = (j.now)();
            let receipt =
                j.db.write_tx(|tx| insert_job_with_note(tx, now, &p, &a, note))
                    .unwrap();
            assert_eq!(receipt.note, note);

            let full = answer.clone();
            j.run_with_timeout(&receipt.job_id, JOB_TIMEOUT, move |_, _| {
                Box::pin(async move { Ok(full) })
            })
            .await
            .unwrap();

            let got = j.lookup(&receipt.job_id).unwrap();
            assert_eq!(
                (got.note.as_str(), &got.answer),
                (note, &answer),
                "the answer stays as given"
            );
            assert_eq!(j.for_run(run.run_id).unwrap()[0].result.note, note);
            let json = serde_json::to_value(&got).unwrap();
            assert_eq!(json.get("note").is_some(), !note.is_empty());

            let mail = h.inbox(&run.step_tokens[0], 0, 0).unwrap();
            if note.is_empty() {
                assert_eq!(mail.len(), 1);
                assert_eq!(mail[0].body, answer);
            } else {
                assert!(mail[0].body.starts_with(&format!("{NOTE}\n\n€")));
                assert!(mail.last().unwrap().body.contains(&receipt.job_id));
                assert!(mail.iter().all(|m| m.body.len() <= 4096));
            }
        }
    }

    #[tokio::test]
    async fn a_database_without_the_note_column_still_serves_jobs() {
        let (j, _) = make_jobs();
        j.db.write_tx::<_, _, StoreError>(|tx| {
            tx.conn().execute_batch(
                "ALTER TABLE advise_jobs DROP COLUMN note; \
                 INSERT INTO advise_jobs(job_key, model, state, question, evidence, created_at) \
                 VALUES ('old', 'opus', 'queued', 'q', 'e', 0);",
            )?;
            Ok(())
        })
        .unwrap();
        j.run_with_timeout("old", JOB_TIMEOUT, |_, _| {
            Box::pin(async { Ok("fine".to_string()) })
        })
        .await
        .unwrap();
        let got = j.lookup("old").unwrap();
        assert_eq!((got.answer.as_str(), got.note.as_str()), ("fine", ""));
    }
}
