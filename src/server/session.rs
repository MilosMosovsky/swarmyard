//! Tools only the user's own session may call: a worker or an advisor is
//! refused by the server, not only told not to.

use crate::hub::Hub;
use crate::server::ServerError;
use crate::server::agent::AGENT_TOOL_NAMES;
use crate::server::settings::SETTINGS_TOOL_NAMES;
use crate::server::swarm::SWARM_TOOL_NAMES;
use serde_json::{Map, Value};

/// A family of tools that is for the user's own session only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserOnly {
    Agent,
    Swarm,
    Settings,
}

impl UserOnly {
    pub(crate) fn of(tool: &str) -> Option<Self> {
        if AGENT_TOOL_NAMES.contains(&tool) {
            Some(Self::Agent)
        } else if SWARM_TOOL_NAMES.contains(&tool) {
            Some(Self::Swarm)
        } else if SETTINGS_TOOL_NAMES.contains(&tool) {
            Some(Self::Settings)
        } else {
            None
        }
    }

    /// The tools, and why a worker may not use them, as said in a refusal.
    fn refusal(self) -> (&'static str, &'static str) {
        match self {
            Self::Agent => ("agent tools", "an agent cannot start another agent"),
            Self::Swarm => ("swarm tools", "a swarm cannot start or control a swarm"),
            Self::Settings => (
                "settings tools",
                "only the user can change settings or read the usage records",
            ),
        }
    }
}

/// Refuses calls coming from a worker, an advisor, or any run/worker token.
pub(crate) fn ensure_user_session(
    family: UserOnly,
    hub: &Hub,
    args: Option<&Map<String, Value>>,
    env_advisor: Option<&str>,
    env_token: Option<&str>,
) -> Result<(), ServerError> {
    let (tools, why) = family.refusal();
    let refuse = |who: &str| {
        Err(ServerError::Refused(format!(
            "{who} may not call {tools}; {why}"
        )))
    };
    if env_advisor.is_some_and(|v| !v.is_empty() && v != "0") {
        return refuse("advisors");
    }
    if env_token.is_some_and(|v| !v.is_empty()) {
        return refuse("workers");
    }
    if let Some(map) = args {
        for key in ["token", "coordinator_token"] {
            if let Some(val) = map.get(key) {
                if let Some(tok) = val.as_str()
                    && !tok.is_empty()
                {
                    let who = match hub.resolve(tok) {
                        Ok(agent) if agent.role() == crate::hub::ADVISOR_ROLE => "advisors",
                        Ok(_) => "run and swarm agents",
                        Err(_) => "callers supplying a run or worker token",
                    };
                    return refuse(who);
                }
                return refuse("workers and advisors");
            }
        }
    }
    Ok(())
}
