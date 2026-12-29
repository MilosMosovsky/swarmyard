//! Advisor request validation, candidate selection, and enqueueing.

use crate::BoxFuture;
use crate::advisor::{AdvisorResult, evidence, jobs};
use crate::config::{
    AdvisorWho, Cell, Config, ConfigError, DIFFICULTIES, Entry, ModelConfig, ModelUse,
    ULTRAHARD_TIER, UsageConfig,
};
use crate::hub::{ADVISOR_ROLE, Agent, COORDINATOR, Hub, HubError, check_advisor_limit};
use crate::pace::why::{PassedOver, Reason, Scope, Why};
use crate::pace::{Assignment, Step};
use crate::providers::{self, CHOOSER_PROVIDERS};
use crate::store::{StoreError, Tx};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdvisorError {
    #[error("no_advisor")]
    NoAdvisor,
    /// The user's own settings leave no advisor; the sentence says where to change that.
    #[error("{0}")]
    Switched(&'static str),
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
        description = "your own full model ID, starting with claude-, gpt-, gemini- or grok-. Omit it with a worker token"
    )]
    pub caller_model: String,
    pub question: String,
    #[schemars(description = "what you think so far and why, and what makes you unsure")]
    pub rationale: String,
    #[serde(default)]
    #[schemars(description = "workspace files the advisor should see; it can open nothing itself")]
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
    /// Whether to keep a row in Stats.
    pub log: UsageConfig,
}

/// Keep the alternate route separate from the evidence and job payload.
#[derive(Debug, Clone)]
pub struct AdvisorPlan {
    job: Prepared,
    /// Models of the caller's own company, the best level first.
    fallbacks: VecDeque<Cell>,
    same_company: bool,
}

impl std::ops::Deref for AdvisorPlan {
    type Target = Prepared;

    fn deref(&self) -> &Prepared {
        &self.job
    }
}

impl AdvisorPlan {
    /// `passed_over` says why none of the models before could answer.
    pub(crate) fn use_fallback(&mut self, passed_over: &[PassedOver]) -> bool {
        let Some(cell) = self.fallbacks.pop_front() else {
            return false;
        };
        self.job.cell = cell;
        self.same_company = true;
        let why = &mut self.job.step.why;
        why.scope = Scope::SameCompany;
        for p in passed_over {
            why.pass_over(&p.provider, p.reason);
        }
        true
    }

    pub fn enqueue(
        &self,
        tx: &Tx<'_>,
        now: Timestamp,
        assignment: &Assignment,
    ) -> Result<AdvisorResult, AdvisorError> {
        self.job.enqueue_for(tx, now, assignment, self.same_company)
    }
}

impl Prepared {
    /// Records the job in the same transaction as the selected model's pending use and cursor.
    pub fn enqueue(
        &self,
        tx: &Tx<'_>,
        now: Timestamp,
        assignment: &Assignment,
    ) -> Result<AdvisorResult, AdvisorError> {
        self.enqueue_for(tx, now, assignment, false)
    }

    fn enqueue_for(
        &self,
        tx: &Tx<'_>,
        now: Timestamp,
        assignment: &Assignment,
        same_company: bool,
    ) -> Result<AdvisorResult, AdvisorError> {
        if assignment.unavailable {
            return Err(AdvisorError::NoAdvisor);
        }
        check_advisor_limit(tx, self.agent.as_ref(), now)?;
        if !same_company {
            return jobs::insert_job(tx, now, self, assignment);
        }
        let company = providers::get(&assignment.provider)
            .ok_or(AdvisorError::NoAdvisor)?
            .company;
        let note = format!(
            "Same-company second opinion ({company}): no other company's advisor was available."
        );
        jobs::insert_job_with_note(tx, now, self, assignment, &note)
    }
}

const ADVISOR_OFF: &str = "The advisor is switched off in your settings, so there is no second opinion. Turn it on under Config > Advisor in the app, or ask your assistant to switch it on.";
const NO_ADVISOR_LEFT: &str = "No advisor is left in your settings: every eligible model is off the advisor list, excluded by the company rule, or its subscription is not in use. Change that under Config > Advisor in the app, or ask your assistant to update the advisor settings.";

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

/// Authenticates the requester, resolves advisor candidates, and snapshots evidence.
pub async fn prepare(
    hub: &Hub,
    cfg: &Config,
    req: Request,
    codex_available: Option<&CodexAdvisorCheck>,
) -> Result<AdvisorPlan, AdvisorError> {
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
) -> Result<AdvisorPlan, AdvisorError> {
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

    let (mut cell, mut fallbacks, mut why) =
        candidates(cfg, &model, &origin, &req.difficulty, ops)?;
    hub.can_advise(agent.as_ref())?;
    let evidence = evidence::snapshot(&root, &identity, &cwd, &req.paths)?;

    let is_codex = |e: &Entry| {
        cfg.models
            .get(&e.model)
            .is_some_and(|m| m.wrapper == "codex-wrapper")
    };
    if let Some(check) = codex_available
        && std::iter::once(&cell)
            .chain(&fallbacks)
            .flat_map(|c| &c.entries)
            .any(is_codex)
        && !check().await
    {
        for e in cell.entries.iter().filter(|e| is_codex(e)) {
            why.pass_over(&cfg.models[&e.model].provider, Reason::CannotAdvise);
        }
        cell.entries.retain(|e| !is_codex(e));
        for fallback in &mut fallbacks {
            fallback.entries.retain(|e| !is_codex(e));
        }
        fallbacks.retain(|c| !c.entries.is_empty());
    }

    let job = Prepared {
        cell,
        step: Step {
            kind: "advise".to_string(),
            difficulty: req.difficulty,
            why,
            ..Step::default()
        },
        agent,
        question: req.question,
        rationale: req.rationale,
        evidence,
        log: cfg.usage.clone(),
    };
    let mut plan = AdvisorPlan {
        job,
        fallbacks,
        same_company: false,
    };
    if plan.cell.entries.is_empty() && !plan.use_fallback(&[]) {
        return Err(AdvisorError::NoAdvisor);
    }
    Ok(plan)
}

/// The models of other companies, then those of the caller's own, and why each
/// provider without a model in the first cell has none there.
fn candidates(
    cfg: &Config,
    model: &str,
    origin: &str,
    difficulty: &str,
    ops: &dyn AdvisorConfigOps,
) -> Result<(Cell, VecDeque<Cell>, Why), AdvisorError> {
    if !DIFFICULTIES.contains(&difficulty) {
        return Err(AdvisorError::InvalidRequest(format!(
            "unknown difficulty {difficulty:?}"
        )));
    }
    if !cfg.advisor.enabled {
        return Err(AdvisorError::Switched(ADVISOR_OFF));
    }
    // Any model may ask, also one the config does not list.
    let listed = cfg.model_called(model);
    let Some(provider) = (listed.map(|(_, m)| m.provider.as_str()))
        .or_else(|| crate::config::provider_of_model_id(model))
    else {
        return Err(AdvisorError::InvalidRequest(format!(
            "unknown caller model {model:?}. Pass your own full model ID starting with claude-, gpt-, gemini- or grok-"
        )));
    };
    let caller_id = listed.map_or(model, |(id, _)| id.as_str());
    let caller_origin = match listed {
        Some((_, m)) => ops.model_origin(m),
        None => crate::config::provider_origin(provider),
    };
    let resolved_origin: String = if !origin.is_empty() {
        origin.to_string()
    } else if let Some(o) = caller_origin {
        o.to_string()
    } else if cfg.advisor.who == AdvisorWho::AnyOtherModel {
        provider.to_string()
    } else {
        return Err(AdvisorError::InvalidRequest(format!(
            "unknown origin for caller {model:?}"
        )));
    };

    let same_as_caller = |id: &str, m: &ModelConfig| -> bool {
        id == caller_id
            || listed.is_some_and(|(_, caller)| {
                m.provider == caller.provider && m.cli_model_id == caller.cli_model_id
            })
    };
    let eligible = |id: &str, m: &ModelConfig| {
        CHOOSER_PROVIDERS.contains(&m.provider.as_str())
            && ops.provider_enabled(cfg, &m.provider)
            && !same_as_caller(id, m)
    };
    let same_company = |m: &ModelConfig| ops.model_origin(m) == Some(resolved_origin.as_str());
    let allow_fallback = cfg.advisor.who == AdvisorWho::OtherCompany && !cfg.advisor_who_explicit;

    let key = match cfg.advisor.who {
        AdvisorWho::OtherCompany => format!("advise/{resolved_origin}/{difficulty}"),
        AdvisorWho::AnyOtherModel => format!("advise/{caller_id}/{difficulty}"),
    };
    let mut cell = Cell {
        source: Default::default(),
        stand_in: false,
        key,
        entries: Vec::new(),
    };
    let mut fallback = Vec::new();
    let mut listed: BTreeSet<&str> = BTreeSet::new();
    for e in ops.advisor_entries(cfg, difficulty) {
        listed.extend(cfg.models.get(&e.model).map(|m| m.provider.as_str()));
        let Some(m) = cfg.models.get(&e.model).filter(|m| eligible(&e.model, m)) else {
            continue;
        };
        if cfg.advisor.who == AdvisorWho::AnyOtherModel
            || ops
                .model_origin(m)
                .is_some_and(|origin| origin != resolved_origin)
        {
            cell.entries.push(e);
        } else if allow_fallback && same_company(m) {
            fallback.push(e);
        }
    }
    let mut why = Why {
        scope: match cfg.advisor.who {
            AdvisorWho::OtherCompany => Scope::OtherCompany,
            AdvisorWho::AnyOtherModel => Scope::OtherModel,
        },
        ..Why::default()
    };
    let askers_company = |provider: &str| {
        cfg.advisor.who == AdvisorWho::OtherCompany
            && (cfg.models.values()).any(|m| m.provider == provider && same_company(m))
    };
    for provider in cfg.providers.keys().map(String::as_str) {
        if (cell.entries.iter()).any(|e| cfg.models[&e.model].provider == provider) {
            continue;
        }
        let reason = if let Some(reason) = cfg.out_of_use(provider) {
            reason
        } else if !CHOOSER_PROVIDERS.contains(&provider) {
            Reason::CannotAdvise
        } else if askers_company(provider) {
            Reason::AskersCompany
        } else if !listed.contains(provider) {
            Reason::NoAdvisor
        } else {
            Reason::AskersModel
        };
        why.pass_over(provider, reason);
    }
    // The last resort may be at its limit, so a lower level comes after it.
    let mut lower = Vec::new();
    if allow_fallback && cfg.advisor.automatic {
        lower = lower_level_advisors(cfg, difficulty, ops, |id, m| {
            eligible(id, m) && same_company(m) && !fallback.iter().any(|e| e.model == *id)
        });
    }
    if cell.entries.is_empty() && fallback.is_empty() && lower.is_empty() {
        let another_enabled_model_exists = cfg.models.iter().any(|(id, m)| {
            eligible(id, m)
                && (cfg.advisor.who == AdvisorWho::AnyOtherModel
                    || allow_fallback
                    || !same_company(m))
        });
        return Err(
            if cfg.has_advisor_exclusions() && another_enabled_model_exists {
                AdvisorError::Switched(NO_ADVISOR_LEFT)
            } else {
                AdvisorError::NoAdvisor
            },
        );
    }
    let fallbacks = [fallback, lower]
        .into_iter()
        .filter(|entries| !entries.is_empty())
        .map(|entries| Cell {
            key: format!("advise/same-company/{caller_id}/{difficulty}"),
            source: Default::default(),
            stand_in: false,
            entries,
        });
    Ok((cell, fallbacks.collect(), why))
}

fn lower_level_advisors(
    cfg: &Config,
    difficulty: &str,
    ops: &dyn AdvisorConfigOps,
    eligible: impl Fn(&str, &ModelConfig) -> bool,
) -> Vec<Entry> {
    // Use the automatic advisor rules, including legacy exclusions, on one level at a time.
    let mut lower = cfg.clone();
    for level in ["standard", "light"] {
        let Some(entries) = lower.levels.remove(level) else {
            continue;
        };
        lower.levels.insert(ULTRAHARD_TIER.into(), entries);
        let mut advisors = ops.advisor_entries(&lower, difficulty);
        advisors.retain(|e| {
            cfg.models
                .get(&e.model)
                .is_some_and(|m| m.model_use == ModelUse::Tasks && eligible(&e.model, m))
        });
        if !advisors.is_empty() {
            for e in &mut advisors {
                e.level = level.into();
            }
            return advisors;
        }
    }
    Vec::new()
}

#[cfg(test)]
pub(crate) fn candidate_cell_with(
    cfg: &Config,
    model: &str,
    origin: &str,
    difficulty: &str,
    ops: &dyn AdvisorConfigOps,
) -> Result<Cell, AdvisorError> {
    let (primary, mut fallbacks, _) = candidates(cfg, model, origin, difficulty, ops)?;
    if primary.entries.is_empty() {
        fallbacks.pop_front().ok_or(AdvisorError::NoAdvisor)
    } else {
        Ok(primary)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::config::{AGY_MODEL_PREFIX, DEFAULT_YAML};

    pub(crate) struct FakeConfigOps;

    pub(crate) use crate::config::provider_origin as fake_provider_origin;

    pub(crate) fn fake_is_agy_model_id(id: &str) -> bool {
        id.starts_with(AGY_MODEL_PREFIX) && id.len() > AGY_MODEL_PREFIX.len()
    }

    pub(crate) fn fake_load_default_config() -> Config {
        Config::from_yaml(DEFAULT_YAML, "default").expect("parse default.yaml")
    }

    impl AdvisorConfigOps for FakeConfigOps {
        fn model_origin(&self, m: &ModelConfig) -> Option<&'static str> {
            fake_provider_origin(&m.provider)
        }

        fn advisor_entries(&self, cfg: &Config, difficulty: &str) -> Vec<Entry> {
            cfg.advisor_entries(difficulty)
        }

        fn provider_enabled(&self, cfg: &Config, provider: &str) -> bool {
            cfg.enabled(provider)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{FakeConfigOps, fake_is_agy_model_id};
    use super::*;
    use crate::config::ModelEntry;

    const LEGACY_YAML: &str = r#"
providers:
  claude: {reserve: 10}
  codex: {}
  antigravity: {}
models:
  haiku:  {provider: claude, cli_model_id: haiku,  wrapper: claude-agent, tier: light}
  sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus:   {provider: claude, cli_model_id: opus,   wrapper: claude-agent, tier: frontier}
  luna:   {provider: codex, cli_model_id: gpt-6-luna,    wrapper: codex-wrapper, tier: light}
  sol:    {provider: codex, cli_model_id: gpt-6.2-sol,   wrapper: codex-wrapper, tier: standard}
  astra:  {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}
  neon-medium:    {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-neon-medium,    wrapper: agy-wrapper, tier: light,    effort: medium}
  hydrogen-xhigh: {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-hydrogen-xhigh, wrapper: agy-wrapper, tier: frontier, effort: xhigh}
  carbon:    {provider: antigravity, quotas: [gemini], cli_model_id: gemini-4-carbon,    wrapper: agy-wrapper, tier: frontier, effort: high}
advisors:
  fable: {provider: claude, cli_model_id: fable, wrapper: claude-agent, tier: frontier, quotas: [weekly, fable]}
kinds:
  review: frontier
"#;

    fn legacy_config() -> Config {
        Config::from_yaml(LEGACY_YAML, "legacy").unwrap()
    }

    #[test]
    fn cross_origin_frontier_cell() {
        let mut cfg = legacy_config();
        let cases: &[(&str, &str, &str, &[&str])] = &[
            ("opus", "anthropic", "low", &["astra", "carbon", "hydrogen"]),
            (
                "gpt-6.3-astra",
                "openai",
                "ultrahard",
                &["carbon", "hydrogen", "opus", "fable"],
            ),
            ("carbon", "google", "medium", &["astra", "opus"]),
            ("gemini-4-neon-medium", "google", "low", &["astra", "opus"]),
        ];

        for &(caller, origin, difficulty, want) in cases {
            let cell = candidate_cell_with(&cfg, caller, "", difficulty, &FakeConfigOps).unwrap();
            let active = crate::priority::applied(&cfg, "codex");
            assert_eq!(
                candidate_cell_with(&active, caller, "", difficulty, &FakeConfigOps).unwrap(),
                cell
            );
            assert_eq!(cell.key, format!("advise/{origin}/{difficulty}"));
            let mut got = Vec::new();
            for e in &cell.entries {
                let m = cfg.models.get(&e.model).unwrap();
                assert_ne!(FakeConfigOps.model_origin(m), Some(origin));
                assert_ne!(
                    e.weight == cell.entries[0].weight,
                    m.model_use == ModelUse::OnRequest
                );
                assert!(!e.effort.is_empty());
                if m.wrapper == "agy-wrapper" {
                    assert!(fake_is_agy_model_id(&m.resolved_cli_model_id(&e.effort)));
                }
                got.push(e.model.as_str());
            }
            assert_eq!(got, want, "caller={caller}");
        }

        for provider in ["codex", "antigravity"] {
            cfg.providers.get_mut(provider).unwrap().enabled = Some(false);
        }
        assert_eq!(cell_of(&cfg, "opus", "medium").unwrap(), ["sonnet"]);
        cfg.advisor_who_explicit = true;
        assert!(matches!(
            candidate_cell_with(&cfg, "opus", "", "medium", &FakeConfigOps),
            Err(AdvisorError::NoAdvisor)
        ));
    }

    fn cell_of(cfg: &Config, caller: &str, difficulty: &str) -> Result<Vec<String>, AdvisorError> {
        candidate_cell_with(cfg, caller, "", difficulty, &RealConfigOps)
            .map(|c| c.entries.into_iter().map(|e| e.model).collect())
    }

    fn only(provider: &str, advisor: &str) -> Config {
        let yaml = format!("{}\n{advisor}\n", crate::config::DEFAULT_YAML);
        let mut cfg = Config::from_yaml(&yaml, "test").unwrap();
        for (name, p) in &mut cfg.providers {
            p.enabled = Some(name == provider);
        }
        cfg
    }

    #[test]
    fn automatic_fallback_uses_another_model_at_its_resolved_effort() {
        for (provider, caller, expected) in [
            ("claude", "claude-opus-5-6", "sonnet"),
            ("codex", "gpt-6.3-astra", "sol"),
            ("antigravity", "gemini-4-neon-xhigh", "helium"),
        ] {
            let cfg = only(provider, "");
            let strict = only(provider, "advisor: {who: other_company}");
            for &difficulty in DIFFICULTIES {
                let cell =
                    candidate_cell_with(&cfg, caller, "", difficulty, &RealConfigOps).unwrap();
                let (want, effort) = match (provider, difficulty) {
                    ("claude", "ultrahard") => ("fable", "xhigh"),
                    ("antigravity", _) => ("helium", "high"),
                    _ => (expected, crate::config::difficulty_effort(difficulty)),
                };
                assert_eq!(cell.entries.len(), 1);
                let e = &cell.entries[0];
                assert_eq!(e.model, want, "{caller} {difficulty}");
                assert_eq!(e.effort, effort);
                assert!(matches!(
                    cell_of(&strict, caller, difficulty),
                    Err(AdvisorError::NoAdvisor)
                ));
            }
        }
    }

    #[test]
    fn automatic_fallback_respects_exclusions_then_tries_light() {
        let cfg = only("claude", "advisor: {premium: false}");
        assert_eq!(cell_of(&cfg, "opus", "ultrahard").unwrap(), ["sonnet"]);
        let cfg = only("claude", "advisor: {models: {sonnet: false}}");
        assert_eq!(cell_of(&cfg, "opus", "medium").unwrap(), ["haiku"]);
        let mut cfg = only("codex", "");
        cfg.levels.remove("standard");
        assert_eq!(cell_of(&cfg, "astra", "low").unwrap(), ["luna"]);
    }

    #[test]
    fn a_lower_level_stands_behind_the_last_resort() {
        let cfg = only("claude", "");
        let (none, routes, _) = candidates(&cfg, "opus", "", "ultrahard", &RealConfigOps).unwrap();
        assert!(none.entries.is_empty());
        let models: Vec<Vec<&str>> = (routes.iter())
            .map(|c| c.entries.iter().map(|e| e.model.as_str()).collect())
            .collect();
        assert_eq!(models, [["fable"], ["sonnet"]]);
    }

    #[test]
    fn neither_an_alias_of_the_caller_nor_grok_can_advise() {
        let mut cfg = only("antigravity", "");
        cfg.models
            .insert("helium".into(), cfg.models["neon"].clone());
        assert!(matches!(
            cell_of(&cfg, "neon", "medium"),
            Err(AdvisorError::NoAdvisor)
        ));
        cfg.models.remove("helium");
        assert!(matches!(
            cell_of(&cfg, "neon", "medium"),
            Err(AdvisorError::NoAdvisor)
        ));

        let mut cfg = crate::providers::test_support::added(crate::config::DEFAULT_YAML, "grok");
        for (name, p) in &mut cfg.providers {
            p.enabled = Some(name == "grok");
        }
        for caller in ["grok-4.7", "opus"] {
            assert!(matches!(
                cell_of(&cfg, caller, "medium"),
                Err(AdvisorError::NoAdvisor)
            ));
        }
    }

    #[test]
    fn custom_lists_never_borrow_from_task_levels() {
        let cfg = only(
            "claude",
            "advisor: {normal: [{model: haiku}], last_resort: [{model: fable}]}",
        );
        assert_eq!(cell_of(&cfg, "opus", "medium").unwrap(), ["haiku"]);
        assert!(matches!(
            cell_of(&cfg, "haiku", "medium"),
            Err(AdvisorError::Switched(_))
        ));
        assert_eq!(cell_of(&cfg, "haiku", "ultrahard").unwrap(), ["fable"]);
    }

    #[test]
    fn custom_advisor_list_and_any_other_model_work() {
        let mut cfg = legacy_config();
        cfg.advisor.automatic = false;
        cfg.advisor.normal = vec![
            ModelEntry {
                prioritize: false,
                model: "carbon".into(),
                effort: "auto".into(),
            },
            ModelEntry {
                prioritize: false,
                model: "sonnet".into(),
                effort: "high".into(),
            },
        ];
        cfg.advisor.last_resort = vec![ModelEntry {
            prioritize: false,
            model: "fable".into(),
            effort: "auto".into(),
        }];
        // Under `other_company`, opus gets carbon only (sonnet is same company).
        assert_eq!(cell_of(&cfg, "opus", "low").unwrap(), ["carbon"]);

        // Under `any_other_model`, opus gets both carbon and sonnet, never opus itself.
        cfg.advisor.who = AdvisorWho::AnyOtherModel;
        assert_eq!(cell_of(&cfg, "opus", "low").unwrap(), ["carbon", "sonnet"]);
        assert_eq!(cell_of(&cfg, "sonnet", "low").unwrap(), ["carbon"]);
    }

    #[test]
    fn an_advisor_that_is_off_or_has_nobody_left_says_where_to_change_it() {
        let mut cfg = legacy_config();
        cfg.advisor.enabled = false;
        let off = cell_of(&cfg, "opus", "low").unwrap_err();
        assert!(matches!(off, AdvisorError::Switched(_)));
        let said = off.to_string();
        assert!(
            said.contains("switched off") && said.contains("Config > Advisor"),
            "{said}"
        );

        // User clears the advisor list: reports where to change it.
        cfg.advisor.enabled = true;
        cfg.advisor.automatic = false;
        cfg.advisor.normal.clear();
        cfg.advisor.last_resort.clear();
        let none = cell_of(&cfg, "opus", "low").unwrap_err();
        assert!(matches!(none, AdvisorError::Switched(_)), "{none}");
        assert!(none.to_string().contains("No advisor is left"), "{none}");

        // A strict company rule still needs a second provider.
        let mut plain = legacy_config();
        plain.advisor_who_explicit = true;
        for provider in ["codex", "antigravity"] {
            plain.providers.get_mut(provider).unwrap().enabled = Some(false);
        }
        assert!(matches!(
            cell_of(&plain, "opus", "low"),
            Err(AdvisorError::NoAdvisor)
        ));
    }

    #[test]
    fn a_model_that_no_config_lists_may_ask_too() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let ask = |model: &str| candidate_cell_with(&cfg, model, "", "medium", &FakeConfigOps);
        for (model, own) in [
            ("claude-novel-9", "claude"),
            ("gpt-9-novel", "codex"),
            ("gemini-9-novel", "antigravity"),
        ] {
            let cell = ask(model).unwrap();
            assert!(!cell.entries.is_empty(), "{model}");
            assert!(
                cell.entries
                    .iter()
                    .all(|e| cfg.models[&e.model].provider != own),
                "{model}"
            );
        }
        assert!(matches!(
            ask("novel-9"),
            Err(AdvisorError::InvalidRequest(_))
        ));
    }

    #[test]
    fn each_provider_that_cannot_advise_has_its_reason() {
        let mut cfg = crate::providers::test_support::added(crate::config::DEFAULT_YAML, "grok");
        let why = |cfg: &Config, caller: &str| {
            let (_, _, why) = candidates(cfg, caller, "", "medium", &RealConfigOps).unwrap();
            let reasons: Vec<_> = (why.passed_over.into_iter())
                .map(|p| (p.provider, p.reason))
                .collect();
            (why.scope, reasons)
        };
        let of = |provider: &str, reason| (provider.to_string(), reason);
        let grok = of("grok", Reason::CannotAdvise);
        assert_eq!(
            why(&cfg, "opus"),
            (
                Scope::OtherCompany,
                vec![of("claude", Reason::AskersCompany), grok.clone()]
            )
        );

        cfg.advisor.who = AdvisorWho::AnyOtherModel;
        cfg.advisor.automatic = false;
        cfg.advisor.normal = ["opus", "astra"]
            .map(|model| ModelEntry {
                prioritize: false,
                model: model.into(),
                effort: "auto".into(),
            })
            .into();
        cfg.advisor.last_resort = Vec::new();
        assert_eq!(
            why(&cfg, "opus"),
            (
                Scope::OtherModel,
                vec![
                    of("antigravity", Reason::NoAdvisor),
                    of("claude", Reason::AskersModel),
                    grok.clone()
                ]
            )
        );
        cfg.providers.get_mut("antigravity").unwrap().enabled = Some(false);
        let (_, reasons) = why(&cfg, "opus");
        assert_eq!(reasons[0], of("antigravity", Reason::SwitchedOff));
    }
}
