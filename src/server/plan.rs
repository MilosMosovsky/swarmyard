//! MCP `plan` and `status` tool implementations.

use crate::advice::{self, Advice};
use crate::chooser::ChooserStep;
use crate::config::{self, Cell, Config};
use crate::hub::{Participant, create_run_tx};
use crate::pace::{self, Assignment, Choice, Input, Output, Step, Use};
use crate::provider::{Credit, Reading};
use crate::server::{Deps, ServerError};
use crate::store::{Pending, StoreError, Tx};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct PlanInput {
    #[schemars(description = "every step of the dispatch, in order")]
    pub steps: Vec<Step>,
    #[serde(default)]
    #[schemars(description = "create a run with a mailbox and token for each step")]
    pub run: bool,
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
    pub target_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<f64>,
    pub pending_pct: f64,
    pub depleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_at: Option<Timestamp>,
    pub accounts: Vec<AccountStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProviderStatus {
    pub provider: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading_taken_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quotas: Vec<QuotaStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<Credit>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub available_credits: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StatusResult {
    pub now: Timestamp,
    pub providers: Vec<ProviderStatus>,
    pub reset_advice: Vec<Advice>,
}

pub async fn plan(deps: &Deps, input: PlanInput) -> Result<PlanResult, ServerError> {
    if input.steps.is_empty() {
        return Err(ServerError::Message(
            "plan needs at least one step".to_string(),
        ));
    }
    let cfg = (deps.config)()?;
    let cells = pace::cells(&cfg, &input.steps)?;
    let mut res = PlanResult {
        steps: Vec::new(),
        reset_advice: Vec::new(),
        stale_providers: Vec::new(),
        run_id: 0,
        coordinator_token: String::new(),
        chosen_by: String::new(),
    };

    assign(
        deps,
        &cfg,
        &input.steps,
        &cells,
        |tx, in_p, out, chosen_by| {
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
            if input.run {
                create_plan_run(tx, in_p.now, &mut res, config::provider_origin)?;
            }
            Ok(())
        },
    )
    .await
    .map_err(|e| ServerError::Message(format!("record plan: {e}")))?;

    Ok(res)
}

/// Revalidates the chooser's preferences and commits pacing and consumer records together.
/// Neither the chooser nor a CLI holds the write lock.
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
    let (prefer, chosen_by) = choose(deps, cfg, cells, steps, (deps.now)()).await;
    deps.store.write_tx(|tx| {
        let now = (deps.now)();
        let mut in_p = plan_input(tx, cfg, cells, now)?;
        in_p.prefer = prefer;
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
    for (step, token) in res.steps.iter_mut().zip(run.step_tokens) {
        step.token = token;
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
    })
}

fn plan_input<'a>(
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
    now: Timestamp,
) -> (Vec<Choice>, String) {
    let Some(build_chooser) = deps.chooser.as_ref() else {
        return (Vec::new(), "rules: no chooser".to_string());
    };
    let Some(chooser) = build_chooser(cfg) else {
        return (Vec::new(), "rules: chooser disabled in config".to_string());
    };
    let dry = match deps.store.view(|tx| {
        let in_p = plan_input(tx, cfg, cells, now)?;
        Ok::<Output, ServerError>(pace::plan_cells(&in_p, steps, cells)?)
    }) {
        Ok(out) => out,
        Err(err) => return (Vec::new(), format!("rules: {err}")),
    };
    let mut ask = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        if let Some(opts) = dry.options.get(i)
            && opts.len() > 1
        {
            ask.push(ChooserStep {
                step: i + 1,
                kind: s.kind.clone(),
                difficulty: s.difficulty.clone(),
                rule_pick: dry.assignments[i].model.clone(),
                options: opts.clone(),
            });
        }
    }
    if ask.is_empty() {
        return (
            Vec::new(),
            "rules: no step had more than one model under pace".to_string(),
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

fn advice_for(cfg: &Config, readings: &BTreeMap<String, Reading>, now: Timestamp) -> Vec<Advice> {
    let mut out = Vec::new();
    for (name, reading) in readings {
        if cfg.enabled(name) && reading.newer_err.is_empty() {
            out.extend(advice::evaluate(&cfg.reset_advice, reading, now));
        }
    }
    out
}

pub fn status(deps: &Deps) -> Result<StatusResult, ServerError> {
    let cfg = (deps.config)()?;
    let now = (deps.now)();
    deps.store.view(|tx| {
        let in_p = load_input(tx, &cfg, now)?;
        let as_p = pace::assess(&in_p);
        let reset_advice = advice_for(&cfg, &in_p.readings, now);
        let mut providers = Vec::with_capacity(cfg.providers.len());

        for name in cfg.providers.keys() {
            let state = as_p
                .providers
                .get(name)
                .map(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            let reason = as_p.reasons.get(name).cloned().unwrap_or_default();
            let mut ps = ProviderStatus {
                provider: name.clone(),
                state,
                reason,
                reading_taken_at: None,
                quotas: Vec::new(),
                credits: Vec::new(),
                available_credits: 0,
            };
            if let Some(r) = in_p.readings.get(name) {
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
                    target_pct: q.target,
                    ahead: None,
                    pending_pct: q.pending,
                    depleted: false,
                    free_at: None,
                    accounts: Vec::with_capacity(q.accounts.len()),
                };
                if q.known {
                    qs.ahead = Some(q.ahead);
                    qs.depleted = q.depleted();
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

        Ok(StatusResult {
            now,
            providers,
            reset_advice,
        })
    })
}
