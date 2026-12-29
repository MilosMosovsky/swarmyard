//! A single answer from a one-step swarm.

use super::{PlanStepSpec, StartRequest, Started, Starter, SwarmDeps, SwarmError, SwarmState};
use super::{hold, start_grouped, store};
use crate::config::ModelChoice;
use crate::live::AgentGroup;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct AgentRequest {
    pub project: PathBuf,
    pub name: String,
    /// The job it belongs to, together with other agents.
    pub group: Option<AgentGroup>,
    pub prompt: String,
    pub kind: String,
    pub difficulty: String,
    pub choice: ModelChoice,
    pub effort: String,
    pub edits: bool,
    pub ignore_uncommitted: bool,
    pub include_untracked: bool,
}

pub fn start_agent(
    deps: &SwarmDeps,
    agent: AgentRequest,
    by: Starter,
) -> Result<Started, SwarmError> {
    let step = PlanStepSpec {
        prompt: agent.prompt,
        edits: agent.edits,
        ..PlanStepSpec::agent(agent.kind, agent.difficulty, agent.choice, agent.effort)
    };
    let request = StartRequest {
        workspace: agent.project,
        goal: agent.name.clone(),
        name: agent.name,
        steps: vec![step],
        one_shot: true,
        max_workers: Some(hold::MAX_ATTEMPTS as usize),
        ignore_uncommitted: agent.ignore_uncommitted,
        include_untracked: agent.include_untracked,
        ..StartRequest::default()
    };
    start_grouped(deps, request, by, agent.group.as_ref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentResult {
    pub id: i64,
    pub state: SwarmState,
    pub why: String,
    pub model: String,
    pub provider: String,
    pub effort: Option<String>,
    pub branch: String,
    pub result_path: String,
    pub answer: String,
}

/// When the session that started the agent reads the final answer, it needs no note
/// about the end any more. `reader` says which session asks from a project.
pub fn agent_result(
    deps: &SwarmDeps,
    id: i64,
    reader: impl Fn(&Path) -> Starter,
) -> Result<AgentResult, SwarmError> {
    let (swarm, task, effort) = deps.store.write_tx(|tx| {
        let swarm = store::swarm(tx, id)?.ok_or(SwarmError::NotFound(id))?;
        if !hold::plan_of(&swarm)?.request.one_shot {
            return Err(SwarmError::Invalid(format!(
                "swarm {id} is not a one-shot agent"
            )));
        }
        // The engine may not have made its task yet.
        let task = store::tasks(tx, id)?.pop().unwrap_or_default();
        let effort = match task.agent_id {
            Some(agent) => crate::live::effort_of(tx, agent)?,
            None => None,
        };
        Ok((swarm, task, effort))
    })?;
    let answer = if swarm.state.has_ended() {
        let by = reader(Path::new(&swarm.project));
        let now = (deps.now)();
        deps.store
            .write_tx(|tx| store::take_note(tx, id, &by.cli, &by.session, now))?;
        hold::in_project(&deps.state_dir, &swarm, &task.output)
    } else {
        String::new()
    };
    Ok(AgentResult {
        id,
        state: swarm.state,
        why: swarm.why,
        model: task.model,
        provider: task.provider,
        effort,
        branch: swarm.branch,
        result_path: swarm.result_path,
        answer,
    })
}
