//! MCP `advise` and `advice` tool implementations.

use crate::advisor::{AdvisorResult, Jobs, Request, prepare};
use crate::hub::Hub;
use crate::server::hub::{poll, validate_wait};
use crate::server::plan::assign;
use crate::server::{Deps, ServerError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::future::Future;

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct AdviseInput {
    #[serde(flatten)]
    pub request: Request,
    #[serde(default)]
    pub wait_seconds: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct AdviceInput {
    pub job_id: String,
    #[serde(default)]
    pub wait_seconds: f64,
}

pub(crate) async fn handle_advise<C: Future<Output = ()>>(
    deps: &Deps,
    hub: &Hub,
    input: AdviseInput,
    cancelled: C,
) -> Result<AdvisorResult, ServerError> {
    validate_wait(input.wait_seconds)?;
    let cfg = (deps.config)()?;
    let prepared = prepare(
        hub,
        &cfg,
        input.request,
        deps.codex_advisor_available.as_ref(),
    )
    .await?;
    let Some(start_advisor) = deps.start_advisor.as_ref() else {
        return Err(ServerError::Message(
            "advisor worker launcher is unavailable".to_string(),
        ));
    };

    let mut receipt = AdvisorResult::default();
    let step = prepared.step.clone();
    let cell = prepared.cell.clone();
    assign(deps, &cfg, &[step], &[cell], |tx, in_p, out, _| {
        receipt = prepared.enqueue(tx, in_p.now, &out.assignments[0])?;
        Ok(())
    })
    .await
    .map_err(|e| ServerError::Message(format!("request advisor: {e}")))?;

    let jobs = Jobs::new(deps.store.clone(), deps.now.clone());
    jobs.launch(&receipt.job_id, |id| start_advisor(id))?;

    let job_id = receipt.job_id.clone();
    let result = poll(
        input.wait_seconds,
        || Ok(jobs.lookup(&job_id)?),
        AdvisorResult::is_terminal,
        cancelled,
    )
    .await?;
    if result.is_terminal() {
        Ok(result)
    } else {
        Ok(receipt)
    }
}

pub(crate) async fn handle_advice<C: Future<Output = ()>>(
    deps: &Deps,
    input: AdviceInput,
    cancelled: C,
) -> Result<AdvisorResult, ServerError> {
    let jobs = Jobs::new(deps.store.clone(), deps.now.clone());
    let job_id = input.job_id;
    poll(
        input.wait_seconds,
        || Ok(jobs.lookup(&job_id)?),
        AdvisorResult::is_terminal,
        cancelled,
    )
    .await
}
