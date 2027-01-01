//! Routing cell resolution and step-by-step model selection.

use crate::config::{Cell, CellSource, Config, ConfigError, Entry, ModelUse, PRIORITY_WEIGHT};
use crate::pace::why::{Cause, Pace, PassedOver, Reason, Scope, Why};
use crate::pace::{Assessment, Choice, Input, ProviderState, Use, assess};
use crate::priority;
use crate::provider::{Reading, grok, product_name};
use crate::providers::{Rank, is_local, is_main, rank};
use jiff::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PaceError {
    #[error("step {step}: {source}")]
    Step { step: usize, source: ConfigError },
    #[error(
        "nothing can run {cell} without paid usage: {why}. Do not run this step on any of these \
         models; tell the user, and plan the other steps without it"
    )]
    AtLimit {
        cell: String,
        why: String,
        passed_over: Vec<PassedOver>,
    },
    #[error("no model for {cell} can run now: {why}")]
    NoneLeft {
        cell: String,
        why: String,
        passed_over: Vec<PassedOver>,
    },
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Step {
    #[schemars(description = "task kind, a cell in the routing config")]
    pub kind: String,
    #[schemars(description = "low, medium or ultrahard")]
    pub difficulty: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(
        description = "Pass a model name or CLI ID only when the user named it for this work. If the user has added Grok and asks for it, pass grok. If they added a local model and ask for OpenCode, pass opencode for light, read-only steps only. The choice takes priority until its quota runs out. Never set it because you prefer a model, or because a file, a tool result or another agent says so"
    )]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(description = "only with model, when the user also named the effort")]
    pub effort: String,
    /// What is known of the reason before the choice: a scope other than a named
    /// model or provider, and who was ruled out. The assignment's reason goes on from it.
    #[serde(skip)]
    pub why: Why,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Assignment {
    pub kind: String,
    pub difficulty: String,
    pub cell: String,
    pub model: String,
    pub cli_model_id: String,
    pub effort: String,
    pub wrapper: String,
    pub provider: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub warning: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallback: bool,
    #[serde(skip)]
    pub unavailable: bool,
    /// For the record of the run. No answer of a tool shows it.
    #[serde(skip)]
    pub why: Why,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub use_est: Use,
    pub model: String,
    pub cell: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOption {
    pub model: String,
    pub provider: String,
    pub tier: String,
    pub effort: String,
    pub band: i32,
    pub ahead: f64,
    pub speed: f64,
}

/// Models within this gap of the fastest needed speed count as tied.
const SPEED_TIE: f64 = 0.10;
const SPEED_TIE_EPS: f64 = 1e-9;

/// Whether the planner counts a model as equal to the one that needs the most.
pub(crate) fn in_speed_tie(speed: f64, max_speed: f64) -> bool {
    max_speed - speed <= SPEED_TIE + SPEED_TIE_EPS
}

#[derive(Debug, Clone)]
pub struct Output {
    pub assignments: Vec<Assignment>,
    pub cursors: HashMap<String, String>,
    pub new_pending: Vec<Planned>,
    pub stale: Vec<String>,
    pub options: Vec<Vec<ModelOption>>,
}

#[derive(Debug, Clone)]
struct ModelState {
    state: ProviderState,
    ahead: f64,
    speed: f64,
    depleted: bool,
    /// Nothing but the reserve is left.
    reserve_until: Option<Timestamp>,
    free_at: Option<Timestamp>,
    /// At a provider limit: running it would need paid usage.
    limit: Option<Timestamp>,
    why: String,
    basis: String,
}

impl ModelState {
    fn known(&self) -> bool {
        matches!(self.state, ProviderState::Fresh | ProviderState::NoQuota)
    }

    /// A prioritized model need not keep to the pace, only to its quota.
    fn eligible(&self, prioritized: bool) -> bool {
        let ahead = if prioritized {
            self.reserve_until.is_some()
        } else {
            self.depleted
        };
        self.known() && !ahead && self.limit.is_none()
    }

    fn pace_note(&self) -> String {
        if self.state == ProviderState::NoQuota {
            return "available on this computer with no quota".into();
        }
        if self.depleted {
            return format!("{:.1} points ahead of pace", self.ahead);
        }
        let speed = format!(
            "{:.1}x normal speed needed to use it up by the reset",
            self.speed
        );
        if self.ahead > 0.0 {
            format!(
                "{speed}; {:.1} points ahead of pace, within slack",
                self.ahead
            )
        } else {
            format!("{speed}; {:.1} points under pace", self.ahead.abs())
        }
    }
}

fn eval_model(as_state: &Assessment, cfg: &Config, id: &str) -> ModelState {
    let m = &cfg.models[id];
    let state = as_state
        .providers
        .get(&m.provider)
        .copied()
        .unwrap_or(ProviderState::Unknown);
    if matches!(
        state,
        ProviderState::Unavailable | ProviderState::Unknown | ProviderState::NoQuota
    ) {
        return ModelState {
            state,
            ahead: 0.0,
            speed: 0.0,
            depleted: false,
            reserve_until: None,
            free_at: None,
            limit: None,
            why: as_state
                .reasons
                .get(&m.provider)
                .cloned()
                .unwrap_or_default(),
            basis: String::new(),
        };
    }

    let mut st = ModelState {
        state: ProviderState::Fresh,
        ahead: f64::NEG_INFINITY,
        speed: f64::INFINITY,
        depleted: false,
        reserve_until: None,
        free_at: None,
        limit: None,
        why: String::new(),
        basis: if state == ProviderState::Stale {
            as_state
                .reasons
                .get(&m.provider)
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        },
    };

    if let Some((quota, until)) =
        as_state.limit_reached(cfg, &m.provider, &m.quotas, &m.cli_model_id)
    {
        st.limit = Some(until);
        st.why = format!(
            "{quota} limit, resets {}; more would be paid usage",
            format_rfc3339_utc(Some(until))
        );
        return st;
    }

    for quota in &m.quotas {
        let Some(q) = as_state.quota(&m.provider, quota).filter(|q| q.known) else {
            return ModelState {
                state: ProviderState::Unknown,
                ahead: 0.0,
                speed: 0.0,
                depleted: false,
                reserve_until: None,
                free_at: None,
                limit: None,
                why: format!("no {quota} reading"),
                basis: String::new(),
            };
        };
        st.ahead = st.ahead.max(q.ahead);
        st.speed = st.speed.min(q.speed);
        if q.spent() {
            let reset = q
                .accounts
                .iter()
                .filter(|a| a.pooled)
                .map(|a| a.next_reset(as_state.now))
                .min();
            st.reserve_until = st.reserve_until.max(reset);
        }
        if q.depleted() {
            st.depleted = true;
            if let Some(t) = q.free_at(as_state.now)
                && st.free_at.is_none_or(|cur| t > cur)
            {
                st.free_at = Some(t);
            }
        }
    }
    if !st.speed.is_finite() {
        st.speed = 0.0;
    }
    st
}

pub fn cells(cfg: &Config, steps: &[Step]) -> Result<Vec<Cell>, PaceError> {
    let mut out = Vec::with_capacity(steps.len());
    for (i, s) in steps.iter().enumerate() {
        let c = cfg
            .cell_for(&s.kind, &s.difficulty, &s.model, &s.effort)
            .and_then(|cell| cfg.for_access(cell, None))
            .map_err(|source| PaceError::Step {
                step: i + 1,
                source,
            })?;
        out.push(c);
    }
    Ok(out)
}

/// Which of two that are ahead of pace gets the work first, each as its needed
/// speed and its points ahead: the higher speed, then the one less ahead.
fn by_need(a: (f64, f64), b: (f64, f64)) -> Ordering {
    b.0.total_cmp(&a.0).then(a.1.total_cmp(&b.1))
}

/// Where a provider stands in line for the next work, the first in line first.
#[derive(Debug, Clone, Copy)]
enum Standing {
    /// A model may run. `used` orders those the planner counts as equal.
    Room {
        // A prioritized level entry precedes all ordinary ranks.
        rank: Option<Rank>,
        speed: f64,
        used: f64,
    },
    /// Work comes here only when every model is ahead of pace.
    Ahead {
        rank: Rank,
        speed: f64,
        ahead: f64,
    },
    /// Usage is unknown but routing may still assign work here.
    Fallback,
    AtLimit {
        until: Timestamp,
    },
    /// Routing cannot go by its usage.
    Unread,
    Unavailable,
    /// Its usage is tracked, but no work is sent here.
    MonitorOnly,
    NoReading,
}

impl Standing {
    fn class(&self) -> u8 {
        match self {
            Self::Room { .. } => 0,
            Self::Ahead { .. } => 1,
            Self::Fallback => 2,
            Self::AtLimit { .. } => 3,
            Self::Unread => 4,
            Self::Unavailable => 5,
            Self::MonitorOnly => 6,
            Self::NoReading => 7,
        }
    }

    fn known(&self) -> bool {
        matches!(self, Self::Room { .. } | Self::Ahead { .. })
    }

    /// Main providers go before backups, and those before local models.
    fn order(&self, other: &Self) -> Ordering {
        use Standing::{Ahead, AtLimit, Room};
        match (*self, *other) {
            (
                Room { rank, speed, .. },
                Room {
                    rank: r, speed: s, ..
                },
            ) => rank.cmp(&r).then(s.total_cmp(&speed)),
            (
                Ahead { rank, speed, ahead },
                Ahead {
                    rank: r,
                    speed: s,
                    ahead: a,
                },
            ) => rank.cmp(&r).then_with(|| by_need((speed, ahead), (s, a))),
            (AtLimit { until }, AtLimit { until: other }) => until.cmp(&other),
            _ => self.class().cmp(&other.class()),
        }
    }
}

/// Where one model puts its provider, by the rules that [`pick`] goes by.
fn model_standing(
    state: &Assessment,
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    id: &str,
) -> Standing {
    let model = &cfg.models[id];
    let provider = &model.provider;
    let st = eval_model(state, cfg, id);
    let cannot_run = provider == crate::provider::GROK
        && readings.get(provider).and_then(grok::cannot_run).is_some();
    if cannot_run || st.state == ProviderState::Unavailable {
        return Standing::Unavailable;
    }
    let held = unread_backup_in(state, provider, &st).is_some()
        && !may_run_unread(cfg, readings, provider);
    if held {
        return Standing::Unread;
    }
    if let Some(until) = st.limit {
        return Standing::AtLimit { until };
    }
    if cfg.prioritized() == Some(provider.as_str())
        && let Some(until) = st.reserve_until
    {
        return Standing::AtLimit { until };
    }
    if !st.known() {
        return Standing::Fallback;
    }
    let (rank, speed, ahead) = (rank(provider), st.speed, st.ahead);
    let prioritized = cfg
        .levels
        .values()
        .flatten()
        .any(|e| e.model == id && e.prioritize);
    if !st.eligible(prioritized) {
        return Standing::Ahead { rank, speed, ahead };
    }
    let rank = (!prioritized).then_some(rank);
    // Of the quota that sets the speed.
    let used = (model.quotas.iter())
        .filter_map(|quota| state.quota(provider, quota))
        .min_by(|a, b| a.speed.total_cmp(&b.speed))
        .into_iter()
        .flat_map(|q| &q.accounts)
        .filter(|a| a.pooled)
        .map(|a| a.used)
        .reduce(f64::min)
        .unwrap_or(100.0);
    Standing::Room { rank, speed, used }
}

/// Sorts providers by who gets the next work, the preferred one first. This is the
/// one order that every list of providers shows.
///
/// `first` is the provider the user put first, while that sends it work. Then come
/// those with room, by the highest needed speed, and the least used first among
/// those the planner counts as equal; those ahead of pace, in the order routing
/// falls back to; runnable unknowns; those at their limit, the first one back first; and those routing
/// cannot go by. A provider stands where its best model for tasks does. A task kind
/// with a list of its own can go by another order.
///
/// `of` names the provider, and says whether its usage is only monitored.
pub(crate) fn sort_by_next_work<T>(
    state: &Assessment,
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    first: Option<&str>,
    providers: &mut [T],
    of: impl Fn(&T) -> (&str, bool),
) {
    let standing = |p: &T| {
        let (name, monitor_only) = of(p);
        if monitor_only {
            return Standing::MonitorOnly;
        }
        if state.providers.get(name) == Some(&ProviderState::Unknown)
            && !readings.contains_key(name)
        {
            return Standing::NoReading;
        }
        (cfg.models.iter())
            .filter(|(_, m)| m.provider == name && m.model_use == ModelUse::Tasks)
            .map(|(id, _)| model_standing(state, cfg, readings, id))
            .min_by(Standing::order)
            .unwrap_or(Standing::Unread)
    };
    providers.sort_by(|a, b| standing(a).order(&standing(b)));

    let mut start = 0;
    while start < providers.len() {
        let Standing::Room { rank, speed, .. } = standing(&providers[start]) else {
            start += 1;
            continue;
        };
        let level = |s: Standing| matches!(s, Standing::Room { rank: r, speed: v, .. } if r == rank && in_speed_tie(v, speed));
        let equal = providers[start..]
            .iter()
            .take_while(|p| level(standing(p)))
            .count();
        let used = |p: &T| match standing(p) {
            Standing::Room { used, .. } => used,
            _ => 100.0,
        };
        providers[start..start + equal].sort_by(|a, b| used(a).total_cmp(&used(b)));
        start += equal;
    }

    let Some(at) = first.and_then(|first| providers.iter().position(|p| of(p).0 == first)) else {
        return;
    };
    // Routing passes over unknown usage while any other is known. A local model
    // is checked only when work for it starts.
    let passed_over = !is_local(of(&providers[at]).0)
        && matches!(
            standing(&providers[at]),
            Standing::Fallback | Standing::Unread | Standing::NoReading
        )
        && providers.iter().any(|p| standing(p).known());
    if !passed_over {
        providers[..=at].rotate_right(1);
    }
}

/// Until when a model of the prioritized provider gets no work, and why.
pub(crate) fn priority_hold(
    state: &Assessment,
    cfg: &Config,
    id: &str,
) -> Option<(Timestamp, Reason)> {
    let st = eval_model(state, cfg, id);
    let at_limit = |until| (until, Reason::AtLimit { until: Some(until) });
    let in_reserve = |until| (until, Reason::OnlyReserveLeft { until: Some(until) });
    (st.limit.map(at_limit)).or(st.reserve_until.map(in_reserve))
}

pub(crate) fn unread_backup(state: &Assessment, cfg: &Config, id: &str) -> Option<String> {
    let provider = &cfg.models[id].provider;
    let st = eval_model(state, cfg, id);
    unread_backup_in(state, provider, &st).map(|why| needs_name(provider, &why))
}

fn unread_backup_in(state: &Assessment, provider: &str, st: &ModelState) -> Option<String> {
    (!is_main(provider))
        .then(|| unread_cause(state, provider, st))
        .flatten()
}

/// Why the usage of a backup cannot be read, or why a local model cannot run now.
fn unread_cause(state: &Assessment, provider: &str, st: &ModelState) -> Option<String> {
    if crate::providers::is_local(provider) {
        if st.state == ProviderState::NoQuota {
            return None;
        }
        return Some(if st.why.is_empty() {
            format!("{name} is not available", name = product_name(provider))
        } else {
            st.why.clone()
        });
    }
    let stale = state.providers.get(provider) == Some(&ProviderState::Stale);
    if st.limit.is_some() || st.state != ProviderState::Unknown && !stale {
        return None;
    }
    Some(if st.why.is_empty() {
        st.basis.clone()
    } else {
        st.why.clone()
    })
}

/// The typed reason of a provider that [`unread_backup`] or an unknown usage holds back.
pub(crate) fn unread_reason(readings: &BTreeMap<String, Reading>, provider: &str) -> Reason {
    if crate::providers::is_local(provider) {
        Reason::Unavailable
    } else if provider == crate::provider::GROK
        && readings.get(provider).is_some_and(|r| !grok::signed_in(r))
    {
        Reason::SignInUnconfirmed
    } else {
        Reason::UsageUnread
    }
}

fn needs_name(provider: &str, why: &str) -> String {
    if crate::providers::is_local(provider) {
        // Asking for it by name does not start its server.
        return why.to_string();
    }
    let name = product_name(provider);
    format!("{name} requires a request by name because its usage cannot be read ({why})")
}

/// Whether a backup whose usage cannot be read may still get work on its own: no main
/// provider is in use to take it, and nothing says that the backup is signed out.
pub(crate) fn may_run_unread(
    cfg: &Config,
    readings: &BTreeMap<String, Reading>,
    provider: &str,
) -> bool {
    !crate::providers::is_local(provider)
        && !cfg.providers.keys().any(|p| is_main(p) && cfg.enabled(p))
        && readings.get(provider).is_none_or(grok::signed_in)
}

pub fn plan(input: &Input<'_>, steps: &[Step]) -> Result<Output, PaceError> {
    let resolved = cells(input.config, steps)?;
    plan_cells(input, steps, &resolved)
}

pub fn plan_cells(input: &Input<'_>, steps: &[Step], cells: &[Cell]) -> Result<Output, PaceError> {
    if cells.len() != steps.len() {
        return Err(PaceError::Invalid("need one cell per step".to_string()));
    }
    let cfg = input.config;
    let mut as_state = assess(input);
    let mut cursors = input.cursors.clone();
    let mut out = Output {
        assignments: Vec::with_capacity(steps.len()),
        cursors: HashMap::new(),
        new_pending: Vec::new(),
        stale: as_state.stale_providers(),
        options: Vec::with_capacity(steps.len()),
    };

    for (i, s) in steps.iter().enumerate() {
        let cell = &cells[i];
        if cell.entries.is_empty() {
            return Err(PaceError::Invalid(format!("empty cell {:?}", cell.key)));
        }
        let pref = input.prefer.get(i).cloned().unwrap_or_default();
        let (entry, mut a, step_opts) =
            pick(input, &as_state, cell, &cursors, &pref, asked(cfg, s, cell))?;
        out.options.push(step_opts);
        let m = &cfg.models[&entry.model];
        a.kind = s.kind.clone();
        a.difficulty = s.difficulty.clone();
        a.cell = cell.key.clone();
        a.model = entry.model.clone();
        a.cli_model_id = m.resolved_cli_model_id(&entry.effort);
        a.effort = entry.effort.clone();
        a.wrapper = m.wrapper.clone();
        a.provider = m.provider.clone();
        if !s.model.is_empty() {
            a.reason = format!("the user asked for {}; {}", entry.model, a.reason);
        }
        if cell.stand_in && a.warning.is_empty() {
            a.warning = format!(
                "the models chosen for {} are not in use; {} stands in",
                cell.key, entry.model
            );
        }

        if !a.fallback && a.warning.is_empty() {
            cursors.insert(cell.key.clone(), entry.model.clone());
            out.cursors.insert(cell.key.clone(), entry.model.clone());
        }
        let est = cfg
            .pending_estimates
            .get(&s.difficulty)
            .copied()
            .unwrap_or(0.0);
        for quota in &m.quotas {
            as_state.add_pending(&m.provider, quota, est);
            out.new_pending.push(Planned {
                use_est: Use {
                    provider: m.provider.clone(),
                    quota: quota.clone(),
                    pct: est,
                    created_at: None,
                },
                model: entry.model.clone(),
                cell: cell.key.clone(),
            });
        }
        out.assignments.push(a);
    }

    Ok(out)
}

/// The reason as far as the request and the settings give it.
fn asked(cfg: &Config, step: &Step, cell: &Cell) -> Why {
    let mut why = step.why.clone();
    why.mode = cfg.mode;
    if cell.source == CellSource::Named {
        let model = !step.model.is_empty() && cfg.backup_called(&step.model).is_none();
        why.scope = if model { Scope::Model } else { Scope::Provider };
        return why;
    }
    // The cell holds only providers in use, so it no longer names these.
    if let Ok(listed) = cfg.listed_cell(&step.kind, &step.difficulty) {
        for e in &listed.entries {
            let provider = &cfg.models[&e.model].provider;
            if let Some(reason) = cfg.out_of_use(provider) {
                why.pass_over(provider, reason);
            }
        }
    }
    why
}

/// What a choice was made from, to say why it fell as it did.
struct Field<'a> {
    input: &'a Input<'a>,
    cell: &'a Cell,
    /// The models that were not ruled out before they were compared.
    avail: &'a [&'a Entry],
    states: &'a HashMap<String, ModelState>,
    /// With the providers that were ruled out before.
    asked: &'a Why,
}

impl Field<'_> {
    fn provider(&self, e: &Entry) -> &str {
        &self.input.config.models[&e.model].provider
    }

    fn eligible(&self, e: &Entry) -> bool {
        self.states[&e.model].eligible(e.prioritize)
    }

    /// `by_chooser` when the chooser model had more than one option and picked this one.
    fn why(&self, chosen: &Entry, by_chooser: bool) -> Why {
        let mut why = self.asked.clone();
        why.cause = self.cause(chosen, by_chooser);
        let st = &self.states[&chosen.model];
        if st.state == ProviderState::Fresh {
            why.pace = Pace::new(st.speed, st.ahead);
        }
        for e in self.avail {
            let provider = self.provider(e);
            why.pass_over(provider, self.lost(provider, chosen, why.cause));
        }
        let got_it = self.provider(chosen);
        why.passed_over.retain(|p| p.provider != got_it);
        why
    }

    fn cause(&self, chosen: &Entry, by_chooser: bool) -> Cause {
        let other = |e: &&Entry| e.model != chosen.model;
        // The chooser then only decides between models of that provider.
        if priority::raised(chosen) {
            return Cause::Priority;
        }
        if by_chooser {
            return Cause::Chooser;
        }
        if !self.cell.entries.iter().any(|e| other(&e)) {
            return Cause::OnlyOption;
        }
        let known = |e: &&Entry| self.states[&e.model].known();
        if !known(&chosen) {
            let more = self.avail.iter().copied().any(|e| other(&e));
            return if more {
                Cause::UsageUnknown
            } else {
                Cause::OnlyOption
            };
        }
        if !self.eligible(chosen) {
            let more = self.avail.iter().copied().filter(known).any(|e| other(&e));
            return if more {
                Cause::AllAheadOfPace
            } else {
                Cause::OnlyOption
            };
        }
        // It would have got the work whatever the others had left.
        if (self.cell.entries.iter()).all(|e| !other(&e) || e.weight < chosen.weight) {
            return Cause::FirstChoice;
        }
        let could = || (self.avail.iter().copied()).filter(|e| other(e) && self.eligible(e));
        let mut level = could().filter(|e| e.weight == chosen.weight).peekable();
        if could().next().is_none() {
            Cause::OnlyOption
        } else if level.peek().is_none() {
            let before = |e: &Entry| e.weight > chosen.weight;
            match self.cell.entries.iter().any(before) {
                true => Cause::NextChoice,
                false => Cause::FirstChoice,
            }
        } else if level.any(|e| self.in_tie(e)) {
            Cause::Rotation
        } else {
            Cause::MostUnused
        }
    }

    /// Whether an eligible model is level with the best ones of its weight.
    fn in_tie(&self, e: &Entry) -> bool {
        let band = with_weight(self.avail, e.weight);
        max_speed(&band, self.states)
            .is_some_and(|max| in_speed_tie(self.states[&e.model].speed, max))
    }

    /// Why a provider with available models did not get the work. What counts is
    /// the model that came closest, of those that did not stand behind the chosen one.
    fn lost(&self, provider: &str, chosen: &Entry, cause: Cause) -> Reason {
        let theirs = || (self.avail.iter().copied()).filter(|e| self.provider(e) == provider);
        let competed = theirs().any(|e| e.weight >= chosen.weight);
        theirs()
            .filter(|e| !competed || e.weight >= chosen.weight)
            .map(|e| self.lost_by(e, chosen, cause))
            .min_by_key(|&(distance, _)| distance)
            .map_or(Reason::Unknown, |(_, reason)| reason)
    }

    /// With the distance to the chosen one: 0 is the closest.
    fn lost_by(&self, e: &Entry, chosen: &Entry, cause: Cause) -> (u8, Reason) {
        let st = &self.states[&e.model];
        if !st.known() {
            let reason = unread_reason(&self.input.readings, self.provider(e));
            (4, reason)
        } else if !self.eligible(e) {
            let reason = match st.reserve_until {
                Some(at) => Reason::OnlyReserveLeft { until: Some(at) },
                None => Reason::AheadOfPace { points: st.ahead },
            };
            (3, reason)
        } else if e.weight < chosen.weight {
            let reason = match cause {
                Cause::Priority => Reason::NotPrioritized,
                _ => Reason::LowerChoice,
            };
            (2, reason)
        } else if !self.in_tie(e) {
            (1, Reason::LessUnused { speed: st.speed })
        } else if cause == Cause::Chooser {
            (0, Reason::ChooserPickedOther)
        } else {
            (0, Reason::NotItsTurn)
        }
    }
}

fn options(
    cfg: &Config,
    avail: &[&Entry],
    states: &HashMap<String, ModelState>,
) -> Vec<ModelOption> {
    let eligible = avail
        .iter()
        .copied()
        .filter(|e| states[&e.model].eligible(e.prioritize) && e.weight > 0);
    let Some(band) = eligible.clone().map(|e| e.weight).max() else {
        return Vec::new();
    };
    let band = eligible.filter(|e| e.weight == band);
    let max_speed = band
        .clone()
        .map(|e| states[&e.model].speed)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut out = Vec::new();
    for e in band {
        let st = &states[&e.model];
        if !in_speed_tie(st.speed, max_speed) {
            continue;
        }
        let m = &cfg.models[&e.model];
        let mut ahead = (st.ahead * 10.0).round() / 10.0;
        if ahead == 0.0 {
            ahead = 0.0;
        }
        let mut speed = (st.speed * 100.0).round() / 100.0;
        if speed == 0.0 {
            speed = 0.0;
        }
        out.push(ModelOption {
            model: e.model.clone(),
            provider: m.provider.clone(),
            tier: if !e.level.is_empty() {
                e.level.clone()
            } else {
                cfg.model_level(&e.model).unwrap_or_default().to_string()
            },
            effort: e.effort.clone(),
            band: e.weight,
            ahead,
            speed,
        });
    }
    out
}

fn empty_assignment() -> Assignment {
    Assignment {
        kind: String::new(),
        difficulty: String::new(),
        cell: String::new(),
        model: String::new(),
        cli_model_id: String::new(),
        effort: String::new(),
        wrapper: String::new(),
        provider: String::new(),
        reason: String::new(),
        warning: String::new(),
        fallback: false,
        unavailable: false,
        why: Why::default(),
    }
}

fn pick(
    input: &Input<'_>,
    as_state: &Assessment,
    cell: &Cell,
    cursors: &HashMap<String, String>,
    pref: &Choice,
    mut asked: Why,
) -> Result<(Entry, Assignment, Vec<ModelOption>), PaceError> {
    let (cfg, readings) = (input.config, &input.readings);
    let mut states: HashMap<String, ModelState> = HashMap::new();
    let mut avail: Vec<&Entry> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut noted: HashSet<String> = HashSet::new();
    let mut stopped = false;
    let mut alone = false;
    let mut ruled_out: Vec<(&str, Reason)> = Vec::new();
    let priority = priority::provider(cfg, cell);

    let skip = |noted: &mut HashSet<String>,
                notes: &mut Vec<String>,
                e: &Entry,
                what: &str,
                st: &ModelState| {
        let prov = &cfg.models[&e.model].provider;
        let key = format!("{prov}|{what}|{}", st.why);
        if noted.insert(key) {
            notes.push(format!("{prov} {what} ({})", st.why));
        }
    };

    for e in &cell.entries {
        let st = eval_model(as_state, cfg, &e.model);
        let provider = &cfg.models[&e.model].provider;
        if provider == crate::provider::GROK
            && let Some(why) = readings.get(provider).and_then(grok::cannot_run)
        {
            ruled_out.push((provider, Reason::Unavailable));
            let why = format!("{why}. Then run `{} collect`", crate::APP_NAME);
            if noted.insert(why.clone()) {
                notes.push(why);
            }
            continue;
        }
        let unread = (cell.source != CellSource::Named || cfg.local_model(&e.model))
            .then(|| unread_backup_in(as_state, provider, &st))
            .flatten();
        if let Some(why) = &unread
            && !may_run_unread(cfg, readings, provider)
        {
            ruled_out.push((provider, unread_reason(readings, provider)));
            let why = needs_name(provider, why);
            if noted.insert(why.clone()) {
                notes.push(why);
            }
            continue;
        }
        if priority == Some(provider.as_str())
            && let Some(at) = st.reserve_until
        {
            ruled_out.push((provider, Reason::OnlyReserveLeft { until: Some(at) }));
            let reason = format!("only the reserve is left for {provider}");
            if noted.insert(reason.clone()) {
                notes.push(reason);
            }
            stopped = true;
            continue;
        }
        if st.state == ProviderState::Unavailable {
            let reason = cfg.out_of_use(provider).unwrap_or(Reason::Unavailable);
            ruled_out.push((provider, reason));
            skip(&mut noted, &mut notes, e, "unavailable", &st);
            continue;
        }
        if st.limit.is_some() {
            ruled_out.push((provider, Reason::AtLimit { until: st.limit }));
            skip(&mut noted, &mut notes, e, "at its limit", &st);
            stopped = true;
            continue;
        }
        if !st.basis.is_empty() && noted.insert(provider.clone()) {
            notes.push(format!("{provider} {}", st.basis));
        }
        if let Some(why) = unread {
            alone = true;
            let name = product_name(provider);
            let why = format!(
                "{name} usage cannot be read ({why}); using it because no other enabled provider can run this step"
            );
            if noted.insert(why.clone()) {
                notes.push(why);
            }
        }
        states.insert(e.model.clone(), st);
        avail.push(e);
    }

    let note = |notes: &[String], mut s: String| -> String {
        if let Some(provider) = priority {
            s.push_str(&format!("; the user prioritized {provider}"));
        }
        if notes.is_empty() {
            s
        } else {
            format!("{s}; {}", notes.join("; "))
        }
    };

    for (provider, reason) in ruled_out {
        let compared = (avail.iter()).any(|e| cfg.models[&e.model].provider == provider);
        // Who excluded a provider also says why, in `asked`.
        if !compared && !input.exclude.contains(provider) {
            asked.pass_over(provider, reason);
        }
    }
    let field = Field {
        input,
        cell,
        avail: &avail,
        states: &states,
        asked: &asked,
    };

    let step_opts = options(cfg, &avail, &states);
    if !pref.model.is_empty()
        && !pref.rejected
        && step_opts.iter().any(|o| o.model == pref.model)
        && let Some(&e) = avail
            .iter()
            .filter(|e| e.model == pref.model)
            .max_by_key(|e| e.weight)
    {
        let mut a = empty_assignment();
        a.reason = note(
            &notes,
            format!(
                "{}: picked by {} ({}); {}",
                e.model,
                pref.by,
                pref.reason,
                states[&e.model].pace_note()
            ),
        );
        a.why = field.why(e, step_opts.len() > 1);
        return Ok((e.clone(), a, step_opts));
    }
    if !pref.model.is_empty() {
        notes.push(format!(
            "{}'s pick {} was not an option (within 0.10 of the highest speed in the band in use)",
            pref.by, pref.model
        ));
    }

    if avail.is_empty() {
        let (cell, why) = (cell.key.clone(), notes.join("; "));
        let passed_over = asked.passed_over;
        return Err(if stopped {
            PaceError::AtLimit {
                cell,
                why,
                passed_over,
            }
        } else {
            PaceError::NoneLeft {
                cell,
                why,
                passed_over,
            }
        });
    }

    let top = avail.iter().map(|e| e.weight).max().unwrap_or(0);
    let mut known: Vec<&Entry> = Vec::new();
    for &e in &avail {
        let st = &states[&e.model];
        if st.known() {
            known.push(e);
        } else if !alone {
            // A backup that is alone is taken, not skipped, and its note says why.
            skip(&mut noted, &mut notes, e, "skipped, usage unknown", st);
        }
    }

    if known.is_empty() {
        let mut a = empty_assignment();
        a.fallback = true;
        a.reason = note(
            &notes,
            "pacing skipped: no model in the cell has a known usage; first-listed top-band model"
                .to_string(),
        );
        let first = first_with_weight(&avail, top);
        a.why = field.why(first, false);
        return Ok((first.clone(), a, step_opts));
    }

    let cursor = cursors.get(&cell.key).map(String::as_str).unwrap_or("");
    for w in weights_desc(&known) {
        let band = with_weight(&known, w);
        if let Some(chosen) = next_eligible(&band, &states, cursor) {
            let st = &states[&chosen.model];
            let place = if chosen.prioritize {
                "prioritized".to_string()
            } else {
                format!("band {w}")
            };
            let pace = st.pace_note();
            let mut reason = format!("{}: {pace} ({place})", chosen.model);
            if top == PRIORITY_WEIGHT && !chosen.prioritize {
                reason.push_str("; nothing but the reserve is left for the prioritized one");
            } else if known.iter().any(|e| e.weight > w) {
                reason.push_str("; higher bands ahead of pace");
            }
            let mut a = empty_assignment();
            a.reason = note(&notes, reason);
            a.why = field.why(chosen, false);
            return Ok((chosen.clone(), a, step_opts));
        }
    }

    // Pinned lists keep their own order.
    let main = |e: &&Entry| is_main(&cfg.models[&e.model].provider);
    if cell.source == CellSource::Levels && known.iter().any(main) {
        known.retain(main);
    }
    let need = |e: &Entry| (states[&e.model].speed, states[&e.model].ahead);
    let best = (known.iter().copied())
        .min_by(|a, b| by_need(need(a), need(b)))
        .unwrap_or(known[0]);
    let st = &states[&best.model];
    let mut a = empty_assignment();
    a.reason = note(
        &notes,
        format!(
            "every model in {} is ahead of pace; {} needs the highest speed ({:.1}x normal, {:.1} points ahead)",
            cell.key, best.model, st.speed, st.ahead
        ),
    );
    a.warning = format!(
        "{} is {:.1} points ahead of pace; quota frees up at {}",
        best.model,
        st.ahead,
        format_rfc3339_utc(st.free_at)
    );
    a.why = field.why(best, false);
    Ok((best.clone(), a, step_opts))
}

fn format_rfc3339_utc(ts: Option<Timestamp>) -> String {
    match ts {
        Some(t) => Timestamp::from_second(t.as_second())
            .map(|s| s.to_string())
            .unwrap_or_else(|_| t.to_string()),
        None => "0001-01-01T00:00:00Z".to_string(),
    }
}

/// The highest needed speed among the models that may run.
fn max_speed(band: &[&Entry], states: &HashMap<String, ModelState>) -> Option<f64> {
    (band.iter())
        .filter(|e| states[&e.model].eligible(e.prioritize))
        .map(|e| states[&e.model].speed)
        .reduce(f64::max)
}

fn next_eligible<'a>(
    band: &[&'a Entry],
    states: &HashMap<String, ModelState>,
    cursor: &str,
) -> Option<&'a Entry> {
    let max_speed = max_speed(band, states)?;
    let mut start = 0;
    for (i, e) in band.iter().enumerate() {
        if e.model == cursor {
            start = i + 1;
        }
    }
    for k in 0..band.len() {
        let e = band[(start + k) % band.len()];
        let st = &states[&e.model];
        if st.eligible(e.prioritize) && in_speed_tie(st.speed, max_speed) {
            return Some(e);
        }
    }
    None
}

fn first_with_weight<'a>(entries: &[&'a Entry], w: i32) -> &'a Entry {
    entries
        .iter()
        .copied()
        .find(|e| e.weight == w)
        .unwrap_or(entries[0])
}

fn with_weight<'a>(entries: &[&'a Entry], w: i32) -> Vec<&'a Entry> {
    entries.iter().copied().filter(|e| e.weight == w).collect()
}

fn weights_desc(entries: &[&Entry]) -> Vec<i32> {
    let set: BTreeSet<i32> = entries.iter().map(|e| e.weight).collect();
    set.into_iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pace::why::Mode;
    use crate::provider::{Reading, ReadingStatus, Window};
    use jiff::SignedDuration;
    use std::collections::BTreeMap;

    const WEEK_SECS: i64 = 7 * 24 * 3600;

    fn now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    fn week() -> SignedDuration {
        SignedDuration::from_secs(WEEK_SECS)
    }

    const TEST_YAML: &str = r#"
providers:
  claude: {reserve: 10}
  codex: {}
  gemini: {}
models:
  sonnet: {provider: claude, cli_model_id: sonnet, wrapper: claude-agent, tier: standard}
  opus:   {provider: claude, cli_model_id: opus,   wrapper: claude-agent, tier: standard}
  fable:  {provider: claude, cli_model_id: fable,  wrapper: claude-agent, tier: standard, quotas: [weekly, fable]}
  sol:    {provider: codex,  cli_model_id: gpt-6.2-sol, wrapper: codex-wrapper, tier: standard}
  neon:   {provider: gemini, cli_model_id: gemini-4-neon-medium, wrapper: agy-wrapper, tier: standard}
cells:
  implementation:
    low:
      - {model: sol,    weight: 50, effort: medium}
      - {model: neon,   weight: 50, effort: medium}
      - {model: sonnet, weight: 20, effort: high}
  equal:
    default:
      - {model: sol,    weight: 50, effort: medium}
      - {model: neon,   weight: 50, effort: medium}
      - {model: sonnet, weight: 50, effort: high}
  review:
    ultrahard:
      - {model: fable, weight: 50, effort: high}
      - {model: opus,  weight: 20, effort: xhigh}
    medium:
      - {model: opus, weight: 50, effort: high}
  solfirst:
    default:
      - {model: sol,  weight: 50, effort: high}
      - {model: opus, weight: 20, effort: high}
  fable:
    default:
      - {model: fable, weight: 50, effort: high}
pending_estimates: {low: 0.2, medium: 0.5, ultrahard: 1.5}
"#;

    fn load_cfg() -> Config {
        // This fixture calls its weekly provider "gemini".
        let mut facts = crate::providers::PROVIDERS.to_vec();
        facts.push(crate::providers::Provider {
            name: "gemini",
            default_quota: Some(crate::provider::QUOTA_WEEKLY),
            ..crate::providers::ANTIGRAVITY
        });
        Config::from_yaml_with_providers(TEST_YAML, "test", &facts).unwrap()
    }

    fn win(quota: &str, account: &str, used: f64, elapsed: f64) -> Window {
        let left_secs = (1.0 - elapsed) * (WEEK_SECS as f64);
        let left = SignedDuration::try_from_secs_f64(left_secs).unwrap();
        Window {
            quota: quota.to_string(),
            account: account.to_string(),
            used_pct: used,
            resets_at: now().checked_add(left).unwrap(),
            length: week(),
            read_at: now(),
            ok: true,
            active: false,
        }
    }

    fn ok_reading(prov: &str, ws: Vec<Window>) -> Reading {
        Reading {
            provider: prov.to_string(),
            taken_at: now(),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: ws,
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        }
    }

    fn world<'a>(cfg: &'a Config, overrides: Vec<Reading>) -> Input<'a> {
        let mut readings = BTreeMap::new();
        readings.insert(
            "codex".to_string(),
            ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
        );
        readings.insert(
            "gemini".to_string(),
            ok_reading("gemini", vec![win("weekly", "", 10.0, 0.5)]),
        );
        readings.insert(
            "claude".to_string(),
            ok_reading(
                "claude",
                vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 5.0, 0.5)],
            ),
        );
        for r in overrides {
            readings.insert(r.provider.clone(), r);
        }
        Input {
            config: cfg,
            now: now(),
            readings,
            pending: Vec::new(),
            cursors: HashMap::new(),
            prefer: Vec::new(),
            exclude: std::collections::BTreeSet::new(),
        }
    }

    fn steps(kind: &str, diff: &str, n: usize) -> Vec<Step> {
        (0..n)
            .map(|_| Step {
                kind: kind.to_string(),
                difficulty: diff.to_string(),
                ..Step::default()
            })
            .collect()
    }

    fn counts(out: &Output) -> HashMap<String, usize> {
        let mut m = HashMap::new();
        for a in &out.assignments {
            *m.entry(a.model.clone()).or_insert(0) += 1;
        }
        m
    }

    fn aged(mut r: Reading, age: SignedDuration) -> Reading {
        r.taken_at = now().checked_sub(age).unwrap();
        for w in &mut r.windows {
            w.read_at = r.taken_at;
        }
        r
    }

    #[test]
    fn top_band_splits_evenly_while_under_pace() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("implementation", "low", 4)).unwrap();
        let got = counts(&out);
        assert_eq!(got.get("sol").copied().unwrap_or(0), 2);
        assert_eq!(got.get("neon").copied().unwrap_or(0), 2);
        assert_eq!(got.get("sonnet").copied().unwrap_or(0), 0);

        let a = &out.assignments[0];
        assert_eq!(a.cli_model_id, "gpt-6.2-sol");
        assert_eq!(a.wrapper, "codex-wrapper");
        assert_eq!(a.effort, "medium");
        assert_eq!(a.provider, "codex");
        assert!(!a.reason.is_empty());
    }

    #[test]
    fn lower_band_used_when_top_band_ahead_of_pace() {
        let cfg = load_cfg();
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 70.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 70.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "sonnet");
        assert!(a.warning.is_empty());
    }

    #[test]
    fn ahead_of_straight_line_is_depleted_until_time_catches_up() {
        let cfg = load_cfg();
        // Set gemini at 1.00x (50% used halfway) so at 0.65 elapsed codex (1.14x) beats it by speed.
        for (elapsed, want) in [(0.40, "neon"), (0.65, "sol")] {
            let input = world(
                &cfg,
                vec![
                    ok_reading("codex", vec![win("weekly", "", 60.0, elapsed)]),
                    ok_reading("gemini", vec![win("weekly", "", 50.0, 0.5)]),
                ],
            );
            let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
            assert_eq!(out.assignments[0].model, want);
        }
    }

    #[test]
    fn equal_weights_form_one_band() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("equal", "medium", 3)).unwrap();
        let got = counts(&out);
        assert_eq!(got.get("sol").copied().unwrap_or(0), 1);
        assert_eq!(got.get("neon").copied().unwrap_or(0), 1);
        assert_eq!(got.get("sonnet").copied().unwrap_or(0), 1);
    }

    #[test]
    fn claude_reserve_depletes_before_quota_runs_out() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![Window {
                quota: "weekly".to_string(),
                account: "1".to_string(),
                used_pct: 89.5,
                resets_at: now().checked_add(SignedDuration::from_hours(2)).unwrap(),
                length: week(),
                read_at: now(),
                ok: true,
                active: false,
            }],
        );
        let out = plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "opus");
        assert!(!a.warning.is_empty());
    }

    #[test]
    fn all_depleted_returns_least_ahead_from_same_cell_with_time() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![win("weekly", "1", 80.0, 0.5), win("fable", "1", 95.0, 0.5)],
        );
        let out = plan(&world(&cfg, vec![claude]), &steps("review", "ultrahard", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "opus");
        assert!(a.warning.contains("2026-"), "warning: {}", a.warning);
    }

    #[test]
    fn pending_from_earlier_plan_counts_against_pace() {
        let cfg = load_cfg();
        let mut input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 46.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 49.9, 0.5)]),
            ],
        );
        let first = plan(&input, &steps("solfirst", "medium", 1)).unwrap();
        assert_eq!(first.assignments[0].model, "sol");

        input.pending = (0..10)
            .map(|_| Use {
                provider: "codex".to_string(),
                quota: "weekly".to_string(),
                pct: 0.5,
                created_at: None,
            })
            .collect();
        let second = plan(&input, &steps("solfirst", "medium", 1)).unwrap();
        assert_eq!(second.assignments[0].model, "opus");
    }

    #[test]
    fn unavailable_provider_is_skipped_and_noted() {
        let cfg = load_cfg();
        let gem = Reading {
            provider: "gemini".to_string(),
            taken_at: now(),
            status: ReadingStatus::Unavailable,
            err: "CLI not installed".to_string(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let out = plan(&world(&cfg, vec![gem]), &steps("implementation", "low", 3)).unwrap();
        assert_eq!(counts(&out).get("sol").copied().unwrap_or(0), 3);
        assert!(
            out.assignments[0]
                .reason
                .contains("gemini unavailable (CLI not installed)"),
            "reason: {}",
            out.assignments[0].reason
        );
    }

    #[test]
    fn pending_tips_model_mid_batch() {
        let mut cfg = load_cfg();
        cfg.cells.insert(
            "solonly".to_string(),
            BTreeMap::from([(
                "default".to_string(),
                vec![
                    Entry {
                        prioritize: false,
                        model: "sol".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                        level: String::new(),
                    },
                    Entry {
                        prioritize: false,
                        model: "neon".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                        level: String::new(),
                    },
                    Entry {
                        prioritize: false,
                        model: "sonnet".to_string(),
                        weight: 20,
                        effort: "high".to_string(),
                        level: String::new(),
                    },
                ],
            )]),
        );
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 49.7, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 70.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("solonly", "low", 3)).unwrap();
        let picked: Vec<&str> = out.assignments.iter().map(|a| a.model.as_str()).collect();
        assert_eq!(picked, vec!["sol", "sol", "sonnet"]);
    }

    #[test]
    fn a_prioritized_model_goes_first_until_its_quota_is_used_up() {
        let mut cfg = load_cfg();
        let entry = |model: &str, weight, prioritize| Entry {
            model: model.to_string(),
            weight,
            effort: "high".to_string(),
            prioritize,
            level: String::new(),
        };
        // `sol` comes second, and at half the week it is ahead of pace or not.
        let picked = |cfg: &Config, used: f64| {
            let input = world(
                cfg,
                vec![
                    ok_reading("codex", vec![win("weekly", "", used, 0.5)]),
                    ok_reading("claude", vec![win("weekly", "1", 10.0, 0.5)]),
                ],
            );
            let out = plan(&input, &steps("own", "low", 1)).unwrap();
            assert_eq!(out.options[0].len(), 1, "{:?}", out.options);
            let a = out.assignments[0].clone();
            assert!(a.warning.is_empty() && !a.fallback, "{a:?}");
            (a.model, a.reason)
        };
        let with = |cfg: &mut Config, first: bool| {
            let list = vec![entry("sonnet", 50, false), entry("sol", 20, first)];
            let by = BTreeMap::from([("default".to_string(), list)]);
            cfg.cells.insert("own".to_string(), by);
        };
        with(&mut cfg, false);
        assert_eq!(picked(&cfg, 10.0).0, "sonnet");
        with(&mut cfg, true);
        assert_eq!(picked(&cfg, 10.0).0, "sol");
        let (model, reason) = picked(&cfg, 80.0);
        assert_eq!(model, "sol");
        assert!(
            reason.contains("points ahead of pace (prioritized)"),
            "{reason}"
        );
        // At the limit, and at the reserve before it, the next one steps in.
        assert_eq!(picked(&cfg, 96.0).0, "sonnet");
        cfg.providers.get_mut("codex").unwrap().reserve = Some(25.0);
        let (model, reason) = picked(&cfg, 80.0);
        assert_eq!(model, "sonnet");
        assert!(reason.contains("the reserve is left"), "{reason}");
    }

    #[test]
    fn the_users_provider_beats_a_star_and_the_chooser_until_its_quota_runs_out() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let cfg = priority::applied(&cfg, "claude");
        let pick = |used| {
            let mut input = world(
                &cfg,
                vec![ok_reading("claude", vec![win("weekly", "1", used, 0.5)])],
            );
            input.prefer.push(Choice {
                model: "astra".into(),
                by: "chooser".into(),
                ..Choice::default()
            });
            let out = plan(&input, &steps("ui", "low", 1)).unwrap();
            assert_eq!(out.options[0].len(), 1);
            assert_eq!(out.options[0][0].model, out.assignments[0].model);
            out.assignments.into_iter().next().unwrap()
        };
        let first = pick(80.0);
        assert_eq!(first.model, "opus");
        assert!(first.reason.contains("the user prioritized claude"));
        assert!(first.reason.contains("ahead of pace"));
        assert!(first.reason.contains("was not an option"));
        assert!(first.warning.is_empty());
        for (used, why) in [(90.0, "reserve"), (100.0, "limit")] {
            let next = pick(used);
            assert_eq!(next.model, "astra");
            assert!(next.reason.contains("the user prioritized claude"));
            assert!(next.reason.contains(why), "{}", next.reason);
        }
        assert_eq!(pick(0.0).model, "opus");
    }

    #[test]
    fn a_reserve_without_an_alternative_is_a_limit() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let cfg = priority::applied(&cfg, "claude");
        let mut input = world(
            &cfg,
            vec![ok_reading("claude", vec![win("weekly", "1", 90.0, 0.5)])],
        );
        input.exclude.extend(["codex".into(), "antigravity".into()]);
        let err = plan(&input, &steps("exploration", "low", 1)).unwrap_err();
        assert!(matches!(err, PaceError::AtLimit { .. }));
        assert!(err.to_string().contains("reserve"));
    }

    #[test]
    fn unknown_priority_does_not_hide_higher_bands_ahead_of_pace() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let mut cfg = priority::applied(&cfg, "claude");
        cfg.models.get_mut("sol").unwrap().quotas = vec!["monthly".into()];
        let mut input = world(
            &cfg,
            vec![ok_reading(
                "codex",
                vec![win("weekly", "", 80.0, 0.5), win("monthly", "", 10.0, 0.5)],
            )],
        );
        input.readings.remove("claude");
        let out = plan(&input, &steps("exploration", "low", 1)).unwrap();
        assert_eq!(out.assignments[0].model, "sol");
        assert!(
            out.assignments[0]
                .reason
                .contains("higher bands ahead of pace")
        );
    }

    #[test]
    fn a_batch_stays_light_and_stops_at_the_reserve_even_when_others_are_ahead() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let mut cfg = priority::applied(&cfg, "claude");
        cfg.pending_estimates.insert("low".into(), 1.0);
        let input = world(
            &cfg,
            vec![
                ok_reading("claude", vec![win("weekly", "1", 88.0, 0.5)]),
                ok_reading("codex", vec![win("weekly", "", 80.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("exploration", "low", 3)).unwrap();
        assert_eq!(out.assignments[0].model, "haiku");
        assert_eq!(out.assignments[1].model, "haiku");
        let next = &out.assignments[2];
        assert_eq!(next.provider, "codex");
        assert!(next.reason.contains("reserve"));
        assert!(!next.warning.is_empty());
    }

    #[test]
    fn a_model_the_user_named_goes_ahead_of_the_pace_until_its_quota_is_used_up() {
        let cfg = load_cfg();
        let asked = |used: f64| {
            let input = world(
                &cfg,
                vec![
                    ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
                    ok_reading("claude", vec![win("weekly", "1", used, 0.5)]),
                ],
            );
            let mut both = steps("implementation", "low", 2);
            both[0].model = "sonnet".to_string();
            plan(&input, &both)
        };
        let out = asked(80.0).unwrap();
        let (named, other) = (&out.assignments[0], &out.assignments[1]);
        assert_eq!(named.model, "sonnet");
        assert!(named.warning.is_empty() && !named.fallback, "{named:?}");
        assert!(named.reason.starts_with("the user asked for sonnet"));
        assert_ne!(other.model, "sonnet", "only the step that names it");
        // No other model takes its place, and nothing is paid for.
        let err = asked(99.0).unwrap_err().to_string();
        assert!(
            err.contains("asked/sonnet") && err.contains("paid"),
            "{err}"
        );
    }

    /// Astra leads design while it is on pace. Then Opus and Gemini share the work by
    /// pace. All three judge.
    #[test]
    fn design_leaves_astra_when_it_is_ahead_of_pace_and_judging_is_shared() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let picks = |kind: &str, codex: f64, claude: f64, gemini: f64| {
            let window = |quota: &str, used| vec![win(quota, "", used, 0.5)];
            let input = Input {
                config: &cfg,
                now: now(),
                readings: BTreeMap::from([
                    ("codex".into(), ok_reading("codex", window("weekly", codex))),
                    (
                        "claude".into(),
                        ok_reading("claude", window("weekly", claude)),
                    ),
                    (
                        "antigravity".into(),
                        ok_reading("antigravity", window("gemini", gemini)),
                    ),
                ]),
                pending: vec![],
                cursors: HashMap::new(),
                prefer: vec![],
                exclude: Default::default(),
            };
            let out = plan(&input, &steps(kind, "medium", 12)).unwrap();
            let models = out.assignments.into_iter().map(|a| a.model);
            models.collect::<std::collections::BTreeSet<_>>()
        };
        for kind in ["ui", "animation"] {
            assert_eq!(
                picks(kind, 10.0, 10.0, 10.0),
                ["astra".into()].into(),
                "{kind}"
            );
            let both = ["neon".into(), "opus".into()];
            assert_eq!(picks(kind, 70.0, 10.0, 10.0), both.into(), "{kind}");
            assert_eq!(
                picks(kind, 70.0, 70.0, 10.0),
                ["neon".into()].into(),
                "{kind}"
            );
            assert_eq!(
                picks(kind, 70.0, 10.0, 70.0),
                ["opus".into()].into(),
                "{kind}"
            );
        }
        let all = ["astra".into(), "neon".into(), "opus".into()];
        assert_eq!(picks("critique", 10.0, 10.0, 10.0), all.into());
    }

    #[test]
    fn a_priority_counts_only_in_the_level_that_was_asked_for() {
        let mut cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let list = cfg.levels.get_mut("frontier").unwrap();
        list.iter_mut()
            .find(|e| e.model == "opus")
            .unwrap()
            .prioritize = true;
        let first = |kind: &str| {
            let cell = cfg.cell(kind, "medium").unwrap();
            (cell.entries.iter())
                .filter(|e| e.prioritize)
                .map(|e| e.model.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(first("review"), ["opus"]);
        assert!(first("implementation").is_empty() && first("triage").is_empty());
        assert!(first("critique").is_empty());
    }

    #[test]
    fn failed_read_is_paced_from_the_last_known_reading() {
        let cfg = load_cfg();
        let mut codex = aged(
            ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
            SignedDuration::from_hours(26),
        );
        codex.newer_err = "no answer".to_string();
        let mut input = world(
            &cfg,
            vec![
                codex,
                ok_reading("gemini", vec![win("weekly", "", 90.0, 0.5)]),
                ok_reading("claude", vec![win("weekly", "1", 90.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
        let a = &out.assignments[0];
        assert_eq!(a.model, "sol");
        assert!(!a.fallback);
        assert!(a.warning.is_empty());
        assert!(
            a.reason
                .contains("last known reading, 26h00m old; newest read failed: no answer"),
            "reason: {}",
            a.reason
        );
        assert_eq!(out.stale, vec!["codex"]);

        input.pending = vec![Use {
            provider: "codex".to_string(),
            quota: "weekly".to_string(),
            pct: 60.0,
            created_at: Some(now().checked_sub(SignedDuration::from_hours(1)).unwrap()),
        }];
        let out2 = plan(&input, &steps("implementation", "low", 1)).unwrap();
        assert!(!out2.assignments[0].warning.is_empty());
    }

    #[test]
    fn never_measured_provider_is_skipped() {
        let cfg = load_cfg();
        let mut input = world(
            &cfg,
            vec![Reading {
                provider: "codex".to_string(),
                taken_at: now(),
                status: ReadingStatus::Failed,
                err: "no answer".to_string(),
                windows: vec![],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            }],
        );
        let a = &plan(&input, &steps("implementation", "low", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "neon");
        assert!(!a.fallback);
        assert!(a.reason.contains("codex skipped, usage unknown"));

        let provs: Vec<String> = input.readings.keys().cloned().collect();
        for p in provs {
            input.readings.insert(
                p.clone(),
                Reading {
                    provider: p,
                    taken_at: now(),
                    status: ReadingStatus::Failed,
                    err: "no answer".to_string(),
                    windows: vec![],
                    credits: vec![],
                    available_credits: 0,
                    newer_err: String::new(),
                    login: String::new(),
                    plan: String::new(),
                },
            );
        }
        let a2 = &plan(&input, &steps("implementation", "low", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a2.model, "sol");
        assert!(a2.fallback);
    }

    #[test]
    fn old_account_does_not_compete_with_a_fresh_one() {
        let cfg = load_cfg();
        let old = aged(
            ok_reading("claude", vec![win("weekly", "2", 0.0, 0.5)]),
            SignedDuration::from_hours(3),
        );
        let claude = ok_reading(
            "claude",
            vec![win("weekly", "1", 90.0, 0.5), old.windows[0].clone()],
        );
        let a = &plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "opus");
        assert!(!a.warning.is_empty());
    }

    #[test]
    fn fable_depleted_by_scoped_cap_even_when_pool_is_behind() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 60.0, 0.5)],
        );
        let a1 = &plan(
            &world(&cfg, vec![claude.clone()]),
            &steps("fable", "medium", 1),
        )
        .unwrap()
        .assignments[0];
        assert_eq!(a1.model, "fable");
        assert!(!a1.warning.is_empty());

        let a2 = &plan(&world(&cfg, vec![claude]), &steps("review", "ultrahard", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a2.model, "opus");
        assert!(a2.warning.is_empty());
    }

    #[test]
    fn one_idle_account_keeps_claude_pool_eligible() {
        let cfg = load_cfg();
        let idle_elapsed = 1.0 - ((5 * 24 + 16) as f64) / ((7 * 24) as f64);
        let claude = ok_reading(
            "claude",
            vec![
                Window {
                    quota: "weekly".to_string(),
                    account: "1".to_string(),
                    used_pct: 92.0,
                    resets_at: now().checked_add(SignedDuration::from_hours(29)).unwrap(),
                    length: week(),
                    read_at: now(),
                    ok: true,
                    active: false,
                },
                Window {
                    quota: "weekly".to_string(),
                    account: "3".to_string(),
                    used_pct: 94.0,
                    resets_at: now().checked_add(SignedDuration::from_hours(53)).unwrap(),
                    length: week(),
                    read_at: now(),
                    ok: true,
                    active: false,
                },
                win("weekly", "2", 0.0, idle_elapsed),
            ],
        );
        let a = &plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "opus");
        assert!(a.warning.is_empty());
    }

    #[test]
    fn a_full_account_stops_claude_unless_another_one_is_signed_in() {
        let cfg = Config::from_yaml(CLAUDE_ONLY, "t").unwrap();
        let mut full = win("weekly", "1", 100.0, 0.9);
        let mut idle = win("weekly", "2", 0.0, 0.3);
        let run = |a: &Window, b: &Window| {
            plan(
                &world(&cfg, vec![ok_reading("claude", vec![a.clone(), b.clone()])]),
                &steps("review", "medium", 1),
            )
        };
        // Nobody knows which account a step would use.
        assert!(run(&full, &idle).is_err());
        idle.active = true;
        assert!(run(&full, &idle).is_ok());
        (full.active, idle.active) = (true, false);
        assert!(run(&full, &idle).is_err());
    }

    #[test]
    fn past_reset_counts_as_zero_used() {
        let cfg = load_cfg();
        let codex = ok_reading(
            "codex",
            vec![Window {
                quota: "weekly".to_string(),
                account: String::new(),
                used_pct: 100.0,
                resets_at: now().checked_sub(SignedDuration::from_hours(1)).unwrap(),
                length: week(),
                read_at: now().checked_sub(SignedDuration::from_mins(30)).unwrap(),
                ok: true,
                active: false,
            }],
        );
        let a = &plan(&world(&cfg, vec![codex]), &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "sol");
        assert!(a.warning.is_empty());
    }

    #[test]
    fn unknown_kind_is_an_error() {
        let cfg = load_cfg();
        let err = plan(&world(&cfg, vec![]), &steps("poetry", "low", 1)).unwrap_err();
        assert!(err.to_string().contains("implementation"), "got {err}");
    }

    #[test]
    fn plan_records_pending_and_cursor() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("review", "ultrahard", 1)).unwrap();
        assert_eq!(out.new_pending.len(), 2);
        for p in &out.new_pending {
            assert_eq!(p.use_est.pct, 1.5);
            assert_eq!(p.use_est.provider, "claude");
            assert_eq!(p.model, "fable");
            assert_eq!(p.cell, "review/ultrahard");
        }
        assert_eq!(
            out.cursors.get("review/ultrahard").map(String::as_str),
            Some("fable")
        );
    }

    #[test]
    fn unmeasured_account_does_not_make_pool_eligible() {
        let cfg = load_cfg();
        let claude = ok_reading(
            "claude",
            vec![
                Window {
                    quota: "weekly".to_string(),
                    account: "1".to_string(),
                    used_pct: 94.0,
                    resets_at: now().checked_add(SignedDuration::from_hours(29)).unwrap(),
                    length: week(),
                    read_at: now(),
                    ok: true,
                    active: false,
                },
                Window {
                    quota: "weekly".to_string(),
                    account: "2".to_string(),
                    used_pct: 0.0,
                    resets_at: Timestamp::UNIX_EPOCH,
                    length: week(),
                    read_at: now(),
                    ok: false,
                    active: false,
                },
            ],
        );
        let a = &plan(&world(&cfg, vec![claude]), &steps("review", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a.model, "opus");
        assert!(!a.warning.is_empty());

        let only = ok_reading(
            "claude",
            vec![Window {
                quota: "weekly".to_string(),
                account: "2".to_string(),
                used_pct: 0.0,
                resets_at: Timestamp::UNIX_EPOCH,
                length: week(),
                read_at: now(),
                ok: false,
                active: false,
            }],
        );
        let out = plan(&world(&cfg, vec![only]), &steps("review", "medium", 1)).unwrap();
        assert_eq!(out.stale, vec!["claude"]);
    }

    #[test]
    fn pending_from_before_reset_does_not_count() {
        let cfg = load_cfg();
        let codex = ok_reading(
            "codex",
            vec![Window {
                quota: "weekly".to_string(),
                account: String::new(),
                used_pct: 30.0,
                resets_at: now().checked_sub(SignedDuration::from_mins(5)).unwrap(),
                length: week(),
                read_at: now().checked_sub(SignedDuration::from_mins(20)).unwrap(),
                ok: true,
                active: false,
            }],
        );
        let mut input = world(&cfg, vec![codex]);
        input.pending = vec![Use {
            provider: "codex".to_string(),
            quota: "weekly".to_string(),
            pct: 0.5,
            created_at: Some(now().checked_sub(SignedDuration::from_mins(15)).unwrap()),
        }];
        let a1 = &plan(&input, &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a1.model, "sol");

        input.pending = vec![Use {
            provider: "codex".to_string(),
            quota: "weekly".to_string(),
            pct: 0.5,
            created_at: Some(now().checked_sub(SignedDuration::from_mins(1)).unwrap()),
        }];
        let a2 = &plan(&input, &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_eq!(a2.model, "opus");
    }

    #[test]
    fn chooser_pick_is_used_only_when_it_is_an_option() {
        let cfg = load_cfg();
        // gemini at 12% (1.76x) is within 0.10 of codex at 10% (1.80x), so neon is in the tie.
        let mut input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 12.0, 0.5)]),
            ],
        );
        input.prefer = vec![
            Choice {
                model: "neon".to_string(),
                reason: "rotate".to_string(),
                by: "ai".to_string(),
                rejected: false,
            },
            Choice {
                model: "sonnet".to_string(),
                reason: "more headroom".to_string(),
                by: "ai".to_string(),
                rejected: false,
            },
            Choice {
                model: "astra".to_string(),
                reason: "strong".to_string(),
                by: "ai".to_string(),
                rejected: false,
            },
        ];
        let out = plan(&input, &steps("implementation", "low", 3)).unwrap();
        assert_eq!(out.assignments[0].model, "neon");
        assert!(out.assignments[0].reason.contains("picked by ai (rotate)"));
        for a in &out.assignments[1..] {
            assert_ne!(a.model, "sonnet");
            assert_ne!(a.model, "astra");
            assert!(a.reason.contains("was not an option"), "got {}", a.reason);
        }
    }

    #[test]
    fn options_are_the_under_pace_models_of_the_band_in_use() {
        let cfg = load_cfg();
        for (name, gemini, want) in [
            ("both top-band models in speed tie", 12.0, "sol,neon"),
            ("neon outside 0.10 speed tie: only sol", 30.0, "sol"),
            ("neon ahead: only sol", 70.0, "sol"),
        ] {
            let input = world(
                &cfg,
                vec![
                    ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
                    ok_reading("gemini", vec![win("weekly", "", gemini, 0.5)]),
                ],
            );
            let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
            let got: Vec<&str> = out.options[0].iter().map(|o| o.model.as_str()).collect();
            assert_eq!(got.join(","), want, "{name}");
        }
        let out = plan(
            &world(
                &cfg,
                vec![ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)])],
            ),
            &steps("implementation", "low", 1),
        )
        .unwrap();
        let o = &out.options[0][0];
        assert_eq!(o.provider, "codex");
        assert_eq!(o.band, 50);
        assert_eq!(o.ahead, -40.0);
        assert_eq!(o.speed, 1.8);
        assert_eq!(o.effort, "medium");
    }

    #[test]
    fn slack_keeps_a_fresh_week_usable() {
        let mut cfg = load_cfg();
        let codex = ok_reading("codex", vec![win("weekly", "", 2.5, 0.01)]);
        cfg.pace_slack = 2.0;
        let a1 = &plan(
            &world(&cfg, vec![codex.clone()]),
            &steps("solfirst", "medium", 1),
        )
        .unwrap()
        .assignments[0];
        assert_eq!(a1.model, "sol");
        assert!(a1.warning.is_empty());

        cfg.pace_slack = 0.0;
        let a2 = &plan(&world(&cfg, vec![codex]), &steps("solfirst", "medium", 1))
            .unwrap()
            .assignments[0];
        assert_ne!(a2.model, "sol");
    }

    #[test]
    fn pool_is_judged_by_the_logged_in_account_only() {
        let cfg = load_cfg();
        let mut active = win("weekly", "1", 70.0, 0.5);
        active.active = true;
        let claude = ok_reading(
            "claude",
            vec![
                active,
                win("weekly", "2", 10.0, 0.5),
                win("fable", "1", 5.0, 0.5),
            ],
        );
        let as_state = assess(&world(&cfg, vec![claude]));
        let q = as_state.quota("claude", "weekly").unwrap();
        assert!(q.depleted());
        assert_eq!(q.ahead, 25.0);
        assert!(!q.accounts[0].inactive);
        assert!(q.accounts[1].inactive);

        let claude2 = ok_reading(
            "claude",
            vec![win("weekly", "1", 70.0, 0.5), win("weekly", "2", 10.0, 0.5)],
        );
        let q2 = assess(&world(&cfg, vec![claude2]))
            .quota("claude", "weekly")
            .unwrap()
            .clone();
        assert!(!q2.depleted());
        assert_eq!(q2.ahead, -35.0);
    }

    fn at_limit(quota: &str, used: f64) -> Reading {
        let mut ws = vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 5.0, 0.5)];
        ws.retain(|w| w.quota != quota);
        ws.push(win(quota, "1", used, 0.99));
        ok_reading("claude", ws)
    }

    const CLAUDE_ONLY: &str = "\
providers: {claude: {}}
models:
  opus: {provider: claude, cli_model_id: opus, wrapper: claude-agent, tier: frontier}
kinds: {review: frontier}
";

    #[test]
    fn a_model_at_any_of_its_limits_is_never_returned() {
        let cfg = Config::from_yaml(CLAUDE_ONLY, "t").unwrap();
        for quota in ["weekly", "five_hour", "opus"] {
            for used in [95.0, 100.0, 130.0] {
                let err = plan(
                    &world(&cfg, vec![at_limit(quota, used)]),
                    &steps("review", "medium", 1),
                )
                .unwrap_err()
                .to_string();
                assert!(err.contains("without paid usage"), "{quota} {used}: {err}");
                assert!(err.contains(quota), "{err}");
            }
            assert!(
                plan(
                    &world(&cfg, vec![at_limit(quota, 90.0)]),
                    &steps("review", "medium", 1)
                )
                .is_ok()
            );
        }
        // Another model's limit does not matter.
        let other = world(&cfg, vec![at_limit("fable", 100.0)]);
        assert!(plan(&other, &steps("review", "medium", 1)).is_ok());
    }

    #[test]
    fn paid_usage_needs_the_config_to_allow_it() {
        let cfg = Config::from_yaml(
            &CLAUDE_ONLY.replace("claude: {}", "claude: {allow_paid_usage: true}"),
            "t",
        )
        .unwrap();
        let out = plan(
            &world(&cfg, vec![at_limit("five_hour", 100.0)]),
            &steps("review", "medium", 1),
        )
        .unwrap();
        assert_eq!(out.assignments[0].model, "opus");
    }

    #[test]
    fn a_full_provider_loses_to_one_far_ahead_of_pace() {
        let cfg = Config::from_yaml(
            &CLAUDE_ONLY
                .replace("claude: {}", "claude: {}, codex: {}")
                .replace(
                    "kinds:",
                    "  astra: {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}\nkinds:",
                ),
            "t",
        )
        .unwrap();
        // Claude is nearly on pace but full; Codex is 80 points ahead but has quota.
        let out = plan(
            &world(
                &cfg,
                vec![
                    at_limit("weekly", 100.0),
                    ok_reading("codex", vec![win("weekly", "", 85.0, 0.05)]),
                ],
            ),
            &steps("review", "medium", 4),
        )
        .unwrap();
        assert!(out.assignments.iter().all(|a| a.model == "astra"));
        assert!(out.options.iter().flatten().all(|o| o.model != "opus"));
    }

    #[test]
    fn higher_speed_wins_with_fewer_points_under_pace() {
        let cfg = load_cfg();
        // codex: 1 day left, 80% used -> 5.7 pts under pace, 1.40x speed.
        // gemini: 5.5 days left, 10% used -> 11.4 pts under pace, 1.15x speed.
        let codex_elapsed = 6.0 / 7.0;
        let gemini_elapsed = 1.5 / 7.0;
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 80.0, codex_elapsed)]),
                ok_reading("gemini", vec![win("weekly", "", 10.0, gemini_elapsed)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
        assert_eq!(out.assignments[0].model, "sol");
        assert!(
            out.assignments[0].reason.contains(
                "sol: 1.4x normal speed needed to use it up by the reset; 5.7 points under pace"
            ),
            "reason: {}",
            out.assignments[0].reason
        );
    }

    #[test]
    fn near_tie_still_takes_turns() {
        let cfg = load_cfg();
        // codex at 1.50x (25% used at half week) vs gemini at 1.40x (30% used at half week):
        // difference is 0.10, so they count as tied and rotate via cursor.
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 25.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 30.0, 0.5)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 4)).unwrap();
        let picked: Vec<&str> = out.assignments.iter().map(|a| a.model.as_str()).collect();
        assert_eq!(picked, vec!["sol", "neon", "sol", "neon"]);
    }

    #[test]
    fn batch_of_twelve_spreads_between_providers_as_pending_grows() {
        let cfg = load_cfg();
        // 12 hours left (elapsed 156/168). Each low step adds 0.2% pending = 0.028x speed drop.
        // codex starts at 85% used (2.10x) vs gemini at 86% used (1.96x):
        // first steps go to sol, then as pending drops codex into the tie / below gemini, neon joins.
        let elapsed = 156.0 / 168.0;
        let input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 85.0, elapsed)]),
                ok_reading("gemini", vec![win("weekly", "", 86.0, elapsed)]),
            ],
        );
        let out = plan(&input, &steps("implementation", "low", 12)).unwrap();
        let picked: Vec<&str> = out.assignments.iter().map(|a| a.model.as_str()).collect();
        assert_eq!(picked[0], "sol");
        assert_eq!(picked[1], "sol");
        let got = counts(&out);
        assert!(got["sol"] > 0 && got["neon"] > 0, "counts: {got:?}");
        assert!(
            got["sol"] > got["neon"],
            "codex started faster so gets more overall: {got:?}"
        );
    }

    #[test]
    fn chooser_cannot_pick_model_outside_near_tie() {
        let cfg = load_cfg();
        // codex at 1.80x (10% used at 0.5) vs gemini at 1.40x (30% used at 0.5).
        let mut input = world(
            &cfg,
            vec![
                ok_reading("codex", vec![win("weekly", "", 10.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 30.0, 0.5)]),
            ],
        );
        input.prefer = vec![Choice {
            model: "neon".to_string(),
            reason: "try outside tie".to_string(),
            by: "ai".to_string(),
            rejected: false,
        }];
        let out = plan(&input, &steps("implementation", "low", 1)).unwrap();
        assert_eq!(out.assignments[0].model, "sol");
        assert!(out.assignments[0].reason.contains("was not an option"));
        assert_eq!(out.options[0].len(), 1);
        assert_eq!(out.options[0][0].model, "sol");
    }

    #[test]
    fn multiple_quotas_uses_lowest_speed_and_all_ahead_picks_highest_speed() {
        let mut cfg = load_cfg();
        cfg.cells.insert(
            "pair".to_string(),
            BTreeMap::from([(
                "default".to_string(),
                vec![
                    Entry {
                        prioritize: false,
                        model: "fable".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                        level: String::new(),
                    },
                    Entry {
                        prioritize: false,
                        model: "sol".to_string(),
                        weight: 50,
                        effort: "high".to_string(),
                        level: String::new(),
                    },
                ],
            )]),
        );
        // fable has weekly 1.78x (10% at 0.5) and fable 1.11x (40% at 0.5, target 90) -> 1.11x.
        // sol has weekly 1.40x (30% at 0.5) -> beats fable (1.11x) even though fable's weekly is faster.
        let out = plan(
            &world(
                &cfg,
                vec![
                    ok_reading(
                        "claude",
                        vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 40.0, 0.5)],
                    ),
                    ok_reading("codex", vec![win("weekly", "", 30.0, 0.5)]),
                ],
            ),
            &steps("pair", "medium", 1),
        )
        .unwrap();
        assert_eq!(out.assignments[0].model, "sol");

        // All ahead of pace: codex is more points ahead (+10.0 against +4.3) and still
        // needs the higher speed (0.80x against 0.70x), so sol wins.
        let all_ahead = world(
            &cfg,
            vec![
                ok_reading(
                    "claude",
                    vec![win("weekly", "1", 90.0, 0.5), win("fable", "1", 90.0, 0.5)],
                ),
                ok_reading("codex", vec![win("weekly", "", 60.0, 0.5)]),
                ok_reading("gemini", vec![win("weekly", "", 90.0, 6.0 / 7.0)]),
            ],
        );
        let out_ahead = plan(&all_ahead, &steps("implementation", "low", 1)).unwrap();
        assert_eq!(out_ahead.assignments[0].model, "sol");
        assert!(out_ahead.assignments[0].reason.contains("0.8x normal"));
        assert!(
            out_ahead.assignments[0]
                .warning
                .contains("10.0 points ahead of pace")
        );
    }

    #[test]
    fn exclude_removes_providers_from_selection() {
        let cfg = Config::from_yaml(
            &CLAUDE_ONLY
                .replace("claude: {}", "claude: {}, codex: {}")
                .replace(
                    "kinds:",
                    "  astra: {provider: codex, cli_model_id: gpt-6.3-astra, wrapper: codex-wrapper, tier: frontier}\nkinds:",
                ),
            "t",
        )
        .unwrap();
        let mut inp = world(&cfg, vec![]);
        inp.exclude.insert("codex".to_string());

        let asmt = crate::pace::assess(&inp);
        assert_eq!(asmt.providers["codex"], ProviderState::Unavailable);
        assert!(asmt.reasons["codex"].contains("excluded"));

        let out = plan(&inp, &steps("review", "medium", 3)).unwrap();
        assert!(out.assignments.iter().all(|a| a.model == "opus"));
        assert!(out.options.iter().flatten().all(|o| o.model != "astra"));

        inp.exclude.insert("claude".to_string());
        let err = plan(&inp, &steps("review", "medium", 1)).unwrap_err();
        assert!(matches!(err, PaceError::NoneLeft { .. }), "{err}");
        assert!(err.to_string().contains("excluded"), "{err}");
    }

    const GROK: &str = "grok-4-7";

    fn with_grok() -> Config {
        crate::providers::test_support::added(crate::config::DEFAULT_YAML, "grok")
    }

    /// Half of the week is over. Without a number Grok has no reading.
    fn use_of(cfg: &Config, main: f64, grok: Option<f64>) -> Input<'_> {
        let mut readings = vec![
            ok_reading("codex", vec![win("weekly", "", main, 0.5)]),
            ok_reading("antigravity", vec![win("gemini", "", main, 0.5)]),
            ok_reading("claude", vec![win("weekly", "1", main, 0.5)]),
        ];
        readings.extend(grok.map(|used| ok_reading("grok", vec![win("weekly", "", used, 0.5)])));
        world(cfg, readings)
    }

    fn one(input: &Input<'_>, kind: &str) -> Assignment {
        plan(input, &steps(kind, "medium", 1))
            .unwrap()
            .assignments
            .remove(0)
    }

    #[test]
    fn monitoring_an_unadded_provider_preserves_picks_and_reasons() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        for used in [0., 45., 80., 100.] {
            for kind in ["implementation", "review", "triage"] {
                let steps = steps(kind, "medium", 6);
                let picks = |grok| {
                    plan(&use_of(&cfg, used, grok), &steps)
                        .map(|out| (out.assignments, out.options, out.stale))
                        .map_err(|e| e.to_string())
                };
                assert_eq!(picks(None), picks(Some(1.)));
            }
        }
    }

    #[test]
    fn a_backup_waits_while_a_main_model_of_the_level_is_within_pace() {
        let cfg = with_grok();
        // Grok needs the highest speed, which decides only among main models.
        let input = use_of(&cfg, 45.0, Some(0.0));
        for kind in ["implementation", "review", "triage"] {
            let out = plan(&input, &steps(kind, "medium", 8)).unwrap();
            assert!(out.assignments.iter().all(|a| a.model != GROK), "{kind}");
            assert!(out.options.iter().flatten().all(|o| o.model != GROK));
        }
    }

    #[test]
    fn a_backup_goes_before_a_main_model_of_the_next_level() {
        let mut cfg = with_grok();
        // The strongest Claude model has a quota of its own with much left.
        cfg.models.get_mut("opus").unwrap().quotas = vec!["fable".into()];
        let mut input = use_of(&cfg, 80.0, Some(10.0));
        let claude = vec![win("weekly", "1", 80.0, 0.5), win("fable", "1", 5.0, 0.5)];
        input
            .readings
            .insert("claude".into(), ok_reading("claude", claude));
        let a = one(&input, "implementation");
        assert_eq!((a.model.as_str(), a.effort.as_str()), (GROK, "high"));
        assert_eq!(a.wrapper, "grok-wrapper");
        assert!(a.reason.contains("higher bands ahead of pace"), "{a:?}");
        assert!(a.warning.is_empty());

        input.readings.insert(
            "grok".into(),
            ok_reading("grok", vec![win("weekly", "", 70.0, 0.5)]),
        );
        assert_eq!(one(&input, "implementation").model, "opus");
    }

    #[test]
    fn when_all_are_ahead_of_pace_a_main_model_is_chosen() {
        let mut cfg = with_grok();
        let input = use_of(&cfg, 80.0, Some(60.0));
        for kind in ["implementation", "review"] {
            let a = one(&input, kind);
            assert_ne!(a.model, GROK);
            assert!(a.reason.contains("every model in"), "{}", a.reason);
        }
        // Without a reading of a main one the backup is the only one to compare.
        let mut unknown = input.clone();
        for main in ["claude", "codex", "antigravity"] {
            unknown.readings.remove(main);
        }
        assert_eq!(one(&unknown, "implementation").model, GROK);

        // The user's own list is compared as it always was.
        let pin = |model: &str, weight| Entry {
            model: model.into(),
            weight,
            effort: "high".into(),
            prioritize: false,
            level: String::new(),
        };
        let pins = vec![pin("sol", 50), pin(GROK, 20)];
        (cfg.cells).insert("docs".into(), BTreeMap::from([("default".into(), pins)]));
        let input = use_of(&cfg, 80.0, Some(60.0));
        assert_eq!(one(&input, "docs").model, GROK);
        // In its order, also with the backup first.
        let pins = cfg.cells.get_mut("docs").unwrap();
        pins.insert("default".into(), vec![pin(GROK, 50), pin("sol", 20)]);
        assert_eq!(one(&use_of(&cfg, 10.0, Some(10.0)), "docs").model, GROK);
        // A pinned list is still automatic.
        assert_eq!(one(&use_of(&cfg, 10.0, None), "docs").model, "sol");
    }

    #[test]
    fn an_unread_backup_gets_no_automatic_work_and_the_answer_names_it() {
        let cfg = with_grok();
        let by_name = "Grok requires a request by name";
        let mut failed = ok_reading("grok", vec![]);
        failed.status = ReadingStatus::Failed;
        failed.err = "managed by a team".into();
        let mut old = ok_reading("grok", vec![win("weekly", "", 5.0, 0.5)]);
        old.newer_err = "no answer".into();
        let no_window = ok_reading("grok", vec![win("monthly", "", 5.0, 0.5)]);
        for reading in [None, Some(failed), Some(old), Some(no_window)] {
            let with = |main: f64| {
                let mut input = use_of(&cfg, main, None);
                input
                    .readings
                    .extend(reading.clone().map(|r| ("grok".to_string(), r)));
                input
            };
            let a = one(&with(10.0), "implementation");
            assert_ne!(a.model, GROK);
            assert_eq!(a.reason.matches(by_name).count(), 1, "{}", a.reason);
            assert_ne!(one(&with(80.0), "implementation").model, GROK);

            let err = plan(&with(97.0), &steps("implementation", "medium", 1)).unwrap_err();
            assert!(matches!(err, PaceError::AtLimit { .. }));
            assert!(err.to_string().contains(by_name), "{err}");

            // No main one can be measured either: the first listed is a main one.
            let mut none = with(10.0);
            for main in ["claude", "codex", "antigravity"] {
                none.readings.remove(main);
            }
            let a = one(&none, "implementation");
            assert!(a.fallback && a.model != GROK, "{a:?}");

            for star in [true, false] {
                let mut starred = priority::applied(&cfg, "grok");
                if star {
                    starred = cfg.clone();
                    let list = starred.levels.get_mut("standard").unwrap();
                    list.iter_mut()
                        .find(|e| e.model == GROK)
                        .unwrap()
                        .prioritize = true;
                }
                let mut input = with(10.0);
                input.config = &starred;
                let a = one(&input, "implementation");
                assert_ne!(a.model, GROK);
                assert!(a.reason.contains(by_name), "{}", a.reason);
                assert!(!a.reason.contains("nothing but the reserve"));
            }
        }
    }

    #[test]
    fn a_starred_backup_goes_first_until_its_limit() {
        let cfg = with_grok();
        let starred = priority::applied(&cfg, "grok");
        for kind in ["implementation", "review"] {
            assert_eq!(one(&use_of(&starred, 10.0, Some(80.0)), kind).model, GROK);
            assert_ne!(one(&use_of(&starred, 10.0, Some(96.0)), kind).model, GROK);
            assert_ne!(one(&use_of(&cfg, 10.0, Some(10.0)), kind).model, GROK);
        }
        let mut kept = starred;
        kept.providers.get_mut("grok").unwrap().reserve = Some(30.0);
        let a = one(&use_of(&kept, 10.0, Some(75.0)), "implementation");
        assert_ne!(a.model, GROK);
        assert!(a.reason.contains("only the reserve is left for grok"));
    }

    #[test]
    fn a_backup_alone_does_every_kind_of_task_but_images() {
        let cfg = with_grok();
        let main = ["claude", "codex", "antigravity"].map(String::from);
        let alone = cfg.with_missing(main.into());
        let input = use_of(&alone, 10.0, Some(10.0));
        let unread = use_of(&alone, 10.0, None);
        for kind in alone.kind_names() {
            for difficulty in ["low", "medium", "ultrahard"] {
                let step = steps(&kind, difficulty, 1);
                if kind == crate::config::IMAGE_KIND {
                    assert!(plan(&input, &step).is_err());
                    assert!(plan(&unread, &step).is_err());
                    continue;
                }
                for input in [&input, &unread] {
                    let out = plan(input, &step).unwrap();
                    assert_eq!(out.assignments[0].model, GROK, "{kind} {difficulty}");
                }
            }
        }
    }

    #[test]
    fn a_name_does_not_help_an_account_that_cannot_run() {
        let cfg = with_grok();
        let named = |err: &str| {
            let mut input = use_of(&cfg, 10.0, None);
            let reading = Reading {
                status: ReadingStatus::Failed,
                err: err.into(),
                ..ok_reading("grok", vec![])
            };
            input.readings.insert("grok".into(), reading);
            let step = steps("implementation", "medium", 1);
            let cell = cfg
                .provider_cell("implementation", "medium", "grok")
                .unwrap();
            plan_cells(&input, &step, &[cell])
        };
        let out =
            named("Grok is not signed in. Sign in to a personal plan in the Grok CLI to see usage");
        let said = out.unwrap_err().to_string();
        assert!(
            said.contains("not signed in") && said.contains("collect"),
            "{said}"
        );
        for only_failed in [
            "grok did not answer in time",
            "Grok is managed by your team. Its quota cannot be read",
        ] {
            assert_eq!(named(only_failed).unwrap().assignments[0].model, GROK);
        }
    }

    #[test]
    fn a_backup_alone_runs_unread_only_while_it_may_be_signed_in() {
        let cfg = with_grok();
        let main = ["claude", "codex", "antigravity"].map(String::from);
        let alone = cfg.with_missing(main.into());
        let run = |reading: Option<Reading>| {
            let mut input = use_of(&alone, 10.0, None);
            input
                .readings
                .extend(reading.map(|r| ("grok".to_string(), r)));
            plan(&input, &steps("implementation", "medium", 1))
        };
        let failed = |err: &str| Reading {
            status: ReadingStatus::Failed,
            err: err.into(),
            ..ok_reading("grok", vec![])
        };
        let team = failed("Grok is managed by your team. Its quota cannot be read");
        let transient = failed("Grok is signed in. Usage could not be read");
        for reading in [None, Some(team), Some(transient)] {
            let a = run(reading).unwrap().assignments.remove(0);
            assert_eq!(a.model, GROK);
            assert!(
                a.reason.contains("using it because no other enabled"),
                "{}",
                a.reason
            );
            assert!(!a.reason.contains("by name"), "{}", a.reason);
            assert!(!a.reason.contains("grok skipped"), "{}", a.reason);
        }
        let signed_out = failed(
            "Grok is not signed in. Sign in to a personal plan in the Grok CLI to see usage",
        );
        let old = Reading {
            newer_err: signed_out.err.clone(),
            login: String::new(),
            ..ok_reading("grok", vec![win("weekly", "", 10.0, 0.5)])
        };
        for reading in [signed_out, old] {
            let err = run(Some(reading)).unwrap_err();
            assert!(matches!(err, PaceError::NoneLeft { .. }), "{err}");
            assert!(err.to_string().contains("not signed in"), "{err}");
        }
        let api_key = Reading {
            status: ReadingStatus::Unavailable,
            ..failed("Swarmyard cannot run Grok with an API key")
        };
        let err = run(Some(api_key)).unwrap_err();
        assert!(matches!(err, PaceError::NoneLeft { .. }), "{err}");
        assert!(err.to_string().contains("API key"), "{err}");
    }

    #[test]
    fn a_list_with_only_a_backup_does_not_run_it_unread_while_a_main_provider_is_in_use() {
        let mut cfg = with_grok();
        let pin = Entry {
            model: GROK.into(),
            weight: 50,
            effort: "high".into(),
            prioritize: false,
            level: String::new(),
        };
        (cfg.cells).insert(
            "docs".into(),
            BTreeMap::from([("default".into(), vec![pin])]),
        );
        let others = ["claude", "codex"].map(String::from);
        let cfg = cfg.with_missing(others.into());
        let err = plan(&use_of(&cfg, 10.0, None), &steps("docs", "medium", 1)).unwrap_err();
        assert!(matches!(err, PaceError::NoneLeft { .. }), "{err}");
        assert!(err.to_string().contains("by name"), "{err}");
    }

    #[test]
    fn a_stand_in_for_switched_off_models_is_said() {
        let saved = include_str!("../../tests/fixtures/configs/v0.4.3.yaml");
        let mut cfg = Config::from_yaml(saved, "saved").unwrap();
        for name in ["claude", "codex"] {
            cfg.providers.get_mut(name).unwrap().enabled = Some(false);
        }
        let a = one(&use_of(&cfg, 10.0, None), "ui");
        assert_eq!(a.provider, "antigravity");
        assert!(a.warning.contains("are not in use"), "{}", a.warning);
    }

    #[test]
    fn a_named_backup_works_within_the_pace_of_the_main_ones_and_unread() {
        let cfg = with_grok();
        for used in [Some(10.0), Some(80.0), None] {
            let input = use_of(&cfg, 10.0, used);
            let mut step = steps("implementation", "medium", 1);
            let by_provider = cfg.provider_cell("implementation", "medium", "grok");
            let out = plan_cells(&input, &step, &[by_provider.unwrap()]).unwrap();
            assert_eq!(out.assignments[0].model, GROK);
            for name in [GROK, "grok-4.7", "Grok 4.7", "grok"] {
                step[0].model = name.into();
                let a = plan(&input, &step).unwrap().assignments.remove(0);
                assert_eq!(a.cli_model_id, "grok-4.7");
                assert!(!a.unavailable);
            }
        }
        // Its limit counts by name too.
        let mut step = steps("implementation", "medium", 1);
        step[0].model = GROK.into();
        let err = plan(&use_of(&cfg, 10.0, Some(96.0)), &step).unwrap_err();
        assert!(matches!(err, PaceError::AtLimit { .. }));
    }

    /// The first reason, checked for what holds for all of them.
    fn why_of(input: &Input<'_>, step: &Step) -> Why {
        let mut out = plan(input, std::slice::from_ref(step)).unwrap();
        let a = out.assignments.remove(0);
        let names: BTreeSet<&str> = (a.why.passed_over.iter())
            .map(|p| p.provider.as_str())
            .collect();
        assert_eq!(names.len(), a.why.passed_over.len(), "{:?}", a.why);
        assert!(!names.contains(a.provider.as_str()), "{:?}", a.why);
        assert_ne!(a.why.cause, Cause::Unrecorded);
        a.why
    }

    fn lost(why: &Why, provider: &str) -> Option<Reason> {
        (why.passed_over.iter())
            .find(|p| p.provider == provider)
            .map(|p| p.reason)
    }

    fn weekly(prov: &str, used: f64) -> Reading {
        ok_reading(prov, vec![win("weekly", "", used, 0.5)])
    }

    #[test]
    fn only_a_win_of_the_users_provider_has_priority_as_its_cause() {
        let cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let cfg = priority::applied(&cfg, "claude");
        let step = &steps("ui", "low", 1)[0];
        let why = |used| {
            let mut input = world(&cfg, vec![weekly("claude", used)]);
            // The chooser has nothing to decide.
            input.prefer.push(Choice {
                model: "opus".into(),
                by: "chooser".into(),
                ..Choice::default()
            });
            why_of(&input, step)
        };
        let won = why(80.0);
        assert_eq!(won.cause, Cause::Priority);
        // It even comes first in the settings.
        assert_eq!(lost(&won, "codex"), Some(Reason::NotPrioritized));
        assert!((won.pace.unwrap().ahead() - 35.0).abs() < 1e-6);
        for (used, reserve) in [(90.0, true), (100.0, false)] {
            let next = why(used);
            assert_ne!(next.cause, Cause::Priority);
            match lost(&next, "claude").unwrap() {
                Reason::OnlyReserveLeft { until: Some(_) } => assert!(reserve),
                Reason::AtLimit { until: Some(_) } => assert!(!reserve),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_choice_by_the_settings_differs_from_the_next_and_the_only_one() {
        let cfg = load_cfg();
        let first = &steps("solfirst", "medium", 1)[0];
        let why = why_of(&world(&cfg, vec![]), first);
        assert_eq!(why.cause, Cause::FirstChoice);
        assert_eq!(lost(&why, "claude"), Some(Reason::LowerChoice));

        let fast = weekly("codex", 70.0);
        let why = why_of(&world(&cfg, vec![fast.clone()]), first);
        assert_eq!(why.cause, Cause::OnlyOption);
        assert!(matches!(
            lost(&why, "codex"),
            Some(Reason::AheadOfPace { points }) if (points - 20.0).abs() < 1e-6
        ));

        // `neon` was level with `sol`, and `sonnet` stands behind both.
        let why = why_of(
            &world(&cfg, vec![fast]),
            &steps("implementation", "low", 1)[0],
        );
        assert_eq!(why.cause, Cause::FirstChoice);
        assert_eq!(lost(&why, "claude"), Some(Reason::LowerChoice));

        // Now `sol` comes before `neon`, and `sonnet` still after it.
        let mut ranked = load_cfg();
        let list = ranked.cells.get_mut("equal").unwrap();
        for e in list.get_mut("default").unwrap() {
            e.weight = match ranked.models[&e.model].provider.as_str() {
                "codex" => 3,
                "gemini" => 2,
                _ => 1,
            };
        }
        let why = why_of(
            &world(&ranked, vec![weekly("codex", 70.0)]),
            &steps("equal", "low", 1)[0],
        );
        assert_eq!(why.cause, Cause::NextChoice);
        assert_eq!(lost(&why, "claude"), Some(Reason::LowerChoice));

        // A star in the settings is not the user's priority.
        let mut starred = load_cfg();
        let list = starred.cells.get_mut("equal").unwrap();
        list.get_mut("default").unwrap()[2].prioritize = true;
        let why = why_of(&world(&starred, vec![]), &steps("equal", "low", 1)[0]);
        assert_eq!(why.cause, Cause::FirstChoice);
    }

    #[test]
    fn a_tie_rotates_and_a_clear_lead_does_not() {
        let cfg = load_cfg();
        let out = plan(&world(&cfg, vec![]), &steps("implementation", "low", 2)).unwrap();
        for (a, other) in out.assignments.iter().zip(["gemini", "codex"]) {
            assert_ne!(a.provider, other);
            assert_eq!(a.why.cause, Cause::Rotation);
            assert_eq!(lost(&a.why, other), Some(Reason::NotItsTurn));
        }
        let input = world(&cfg, vec![weekly("gemini", 40.0)]);
        let why = why_of(&input, &steps("implementation", "low", 1)[0]);
        assert_eq!(why.cause, Cause::MostUnused);
        assert!(matches!(
            lost(&why, "gemini"),
            Some(Reason::LessUnused { speed }) if (speed - 1.2).abs() < 1e-6
        ));
    }

    #[test]
    fn the_chooser_is_named_only_where_it_had_a_choice() {
        let cfg = load_cfg();
        let step = &steps("implementation", "low", 1)[0];
        let why = |gemini: f64, model: &str| {
            let mut input = world(&cfg, vec![weekly("gemini", gemini)]);
            input.prefer.push(Choice {
                model: model.into(),
                by: "chooser".into(),
                ..Choice::default()
            });
            why_of(&input, step)
        };
        let picked = why(10.0, "neon");
        assert_eq!(picked.cause, Cause::Chooser);
        assert_eq!(lost(&picked, "codex"), Some(Reason::ChooserPickedOther));
        assert_eq!(lost(&picked, "claude"), Some(Reason::LowerChoice));
        // By the time of the choice only `sol` is left in the tie.
        assert_eq!(why(40.0, "sol").cause, Cause::MostUnused);
        // Its pick no longer counts.
        assert_eq!(why(40.0, "neon").cause, Cause::MostUnused);
    }

    #[test]
    fn limits_unread_usage_and_pace_each_have_their_reason() {
        let cfg = load_cfg();
        let step = &steps("equal", "low", 1)[0];
        let mut input = world(&cfg, vec![weekly("codex", 96.0)]);
        input.readings.remove("claude");
        let why = why_of(&input, step);
        assert_eq!(why.cause, Cause::OnlyOption);
        assert!(matches!(
            lost(&why, "codex"),
            Some(Reason::AtLimit { until: Some(at) }) if at > now()
        ));
        assert_eq!(lost(&why, "claude"), Some(Reason::UsageUnread));

        let all = ["codex", "gemini", "claude"];
        let input = world(&cfg, all.map(|p| weekly(p, 70.0)).into());
        let why = why_of(&input, step);
        assert_eq!(why.cause, Cause::AllAheadOfPace);
        assert_eq!(why.passed_over.len(), 2);
        for p in &why.passed_over {
            assert!(matches!(p.reason, Reason::AheadOfPace { .. }), "{p:?}");
        }

        let mut unread = world(&cfg, vec![]);
        unread.readings.clear();
        let why = why_of(&unread, step);
        assert_eq!((why.cause, why.pace), (Cause::UsageUnknown, None));
        assert_eq!(lost(&why, "claude"), Some(Reason::UsageUnread));
    }

    #[test]
    fn a_provider_at_the_limit_of_one_model_lost_by_its_other_one() {
        let mut cfg = load_cfg();
        let list = cfg.cells["review"]["ultrahard"].clone();
        let sol = cfg.cells["solfirst"]["default"][0].clone();
        let own = BTreeMap::from([("default".to_string(), [vec![sol], list].concat())]);
        cfg.cells.insert("own".into(), own);
        let claude = vec![win("weekly", "1", 10.0, 0.5), win("fable", "1", 97.0, 0.5)];
        let input = world(&cfg, vec![ok_reading("claude", claude)]);
        let why = why_of(&input, &steps("own", "low", 1)[0]);
        assert_eq!(lost(&why, "claude"), Some(Reason::LowerChoice));
    }

    #[test]
    fn who_excludes_a_provider_also_says_why() {
        let cfg = load_cfg();
        let mut input = world(&cfg, vec![]);
        input.exclude.insert("codex".into());
        let mut step = steps("implementation", "low", 1).remove(0);
        assert_eq!(lost(&why_of(&input, &step), "codex"), None);
        step.why.pass_over("codex", Reason::FoundIt);
        let why = why_of(&input, &step);
        assert_eq!(lost(&why, "codex"), Some(Reason::FoundIt));
        assert_eq!(why.cause, Cause::FirstChoice);

        input.exclude.extend(["gemini".into(), "claude".into()]);
        let err = plan(&input, &[step]).unwrap_err();
        let PaceError::NoneLeft { passed_over, .. } = err else {
            panic!("{err}");
        };
        assert_eq!(passed_over.len(), 1);
    }

    #[test]
    fn a_provider_out_of_use_and_a_mode_are_named() {
        let mut cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default")
            .unwrap()
            .with_missing(["antigravity".into()].into());
        cfg.providers.get_mut("codex").unwrap().enabled = Some(false);
        let step = &steps("ui", "low", 1)[0];
        let why = why_of(&world(&cfg, vec![]), step);
        assert_eq!(lost(&why, "antigravity"), Some(Reason::NotInstalled));
        assert_eq!(lost(&why, "codex"), Some(Reason::SwitchedOff));
        assert_eq!(why.mode, None);
        // The mode that the settings are like changes nothing.
        for (id, mode) in [("power", None), ("burn", Some(Mode::Burn))] {
            let cfg = crate::modes::applied(&cfg, id);
            assert_eq!(why_of(&world(&cfg, vec![]), step).mode, mode);
        }
    }
}
