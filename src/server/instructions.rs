//! MCP `instructions`: what the files and skills would have told a session, for
//! one where setting them up failed or never happened.

use crate::install::{self, SyncEnv, SyncOptions};
use crate::{installed, skills, store};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(crate) const INSTRUCTIONS_TOOL: &str = "instructions";

/// Sent to every client when it connects, so it has to be short.
pub(crate) const ON_CONNECT: &str = "Swarmyard runs swarms in the background and picks a model for each step from Claude Code, Codex and Antigravity. Grok can take work only after the user adds it. OpenCode can take light, read-only work after the user adds a model served locally by Ollama or LM Studio. \
     For one simple question or job, such as classifying or summarizing, call `agent_run` with its difficulty: Swarmyard picks the model and returns the answer. \
     If nothing in your context explains \"Swarmyard run dispatch\" and there is no `swarm` skill, its setup is missing: call the `instructions` tool before you use `plan`, start a subagent or start a swarm. \
     When you are not confident and a wrong answer would cost real work, before a step that is hard to undo, or when the same fix failed twice, ask for a second opinion with the `advise` tool, with your own model ID as caller_model; `advice` returns the answer.";

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct InstructionsInput {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SetupProblem {
    pub cli: String,
    pub reason: String,
    /// What setting it up would change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InstructionsResult {
    /// How to dispatch the steps of a `plan` yourself.
    pub dispatch: String,
    /// How to have one agent do one question or small job, in one call.
    pub one_agent: String,
    /// When and how to ask for a second opinion.
    pub advisor: String,
    /// How to write, start and follow a swarm.
    pub swarm: String,
    /// How much review a change needs, who judges it and when to stop.
    pub review_loops: String,
    /// What is missing or broken in the setup; empty when all is in place.
    pub setup_problems: Vec<SetupProblem>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tell_the_user: String,
}

pub(crate) fn instructions(setup_problems: Vec<SetupProblem>) -> InstructionsResult {
    InstructionsResult {
        dispatch: skills::dispatch_section().to_string(),
        one_agent: skills::one_agent_section().to_string(),
        advisor: skills::advisor_section().to_string(),
        swarm: skills::swarm_skill().to_string(),
        review_loops: skills::review_loops_skill().to_string(),
        tell_the_user: if setup_problems.is_empty() {
            String::new()
        } else {
            "Swarmyard is not fully set up. Say what is missing, and that the Swarm page of the Swarmyard app or `swarmyard sync` puts it right. Do not change those files yourself. The work can go on meanwhile with the instructions here."
                .to_string()
        },
        setup_problems,
    }
}

/// Looks at the setup of this computer without starting or changing anything.
pub(crate) fn setup_problems() -> Vec<SetupProblem> {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return Vec::new();
    };
    let db = store::default_db_path();
    let binary = (db.parent())
        .and_then(install::recorded_binary)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from(crate::APP_NAME));
    let env = SyncEnv {
        home: PathBuf::from(home),
        binary,
        db,
        path_dirs: installed::path_dirs(),
        opts: SyncOptions::default(),
    };
    install::check(&env)
        .into_iter()
        .filter(|c| c.state.needs_attention())
        .map(|c| SetupProblem {
            cli: c.cli.display().to_string(),
            reason: c.reason,
            changes: c.changes,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grok_is_an_optional_worker_in_the_instructions() {
        let text = instructions(vec![]);
        assert_eq!(text.dispatch.matches("grok-wrapper").count(), 1);
        assert!(text.dispatch.contains("swarmyard exec -- grok"));
        assert_eq!(text.review_loops, skills::review_loops_skill());
        for section in [text.one_agent, text.swarm] {
            assert!(section.contains("Grok") && section.contains("xAI"));
        }
    }
}
