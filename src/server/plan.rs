//! MCP `plan` and `status` tool implementations.

use crate::advice::{self, Advice};
use crate::chooser::{self, ChooserStep};
use crate::config::{self, Cell, Config, UsageConfig};
use crate::hub::{Participant, agent_by_token, create_run_tx};
use crate::pace::{self, Assignment, Choice, Input, Output, Step, Use};
use crate::provider::{Credit, Reading};
use crate::server::{Deps, ServerError};
use crate::stats::record::{self, NewAttempt, Owner};
use crate::store::{Pending, StoreError, Tx};
use crate::trigger::Host;
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(extend("required" = ["project", "name", "steps"]))]
pub struct PlanInput {
    #[serde(default)]
    #[schemars(description = "absolute path of the project folder the work is for")]
    pub project: String,
    #[serde(default)]
    #[schemars(
        description = "what the work is for, in a few words, such as \"Fix the login redirect\"; keep it the same when you plan the same task again"
    )]
    pub name: String,
    #[schemars(description = "every step of the dispatch, in order")]
    pub steps: Vec<PlannedStep>,
    #[serde(default)]
    #[schemars(description = "create a run with a mailbox and token for each step")]
    pub run: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[schemars(extend("required" = ["title", "kind", "difficulty"]))]
pub struct PlannedStep {
    #[serde(default)]
    #[schemars(
        description = "what this agent does, in a few words, such as \"Review the token check\"; keep it the same when the step runs again"
    )]
    pub title: String,
    #[serde(flatten)]
    pub step: Step,
}

/// What a run is for, as its coordinator said it. The user sees it while the agents work.
pub(crate) struct RunNames {
    project: PathBuf,
    name: String,
    titles: Vec<String>,
}

impl RunNames {
    pub(crate) fn of(input: &PlanInput) -> Result<Self, String> {
        let project = PathBuf::from(&input.project);
        if !project.is_absolute() || !project.is_dir() {
            return Err(format!(
                "with run=true, project must be the absolute path of the project folder, not {:?}",
                input.project
            ));
        }
        let titles = input.steps.iter().enumerate().map(|(i, s)| {
            crate::live::checked_name(&format!("the title of step {}", i + 1), &s.title)
        });
        Ok(Self {
            project: std::fs::canonicalize(&project).unwrap_or(project),
            name: crate::live::checked_name("name", &input.name)?,
            titles: titles.collect::<Result<_, _>>()?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanStep {
    #[serde(flatten)]
    pub assignment: Assignment,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanResult {
    pub steps: Vec<PlanStep>,
    pub reset_advice: Vec<Advice>,
    pub stale_providers: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub run_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub coordinator_token: String,
    pub chosen_by: String,
    /// Settings in the config file that have no effect, for the user to know.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_note: String,
    /// This session runs an older version of a model in the plan, and its own
    /// subagents would too. For the user to know.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_note: String,
}

/// Claude Code starts a subagent asked for by family name on the version its session
/// runs, and a session opened again keeps the version it had.
pub(crate) fn session_note(
    deps: &Deps,
    host: Option<Host>,
    project: &str,
    steps: &[PlanStep],
) -> String {
    let (Some(state), Some(Host::Claude), Ok(cfg)) = (&deps.state_dir, host, (deps.config)())
    else {
        return String::new();
    };
    let ids: BTreeSet<&str> = (steps.iter())
        .filter(|s| s.assignment.provider == "claude")
        .map(|s| s.assignment.cli_model_id.as_str())
        .collect();
    if ids.is_empty() {
        return String::new();
    }
    let Some(runs) = crate::session::model_of(state, Host::Claude, Path::new(project)) else {
        return String::new();
    };
    (ids.into_iter())
        .find_map(|id| cfg.older_claude(&runs, id))
        .map(|old| {
            format!(
                "This session runs on {}. Subagents you start in it with model `{}` get that version too, not {}. Tell the user, and that `/model {}` in this session changes it, or `/model {}` if it still shows the old one. Go on with the work.",
                old.runs, old.alias, old.newest, old.alias, old.newest_id
            )
        })
        .unwrap_or_default()
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
pub struct StatusInput {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AccountStatus {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
    pub used_pct: f64,
    pub line_pct: f64,
    pub ahead: f64,
    pub resets_at: Timestamp,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub inactive: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct QuotaStatus {
    pub quota: String,
    /// The long quota of this plan lasts a month, not a week.
    #[serde(default, skip_serializing_if = "is_false")]
    pub monthly: bool,
    pub target_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<f64>,
    /// How fast the rest must be used to be gone at the reset; 1 is normal speed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    pub pending_pct: f64,
    pub depleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_at: Option<Timestamp>,
    /// Set while the quota is at its limit and the provider gets no steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_until: Option<Timestamp>,
    pub accounts: Vec<AccountStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProviderStatus {
    pub provider: String,
    /// Usage can be tracked, but the planner cannot send work here.
    #[serde(default, skip_serializing_if = "is_false")]
    pub monitor_only: bool,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading_taken_at: Option<Timestamp>,
    /// The latest usage request was rate limited. Cached quotas can still be shown.
    #[serde(default, skip_serializing_if = "is_false")]
    pub usage_limited: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<QuotaStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<Credit>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub available_credits: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PriorityState {
    Active,
    Spent,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StatusResult {
    pub now: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prioritized: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_state: Option<PriorityState>,
    pub providers: Vec<ProviderStatus>,
    pub reset_advice: Vec<Advice>,
}

/// Refuses a plan that names a model the user did not name, and once a plan that
/// leaves out the one they named.
pub(crate) fn ensure_named(
    deps: &Deps,
    host: Option<Host>,
    input: &PlanInput,
) -> Result<(), ServerError> {
    let asked: Vec<&str> = (input.steps.iter())
        .map(|s| s.step.model.as_str())
        .filter(|m| !m.is_empty())
        .collect();
    let project = Some(Path::new(&input.project)).filter(|p| p.is_absolute());
    crate::session::check_named(
        deps.state_dir.as_deref(),
        &*(deps.config)()?,
        host,
        project,
        &asked,
    )
    .map_err(ServerError::Message)
}

pub async fn plan(deps: &Deps, input: PlanInput) -> Result<PlanResult, ServerError> {
    if input.steps.is_empty() {
        return Err(ServerError::Message(
            "plan needs at least one step".to_string(),
        ));
    }
    let cfg = (deps.config)()?;
    let names =
        (input.run.then(|| RunNames::of(&input)).transpose()).map_err(ServerError::Message)?;
    let steps: Vec<Step> = input.steps.into_iter().map(|s| s.step).collect();
    let cells = pace::cells(&cfg, &steps)?;
    let mut res = PlanResult {
        steps: Vec::new(),
        reset_advice: Vec::new(),
        stale_providers: Vec::new(),
        run_id: 0,
        coordinator_token: String::new(),
        chosen_by: String::new(),
        config_note: cfg.unknown_note().unwrap_or_default(),
        session_note: String::new(),
    };

    assign(deps, &cfg, &steps, &cells, |tx, in_p, out, chosen_by| {
        res.steps = out
            .assignments
            .into_iter()
            .map(|assignment| PlanStep {
                assignment,
                token: String::new(),
            })
            .collect();
        res.chosen_by = chosen_by;
        res.stale_providers = out.stale;
        res.reset_advice = advice_for(&cfg, &in_p.readings, in_p.now);
        if let Some(names) = &names {
            create_plan_run(
                tx,
                in_p.now,
                &mut res,
                names,
                &cfg.usage,
                config::provider_origin,
            )?;
        }
        Ok(())
    })
    .await
    .map_err(|e| ServerError::Message(format!("record plan: {e}")))?;

    Ok(res)
}

pub(crate) async fn assign<F>(
    deps: &Deps,
    cfg: &Config,
    steps: &[Step],
    cells: &[Cell],
    record: F,
) -> Result<(), ServerError>
where
    F: FnOnce(&Tx<'_>, &Input<'_>, Output, String) -> Result<(), ServerError>,
{
    if cells
        .iter()
        .flat_map(|c| &c.entries)
        .any(|e| cfg.local_model(&e.model))
    {
        let store = deps.store.clone();
        let cfg = cfg.clone();
        let now = (deps.now)();
        tokio::task::spawn_blocking(move || crate::provider::local::recheck(&store, &cfg, now))
            .await
            .map_err(|e| ServerError::Message(format!("check local models: {e}")))??;
    }
    assign_with_exclude(deps, cfg, steps, cells, &BTreeSet::new(), record).await
}

/// Revalidates the chooser's preferences and commits pacing and consumer records together.
/// Neither the chooser nor a CLI holds the write lock.
pub(crate) async fn assign_with_exclude<F>(
    deps: &Deps,
    cfg: &Config,
    steps: &[Step],
    cells: &[Cell],
    exclude: &BTreeSet<String>,
    record: F,
) -> Result<(), ServerError>
where
    F: FnOnce(&Tx<'_>, &Input<'_>, Output, String) -> Result<(), ServerError>,
{
    let (prefer, chosen_by) = choose(deps, cfg, cells, steps, exclude, (deps.now)()).await;
    deps.store.write_tx(|tx| {
        let now = (deps.now)();
        let mut in_p = plan_input(tx, cfg, cells, now)?;
        in_p.prefer = prefer;
        in_p.exclude = exclude.clone();
        let out = pace::plan_cells(&in_p, steps, cells)?;
        for p in &out.new_pending {
            tx.add_pending(&Pending {
                provider: p.use_est.provider.clone(),
                quota: p.use_est.quota.clone(),
                pct: p.use_est.pct,
                created_at: now,
                model: p.model.clone(),
                cell: p.cell.clone(),
            })?;
        }
        for (cell, model) in &out.cursors {
            tx.set_cursor(cell, model)?;
        }
        record(tx, &in_p, out, chosen_by)
    })
}

pub(crate) fn create_plan_run(
    tx: &Tx<'_>,
    now: Timestamp,
    res: &mut PlanResult,
    names: &RunNames,
    log: &UsageConfig,
    origin_fn: fn(&str) -> Option<&'static str>,
) -> Result<(), ServerError> {
    let mut participants = Vec::with_capacity(res.steps.len());
    for (i, step) in res.steps.iter().enumerate() {
        let Some(origin) = origin_fn(&step.assignment.provider) else {
            return Err(ServerError::Message(format!(
                "create plan run: no model origin for step {} provider {:?}",
                i + 1,
                step.assignment.provider
            )));
        };
        participants.push(Participant {
            cli_model_id: step.assignment.cli_model_id.clone(),
            model: step.assignment.model.clone(),
            origin: origin.to_string(),
        });
    }
    // The coordinator's model is outside the plan, so its metadata is unset.
    let run = create_run_tx(tx, now, &Participant::default(), &participants)
        .map_err(|e| ServerError::Message(format!("create plan run: {e}")))?;
    res.run_id = run.run_id;
    res.coordinator_token = run.coordinator_token;
    crate::live::name_run(tx, run.run_id, &names.project, &names.name)?;
    let steps = res.steps.iter_mut().zip(run.step_tokens);
    for (i, ((step, token), title)) in steps.zip(&names.titles).enumerate() {
        let (agent, _) = agent_by_token(tx, &token)
            .map_err(|e| ServerError::Message(format!("create plan run: {e}")))?;
        step.token = token;
        let (number, effort) = ((i + 1).to_string(), &step.assignment.effort);
        crate::live::describe_step(tx, run.run_id, &number, title, effort)?;
        let planned = NewAttempt {
            owner: Owner::Plan {
                run: agent.run_id,
                agent: agent.id,
            },
            number: 1,
            chosen: &step.assignment,
            at: now,
        };
        record::create(tx, log, &planned);
    }
    Ok(())
}

fn load_input<'a>(tx: &Tx<'_>, cfg: &'a Config, now: Timestamp) -> Result<Input<'a>, StoreError> {
    let readings = tx.latest_readings()?;
    let pending_rows = tx.pending()?;
    let pending = pending_rows
        .into_iter()
        .map(|p| Use {
            provider: p.provider,
            quota: p.quota,
            pct: p.pct,
            created_at: Some(p.created_at),
        })
        .collect();
    Ok(Input {
        config: cfg,
        now,
        readings,
        pending,
        cursors: HashMap::new(),
        prefer: Vec::new(),
        exclude: BTreeSet::new(),
    })
}

pub(crate) fn plan_input<'a>(
    tx: &Tx<'_>,
    cfg: &'a Config,
    cells: &[Cell],
    now: Timestamp,
) -> Result<Input<'a>, StoreError> {
    let mut in_p = load_input(tx, cfg, now)?;
    for c in cells {
        if let Some(model) = tx.cursor(&c.key)? {
            in_p.cursors.insert(c.key.clone(), model);
        }
    }
    Ok(in_p)
}

async fn choose(
    deps: &Deps,
    cfg: &Config,
    cells: &[Cell],
    steps: &[Step],
    exclude: &BTreeSet<String>,
    now: Timestamp,
) -> (Vec<Choice>, String) {
    let Some(build_chooser) = deps.chooser.as_ref() else {
        return (Vec::new(), "rules: no chooser".to_string());
    };
    let (dry, who, chooser_stopped) = match deps.store.view(|tx| {
        let mut in_p = plan_input(tx, cfg, cells, now)?;
        let state = pace::assess(&in_p);
        let stopped = |c: &config::ChooserConfig| chooser::at_limit(cfg, &state, c);
        let who = chooser::resolved(cfg, &in_p.readings, |c| !stopped(c));
        let is_stopped = who.enabled && stopped(&who);
        in_p.exclude = exclude.clone();
        Ok::<_, ServerError>((pace::plan_cells(&in_p, steps, cells)?, who, is_stopped))
    }) {
        Ok(out) => out,
        Err(err) => return (Vec::new(), format!("rules: {err}")),
    };
    let mut asking = cfg.clone();
    asking.chooser = who;
    let Some(chooser) = build_chooser(&asking) else {
        return (
            Vec::new(),
            "rules: no AI picks (switched off, or none can be used now)".to_string(),
        );
    };
    if chooser_stopped {
        return (
            Vec::new(),
            format!("rules: chooser {} is at its limit", chooser.name()),
        );
    }
    let mut ask = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        if let Some(opts) = dry.options.get(i)
            && opts.len() > 1
        {
            ask.push(ChooserStep {
                step: i + 1,
                kind: s.kind.clone(),
                description: cfg.descriptions.get(&s.kind).cloned().unwrap_or_default(),
                difficulty: s.difficulty.clone(),
                rule_pick: dry.assignments[i].model.clone(),
                options: opts.clone(),
            });
        }
    }
    if ask.is_empty() {
        return (
            Vec::new(),
            "rules: no step had more than one eligible model tied for first".to_string(),
        );
    }
    match chooser.choose(&ask).await {
        Err(err) => (
            Vec::new(),
            format!("rules: chooser {} failed ({err})", chooser.name()),
        ),
        Ok(mut picks) => {
            let mut prefer = vec![Choice::default(); steps.len()];
            for (i, slot) in prefer.iter_mut().enumerate() {
                if let Some(mut p) = picks.remove(&(i + 1)) {
                    p.by = chooser.name().to_string();
                    *slot = p;
                }
            }
            (prefer, chooser.name().to_string())
        }
    }
}

pub(crate) fn advice_for(
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    now: Timestamp,
) -> Vec<Advice> {
    let mut out = Vec::new();
    for (name, reading) in readings {
        if cfg.enabled(name) && reading.newer_err.is_empty() {
            out.extend(advice::evaluate(&cfg.reset_advice, reading, now));
        }
    }
    out
}

pub fn status(deps: &Deps) -> Result<StatusResult, ServerError> {
    let original = (deps.config)()?;
    let now = (deps.now)();
    deps.store.view(|tx| {
        let mut in_p = load_input(tx, &original, now)?;
        // Only the status snapshot gets the extra quota.
        let monitor = original.grok_monitor() == Some(true)
            && in_p.readings.contains_key(crate::provider::GROK);
        let mut cfg = original.clone();
        if monitor {
            std::sync::Arc::make_mut(&mut cfg).providers.insert(
                crate::provider::GROK.into(),
                config::ProviderConfig {
                    enabled: Some(true),
                    stale_minutes: config::DEFAULT_STALE_MINUTES,
                    ..Default::default()
                },
            );
            in_p.config = &cfg;
        }
        let as_p = pace::assess(&in_p);
        let reset_advice = advice_for(&cfg, &in_p.readings, now);
        let mut providers = Vec::with_capacity(cfg.providers.len());

        for name in cfg.providers.keys() {
            let monitor_only = monitor && name == crate::provider::GROK;
            if (name == crate::provider::GROK || crate::providers::is_local(name))
                && !cfg.enabled(name)
                && cfg.prioritized.as_ref() != Some(name)
            {
                continue;
            }
            let state = as_p.providers[name].as_str().to_string();
            let reason = as_p.reasons.get(name).cloned().unwrap_or_default();
            let mut ps = ProviderStatus {
                monitor_only,
                provider: name.clone(),
                state,
                reason,
                usage_limited: false,
                reading_taken_at: None,
                quotas: Vec::new(),
                credits: Vec::new(),
                available_credits: 0,
            };
            if let Some(r) = in_p.readings.get(name) {
                ps.usage_limited = r.usage_limited();
                ps.reading_taken_at = Some(r.taken_at);
                ps.available_credits = r.available_credits;
                ps.credits = r.credits.clone();
            }
            let mut quotas: Vec<_> = as_p
                .quotas
                .values()
                .filter(|q| q.provider == *name)
                .collect();
            quotas.sort_by(|a, b| a.quota.cmp(&b.quota));
            for q in quotas {
                let mut qs = QuotaStatus {
                    quota: q.quota.clone(),
                    monthly: (q.accounts.iter())
                        .any(|a| a.length > jiff::SignedDuration::from_hours(8 * 24)),
                    target_pct: q.target,
                    ahead: None,
                    speed: None,
                    pending_pct: q.pending,
                    depleted: false,
                    free_at: None,
                    stopped_until: q
                        .stopped_until(now)
                        .filter(|_| !ps.monitor_only && !cfg.allows_paid_usage(name)),
                    accounts: Vec::with_capacity(q.accounts.len()),
                };
                if q.known {
                    qs.ahead = Some(q.ahead);
                    qs.speed = (!ps.monitor_only).then_some(q.speed);
                    // A quota that no model is paced by, as the 5-hour one, sends no
                    // work away before its limit.
                    let paces = (cfg.models.values())
                        .any(|m| m.provider == *name && m.quotas.contains(&q.quota));
                    qs.depleted = !monitor_only && paces && q.depleted();
                    if qs.depleted {
                        qs.free_at = q.free_at(now);
                    }
                }
                for a in &q.accounts {
                    qs.accounts.push(AccountStatus {
                        account: a.account.clone(),
                        used_pct: a.used,
                        line_pct: a.line,
                        ahead: a.ahead,
                        resets_at: a.resets_at,
                        stale: a.stale,
                        inactive: a.inactive,
                    });
                }
                ps.quotas.push(qs);
            }
            providers.push(ps);
        }

        let priority_state = cfg.prioritized.as_deref().map(|name| {
            if (monitor && name == crate::provider::GROK)
                || as_p.providers.get(name) == Some(&pace::ProviderState::Unavailable)
            {
                return PriorityState::Unavailable;
            }
            // A local server is checked when work for it starts.
            let unchecked = crate::providers::is_local(name)
                && matches!(
                    as_p.providers.get(name),
                    None | Some(pace::ProviderState::Unknown)
                );
            let hold = cfg
                .models
                .iter()
                .filter(|(_, m)| m.provider == name && m.model_use == config::ModelUse::Tasks)
                .filter(|(id, _)| {
                    unchecked
                        || pace::select::unread_backup(&as_p, &cfg, id).is_none()
                        || pace::select::may_run_unread(&cfg, &in_p.readings, name)
                })
                .map(|(id, _)| pace::select::priority_hold(&as_p, &cfg, id).is_some())
                .min();
            match hold {
                None => PriorityState::Unavailable,
                Some(false) => PriorityState::Active,
                Some(true) => PriorityState::Spent,
            }
        });
        // A spent or unavailable priority sends nothing here.
        let first =
            (cfg.prioritized.as_deref()).filter(|_| priority_state == Some(PriorityState::Active));
        pace::select::sort_by_next_work(&as_p, &cfg, &in_p.readings, first, &mut providers, |p| {
            (&p.provider, p.monitor_only)
        });
        Ok(StatusResult {
            now,
            priority_state,
            prioritized: cfg.prioritized.clone(),
            providers,
            reset_advice,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BoxFuture;
    use crate::chooser::{Chooser, ChooserError, ChooserStep};
    use crate::provider::claude::QUOTA_FIVE_HOUR;
    use crate::provider::{QUOTA_WEEKLY, ReadingStatus, Window};
    use crate::server::{ToolMode, fixed_config};
    use crate::store::Store;
    use jiff::SignedDuration;
    use std::sync::{Arc, Mutex};

    fn plan_only(steps: Vec<Step>) -> PlanInput {
        let steps = steps.into_iter().map(|step| PlannedStep {
            title: String::new(),
            step,
        });
        PlanInput {
            project: String::new(),
            name: String::new(),
            steps: steps.collect(),
            run: false,
        }
    }

    struct SpyChooser {
        asked: Arc<Mutex<Vec<ChooserStep>>>,
        pick_model: Option<String>,
    }

    impl Chooser for SpyChooser {
        fn name(&self) -> &str {
            "spy-ai"
        }

        fn choose<'a>(
            &'a self,
            steps: &'a [ChooserStep],
        ) -> BoxFuture<'a, Result<HashMap<usize, Choice>, ChooserError>> {
            let asked = Arc::clone(&self.asked);
            let pick_model = self.pick_model.clone();
            Box::pin(async move {
                asked.lock().unwrap().extend(steps.iter().cloned());
                let mut out = HashMap::new();
                for s in steps {
                    let model = pick_model
                        .clone()
                        .unwrap_or_else(|| s.options.last().unwrap().model.clone());
                    out.insert(
                        s.step,
                        Choice {
                            model,
                            reason: "spy".to_string(),
                            by: String::new(),
                            rejected: false,
                        },
                    );
                }
                Ok(out)
            })
        }
    }

    fn test_deps(
        cfg: Config,
        now: Timestamp,
        readings: Vec<Reading>,
        chooser: Option<Arc<dyn Chooser>>,
    ) -> Deps {
        let store = Store::open_memory().unwrap();
        for r in &readings {
            store.save_reading(r).unwrap();
        }
        Deps {
            codex_advisor_available: None,
            config: fixed_config(cfg),
            store,
            now: Arc::new(move || now),
            chooser: chooser.map(|c| {
                Arc::new(move |_: &Config| Some(Arc::clone(&c)))
                    as Arc<dyn Fn(&Config) -> Option<Arc<dyn Chooser>> + Send + Sync>
            }),
            start_advisor: None,
            mode: ToolMode::Full,
            state_dir: None,
        }
    }

    fn week_reading(
        provider: &str,
        quota: &str,
        used_pct: f64,
        days_left: f64,
        now: Timestamp,
    ) -> Reading {
        let left = SignedDuration::try_from_secs_f64(days_left * 86_400.0).unwrap();
        Reading {
            provider: provider.to_string(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![Window {
                quota: quota.to_string(),
                account: String::new(),
                used_pct,
                resets_at: now + left,
                length: SignedDuration::from_hours(7 * 24),
                read_at: now,
                ok: true,
                active: true,
            }],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        }
    }

    #[tokio::test]
    async fn chooser_skips_single_candidate_and_only_sees_speed_tie_in_batch() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let mut cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        cfg.pending_estimates.insert("medium".to_string(), 1.5);

        // Step 1 starts with codex (1.435x: 79.5% used, 1d left) >0.10 faster than antigravity
        // (1.26x: 82% used, 1d left). Pending (1.5% per step = 0.105x) drops codex to 1.330x,
        // inside the 0.10 tie from step 2 onward!
        let readings = vec![
            week_reading("codex", QUOTA_WEEKLY, 79.5, 1.0, now),
            week_reading("antigravity", "gemini", 82.0, 1.0, now),
            week_reading("claude", QUOTA_WEEKLY, 90.0, 3.5, now),
        ];

        // 1. Single-step call where only codex is in the tie -> chooser is NOT called.
        let asked_one = Arc::new(Mutex::new(Vec::new()));
        let spy_one = Arc::new(SpyChooser {
            asked: Arc::clone(&asked_one),
            pick_model: None,
        });
        let deps_one = test_deps(cfg.clone(), now, readings.clone(), Some(spy_one));
        let res_one = plan(
            &deps_one,
            plan_only(vec![Step {
                kind: "implementation".to_string(),
                difficulty: "medium".to_string(),
                ..Step::default()
            }]),
        )
        .await
        .unwrap();
        assert!(asked_one.lock().unwrap().is_empty());
        assert_eq!(res_one.steps[0].assignment.model, "sol");
        assert!(res_one.chosen_by.starts_with("rules:"));

        // 2. Batch of 3 steps: step 1 has only `sol` (not sent to chooser), while steps 2..=3
        // drop `sol` into the tie and offer both `sol` and antigravity models with `speed`.
        let asked_batch = Arc::new(Mutex::new(Vec::new()));
        let spy_batch = Arc::new(SpyChooser {
            asked: Arc::clone(&asked_batch),
            pick_model: Some("hydrogen".to_string()),
        });
        let deps_batch = test_deps(cfg.clone(), now, readings.clone(), Some(spy_batch));
        let res_batch = plan(
            &deps_batch,
            plan_only(vec![
                Step {
                    kind: "implementation".to_string(),
                    difficulty: "medium".to_string(),
                    ..Step::default()
                };
                3
            ]),
        )
        .await
        .unwrap();
        let asked = asked_batch.lock().unwrap().clone();
        assert!(
            asked.iter().all(|s| s.step >= 2),
            "step 1 was single-candidate: {asked:?}"
        );
        assert!(!asked.is_empty());
        for s in asked.iter() {
            let max_sp = s.options.iter().map(|o| o.speed).fold(0.0_f64, f64::max);
            assert!(
                s.options.iter().all(|o| max_sp - o.speed <= 0.101),
                "all chooser options must be within 0.10 of max speed: {:?}",
                s.options
            );
        }
        assert_eq!(res_batch.steps[0].assignment.model, "sol");

        // 3. Even if chooser returns an out-of-tie model ("sonnet" on step 2), plan rejects it.
        let spy_wrong = Arc::new(SpyChooser {
            asked: Arc::new(Mutex::new(Vec::new())),
            pick_model: Some("sonnet".to_string()),
        });
        let deps_wrong = test_deps(cfg, now, readings, Some(spy_wrong));
        let res_wrong = plan(
            &deps_wrong,
            plan_only(vec![
                Step {
                    kind: "implementation".to_string(),
                    difficulty: "medium".to_string(),
                    ..Step::default()
                };
                2
            ]),
        )
        .await
        .unwrap();
        assert_ne!(res_wrong.steps[1].assignment.model, "sonnet");
        assert!(
            res_wrong.steps[1]
                .assignment
                .reason
                .contains("was not an option")
        );
    }

    #[test]
    fn a_refusal_keeps_the_last_measurement_and_its_original_time() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let mut good = week_reading(
            "claude",
            QUOTA_WEEKLY,
            51.0,
            3.0,
            now - SignedDuration::from_mins(14),
        );
        good.login = "a".into();
        let refused = Reading {
            status: ReadingStatus::Failed,
            err: "GET example returned HTTP 429 Too Many Requests".into(),
            taken_at: now,
            windows: vec![],
            ..good.clone()
        };
        let latest = |readings| {
            status(&test_deps(cfg.clone(), now, readings, None))
                .unwrap()
                .providers
                .into_iter()
                .find(|p| p.provider == "claude")
                .unwrap()
        };
        let cached = latest(vec![good.clone(), refused.clone()]);
        assert!(cached.usage_limited);
        assert_eq!(cached.reading_taken_at, Some(good.taken_at));
        assert_eq!(cached.quotas[0].accounts[0].used_pct, 51.0);
        let cold = latest(vec![refused.clone()]);
        assert!(cold.usage_limited && cold.quotas.is_empty());
        let mixed = Reading {
            err: format!("{}; account b: sign in again", refused.err),
            ..refused
        };
        assert!(!latest(vec![good, mixed]).usage_limited);
    }

    #[test]
    fn status_includes_speed_and_preserves_fields() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let readings = vec![week_reading("codex", QUOTA_WEEKLY, 20.0, 3.0, now)];
        let deps = test_deps(cfg, now, readings, None);

        let st = status(&deps).unwrap();
        assert!(
            serde_json::to_value(&st)
                .unwrap()
                .get("prioritized")
                .is_none()
        );
        let codex = st.providers.iter().find(|p| p.provider == "codex").unwrap();
        assert_eq!(codex.quotas.len(), 1);
        let q = &codex.quotas[0];
        assert!((q.speed.unwrap() - 1.866_667).abs() < 1e-4);
        assert!(q.ahead.is_some());

        // Also check JSON shape contains `speed` alongside all existing QuotaStatus fields.
        let val = serde_json::to_value(&st).unwrap();
        let q_json = val["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "codex")
            .unwrap()["quotas"][0]
            .as_object()
            .unwrap();
        for key in [
            "quota",
            "target_pct",
            "ahead",
            "speed",
            "pending_pct",
            "depleted",
            "accounts",
        ] {
            assert!(q_json.contains_key(key), "missing {key}");
        }

        // Unknown provider omits speed cleanly.
        let claude = st
            .providers
            .iter()
            .find(|p| p.provider == "claude")
            .unwrap();
        assert!(claude.quotas.is_empty());
    }

    /// A week of `provider` with `used` percent gone, `ahead` points past the pace
    /// line of a quota that may be used up to `target`.
    fn paced(provider: &str, used: f64, ahead: f64, target: f64, now: Timestamp) -> Reading {
        let quota = if provider == "antigravity" {
            "gemini"
        } else {
            QUOTA_WEEKLY
        };
        let elapsed = (used - ahead) / target;
        week_reading(provider, quota, used, 7.0 * (1.0 - elapsed), now)
    }

    fn with_five_hours(mut reading: Reading, used: f64, now: Timestamp) -> Reading {
        let mut short = reading.windows[0].clone();
        short.quota = QUOTA_FIVE_HOUR.into();
        short.used_pct = used;
        short.length = SignedDuration::from_hours(5);
        short.resets_at = now + SignedDuration::from_hours(4);
        reading.windows.push(short);
        reading
    }

    /// The order of `status`, after checking it against routing: the first gets the
    /// next step, the second gets it when the first is gone, and so on.
    fn line(cfg: &Config, readings: Vec<Reading>, now: Timestamp) -> Vec<String> {
        let deps = test_deps(cfg.clone(), now, readings, None);
        let order: Vec<String> = (status(&deps).unwrap().providers.into_iter())
            .map(|p| p.provider)
            .collect();
        let step = [Step {
            kind: "implementation".into(),
            difficulty: "low".into(),
            ..Step::default()
        }];
        let mut gone = BTreeSet::new();
        for next in &order {
            let mut input = deps.store.view(|tx| load_input(tx, cfg, now)).unwrap();
            input.exclude = gone.clone();
            let Ok(picked) = pace::plan(&input, &step) else {
                break;
            };
            // Providers never read are displayed separately at the end.
            if picked.assignments[0].fallback
                && !input.readings.contains_key(&picked.assignments[0].provider)
            {
                break;
            }
            assert_eq!(&picked.assignments[0].provider, next, "{order:?}");
            gone.insert(next.clone());
        }
        order
    }

    #[test]
    fn the_one_with_room_leads_however_soon_its_five_hours_may_fill() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = crate::providers::test_support::added(config::DEFAULT_YAML, "grok");
        let readings = vec![
            paced("codex", 26.0, 14.6, 100.0, now),
            paced("antigravity", 30.0, 16.5, 100.0, now),
            with_five_hours(paced("claude", 19.0, -12.3, 90.0, now), 31.0, now),
        ];
        let order = line(&cfg, readings, now);
        assert_eq!(order[0], "claude", "{order:?}");
        assert_eq!(order[3], "grok");
    }

    #[test]
    fn all_ahead_of_pace_stand_as_routing_falls_back_to_them() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = crate::providers::test_support::added(config::DEFAULT_YAML, "grok");
        let readings = vec![
            paced("claude", 70.0, 20.0, 90.0, now),
            paced("codex", 30.0, 15.0, 100.0, now),
            paced("antigravity", 60.0, 15.0, 100.0, now),
            // A backup with room goes before a main provider without.
            paced("grok", 20.0, -20.0, 100.0, now),
        ];
        assert_eq!(
            line(&cfg, readings.clone(), now),
            ["grok", "codex", "antigravity", "claude"]
        );
        let ahead = (readings.into_iter().take(3))
            .chain([paced("grok", 20.0, 10.0, 100.0, now)])
            .collect();
        assert_eq!(
            line(&cfg, ahead, now),
            ["codex", "antigravity", "claude", "grok"]
        );
    }

    #[test]
    fn room_comes_before_ahead_of_pace_and_that_before_the_limit() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(config::DEFAULT_YAML, "default").unwrap();
        let mut codex = paced("codex", 100.0, 40.0, 100.0, now);
        let mut claude = with_five_hours(paced("claude", 10.0, -40.0, 90.0, now), 100.0, now);
        let antigravity = paced("antigravity", 60.0, 20.0, 100.0, now);
        assert_eq!(
            line(
                &cfg,
                vec![codex.clone(), claude.clone(), antigravity.clone()],
                now
            ),
            // The five hours of Claude are full, and they reset before the week of Codex.
            ["antigravity", "claude", "codex"]
        );

        // An old reading still paces a main provider, so it keeps its place.
        claude.windows.pop();
        let old = now - SignedDuration::from_hours(3);
        claude.taken_at = old;
        claude.windows[0].read_at = old;
        codex.status = ReadingStatus::Failed;
        codex.err = "timeout".into();
        codex.windows.clear();
        assert_eq!(
            line(&cfg, vec![codex, claude, antigravity], now),
            ["claude", "antigravity", "codex"]
        );
    }

    #[test]
    fn a_priority_leads_only_while_it_sends_work() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(config::DEFAULT_YAML, "default").unwrap();
        let cfg = crate::priority::applied(&cfg, "claude");
        let others = [
            paced("codex", 20.0, -20.0, 100.0, now),
            paced("antigravity", 60.0, 20.0, 100.0, now),
        ];
        let with = |claude: Option<Reading>| {
            let readings = others.iter().cloned().chain(claude).collect();
            line(&cfg, readings, now)
        };
        // It need not keep to the pace.
        let ahead = paced("claude", 70.0, 30.0, 90.0, now);
        assert_eq!(
            with(Some(ahead.clone())),
            ["claude", "codex", "antigravity"]
        );
        let full = with_five_hours(ahead, 100.0, now);
        assert_eq!(with(Some(full)), ["codex", "antigravity", "claude"]);
        assert_eq!(with(None), ["codex", "antigravity", "claude"]);
    }

    #[test]
    fn spent_star_cannot_lead_even_within_pace_slack() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(config::DEFAULT_YAML, "default").unwrap();
        let cfg = crate::priority::applied(&cfg, "claude");
        let readings = vec![
            paced("claude", 90.0, 0.9, 90.0, now),
            paced("codex", 60.0, 10.0, 100.0, now),
            paced("antigravity", 100.0, 40.0, 100.0, now),
        ];
        assert_eq!(line(&cfg, readings, now)[0], "codex");
    }

    #[test]
    fn level_priority_can_lead_even_ahead_of_pace() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let mut cfg = Config::from_yaml(config::DEFAULT_YAML, "default").unwrap();
        for entry in cfg.levels.values_mut().flatten() {
            entry.prioritize = cfg.models[&entry.model].provider == "claude";
        }
        let readings = vec![
            paced("claude", 70.0, 30.0, 90.0, now),
            paced("codex", 20.0, -20.0, 100.0, now),
            paced("antigravity", 60.0, 20.0, 100.0, now),
        ];
        assert_eq!(line(&cfg, readings, now)[0], "claude");
    }

    #[test]
    fn runnable_fallback_precedes_a_hard_limit() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(config::DEFAULT_YAML, "default")
            .unwrap()
            .with_missing(["antigravity".into()].into());
        let mut failed = paced("codex", 20.0, -20.0, 100.0, now);
        failed.status = ReadingStatus::Failed;
        failed.err = "timeout".into();
        failed.windows.clear();
        let readings = vec![paced("claude", 95.0, 40.0, 90.0, now), failed];
        assert_eq!(
            line(&cfg, readings, now),
            ["codex", "claude", "antigravity"]
        );
    }

    #[test]
    fn status_puts_the_users_provider_first_and_names_it() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let now = Timestamp::now();
        let readings = vec![
            week_reading("codex", QUOTA_WEEKLY, 20.0, 3.0, now),
            week_reading("claude", QUOTA_WEEKLY, 80.0, 3.0, now),
        ];
        let cfg = crate::priority::applied(&cfg, "claude");
        let st = status(&test_deps(cfg, now, readings, None)).unwrap();
        assert_eq!(st.providers[0].provider, "claude");
        assert_eq!(serde_json::to_value(&st).unwrap()["prioritized"], "claude");
    }

    #[test]
    fn priority_status_uses_the_same_quotas_as_routing() {
        let now = Timestamp::now();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let mut cfg = crate::priority::applied(&cfg, "claude");
        let show = |cfg: &Config, reading| {
            status(&test_deps(cfg.clone(), now, vec![reading], None)).unwrap()
        };
        let mut reading = week_reading("claude", QUOTA_WEEKLY, 20.0, 3.0, now);
        let mut short = reading.windows[0].clone();
        short.quota = QUOTA_FIVE_HOUR.into();
        short.used_pct = 100.0;
        reading.windows.push(short);
        assert_eq!(
            show(&cfg, reading.clone()).priority_state,
            Some(PriorityState::Spent)
        );
        cfg.providers.get_mut("claude").unwrap().allow_paid_usage = true;
        assert_eq!(
            show(&cfg, reading.clone()).priority_state,
            Some(PriorityState::Active)
        );
        for m in cfg.models.values_mut().filter(|m| m.provider == "claude") {
            m.quotas = vec!["monthly".into()];
        }
        reading.windows[1].quota = "monthly".into();
        assert_eq!(
            show(&cfg, reading.clone()).priority_state,
            Some(PriorityState::Spent)
        );
        reading.windows[1].active = false;
        assert_eq!(
            show(&cfg, reading).priority_state,
            Some(PriorityState::Active)
        );
    }

    #[test]
    fn priority_pauses_when_backup_quota_is_unreadable() {
        let cfg = crate::providers::test_support::added(config::DEFAULT_YAML, "grok");
        let cfg = crate::priority::applied(&cfg, "grok");
        let now = Timestamp::now();
        let show = |readings| {
            status(&test_deps(cfg.clone(), now, readings, None))
                .unwrap()
                .priority_state
        };
        let good = week_reading("grok", QUOTA_WEEKLY, 20.0, 3.0, now);
        let mut failed = good.clone();
        failed.status = ReadingStatus::Failed;
        failed.err = "reader unavailable".into();
        failed.windows.clear();
        assert_eq!(show(vec![]), Some(PriorityState::Unavailable));
        let missing = week_reading("grok", "monthly", 20.0, 3.0, now);
        assert_eq!(show(vec![missing]), Some(PriorityState::Unavailable));
        let spent = week_reading("grok", QUOTA_WEEKLY, 100.0, 3.0, now);
        assert_eq!(show(vec![spent]), Some(PriorityState::Spent));
        assert_eq!(show(vec![good.clone()]), Some(PriorityState::Active));
        let mut off = cfg.clone();
        off.providers.get_mut("grok").unwrap().enabled = Some(false);
        let mut unmonitored = off.clone();
        unmonitored.app.monitor_grok = false;
        for paused in [
            off.clone(),
            unmonitored,
            cfg.clone().with_missing(["grok".into()].into()),
        ] {
            let snapshot = status(&test_deps(paused, now, vec![], None)).unwrap();
            assert_eq!(snapshot.priority_state, Some(PriorityState::Unavailable));
            assert_eq!(snapshot.providers[0].provider, "grok");
            assert_eq!(snapshot.providers[0].state, "unavailable");
        }
        let snapshot = status(&test_deps(off, now, vec![good.clone()], None)).unwrap();
        assert_eq!(snapshot.priority_state, Some(PriorityState::Unavailable));
        assert!(snapshot.providers[0].monitor_only);
        assert_eq!(show(vec![good, failed]), Some(PriorityState::Unavailable));
    }

    #[test]
    fn priority_stays_on_an_unread_backup_that_is_alone() {
        let cfg = crate::providers::test_support::added(config::DEFAULT_YAML, "grok");
        let main = ["claude", "codex", "antigravity"].map(String::from);
        let cfg = crate::priority::applied(&cfg.with_missing(main.into()), "grok");
        let now = Timestamp::now();
        let show = |readings| {
            status(&test_deps(cfg.clone(), now, readings, None))
                .unwrap()
                .priority_state
        };
        assert_eq!(show(vec![]), Some(PriorityState::Active));
        let mut failed = week_reading("grok", QUOTA_WEEKLY, 20.0, 3.0, now);
        failed.status = ReadingStatus::Failed;
        failed.windows.clear();
        failed.err = "Grok is managed by your team. Its quota cannot be read".into();
        assert_eq!(show(vec![failed.clone()]), Some(PriorityState::Active));
        failed.err =
            "Grok is not signed in. Sign in to a personal plan in the Grok CLI to see usage".into();
        assert_eq!(show(vec![failed.clone()]), Some(PriorityState::Unavailable));
        failed.status = ReadingStatus::Unavailable;
        failed.err = "Swarmyard cannot run Grok with an API key".into();
        assert_eq!(show(vec![failed]), Some(PriorityState::Unavailable));
    }

    #[test]
    fn a_disabled_or_missing_provider_keeps_a_clearable_star() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let mut off = cfg.clone();
        off.providers.get_mut("claude").unwrap().enabled = Some(false);
        for cfg in [off, cfg.with_missing(["claude".into()].into())] {
            let cfg = crate::priority::applied(&cfg, "claude");
            assert_eq!(cfg.prioritized(), None);
            let now = Timestamp::now();
            let codex = week_reading("codex", QUOTA_WEEKLY, 20.0, 3.0, now);
            let st = status(&test_deps(cfg, now, vec![codex], None)).unwrap();
            assert_eq!(st.prioritized.as_deref(), Some("claude"));
            assert_eq!(st.priority_state, Some(PriorityState::Unavailable));
            // A priority that sends no work does not lead the list.
            assert_eq!(st.providers[0].provider, "codex");
        }
    }

    #[test]
    fn a_five_hour_window_used_fast_is_not_shown_as_sending_work_away() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let show = |weekly: f64, five: f64| {
            let mut reading = week_reading("claude", QUOTA_WEEKLY, weekly, 3.0, now);
            let mut short = reading.windows[0].clone();
            short.quota = "five_hour".to_string();
            short.length = SignedDuration::from_hours(5);
            short.resets_at = now + SignedDuration::from_mins(288);
            short.used_pct = five;
            reading.windows.push(short);
            let st = status(&test_deps(cfg.clone(), now, vec![reading], None)).unwrap();
            let claude = st.providers.into_iter().find(|p| p.provider == "claude");
            let quotas = claude.unwrap().quotas.into_iter();
            quotas
                .map(|q| (q.quota, q.depleted, q.stopped_until.is_some()))
                .collect::<Vec<_>>()
        };
        let is = |five: (bool, bool), weekly: bool| {
            vec![
                ("five_hour".to_string(), five.0, five.1),
                (QUOTA_WEEKLY.to_string(), weekly, false),
            ]
        };
        // 4% of the five hours have passed.
        assert_eq!(show(20.0, 6.0), is((false, false), false));
        assert_eq!(show(20.0, 100.0), is((false, true), false));
        assert_eq!(show(80.0, 6.0), is((false, false), true));
    }

    #[tokio::test]
    async fn a_five_hour_window_used_fast_keeps_its_provider_until_the_limit() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        // 4% of the five hours have passed. Claude is the furthest behind its week.
        for (five, goes_to_claude) in [(6.0, true), (50.0, true), (100.0, false)] {
            let mut claude = week_reading("claude", QUOTA_WEEKLY, 5.0, 1.0, now);
            let mut short = claude.windows[0].clone();
            short.quota = "five_hour".to_string();
            short.length = SignedDuration::from_hours(5);
            short.resets_at = now + SignedDuration::from_mins(288);
            short.used_pct = five;
            claude.windows.push(short);
            let codex = week_reading("codex", QUOTA_WEEKLY, 60.0, 1.0, now);
            let gemini = week_reading("antigravity", "gemini", 60.0, 1.0, now);
            let deps = test_deps(cfg.clone(), now, vec![claude, codex, gemini], None);
            let out = plan(
                &deps,
                plan_only(vec![Step {
                    kind: "implementation".to_string(),
                    difficulty: "medium".to_string(),
                    ..Step::default()
                }]),
            )
            .await;
            let step = &out.unwrap().steps[0];
            assert_eq!(
                step.assignment.provider == "claude",
                goes_to_claude,
                "{five}%: {step:?}"
            );
        }
    }

    #[test]
    fn providers_stand_in_the_order_they_get_work() {
        let now: Timestamp = "2026-12-18T13:06:00Z".parse().unwrap();
        let order = |readings: Vec<Reading>| {
            let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
            let st = status(&test_deps(cfg, now, readings, None)).unwrap();
            let names: Vec<_> = st.providers.into_iter().map(|p| p.provider).collect();
            names.join(" ")
        };
        let claude = |used, days| week_reading("claude", QUOTA_WEEKLY, used, days, now);
        let codex = |used, days| week_reading("codex", QUOTA_WEEKLY, used, days, now);
        let agy = |used, days| week_reading("antigravity", "gemini", used, days, now);

        // The real numbers of that day: 1.41x and 1.43x are equal, so the least used leads.
        let day = vec![codex(54.0, 3.37), agy(38.2, 3.02), claude(11.0, 4.37)];
        assert_eq!(order(day), "claude antigravity codex");
        // Clearly more urgent beats less used.
        let urgent = vec![claude(11.0, 4.37), agy(38.2, 1.5), codex(54.0, 3.37)];
        assert_eq!(order(urgent), "antigravity claude codex");
        // At its limit: after every provider that can work, before one with no reading.
        assert_eq!(
            order(vec![claude(99.0, 0.5), codex(54.0, 3.37)]),
            "codex claude antigravity"
        );
    }

    #[test]
    fn backups_without_a_current_reading_and_monitored_ones_stand_low() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let mut cfg = crate::providers::test_support::added(config::DEFAULT_YAML, "grok");
        let codex = paced("codex", 100.0, 40.0, 100.0, now);
        let mut grok = paced("grok", 20.0, -20.0, 100.0, now);
        let old = now - SignedDuration::from_hours(3);
        (grok.taken_at, grok.windows[0].read_at) = (old, old);
        // Routing takes an old reading of a backup for none.
        assert_eq!(
            line(&cfg, vec![codex.clone(), grok], now),
            ["codex", "grok", "antigravity", "claude"]
        );

        cfg.providers.get_mut("grok").unwrap().enabled = Some(false);
        let grok = paced("grok", 20.0, -20.0, 100.0, now);
        assert_eq!(
            line(&cfg, vec![codex, grok], now),
            ["codex", "grok", "antigravity", "claude"]
        );
    }

    #[tokio::test]
    async fn a_planned_step_has_a_row_with_its_reason_and_is_no_run_until_it_starts() {
        use crate::hub::test_support::attempts;
        use crate::pace::why::{Cause, Why};
        let now = Timestamp::now();
        let dir = tempfile::tempdir().unwrap();
        for (run, enabled) in [(true, true), (false, true), (true, false)] {
            let mut cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
            cfg.usage.enabled = enabled;
            let deps = test_deps(cfg, now, vec![], None);
            let step = |model: &str| Step {
                kind: "review".into(),
                difficulty: "medium".into(),
                model: model.into(),
                ..Step::default()
            };
            let mut input = plan_only(vec![step("opus"), step("sol")]);
            for step in &mut input.steps {
                step.title = "Look".into();
            }
            input.project = dir.path().to_string_lossy().into();
            (input.name, input.run) = ("Look at it".into(), run);
            let planned = plan(&deps, input).await.unwrap();
            let rows = deps.store.view(attempts).unwrap();
            assert_eq!(rows.len(), if run && enabled { 2 } else { 0 });
            for (row, step) in rows.iter().zip(&planned.steps) {
                let hub = crate::hub::Hub::with_system_clock(deps.store.clone());
                assert_eq!(row.agent, Some(hub.resolve(&step.token).unwrap().id()));
                assert_eq!((row.source.as_str(), row.number), ("plan", 1));
                assert_eq!((row.kind.as_str(), row.started), ("review", None));
                assert_eq!(row.outcome, "");
            }
            let whys: Vec<String> = deps
                .store
                .view(|tx| {
                    let mut stmt = tx.conn().prepare("SELECT why_json FROM attempts")?;
                    let whys = stmt.query_map([], |r| r.get(0))?;
                    Ok::<_, StoreError>(whys.collect::<Result<_, _>>()?)
                })
                .unwrap();
            for (why, step) in whys.iter().zip(&planned.steps) {
                let why: Why = serde_json::from_str(why).unwrap();
                assert_eq!(why, step.assignment.why);
                assert_ne!(why.cause, Cause::Unrecorded);
            }
        }
    }

    #[test]
    fn a_starred_local_model_that_was_not_checked_yet_is_not_paused() {
        let (cfg, _server) = crate::providers::test_support::with_local_server();
        let cfg = crate::priority::applied(&cfg, "opencode");
        let now = Timestamp::now();
        let codex = week_reading("codex", QUOTA_WEEKLY, 20.0, 3.0, now);
        let st = status(&test_deps(cfg, now, vec![codex], None)).unwrap();
        assert_eq!(st.priority_state, Some(PriorityState::Active));
        assert_eq!(st.providers[0].provider, "opencode");
    }

    #[tokio::test]
    async fn local_plan_requires_a_name_and_checks_the_chosen_server_again() {
        let (cfg, server) = crate::providers::test_support::with_local_server();
        let now = Timestamp::now();
        let mut deps = test_deps(cfg, now, vec![], None);
        let ask = |model: &str| {
            plan_only(vec![Step {
                kind: "triage".into(),
                difficulty: "low".into(),
                model: model.into(),
                ..Default::default()
            }])
        };
        let why = plan(&deps, ask("")).await.unwrap_err().to_string();
        assert!(why.contains("read-only"), "{why}");
        let result = plan(&deps, ask("toy")).await.unwrap();
        let a = &result.steps[0].assignment;
        assert_eq!(a.wrapper, "opencode-wrapper");
        assert!(
            a.reason.contains("no quota") && !a.reason.contains("pace"),
            "{}",
            a.reason
        );
        assert!(result.stale_providers.is_empty());
        let local = &status(&deps).unwrap().providers[0];
        assert_eq!(local.state, "no_quota");
        assert!(local.quotas.is_empty());
        drop(server);
        // A request looks again at once, however fresh the last reading is.
        deps.now = Arc::new(move || now + SignedDuration::from_secs(1));
        let why = plan(&deps, ask("opencode")).await.unwrap_err().to_string();
        assert!(why.contains("does not answer"), "{why}");
        assert_eq!(status(&deps).unwrap().providers[0].state, "unavailable");
    }
}
