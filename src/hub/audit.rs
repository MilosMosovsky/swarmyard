//! Local audit queries for `swarmyard runs` and `swarmyard show`.

use crate::hub::messages::{MESSAGE_SELECT, scan_message_row, unread_counts};
use crate::hub::{HubError, Message};
use crate::store::{StoreError, Tx};
use rusqlite::params;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    #[serde(rename = "run_id")]
    pub id: i64,
    #[serde(rename = "created_at_ms")]
    pub created: i64,
    #[serde(rename = "closed_at_ms")]
    pub closed: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub step: String,
    pub model: String,
    pub role: String,
    pub unread: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAudit {
    #[serde(flatten)]
    pub summary: RunSummary,
    pub agents: Vec<AgentSummary>,
    pub messages: Vec<Message>,
}

pub(crate) fn runs_tx(tx: &Tx<'_>) -> Result<Vec<RunSummary>, HubError> {
    let mut stmt = tx
        .conn()
        .prepare("SELECT id, created_at, closed_at FROM runs ORDER BY id DESC")
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(RunSummary {
                id: row.get(0)?,
                created: row.get(1)?,
                closed: row.get(2)?,
            })
        })
        .map_err(StoreError::from)?;
    let mut runs = Vec::new();
    for row in rows {
        runs.push(row.map_err(StoreError::from)?);
    }
    Ok(runs)
}

pub(crate) fn show_tx(tx: &Tx<'_>, id: i64) -> Result<RunAudit, HubError> {
    let summary = tx
        .conn()
        .query_row(
            "SELECT id, created_at, closed_at FROM runs WHERE id = ?1",
            params![id],
            |row| {
                Ok(RunSummary {
                    id: row.get(0)?,
                    created: row.get(1)?,
                    closed: row.get(2)?,
                })
            },
        )
        .map_err(|e| HubError::InvalidArg(format!("read run {id}: {e}")))?;

    let unread = unread_counts(tx, id)?;

    let mut agents_stmt = tx
        .conn()
        .prepare("SELECT step, model, role FROM agents WHERE run_id = ?1 ORDER BY id")
        .map_err(StoreError::from)?;
    let agent_rows = agents_stmt
        .query_map(params![id], |row| {
            let step: String = row.get(0)?;
            let model: String = row.get(1)?;
            let role: String = row.get(2)?;
            Ok((step, model, role))
        })
        .map_err(StoreError::from)?;
    let mut agents = Vec::new();
    for row in agent_rows {
        let (step, model, role) = row.map_err(StoreError::from)?;
        let u = *unread.get(&step).unwrap_or(&0);
        agents.push(AgentSummary {
            step,
            model,
            role,
            unread: u,
        });
    }

    let msg_sql = format!("{MESSAGE_SELECT} WHERE m.run_id = ?1 AND m.expired = 0 ORDER BY m.id");
    let mut msg_stmt = tx.conn().prepare(&msg_sql).map_err(StoreError::from)?;
    let msg_rows = msg_stmt
        .query_map(params![id], scan_message_row)
        .map_err(StoreError::from)?;
    let mut messages = Vec::new();
    for row in msg_rows {
        messages.push(row.map_err(StoreError::from)?);
    }

    Ok(RunAudit {
        summary,
        agents,
        messages,
    })
}
