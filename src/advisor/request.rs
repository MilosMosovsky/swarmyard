//! Advisor request validation, cross-origin candidate selection, and enqueueing.

use crate::BoxFuture;
use crate::advisor::{AdvisorResult, evidence, jobs};
use crate::config::{Cell, Config, ConfigError, DIFFICULTIES, Entry, ModelConfig};
use crate::hub::{ADVISOR_ROLE, Agent, COORDINATOR, Hub, HubError, check_advisor_limit};
use crate::pace::{Assignment, Step};
use crate::store::{StoreError, Tx};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdvisorError {
    #[error("no_advisor")]
    NoAdvisor,
    #[error("advisor recursion rejected")]
    RecursionRejected,
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Hub(#[from] HubError),
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Evidence(String),
    #[error("{0}")]
    Execution(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Request {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "caller model outside a run or for a coordinator without an assignment"
    )]
    pub caller_model: String,
    pub question: String,
    pub rationale: String,
    #[schemars(description = "workspace files to snapshot")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(description = "subdirectory of the server workspace when outside a run")]
    pub cwd: String,
    #[schemars(description = "low, medium or ultrahard")]
    pub difficulty: String,
}

#[derive(Debug, Clone)]
pub struct Prepared {
    pub cell: Cell,
    pub step: Step,
    pub agent: Option<Agent>,
    pub question: String,
    pub rationale: String,
    pub evidence: String,
}

impl Prepared {
    /// Records the job in the same transaction as the selected model's pending use and cursor.
    pub fn enqueue(
        &self,
        tx: &Tx<'_>,
        now: Timestamp,
        assignment: &Assignment,
    ) -> Result<AdvisorResult, AdvisorError> {
        if assignment.unavailable {
            return Err(AdvisorError::NoAdvisor);
        }
        check_advisor_limit(tx, self.agent.as_ref(), now)?;
        jobs::insert_job(tx, now, self, assignment)
    }
}

pub type CodexAdvisorCheck = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

pub(crate) trait AdvisorConfigOps: Send + Sync {
    fn model_origin(&self, m: &ModelConfig) -> Option<&'static str>;
    fn advisor_entries(&self, cfg: &Config, difficulty: &str) -> Vec<Entry>;
    fn provider_enabled(&self, cfg: &Config, provider: &str) -> bool;
}

pub(crate) struct RealConfigOps;

impl AdvisorConfigOps for RealConfigOps {
    fn model_origin(&self, m: &ModelConfig) -> Option<&'static str> {
        m.origin()
    }
    fn advisor_entries(&self, cfg: &Config, difficulty: &str) -> Vec<Entry> {
        cfg.advisor_entries(difficulty)
    }
    fn provider_enabled(&self, cfg: &Config, provider: &str) -> bool {
        cfg.enabled(provider)
    }
}

/// Authenticates the requester, resolves cross-origin candidates, and snapshots evidence.
pub async fn prepare(
    hub: &Hub,
    cfg: &Config,
    req: Request,
    codex_available: Option<&CodexAdvisorCheck>,
) -> Result<Prepared, AdvisorError> {
    let env_advisor = std::env::var(crate::ADVISOR_ENV).ok();
    let env_token = std::env::var(crate::TOKEN_ENV).ok();
    prepare_with(
        hub,
        cfg,
        req,
        codex_available,
        &RealConfigOps,
        env_advisor.as_deref(),
        env_token.as_deref(),
        ".",
        "",
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_with(
    hub: &Hub,
    cfg: &Config,
    mut req: Request,
    codex_available: Option<&CodexAdvisorCheck>,
    ops: &(dyn AdvisorConfigOps + Sync),
    env_advisor: Option<&str>,
    env_token: Option<&str>,
    default_workspace: &str,
    default_identity: &str,
) -> Result<Prepared, AdvisorError> {
    if env_advisor == Some("1") {
        return Err(AdvisorError::RecursionRejected);
    }
    if req.token.is_empty()
        && let Some(tok) = env_token
    {
        req.token = tok.to_string();
    }

    let mut root = default_workspace.to_string();
    let mut model = req.caller_model.clone();
    let mut identity = default_identity.to_string();
    let mut cwd = req.cwd.clone();
    let mut origin = String::new();
    let mut agent: Option<Agent> = None;

    if !req.token.is_empty() {
        let a = hub.resolve(&req.token)?;
        if a.role() == ADVISOR_ROLE {
            return Err(AdvisorError::RecursionRejected);
        }
        root = a.workspace().to_string();
        model = a.model().to_string();
        origin = a.origin().to_string();
        identity = a.workspace_identity().to_string();
        cwd.clear();
        if a.role() == COORDINATOR && model.is_empty() {
            model = req.caller_model.clone();
        }
        agent = Some(a);
    }

    if req.question.trim().is_empty() || req.rationale.trim().is_empty() {
        return Err(AdvisorError::InvalidRequest(
            "question and rationale are required".to_string(),
        ));
    }

    let mut cell = candidate_cell_with(cfg, &model, &origin, &req.difficulty, ops)?;
    hub.can_advise(agent.as_ref())?;
    let evidence = evidence::snapshot(&root, &identity, &cwd, &req.paths)?;

    let is_codex = |e: &Entry| {
        cfg.models
            .get(&e.model)
            .is_some_and(|m| m.wrapper == "codex-wrapper")
    };
    if let Some(check) = codex_available
        && cell.entries.iter().any(is_codex)
        && !check().await
    {
        cell.entries.retain(|e| !is_codex(e));
        if cell.entries.is_empty() {
            return Err(AdvisorError::NoAdvisor);
        }
    }

    Ok(Prepared {
        cell,
        step: Step {
            kind: "advise".to_string(),
            difficulty: req.difficulty,
        },
        agent,
        question: req.question,
        rationale: req.rationale,
        evidence,
    })
}

pub(crate) fn candidate_cell_with(
    cfg: &Config,
    model: &str,
    origin: &str,
    difficulty: &str,
    ops: &dyn AdvisorConfigOps,
) -> Result<Cell, AdvisorError> {
    if !DIFFICULTIES.contains(&difficulty) {
        return Err(AdvisorError::InvalidRequest(format!(
            "unknown difficulty {difficulty:?}"
        )));
    }
    let mut caller = cfg.models.get(model);
    if caller.is_none() && !model.is_empty() {
        caller = cfg.models.values().find(|m| m.cli_model_id == model);
    }
    let Some(caller) = caller else {
        return Err(AdvisorError::InvalidRequest(format!(
            "unknown caller model {model:?}"
        )));
    };
    let resolved_origin: &str = if origin.is_empty() {
        ops.model_origin(caller).unwrap_or("")
    } else {
        origin
    };
    if resolved_origin.is_empty() {
        return Err(AdvisorError::InvalidRequest(format!(
            "unknown origin for caller {model:?}"
        )));
    }

    let mut cell = Cell {
        key: format!("advise/{resolved_origin}/{difficulty}"),
        entries: Vec::new(),
    };
    for e in ops.advisor_entries(cfg, difficulty) {
        if let Some(m) = cfg.models.get(&e.model) {
            let m_origin = ops.model_origin(m).unwrap_or("");
            if !m_origin.is_empty()
                && m_origin != resolved_origin
                && ops.provider_enabled(cfg, &m.provider)
            {
                cell.entries.push(e);
            }
        }
    }
    if cell.entries.is_empty() {
        return Err(AdvisorError::NoAdvisor);
    }
    Ok(cell)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::config::AGY_MODEL_PREFIX;

    pub(crate) struct FakeConfigOps;

    pub(crate) fn fake_provider_origin(provider: &str) -> Option<&'static str> {
        match provider {
            "claude" => Some("anthropic"),
            "codex" => Some("openai"),
            "antigravity" => Some("google"),
            _ => None,
        }
    }

    pub(crate) fn fake_is_agy_model_id(id: &str) -> bool {
        id.starts_with(AGY_MODEL_PREFIX) && id.len() > AGY_MODEL_PREFIX.len()
    }

    pub(crate) fn fake_load_default_config() -> Config {
        let raw = include_str!("../../config/default.yaml");
        let mut cfg: Config = serde_yaml_ng::from_str(raw).expect("parse default.yaml");
        // Mirror Go's mergeAdvisors + applyDefaults so unit tests do not call U1's Config::load.
        let advisors = std::mem::take(&mut cfg.advisors);
        for (id, mut m) in advisors {
            m.premium = true;
            cfg.models.insert(id, m);
        }
        for (name, p) in &mut cfg.providers {
            if p.enabled.is_none() {
                p.enabled = Some(true);
            }
            if p.reserve.is_none() {
                p.reserve = Some(if name == "claude" { 10.0 } else { 0.0 });
            }
            if p.stale_minutes == 0 {
                p.stale_minutes = 75;
            }
        }
        for m in cfg.models.values_mut() {
            if m.quotas.is_empty() {
                m.quotas = vec!["weekly".to_string()];
            }
        }
        cfg
    }

    impl AdvisorConfigOps for FakeConfigOps {
        fn model_origin(&self, m: &ModelConfig) -> Option<&'static str> {
            fake_provider_origin(&m.provider)
        }

        fn advisor_entries(&self, cfg: &Config, difficulty: &str) -> Vec<Entry> {
            let diff_effort = match difficulty {
                "low" => "medium",
                "medium" => "high",
                "ultrahard" => "xhigh",
                _ => "high",
            };
            let mut entries = Vec::new();
            for (name, m) in &cfg.models {
                if !m.premium && m.tier == "frontier" {
                    let effort = if m.effort.is_empty() {
                        diff_effort.to_string()
                    } else {
                        m.effort.clone()
                    };
                    entries.push(Entry {
                        model: name.clone(),
                        weight: 50,
                        effort,
                    });
                }
            }
            if difficulty == "ultrahard" {
                for (name, m) in &cfg.models {
                    if m.premium && m.tier == "frontier" {
                        let effort = if m.effort.is_empty() {
                            diff_effort.to_string()
                        } else {
                            m.effort.clone()
                        };
                        entries.push(Entry {
                            model: name.clone(),
                            weight: 1,
                            effort,
                        });
                    }
                }
            }
            entries
        }

        fn provider_enabled(&self, cfg: &Config, provider: &str) -> bool {
            cfg.providers
                .get(provider)
                .and_then(|p| p.enabled)
                .unwrap_or(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeConfigOps, fake_is_agy_model_id, fake_load_default_config};
    use super::*;

    #[test]
    fn cross_origin_frontier_cell() {
        let mut cfg = fake_load_default_config();
        let cases: &[(&str, &str, &str, &[&str])] = &[
            (
                "opus",
                "anthropic",
                "low",
                &["astra", "carbon-high", "hydrogen-xhigh"],
            ),
            (
                "gpt-6.3-astra",
                "openai",
                "ultrahard",
                &["carbon-high", "hydrogen-xhigh", "opus", "fable"],
            ),
            ("carbon-high", "google", "medium", &["astra", "opus"]),
            ("gemini-4-neon-medium", "google", "low", &["astra", "opus"]),
        ];

        for &(caller, origin, difficulty, want) in cases {
            let cell = candidate_cell_with(&cfg, caller, "", difficulty, &FakeConfigOps).unwrap();
            assert_eq!(cell.key, format!("advise/{origin}/{difficulty}"));
            let mut got = Vec::new();
            for e in &cell.entries {
                let m = cfg.models.get(&e.model).unwrap();
                assert_eq!(m.tier, "frontier");
                assert_ne!(FakeConfigOps.model_origin(m), Some(origin));
                assert_ne!(e.weight == cell.entries[0].weight, m.premium);
                assert!(!e.effort.is_empty());
                if m.wrapper == "agy-wrapper" {
                    assert!(fake_is_agy_model_id(&m.cli_model_id));
                }
                got.push(e.model.as_str());
            }
            assert_eq!(got, want, "caller={caller}");
        }

        for provider in ["codex", "antigravity"] {
            cfg.providers.get_mut(provider).unwrap().enabled = Some(false);
        }
        assert!(matches!(
            candidate_cell_with(&cfg, "opus", "", "medium", &FakeConfigOps),
            Err(AdvisorError::NoAdvisor)
        ));
    }
}
