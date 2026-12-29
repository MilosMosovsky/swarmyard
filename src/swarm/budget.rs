//! What a swarm may spend: its fixed limits, and whether a provider may take a
//! step now.

use crate::config::{Cell, CellSource, Config, SwarmConfig};
use crate::forecast::SAME_WINDOW;
use crate::pace::why::{PassedOver, Reason, Why};
use crate::pace::{self, ProviderState};
use crate::provider::claude::QUOTA_FIVE_HOUR;
use crate::provider::{Reading, ReadingStatus, Window, product_name};
use crate::runner::worker::Cli;
use crate::swarm::plan::PlanStepSpec;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The limits of a swarm, fixed at its start.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwarmLimits {
    /// Workers at the same time, of all swarms together. This is what was set at
    /// the start, for whoever started it; the engine asks the current settings.
    pub max_concurrent: usize,
    /// Workers in total, retries included.
    pub max_total_workers: usize,
    /// Time in which this Mac was awake.
    pub max_awake_ms: i64,
    pub worker_deadline_ms: u64,
    /// Percent of each provider's week.
    pub weekly_share: f64,
    /// From here on a provider's 5-hour window is left to the user.
    pub five_hour_limit_pct: f64,
}

impl SwarmLimits {
    pub const FIVE_HOUR_LIMIT_PCT: f64 = 70.0;

    /// `max_workers` is what the user allowed this swarm; it can only lower the limit.
    pub fn new(config: &SwarmConfig, max_workers: Option<usize>) -> Self {
        Self {
            max_concurrent: config.limits.at_once,
            max_total_workers: max_workers
                .unwrap_or(config.limits.agents)
                .min(config.limits.agents),
            max_awake_ms: (config.limits.hours * 3_600_000.0).round() as i64,
            worker_deadline_ms: crate::runner::worker::WORKER_DEADLINE.as_millis() as u64,
            weekly_share: config.weekly_share,
            five_hour_limit_pct: Self::FIVE_HOUR_LIMIT_PCT,
        }
    }
}

/// The long windows of each provider when the swarm began.
pub(crate) type Usage = BTreeMap<String, Vec<Window>>;

/// Adds the first good reading of each provider. Says whether there was one.
pub(crate) fn note_first_use(usage: &mut Usage, readings: &BTreeMap<String, Reading>) -> bool {
    let before = usage.len();
    for (provider, reading) in readings {
        if !crate::providers::is_local(provider)
            && reading.status == ReadingStatus::Ok
            && !usage.contains_key(provider)
        {
            let windows = long_windows(reading).filter(|w| w.ok).cloned();
            usage.insert(provider.clone(), windows.collect());
        }
    }
    usage.len() > before
}

fn long_windows(reading: &Reading) -> impl Iterator<Item = &Window> {
    (reading.windows.iter()).filter(|w| w.quota != QUOTA_FIVE_HOUR)
}

/// Largest increase since the swarm began, as a percentage of one week.
fn risen(before: &[Window], reading: &Reading, now: Timestamp) -> f64 {
    let one_active = reading.windows.iter().any(|w| w.active);
    long_windows(reading)
        .filter(|w| w.ok && (w.active || !one_active))
        .filter_map(|w| {
            let b = (before.iter()).find(|b| b.quota == w.quota && b.account == w.account)?;
            let same = w.resets_at.duration_since(b.resets_at).abs() <= SAME_WINDOW;
            let rise = w.used_at(now) - if same { b.used_pct } else { 0.0 };
            // Both the limit and other swarms' estimates are percentages of a week.
            let weeks = w.length.as_secs_f64() / (7.0 * 86_400.0);
            Some(rise * weeks.max(1.0))
        })
        .fold(0.0, f64::max)
}

/// Providers that would not start a worker, and why.
pub(crate) type NotStarting = BTreeMap<String, String>;

/// When a provider may be free again, as far as that is known, and why it is not.
pub(crate) type Blocked = (Option<Timestamp>, String);

/// Why a provider gets no work now: for people, and for the record of the run.
pub(crate) struct Denied {
    pub why: String,
    pub reason: Reason,
}

impl Denied {
    fn new(reason: Reason, why: impl Into<String>) -> Self {
        let why = why.into();
        Self { why, reason }
    }
}

/// What stands between a step and one provider.
pub(crate) enum Standing {
    Free,
    /// Waiting helps.
    Later(Option<Timestamp>, Denied),
    /// The swarm has used its share.
    Used(Denied),
    /// Disabled, not installed or not made for this step.
    Out(Denied),
    /// An unreadable or blocked backup. Waiting for a quota reset won't help, and
    /// a swarm that waits still names it.
    Unread(Denied),
}

/// What a step can do.
pub(crate) enum Options {
    /// Start with one of these providers.
    Start(BTreeSet<String>),
    Wait(Vec<Blocked>),
    /// Waiting does not help.
    Never(String),
}

pub(crate) struct Budget<'a> {
    pub input: &'a pace::Input<'a>,
    pub state: &'a pace::Assessment,
    pub limits: SwarmLimits,
    pub usage: &'a Usage,
    pub spent: &'a BTreeMap<String, f64>,
    /// What other swarms used meanwhile, so that they do not stop this one.
    pub others: &'a BTreeMap<String, f64>,
}

impl Budget<'_> {
    pub fn options(&self, step: &PlanStepSpec) -> Options {
        self.options_without(step, &NotStarting::new())
    }

    /// Nothing starts at, or waits for, a provider in `not_starting`.
    pub fn options_without(&self, step: &PlanStepSpec, not_starting: &NotStarting) -> Options {
        let cfg = self.input.config;
        let cell = match step.cell(cfg) {
            Ok(cell) => cell,
            Err(e) => return Options::Never(e.to_string()),
        };
        let providers: BTreeSet<&String> = (cell.entries.iter())
            .map(|e| &cfg.models[&e.model].provider)
            .collect();
        if providers.is_empty() {
            return Options::Never("no model is configured for this step".into());
        }
        let (mut free, mut later, mut blocked) = (BTreeSet::new(), Vec::new(), Vec::new());
        let mut unread = Vec::new();
        for provider in providers {
            if let Some(why) = not_starting.get(provider) {
                unread.push(why.clone());
                continue;
            }
            match self.standing_in(step, provider, &cell) {
                Standing::Free => drop(free.insert(provider.clone())),
                Standing::Later(at, no) => later.push((at, no.why)),
                Standing::Used(no) | Standing::Out(no) => blocked.push(no.why),
                Standing::Unread(no) => unread.push(no.why),
            }
        }
        if !free.is_empty() {
            Options::Start(free)
        } else if let Some(&(at, _)) = later.first() {
            // Said too, but it does not change how long to wait.
            later.extend(unread.into_iter().map(|why| (at, why)));
            Options::Wait(later)
        } else {
            blocked.extend(unread);
            Options::Never(blocked.join("; "))
        }
    }

    /// The providers that cannot start a step now, each with its reason; first
    /// those in `not_starting`. One that the swarm avoids is not among them.
    pub fn passed_over(&self, step: &PlanStepSpec, not_starting: &NotStarting) -> Vec<PassedOver> {
        let cfg = self.input.config;
        let Ok(cell) = step.cell(cfg) else {
            return Vec::new();
        };
        let mut found = Why::default();
        for e in &cell.entries {
            let provider = &cfg.models[&e.model].provider;
            if not_starting.contains_key(provider) {
                found.pass_over(provider, Reason::DidNotStart);
            }
        }
        // The cell holds only providers that can do the step, so it does not name
        // one that is in use but cannot edit.
        if cell.source != CellSource::Named
            && let Ok(listed) = cfg.listed_cell(&step.kind, &step.difficulty)
        {
            for e in &listed.entries {
                let provider = &cfg.models[&e.model].provider;
                if cfg.enabled(provider) && step.edit_problem(provider).is_some() {
                    found.pass_over(provider, Reason::CannotEdit);
                }
            }
        }
        for e in &cell.entries {
            let provider = &cfg.models[&e.model].provider;
            match self.standing_in(step, provider, &cell) {
                Standing::Free => {}
                Standing::Later(_, no)
                | Standing::Used(no)
                | Standing::Out(no)
                | Standing::Unread(no) => found.pass_over(provider, no.reason),
            }
        }
        found.passed_over
    }

    /// The providers that can do a step, now or later.
    fn able(&self, step: &PlanStepSpec) -> BTreeSet<String> {
        let cfg = self.input.config;
        let Ok(cell) = step.cell(cfg) else {
            return BTreeSet::new();
        };
        (cell.entries.iter())
            .map(|e| &cfg.models[&e.model].provider)
            .filter(|p| {
                let standing = self.standing_in(step, p, &cell);
                matches!(standing, Standing::Free | Standing::Later(..))
            })
            .cloned()
            .collect()
    }

    /// Why the steps together need more than the swarm's share of the one provider
    /// that can do them. Lists, rounds and second tries only add to it.
    pub fn too_much(&self, steps: &[PlanStepSpec]) -> Option<String> {
        let mut needed: BTreeMap<String, f64> = BTreeMap::new();
        for step in steps {
            let mut able = self.able(step).into_iter();
            if let (Some(only), None) = (able.next(), able.next())
                && !crate::providers::is_local(&only)
            {
                *needed.entry(only).or_default() +=
                    step.fixed_size() as f64 * estimate(self.input.config, step);
            }
        }
        let share = self.limits.weekly_share;
        let (provider, needed) = needed.into_iter().find(|(_, n)| *n > share + 1e-9)?;
        Some(format!(
            "only {} can do these steps. They need about {needed:.1}% of its week, and a swarm may \
             use {share}%. Use fewer or easier steps",
            product_name(&provider)
        ))
    }

    pub fn standing(&self, step: &PlanStepSpec, provider: &str) -> Standing {
        match step.cell(self.input.config) {
            Ok(cell) => self.standing_in(step, provider, &cell),
            Err(e) => Standing::Out(Denied::new(Reason::NoModelForStep, e.to_string())),
        }
    }

    fn standing_in(&self, step: &PlanStepSpec, provider: &str, cell: &Cell) -> Standing {
        let cfg = self.input.config;
        let name = product_name(provider);
        if let (Some(reason), Some(why)) =
            (cfg.out_of_use(provider), cfg.provider_problem(provider))
        {
            return Standing::Out(Denied::new(reason, why));
        }
        if let Some(why) = step.edit_problem(provider) {
            return Standing::Out(Denied::new(Reason::CannotEdit, why));
        }
        if Cli::from_provider(provider).is_none() {
            let why = format!("{name} is not used for this step");
            return Standing::Out(Denied::new(Reason::NoWorkers, why));
        }
        let local = crate::providers::is_local(provider);
        if !local
            && !crate::providers::is_main(provider)
            && let Some(r) = self.input.readings.get(provider)
        {
            if let Some(why) = crate::provider::grok::cannot_run(r) {
                return Standing::Unread(Denied::new(Reason::Unavailable, why));
            }
            if r.status == ReadingStatus::Unavailable {
                return Standing::Unread(Denied::new(Reason::Unavailable, r.err.as_str()));
            }
            if !crate::provider::grok::signed_in(r) {
                let why = format!("could not confirm that {name} is signed in");
                let no = Denied::new(Reason::SignInUnconfirmed, why);
                // It was, so this check may only have failed.
                return match r.status {
                    ReadingStatus::Ok => Standing::Later(None, no),
                    _ => Standing::Unread(no),
                };
            }
        }
        let unread = (cell.entries.iter())
            .filter(|e| cfg.models[&e.model].provider == provider)
            .find_map(|e| pace::select::unread_backup(self.state, cfg, &e.model));
        if (local || cell.source != CellSource::Named)
            && !pace::select::may_run_unread(cfg, &self.input.readings, provider)
            && let Some(why) = unread
        {
            let reason = pace::select::unread_reason(&self.input.readings, provider);
            return Standing::Unread(Denied::new(reason, why));
        }
        self.by_use(step, provider, cell, unread.is_some())
    }

    /// A backup without a reading still counts against the swarm's share.
    fn by_use(&self, step: &PlanStepSpec, provider: &str, cell: &Cell, unread: bool) -> Standing {
        let cfg = self.input.config;
        let name = product_name(provider);
        let no_model = || {
            let why = format!("{name} has no model for this step");
            Denied::new(Reason::NoModelForStep, why)
        };
        let unreadable = |what: &str| {
            let why = format!("{name}: its {what} could not be read");
            Standing::Later(None, Denied::new(Reason::UsageUnread, why))
        };
        if crate::providers::is_local(provider) {
            return if cell.entries.iter().any(|e| cfg.local_model(&e.model)) {
                // unread_backup already checked that this server has the model.
                Standing::Free
            } else {
                Standing::Out(no_model())
            };
        }
        let share = self.limits.weekly_share;
        let spent = self.spent.get(provider).copied().unwrap_or_default();
        if spent + estimate(cfg, step) > share + 1e-9 {
            if spent == 0.0 {
                let why = format!(
                    "{name}: this step alone would exceed the swarm's share, {share}% of the week"
                );
                return Standing::Used(Denied::new(Reason::StepAboveShare { share }, why));
            }
            let why = format!("{name}: the swarm used its share, {share}% of the week");
            return Standing::Used(Denied::new(Reason::SwarmShareUsed { share }, why));
        }
        let risen = match (self.usage.get(provider), self.input.readings.get(provider)) {
            (Some(before), Some(reading)) => risen(before, reading, self.input.now),
            _ => 0.0,
        };
        let others = self.others.get(provider).copied().unwrap_or_default();
        if risen - others >= 2.0 * share {
            let why =
                format!("{name}: usage rose by {risen:.0}% of a week, twice the swarm's share");
            let points = risen;
            return Standing::Used(Denied::new(Reason::UseRoseTooMuch { points, share }, why));
        }
        if unread {
            return Standing::Free;
        }
        if self.state.providers.get(provider) == Some(&ProviderState::Unavailable) {
            let why = format!("{name} is not set up on this Mac");
            return Standing::Out(Denied::new(Reason::Unavailable, why));
        }
        if !self.state.usage_known(provider) {
            return unreadable("usage");
        }
        // The short window alone says nothing about the share of the week.
        let mut long = (self.state.quotas.values())
            .filter(|q| q.provider == provider && q.quota != QUOTA_FIVE_HOUR);
        if !long.any(|q| q.usable(self.input.now)) {
            return unreadable("use of the week");
        }
        if let Some(window) = self.state.quota(provider, QUOTA_FIVE_HOUR) {
            if !window.usable(self.input.now) {
                return unreadable("5-hour window");
            }
            let limit = self.limits.five_hour_limit_pct;
            let full = (window.accounts.iter()).filter(|a| a.pooled && a.used >= limit);
            if let Some(reset) = full.map(|a| a.next_reset(self.input.now)).max() {
                let why = format!("{name}: its 5-hour window is at {limit}% or more");
                let until = Some(reset);
                let no = Denied::new(Reason::FiveHourWindow { limit, until }, why);
                return Standing::Later(until, no);
            }
        }
        let prioritized = crate::priority::provider(cfg, cell) == Some(provider);
        let full = (cell.entries.iter())
            .filter(|e| cfg.models[&e.model].provider == provider)
            .map(|e| {
                if prioritized {
                    return pace::select::priority_hold(self.state, cfg, &e.model);
                }
                let m = &cfg.models[&e.model];
                self.state
                    .limit_reached(cfg, provider, &m.quotas, &m.cli_model_id)
                    .map(|(_, until)| (until, Reason::AtLimit { until: Some(until) }))
            })
            .min_by_key(|hold| hold.map(|(until, _)| until));
        match full {
            None => Standing::Out(no_model()),
            Some(None) => Standing::Free,
            Some(Some((until, reason))) => {
                let why = format!("{name} is at its usage limit");
                Standing::Later(Some(until), Denied::new(reason, why))
            }
        }
    }
}

/// Percent of a week one worker is expected to use.
pub(crate) fn estimate(cfg: &Config, step: &PlanStepSpec) -> f64 {
    (cfg.pending_estimates.get(&step.difficulty))
        .copied()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelChoice;

    #[test]
    fn a_plan_can_only_lower_the_configured_worker_limit() {
        let config = SwarmConfig {
            limits: crate::config::SwarmLimitConfig {
                at_once: 8,
                agents: 24,
                hours: 3.0,
            },
            weekly_share: 15.0,
            ..Default::default()
        };
        assert_eq!(SwarmLimits::new(&config, None).max_total_workers, 24);
        assert_eq!(SwarmLimits::new(&config, Some(40)).max_total_workers, 24);
        assert_eq!(SwarmLimits::new(&config, Some(6)).max_total_workers, 6);
    }

    use jiff::SignedDuration;

    #[test]
    fn use_is_measured_from_the_start_of_the_swarm_or_of_the_week() {
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let reading = |used_pct: f64, resets_in: SignedDuration, quota: &str| Reading {
            provider: "claude".into(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![Window {
                quota: quota.into(),
                account: "a".into(),
                used_pct,
                resets_at: now + resets_in,
                length: SignedDuration::from_hours(168),
                read_at: now,
                ok: true,
                active: true,
            }],
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let day = SignedDuration::from_hours(24);
        let week = |used| reading(used, day, "weekly");
        let mut usage = Usage::new();
        let first = BTreeMap::from([("claude".to_string(), week(30.0))]);
        assert!(note_first_use(&mut usage, &first));
        let later = BTreeMap::from([("claude".to_string(), week(40.0))]);
        assert!(!note_first_use(&mut usage, &later));
        let risen = |r: Reading| risen(&usage["claude"], &r, now);
        assert_eq!(risen(week(42.0)), 12.0);
        assert_eq!(risen(week(20.0)), 0.0);
        let mut month = week(37.0);
        month.windows[0].length = day * 30;
        assert_eq!(risen(month), 30.0);
        // Providers report the same reset a few seconds apart.
        let jitter = day + SignedDuration::from_secs(2);
        assert_eq!(risen(reading(42.0, jitter, "weekly")), 12.0);
        // A new week starts at zero.
        assert_eq!(risen(reading(5.0, day * 7, "weekly")), 5.0);
        assert_eq!(risen(reading(90.0, day, QUOTA_FIVE_HOUR)), 0.0);
    }

    #[test]
    fn a_provider_is_free_by_its_week_and_its_short_window_if_it_has_one() {
        // With paid use switched on, pacing itself stops at no limit.
        let yaml = crate::config::DEFAULT_YAML;
        let mut config = Config::from_yaml(yaml, "default").unwrap();
        let codex = config.providers.get_mut("codex").unwrap();
        codex.allow_paid_usage = true;
        assert!(config.allows_paid_usage("codex"));
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let window = |quota: &str, used_pct: f64, hours: i64, ok: bool| Window {
            quota: quota.into(),
            account: String::new(),
            used_pct,
            resets_at: now + SignedDuration::from_hours(hours / 2),
            length: SignedDuration::from_hours(hours),
            read_at: now,
            ok,
            active: false,
        };
        let is_free = |windows: Vec<Window>| {
            let reading = Reading {
                provider: "codex".into(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                windows,
                credits: Vec::new(),
                available_credits: 0,
                newer_err: String::new(),
                login: String::new(),
                plan: String::new(),
            };
            let input = pace::Input {
                config: &config,
                now,
                readings: BTreeMap::from([("codex".to_string(), reading)]),
                pending: Vec::new(),
                cursors: Default::default(),
                prefer: Vec::new(),
                exclude: BTreeSet::new(),
            };
            let budget = Budget {
                input: &input,
                state: &pace::assess(&input),
                limits: SwarmLimits::new(&SwarmConfig::default(), None),
                usage: &Usage::new(),
                spent: &BTreeMap::new(),
                others: &BTreeMap::new(),
            };
            let step = serde_json::json!({
                "id": "a", "kind": "implementation", "difficulty": "low", "prompt": "p",
            });
            let step = serde_json::from_value(step).unwrap();
            matches!(budget.standing(&step, "codex"), Standing::Free)
        };
        let week = || window("weekly", 20.0, 168, true);
        assert!(is_free(vec![week()]));
        assert!(is_free(vec![
            week(),
            window(QUOTA_FIVE_HOUR, 10.0, 5, true)
        ]));
        assert!(!is_free(vec![
            week(),
            window(QUOTA_FIVE_HOUR, 100.0, 5, true)
        ]));
        assert!(!is_free(vec![
            week(),
            window(QUOTA_FIVE_HOUR, 0.0, 5, false)
        ]));
        let no_week = window("weekly", 0.0, 168, false);
        assert!(!is_free(vec![
            no_week,
            window(QUOTA_FIVE_HOUR, 10.0, 5, true)
        ]));

        // A full five-hour account with a past reset never returns a time in the past.
        let reading = Reading {
            provider: "codex".into(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![
                week(),
                Window {
                    quota: QUOTA_FIVE_HOUR.into(),
                    account: String::new(),
                    used_pct: 90.0,
                    resets_at: now - SignedDuration::from_hours(1),
                    length: SignedDuration::ZERO,
                    read_at: now,
                    ok: true,
                    active: false,
                },
            ],
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let input = pace::Input {
            config: &config,
            now,
            readings: BTreeMap::from([("codex".to_string(), reading)]),
            pending: Vec::new(),
            cursors: Default::default(),
            prefer: Vec::new(),
            exclude: BTreeSet::new(),
        };
        let budget = Budget {
            input: &input,
            state: &pace::assess(&input),
            limits: SwarmLimits::new(&SwarmConfig::default(), None),
            usage: &Usage::new(),
            spent: &BTreeMap::new(),
            others: &BTreeMap::new(),
        };
        let step = serde_json::from_value(serde_json::json!({
            "id": "a", "kind": "implementation", "difficulty": "low", "prompt": "p",
        }))
        .unwrap();
        assert!(matches!(
            budget.standing(&step, "codex"),
            Standing::Later(Some(at), _) if at >= now
        ));
    }

    #[test]
    fn antigravity_can_edit_but_a_tool_without_a_runner_cannot() {
        let config = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let input = pace::Input {
            config: &config,
            now: "2026-12-10T12:00:00Z".parse().unwrap(),
            readings: BTreeMap::new(),
            pending: Vec::new(),
            cursors: Default::default(),
            prefer: Vec::new(),
            exclude: BTreeSet::new(),
        };
        let budget = Budget {
            input: &input,
            state: &pace::assess(&input),
            limits: SwarmLimits::new(&SwarmConfig::default(), None),
            usage: &Usage::new(),
            spent: &BTreeMap::new(),
            others: &BTreeMap::new(),
        };
        let step = PlanStepSpec {
            kind: "implementation".into(),
            difficulty: "low".into(),
            edits: true,
            ..Default::default()
        };
        assert!(step.edit_problem("opencode").is_some());
        for provider in ["antigravity", "claude"] {
            assert!(step.edit_problem(provider).is_none());
            // Only a reading is missing.
            assert!(matches!(
                budget.standing(&step, provider),
                Standing::Later(..)
            ));
        }
    }

    #[test]
    fn a_swarm_does_not_wait_for_an_unread_backup() {
        let yaml = crate::config::DEFAULT_YAML;
        let config = crate::providers::test_support::added(yaml, "grok");
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let reading = |provider: &str, quota: &str, used_pct: f64| Reading {
            provider: provider.into(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![Window {
                quota: quota.into(),
                account: String::new(),
                used_pct,
                resets_at: now + SignedDuration::from_hours(84),
                length: SignedDuration::from_hours(168),
                read_at: now,
                ok: true,
                active: false,
            }],
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let step = |choice: Option<ModelChoice>| PlanStepSpec {
            kind: "implementation".into(),
            difficulty: "medium".into(),
            choice,
            ..Default::default()
        };
        let main = [
            ("claude", "weekly"),
            ("codex", "weekly"),
            ("antigravity", "gemini"),
        ];
        let with = |config: &Config, used: f64, share: f64, look: &dyn Fn(&Budget)| {
            let readings = main.map(|(p, quota)| (p.to_string(), reading(p, quota, used)));
            let input = pace::Input {
                config,
                now,
                readings: readings.into(),
                pending: Vec::new(),
                cursors: Default::default(),
                prefer: Vec::new(),
                exclude: BTreeSet::new(),
            };
            look(&Budget {
                input: &input,
                state: &pace::assess(&input),
                limits: SwarmLimits::new(&config.swarm, None),
                usage: &Usage::new(),
                spent: &main.map(|(p, _)| (p.to_string(), share)).into(),
                others: &BTreeMap::new(),
            });
        };
        let by_name = "Grok requires a request by name";

        // A pin can leave out a main provider that is still switched on.
        let mut pinned = config.clone();
        let ui = pinned
            .cells
            .get_mut("ui")
            .unwrap()
            .get_mut("default")
            .unwrap();
        ui.retain(|e| e.model == "grok-4-7");
        with(&pinned, 10.0, 0.0, &|budget| {
            let mut task = step(None);
            task.kind = "ui".into();
            assert!(matches!(budget.options(&task), Options::Never(why) if why.contains(by_name)));
        });

        with(&config, 10.0, 0.0, &|budget| {
            let Options::Start(free) = budget.options(&step(None)) else {
                panic!("the main ones are free");
            };
            assert_eq!(free.len(), 3);
        });
        // The share of the swarm is used: no reading of Grok would help.
        with(&config, 10.0, 10.0, &|budget| {
            let Options::Never(why) = budget.options(&step(None)) else {
                panic!("it waits");
            };
            assert!(
                why.contains("used its share") && why.contains(by_name),
                "{why}"
            );
        });
        // The main ones come back: it waits for them and no less long.
        with(&config, 97.0, 0.0, &|budget| {
            let Options::Wait(why) = budget.options(&step(None)) else {
                panic!("it does not wait");
            };
            assert_eq!(why.len(), 4);
            assert!(why.iter().all(|(at, _)| at.is_some()));
            assert!(why.iter().any(|(_, why)| why.contains(by_name)));
        });
        let alone = (config.clone()).with_missing(main.map(|(p, _)| p.to_string()).into());
        with(&alone, 10.0, 0.0, &|budget| {
            let options = |grok: Option<Reading>, spent| {
                let mut input = budget.input.clone();
                input.readings = grok.into_iter().map(|r| (r.provider.clone(), r)).collect();
                Budget {
                    input: &input,
                    state: &pace::assess(&input),
                    spent: &BTreeMap::from([("grok".into(), spent)]),
                    ..*budget
                }
                .options(&step(None))
            };
            let failed = |err: &str| Reading {
                status: ReadingStatus::Failed,
                err: err.into(),
                windows: Vec::new(),
                ..reading("grok", "weekly", 0.0)
            };
            let team = failed("Grok is managed by your team. Its quota cannot be read");
            let transient = failed("Grok is signed in. Usage could not be read");
            for grok in [None, Some(team), Some(transient)] {
                let Options::Start(free) = options(grok.clone(), 0.0) else {
                    panic!("only Grok is enabled");
                };
                assert_eq!(free, BTreeSet::from(["grok".into()]));
                let spent = options(grok, budget.limits.weekly_share);
                assert!(matches!(spent, Options::Never(why) if why.contains("used its share")));
            }
            let signed_out = failed(
                "Grok is not signed in. Sign in to a personal plan in the Grok CLI to see usage",
            );
            let old = Reading {
                newer_err: signed_out.err.clone(),
                login: String::new(),
                ..reading("grok", "weekly", 10.0)
            };
            let api_key = Reading {
                status: ReadingStatus::Unavailable,
                ..failed("Swarmyard cannot run Grok with an API key")
            };
            for blocked in [signed_out, old, api_key] {
                assert!(matches!(options(Some(blocked), 0.0), Options::Never(_)));
            }
        });
        // By name it runs without a reading, within the share of the swarm.
        with(&config, 10.0, 0.0, &|budget| {
            let mut blocked = reading("grok", "weekly", 0.);
            blocked.status = ReadingStatus::Unavailable;
            blocked.err = "API key".into();
            let mut input = budget.input.clone();
            input.readings.insert("grok".into(), blocked);
            let paid = Budget {
                state: &pace::assess(&input),
                input: &input,
                ..*budget
            };
            for choice in ["grok", "grok-4.7"] {
                let step = step(Some(config.model_choice(choice)));
                assert!(
                    matches!(paid.options(&step), Options::Never(why) if why.contains("API key"))
                );
                assert!(!matches!(
                    budget.standing(&step, "grok"),
                    Standing::Unread(_)
                ));
                let cell = step.cell(&config).unwrap();
                let free = budget.by_use(&step, "grok", &cell, true);
                assert!(matches!(free, Standing::Free), "{choice}");
            }
        });
    }

    fn use_at(now: Timestamp, provider: &str, windows: &[(&str, f64)]) -> (String, Reading) {
        let windows = windows.iter().map(|&(quota, used_pct)| Window {
            quota: quota.into(),
            account: String::new(),
            used_pct,
            resets_at: now + SignedDuration::from_hours(2),
            length: SignedDuration::from_hours(if quota == QUOTA_FIVE_HOUR { 5 } else { 168 }),
            read_at: now,
            ok: true,
            active: false,
        });
        let reading = Reading {
            provider: provider.into(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: windows.collect(),
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        (provider.into(), reading)
    }

    #[test]
    fn each_limit_of_a_swarm_has_its_reason() {
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let config = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        let codex_first = crate::priority::applied(&config, "codex");
        let mut reserved = codex_first.clone();
        reserved.providers.get_mut("codex").unwrap().reserve = Some(20.0);
        let share = SwarmLimits::new(&config.swarm, None).weekly_share;
        let until = Some(now + SignedDuration::from_hours(2));
        let limit = SwarmLimits::FIVE_HOUR_LIMIT_PCT;
        let points = 2.0 * share + 1.0;
        let low = 1.0;
        for (cfg, windows, before, spent, reason) in [
            (&config, vec![("weekly", low)], low, 0.0, None),
            (
                &config,
                vec![("weekly", 96.0)],
                96.0,
                0.0,
                Some(Reason::AtLimit { until }),
            ),
            (
                &reserved,
                vec![("weekly", 85.0)],
                85.0,
                0.0,
                Some(Reason::OnlyReserveLeft { until }),
            ),
            (
                &config,
                vec![("weekly", low), (QUOTA_FIVE_HOUR, 70.0)],
                low,
                0.0,
                Some(Reason::FiveHourWindow { limit, until }),
            ),
            (
                &config,
                vec![("weekly", low)],
                low,
                share,
                Some(Reason::SwarmShareUsed { share }),
            ),
            (
                &config,
                vec![("weekly", points)],
                0.0,
                0.0,
                Some(Reason::UseRoseTooMuch { points, share }),
            ),
            (
                &config,
                vec![(QUOTA_FIVE_HOUR, low)],
                low,
                0.0,
                Some(Reason::UsageUnread),
            ),
        ] {
            let others = [("claude", "weekly"), ("antigravity", "gemini")];
            let mut readings: BTreeMap<_, _> =
                (others.map(|(p, quota)| use_at(now, p, &[(quota, low)]))).into();
            readings.extend([use_at(now, "codex", &windows)]);
            let input = pace::Input {
                config: cfg,
                now,
                readings,
                pending: Vec::new(),
                cursors: Default::default(),
                prefer: Vec::new(),
                exclude: BTreeSet::new(),
            };
            let (_, first) = use_at(now, "codex", &[("weekly", before)]);
            let budget = Budget {
                input: &input,
                state: &pace::assess(&input),
                limits: SwarmLimits::new(&config.swarm, None),
                usage: &BTreeMap::from([("codex".into(), first.windows)]),
                spent: &BTreeMap::from([("codex".into(), spent)]),
                others: &BTreeMap::new(),
            };
            let step = PlanStepSpec {
                kind: "docs".into(),
                difficulty: "low".into(),
                ..Default::default()
            };
            let expected: Vec<PassedOver> = (reason.into_iter())
                .map(|reason| PassedOver {
                    provider: "codex".into(),
                    reason,
                })
                .collect();
            assert_eq!(budget.passed_over(&step, &NotStarting::new()), expected);
            let Options::Start(free) = budget.options(&step) else {
                panic!("others are free");
            };
            assert_eq!(free.contains("codex"), expected.is_empty());

            // The share is too small for the step from the start.
            let limits = SwarmLimits {
                weekly_share: 0.01,
                ..budget.limits
            };
            let tight = Budget { limits, ..budget };
            let Standing::Used(no) = tight.standing(&step, "claude") else {
                panic!("it needs more than the share");
            };
            assert_eq!(no.reason, Reason::StepAboveShare { share: 0.01 });
        }
    }

    #[test]
    fn a_provider_that_cannot_edit_is_named_for_a_step_with_edits() {
        let yaml = crate::providers::test_support::LOCAL
            .replace("providers: {", "providers: {claude: {}, ")
            .replace(
                "models:\n",
                "models:\n  other: {provider: claude, cli_model_id: other}\n",
            )
            .replace("[{model: toy}]", "[{model: toy}, {model: other}]");
        let config = Config::from_yaml(&yaml, "local").unwrap();
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let input = pace::Input {
            config: &config,
            now,
            readings: [use_at(now, "claude", &[("weekly", 1.0)])].into(),
            pending: Vec::new(),
            cursors: Default::default(),
            prefer: Vec::new(),
            exclude: BTreeSet::new(),
        };
        let budget = Budget {
            input: &input,
            state: &pace::assess(&input),
            limits: SwarmLimits::new(&SwarmConfig::default(), None),
            usage: &Usage::new(),
            spent: &BTreeMap::new(),
            others: &BTreeMap::new(),
        };
        // Without edits only its server is missing.
        for (edits, reason) in [(true, Reason::CannotEdit), (false, Reason::Unavailable)] {
            let step = PlanStepSpec {
                kind: "triage".into(),
                difficulty: "low".into(),
                edits,
                ..Default::default()
            };
            let found = budget.passed_over(&step, &NotStarting::new());
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].provider, "opencode");
            assert_eq!(found[0].reason, reason);
        }
    }
}
