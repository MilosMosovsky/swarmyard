//! Run-level advisor audit queries (redacting private `job_key` capability).

use crate::advisor::{AdvisorError, AdvisorResult, Jobs};
use crate::store::{StoreError, Tx};
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobAudit {
    #[serde(flatten)]
    pub result: AdvisorResult,
    #[serde(rename = "record_id")]
    pub id: i64,
    pub requester: String,
    pub question: String,
    pub rationale: String,
    pub evidence: String,
}

pub(crate) fn for_run_tx(tx: &Tx<'_>, run_id: i64) -> Result<Vec<JobAudit>, AdvisorError> {
    let mut stmt = tx
        .conn()
        .prepare(
            "SELECT j.id, COALESCE(a.step, ''), j.model, j.state, j.question, \
                    COALESCE(j.rationale, ''), j.evidence, COALESCE(j.answer, ''), COALESCE(j.error, '') \
             FROM advise_jobs j LEFT JOIN agents a ON a.id = j.requester \
             WHERE j.run_id = ?1 ORDER BY j.id",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map(params![run_id], |row| {
            Ok(JobAudit {
                id: row.get(0)?,
                requester: row.get(1)?,
                result: AdvisorResult {
                    job_id: String::new(),
                    model: row.get(2)?,
                    state: row.get(3)?,
                    answer: row.get(7)?,
                    error: row.get(8)?,
                },
                question: row.get(4)?,
                rationale: row.get(5)?,
                evidence: row.get(6)?,
            })
        })
        .map_err(StoreError::from)?;
    let mut jobs = Vec::new();
    for row in rows {
        jobs.push(row.map_err(StoreError::from)?);
    }
    Ok(jobs)
}

impl Jobs {
    pub fn for_run(&self, run_id: i64) -> Result<Vec<JobAudit>, AdvisorError> {
        self.store.view(|tx| for_run_tx(tx, run_id)).map_err(|e| {
            AdvisorError::Execution(format!("read advisor jobs for run {run_id}: {e}"))
        })
    }
}
