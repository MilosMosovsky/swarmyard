//! The MCP tools for one agent: pick a model for it, run it once, read its answer.

use crate::advice::Advice;
use crate::config::{Cell, Config, ModelChoice};
use crate::live::{AgentGroup, checked_name};
use crate::pace::Assignment;
use crate::server::hub::validate_wait;
use crate::server::plan::{PlanStep, advice_for, assign, session_note};
use crate::server::swarm::{
    SWARM_RESULT_NOTICE, default_wait_seconds, starter, wait_for_change, wrap_result,
};
use crate::server::{Deps, ServerError, blocking};
use crate::session;
use crate::swarm::{
    self, AgentRequest, AgentResult, PlanStepSpec, SwarmDeps, SwarmError, SwarmState, name_of,
};
use crate::trigger::Host;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const AGENT_TOOL_NAMES: &[&str] = &["agent_pick", "agent_run", "agent_result"];

const ANSWER_LIMIT: usize = 32 * 1024;

/// Every session starts a tools server for itself, so this tells sessions apart.
static SERVER: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

/// The kind of a task whose caller only said how hard it is. Simple work goes to the
/// light models. Without that kind in the config, any answer is research.
fn usual_kind(cfg: &Config, difficulty: &str, edits: bool) -> &'static str {
    let kind = match (difficulty, edits) {
        ("low", false) => "triage",
        ("low", true) => "mechanical",
        (_, true) => "implementation",
        (_, false) => "research",
    };
    if cfg.kinds.contains_key(kind) {
        kind
    } else {
        "research"
    }
}

/// Which model an agent gets. Everything may be left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentChoiceInput {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "auto (default) or best chooses by task and remaining quota. cheapest picks a light model. To limit the choice, pass a provider (claude, codex, gemini, grok or opencode), a model name or a CLI ID. Grok and local models require setup by the user. OpenCode takes only light, read-only jobs. For agent_pick the user must name OpenCode or the local model. The user must also name any on_request model."
    )]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(description = "Only when model names one model: the effort for it.")]
    pub effort: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "Optional task kind from the config, as listed by plan. Without it the difficulty decides which models fit: low goes to a light model."
    )]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "How hard the task is: low for simple work such as classifying, extracting or summarizing, medium (default) or ultrahard. low is the default when model is cheapest."
    )]
    pub difficulty: String,
}

impl AgentChoiceInput {
    /// The one step such a call stands for, and the models that can do it.
    fn step(&self, cfg: &Config, edits: bool) -> Result<(PlanStepSpec, Cell), ServerError> {
        let choice = cfg.model_choice(&self.model);
        let difficulty = match self.difficulty.trim() {
            "" if choice == ModelChoice::Cheapest => "low",
            "" => "medium",
            given => given,
        };
        let kind = match self.kind.trim() {
            "" => usual_kind(cfg, difficulty, edits),
            given => given,
        };
        let unknown = (choice.named()).is_some_and(|model| cfg.model_called(model).is_none());
        let mut step = PlanStepSpec::agent(
            kind.to_string(),
            difficulty.to_string(),
            choice,
            self.effort.trim().to_string(),
        );
        step.edits = edits;
        match step.cell(cfg) {
            Ok(cell) => Ok((step, cell)),
            Err(e) if unknown => Err(ServerError::Message(format!(
                "{e}. `model` also takes auto, cheapest, or a provider (claude, codex, gemini, grok or opencode). The user must first add Grok or a local model to use it"
            ))),
            Err(e) => Err(e.into()),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentPickInput {
    #[serde(flatten)]
    pub choice: AgentChoiceInput,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "Absolute path of the project folder. Without it, model requests are checked against the most recent session of this CLI."
    )]
    pub project: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentPickResult {
    #[serde(flatten)]
    pub assignment: Assignment,
    pub chosen_by: String,
    pub reset_advice: Vec<Advice>,
    /// Settings in the config file that have no effect, for the user to know.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_note: String,
    /// This session runs an older version of the model, and its own subagents would
    /// too. For the user to know.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentRunInput {
    #[schemars(description = "Absolute path of the project folder.")]
    pub project: String,
    #[schemars(
        description = "What this agent does, in a few words, such as \"Find the slow query\". The user sees it while the agent works. No date, time or folder name."
    )]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "Give it when you start several agents for one job: what the job is, in a few words, the same for each of them, such as \"Checkout research\". The user then sees them as one entry, each under its own name. Leave it out for a single agent."
    )]
    pub group: String,
    #[schemars(
        description = "Self-contained instructions: the agent gets a copy of the project and this text, and nothing of your conversation."
    )]
    pub prompt: String,
    #[serde(flatten)]
    pub choice: AgentChoiceInput,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "true when the agent is to change files (default false). The changes in its copy of the project come back on a local branch."
    )]
    pub edits: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "Only with edits: start from the last commit even when tracked files are dirty."
    )]
    pub ignore_uncommitted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(
        description = "Only when the user asks for it, and not with edits: also give the agent files that are not in git yet."
    )]
    pub include_untracked: bool,
    #[serde(default = "default_wait_seconds")]
    #[schemars(description = "Seconds to wait for the answer (0 to 50, default 50).")]
    pub wait_seconds: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentResultInput {
    #[schemars(description = "The id that agent_run returned.")]
    pub id: i64,
    #[serde(default = "default_wait_seconds")]
    #[schemars(description = "Seconds to wait for the answer (0 to 50, default 50).")]
    pub wait_seconds: f64,
}

/// What `agent_run` and `agent_result` return, with or without the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentOut {
    pub id: i64,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_notice: Option<String>,
    /// What to do now.
    pub next: String,
}

impl AgentOut {
    fn of(result: AgentResult, warnings: Vec<String>) -> Self {
        let next = next(&result);
        let answer = (!result.answer.trim().is_empty())
            .then(|| wrap_result(&result.answer, &result.result_path, ANSWER_LIMIT));
        Self {
            id: result.id,
            state: name_of(result.state),
            model: result.model,
            provider: result.provider,
            effort: result.effort,
            data_notice: (answer.as_ref()).map(|_| SWARM_RESULT_NOTICE.to_string()),
            answer,
            why: result.why,
            branch: result.branch,
            result_path: result.result_path,
            warnings,
            next,
        }
    }
}

fn next(result: &AgentResult) -> String {
    let AgentResult { id, branch, .. } = result;
    let changes = match branch.as_str() {
        "" => String::new(),
        branch => format!(
            "; its changes are on the local branch {branch}, which you merge only when the user says so"
        ),
    };
    match result.state {
        SwarmState::Running => format!(
            "The agent is still at work: call agent_result with id {id} again, or end it with swarm_control, id {id} and action stop."
        ),
        SwarmState::Paused => format!(
            "The agent is paused: tell the user, and call swarm_control with id {id} and action resume when they want it to go on, or action stop to end it."
        ),
        SwarmState::Done => format!(
            "The agent has finished: check what its answer claims before you use it{changes}."
        ),
        SwarmState::Failed => format!(
            "The agent failed: read why, and call agent_run again only when that can change it{changes}."
        ),
        SwarmState::Stopped => format!(
            "The agent was stopped: start it again only when the user asks for it{changes}."
        ),
    }
}

fn project_folder(project: &str) -> Result<PathBuf, ServerError> {
    let folder = PathBuf::from(project);
    if !folder.is_absolute() || !folder.is_dir() {
        return Err(ServerError::Message(format!(
            "project must be the absolute path of an existing folder, not {project:?}"
        )));
    }
    Ok(folder)
}

pub(crate) async fn handle_agent_pick(
    deps: &Deps,
    caller: Option<Host>,
    input: AgentPickInput,
) -> Result<AgentPickResult, ServerError> {
    let cfg = (deps.config)()?;
    let project = match input.project.as_str() {
        "" => None,
        project => Some(project_folder(project)?),
    };
    let (step, cell) = input.choice.step(&cfg, false)?;
    let cell = cfg.for_access(cell, None)?;
    if cell.entries.iter().any(|e| cfg.local_model(&e.model)) {
        session::check_named(
            deps.state_dir.as_deref(),
            &cfg,
            caller,
            project.as_deref(),
            &[&input.choice.model],
        )
        .map_err(ServerError::Message)?;
    } else {
        ensure_allowed(
            deps.state_dir.as_deref(),
            &cfg,
            caller,
            project.as_deref(),
            &step,
        )?;
    }
    let mut picked = None;
    assign(
        deps,
        &cfg,
        &[step.pace_step()],
        &[cell],
        |_, in_p, out, chosen_by| {
            let advice = advice_for(&cfg, &in_p.readings, in_p.now);
            picked = (out.assignments.into_iter().next()).map(|a| (a, chosen_by, advice));
            Ok(())
        },
    )
    .await
    .map_err(|e| ServerError::Message(format!("pick a model: {e}")))?;
    let (assignment, chosen_by, reset_advice) =
        picked.ok_or_else(|| ServerError::Message("no model was picked".to_string()))?;
    let steps = [PlanStep {
        assignment,
        token: String::new(),
    }];
    let session_note = session_note(deps, caller, &input.project, &steps);
    let [PlanStep { assignment, .. }] = steps;
    Ok(AgentPickResult {
        assignment,
        chosen_by,
        reset_advice,
        config_note: cfg.unknown_note().unwrap_or_default(),
        session_note,
    })
}

fn ensure_allowed(
    state_dir: Option<&Path>,
    cfg: &Config,
    caller: Option<Host>,
    project: Option<&Path>,
    step: &PlanStepSpec,
) -> Result<(), ServerError> {
    let choice = step.choice.clone().unwrap_or_default();
    session::check_choice(state_dir, cfg, caller, project, &choice).map_err(ServerError::Message)
}

pub(crate) async fn handle_agent_run<C: Future<Output = ()>>(
    deps: &SwarmDeps,
    caller: Option<Host>,
    input: AgentRunInput,
    cancelled: C,
) -> Result<AgentOut, ServerError> {
    // Whatever can be refused is refused before anything starts.
    validate_wait(input.wait_seconds)?;
    if input.prompt.trim().is_empty() {
        return Err(ServerError::Message(
            "prompt is empty; write self-contained instructions for the agent".to_string(),
        ));
    }
    let cfg = (deps.config)()?;
    let project = project_folder(&input.project)?;
    let (step, _) = input.choice.step(&cfg, input.edits)?;
    ensure_allowed(Some(&deps.state_dir), &cfg, caller, Some(&project), &step)?;
    let group = match input.group.trim() {
        "" => None,
        group => Some(AgentGroup {
            starter: SERVER.clone(),
            name: checked_name("group", group).map_err(ServerError::Message)?,
        }),
    };
    let by = starter(deps, caller, &project);
    let request = AgentRequest {
        project,
        name: input.name,
        group,
        prompt: input.prompt,
        kind: step.kind,
        difficulty: step.difficulty,
        choice: step.choice.unwrap_or_default(),
        effort: step.effort,
        edits: input.edits,
        ignore_uncommitted: input.ignore_uncommitted,
        include_untracked: input.include_untracked,
    };
    let starting = deps.clone();
    let started = blocking(move || Ok(swarm::start_agent(&starting, request, by)?)).await?;
    let id = (started.swarm_id)
        .ok_or_else(|| ServerError::Message("the agent was not started".to_string()))?;
    let result = (wait_for_answer(deps, caller, id, input.wait_seconds, cancelled).await).map_err(|e| {
        ServerError::Message(format!(
            "agent {id} was started and goes on, but its answer could not be waited for: {e}. Call agent_result with id {id}"
        ))
    })?;
    Ok(AgentOut::of(result, started.warnings))
}

pub(crate) async fn handle_agent_result<C: Future<Output = ()>>(
    deps: &SwarmDeps,
    caller: Option<Host>,
    input: AgentResultInput,
    cancelled: C,
) -> Result<AgentOut, ServerError> {
    let result = wait_for_answer(deps, caller, input.id, input.wait_seconds, cancelled).await;
    let result = result.map_err(|e| match e {
        ServerError::Swarm(SwarmError::NotFound(id)) => ServerError::Message(format!(
            "there is no agent {id}; use the id that agent_run returned"
        )),
        ServerError::Swarm(e @ SwarmError::Invalid(_)) => {
            ServerError::Message(format!("{e}; read a swarm with swarm_wait"))
        }
        e => e,
    })?;
    Ok(AgentOut::of(result, Vec::new()))
}

async fn wait_for_answer<C: Future<Output = ()>>(
    deps: &SwarmDeps,
    caller: Option<Host>,
    id: i64,
    wait_seconds: f64,
    cancelled: C,
) -> Result<AgentResult, ServerError> {
    validate_wait(wait_seconds)?;
    let read = || swarm::agent_result(deps, id, |project| starter(deps, caller, project));
    // Also refuses the number of a swarm, before any waiting.
    let result = read()?;
    if result.state != SwarmState::Running {
        return Ok(result);
    }
    // Only the end counts, not each change on the way.
    wait_for_change(deps, id, i64::MAX, wait_seconds, cancelled).await?;
    Ok(read()?)
}

#[cfg(test)]
mod tests;
