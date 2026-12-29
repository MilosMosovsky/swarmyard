//! Measures each quota against its straight-line pace to reset and picks a model per step.

pub mod select;
pub mod why;

pub use select::{
    Assignment, ModelOption, Output, PaceError, Planned, Step, cells, plan, plan_cells,
};

/// Minimum remaining seconds (1 ms) so tiny or past durations never divide by zero.
const MIN_TIME_LEFT_SECS: f64 = 1e-3;
/// Finite fallback speed when a window has non-positive length and remaining quota.
const INVALID_WINDOW_SPEED: f64 = 1e6;

use crate::config::Config;
use crate::provider::claude::QUOTA_FIVE_HOUR;
use crate::provider::{Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    Fresh,
    /// The chosen local model is available. It has no quota windows.
    NoQuota,
    Stale,
    Unknown,
    Unavailable,
}

impl ProviderState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::NoQuota => "no_quota",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Use {
    pub provider: String,
    pub quota: String,
    pub pct: f64,
    pub created_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Choice {
    pub model: String,
    pub reason: String,
    pub by: String,
    pub rejected: bool,
}

#[derive(Debug, Clone)]
pub struct Input<'a> {
    pub config: &'a Config,
    pub now: Timestamp,
    pub readings: BTreeMap<String, Reading>,
    pub pending: Vec<Use>,
    pub cursors: HashMap<String, String>,
    pub prefer: Vec<Choice>,
    pub exclude: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountPace {
    pub account: String,
    pub used: f64,
    pub line: f64,
    pub ahead: f64,
    pub speed: f64,
    pub resets_at: Timestamp,
    pub length: SignedDuration,
    pub stale: bool,
    pub pooled: bool,
    pub inactive: bool,
}

impl AccountPace {
    /// The next reset. An old reading can name one that has passed.
    pub(crate) fn next_reset(&self, now: Timestamp) -> Timestamp {
        if self.resets_at > now {
            return self.resets_at;
        }
        if self.length <= SignedDuration::ZERO {
            return now;
        }
        let past = now.duration_since(self.resets_at).as_nanos();
        let length = self.length.as_nanos();
        let Some(ahead_ns) = (past / length + 1).checked_mul(length) else {
            return now;
        };
        let Ok(secs) = i64::try_from(ahead_ns / 1_000_000_000) else {
            return now;
        };
        let nanos = (ahead_ns % 1_000_000_000) as i32;
        self.resets_at
            .checked_add(SignedDuration::new(secs, nanos))
            .unwrap_or(now)
    }
}

/// How long a swarm goes by the last good reading while newer reads fail.
pub(crate) const LAST_READING_LASTS: SignedDuration = SignedDuration::from_hours(24);

/// A quota this full gets no more steps: past 100% a provider with extra usage or
/// credits bills money, and a step started just below it would cross the line.
const STOP_AT_PCT: f64 = 95.0;

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaPace {
    pub provider: String,
    pub quota: String,
    pub target: f64,
    pub known: bool,
    pub read_at: Option<Timestamp>,
    pub accounts: Vec<AccountPace>,
    pub pending: f64,
    pub ahead: f64,
    pub speed: f64,
    pub slack: f64,
    pub failed: bool,
}

impl QuotaPace {
    /// Whether it was measured recently enough for a swarm to go by it.
    pub(crate) fn usable(&self, now: Timestamp) -> bool {
        let fresh = !self.failed && self.accounts.iter().any(|a| a.pooled && !a.stale);
        let recent = |at| now.duration_since(at) <= LAST_READING_LASTS;
        self.known && (fresh || self.read_at.is_some_and(recent))
    }

    pub fn depleted(&self) -> bool {
        self.known && self.ahead > self.slack
    }

    /// Whether all that may be used is used: the rest is the reserve.
    pub fn spent(&self) -> bool {
        (self.accounts.iter())
            .filter(|a| a.pooled)
            .all(|a| a.used + self.pending >= self.target)
    }

    /// When a quota that is at its limit resets. With several accounts in the pool
    /// nobody knows which one a step will use, so one full account is enough.
    pub fn stopped_until(&self, now: Timestamp) -> Option<Timestamp> {
        self.accounts
            .iter()
            .filter(|a| a.pooled && a.used + self.pending >= STOP_AT_PCT)
            .map(|a| a.next_reset(now))
            .max()
    }

    pub fn free_at(&self, now: Timestamp) -> Option<Timestamp> {
        let mut best: Option<Timestamp> = None;
        for a in &self.accounts {
            if !a.pooled {
                continue;
            }
            let over = a.ahead + self.pending - self.slack;
            let mut at = now;
            if over > 0.0 && self.target > 0.0 {
                let secs = (over / self.target) * a.length.as_secs_f64();
                if let Ok(d) = SignedDuration::try_from_secs_f64(secs)
                    && let Ok(t) = now.checked_add(d)
                {
                    at = t;
                }
            }
            let reset = a.next_reset(now);
            if at > reset {
                at = reset;
            }
            if best.is_none_or(|b| at < b) {
                best = Some(at);
            }
        }
        best
    }

    fn pool(&mut self, measured: &[(usize, Timestamp)], now: Timestamp) {
        let fresh = measured.iter().any(|&(i, _)| !self.accounts[i].stale);
        for &(i, read_at) in measured {
            let a = &mut self.accounts[i];
            if fresh && a.stale {
                continue;
            }
            a.pooled = true;
            self.known = true;
            self.ahead = self.ahead.min(a.ahead);
            if self.read_at.is_none_or(|r| read_at < r) {
                self.read_at = Some(read_at);
            }
        }
        self.recompute_speed(now);
    }

    fn recompute_speed(&mut self, now: Timestamp) {
        let mut best = 0.0_f64;
        for a in &self.accounts {
            if !a.pooled {
                continue;
            }
            let s = needed_speed(
                self.target,
                a.used,
                self.pending,
                a.resets_at,
                a.length,
                now,
            );
            if s > best {
                best = s;
            }
        }
        self.speed = best;
    }

    fn reset_since(&self, t: Timestamp, now: Timestamp) -> bool {
        self.accounts
            .iter()
            .any(|a| a.pooled && a.resets_at > t && a.resets_at <= now)
    }
}

#[derive(Debug, Clone)]
pub struct Assessment {
    pub now: Timestamp,
    pub providers: BTreeMap<String, ProviderState>,
    pub reasons: BTreeMap<String, String>,
    pub quotas: BTreeMap<(String, String), QuotaPace>,
}

impl Assessment {
    pub fn quota(&self, prov: &str, quota: &str) -> Option<&QuotaPace> {
        self.quotas.get(&(prov.to_string(), quota.to_string()))
    }

    pub fn quota_mut(&mut self, prov: &str, quota: &str) -> Option<&mut QuotaPace> {
        self.quotas.get_mut(&(prov.to_string(), quota.to_string()))
    }

    /// The full quota that keeps a model from running without paid usage, and its
    /// reset. Besides the quotas the config names, every model uses the provider's
    /// short window and any quota the provider reports under the model's own name.
    pub(crate) fn limit_reached(
        &self,
        cfg: &Config,
        provider: &str,
        quotas: &[String],
        cli_model_id: &str,
    ) -> Option<(&str, Timestamp)> {
        if cfg.allows_paid_usage(provider) {
            return None;
        }
        let id = cli_model_id.to_lowercase();
        self.quotas
            .values()
            .filter(|q| {
                q.provider == provider
                    && (quotas.contains(&q.quota)
                        || q.quota == QUOTA_FIVE_HOUR
                        || id.contains(&q.quota))
            })
            .filter_map(|q| Some((q.quota.as_str(), q.stopped_until(self.now)?)))
            .max_by_key(|&(_, until)| until)
    }

    /// Whether a swarm may go by what is known of a provider's usage. After a failed
    /// read that is the last good reading.
    pub(crate) fn usage_known(&self, provider: &str) -> bool {
        match self.providers.get(provider) {
            Some(ProviderState::Fresh) => true,
            Some(ProviderState::Stale) => {
                (self.quotas.values()).any(|q| q.provider == provider && q.usable(self.now))
            }
            _ => false,
        }
    }

    pub fn stale_providers(&self) -> Vec<String> {
        self.providers
            .iter()
            .filter(|(name, st)| {
                !crate::providers::is_local(name)
                    && matches!(st, ProviderState::Stale | ProviderState::Unknown)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub(crate) fn add_pending(&mut self, prov: &str, quota: &str, pct: f64) {
        let now = self.now;
        if let Some(q) = self.quota_mut(prov, quota) {
            q.pending += pct;
            if q.known {
                q.ahead += pct;
                q.recompute_speed(now);
            }
        }
    }
}

pub fn assess(input: &Input<'_>) -> Assessment {
    let cfg = input.config;
    let now = input.now;
    let mut as_state = Assessment {
        now,
        providers: BTreeMap::new(),
        reasons: BTreeMap::new(),
        quotas: BTreeMap::new(),
    };

    for name in cfg.providers.keys() {
        let reading = input.readings.get(name);
        if input.exclude.contains(name) {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Unavailable);
            // A swarm excludes a stopped local server before it asks for a
            // pick. Keep the reason in the assignment of the next provider.
            let reason = reading
                .filter(|r| {
                    crate::providers::is_local(name) && r.status == ReadingStatus::Unavailable
                })
                .map_or("excluded", |r| r.err.as_str());
            as_state.reasons.insert(name.clone(), reason.to_string());
            continue;
        }
        if !cfg.enabled(name) {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Unavailable);
            as_state.reasons.insert(
                name.clone(),
                if cfg.installed(name) {
                    "disabled in config"
                } else {
                    "not installed"
                }
                .to_string(),
            );
            continue;
        }
        let Some(r) = reading else {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Unknown);
            as_state
                .reasons
                .insert(name.clone(), "no reading yet".to_string());
            continue;
        };
        match r.status {
            ReadingStatus::Unavailable => {
                as_state
                    .providers
                    .insert(name.clone(), ProviderState::Unavailable);
                as_state.reasons.insert(name.clone(), r.err.clone());
                continue;
            }
            ReadingStatus::Failed => {
                as_state
                    .providers
                    .insert(name.clone(), ProviderState::Unknown);
                as_state
                    .reasons
                    .insert(name.clone(), format!("last read failed: {}", r.err));
                continue;
            }
            ReadingStatus::Ok if crate::providers::is_local(name) => {
                if r.newer_err.is_empty() {
                    as_state
                        .providers
                        .insert(name.clone(), ProviderState::NoQuota);
                } else {
                    as_state
                        .providers
                        .insert(name.clone(), ProviderState::Unavailable);
                    as_state.reasons.insert(name.clone(), r.newer_err.clone());
                }
                continue;
            }
            ReadingStatus::Ok => {
                as_state
                    .providers
                    .insert(name.clone(), ProviderState::Fresh);
            }
        }

        let mut stale_after = SignedDuration::from_mins(cfg.stale_minutes(name) as i64);
        if !r.newer_err.is_empty() {
            stale_after = stale_after.min(LAST_READING_LASTS);
        }
        let target = cfg.target(name);
        let has_active = r.windows.iter().any(|w| w.active);
        let mut measured: BTreeMap<String, Vec<(usize, Timestamp)>> = BTreeMap::new();

        for w in &r.windows {
            let key = (name.clone(), w.quota.clone());
            let q = as_state.quotas.entry(key).or_insert_with(|| QuotaPace {
                provider: name.clone(),
                quota: w.quota.clone(),
                target,
                known: false,
                read_at: None,
                accounts: Vec::new(),
                pending: 0.0,
                ahead: f64::INFINITY,
                speed: 0.0,
                slack: cfg.pace_slack,
                failed: !r.newer_err.is_empty(),
            });
            let mut ap = measure(w, target, now);
            ap.stale = !w.ok || now.duration_since(w.read_at) > stale_after;
            ap.inactive = has_active && !w.active;
            q.accounts.push(ap);
            let idx = q.accounts.len() - 1;
            if w.ok && !q.accounts[idx].inactive {
                measured
                    .entry(w.quota.clone())
                    .or_default()
                    .push((idx, w.read_at));
            }
        }

        for (quota_name, ms) in measured {
            if let Some(q) = as_state.quota_mut(name, &quota_name) {
                q.pool(&ms, now);
            }
        }
    }

    for p in &input.pending {
        if let Some(created) = p.created_at
            && let Some(q) = as_state.quota(&p.provider, &p.quota)
            && q.reset_since(created, now)
        {
            continue;
        }
        as_state.add_pending(&p.provider, &p.quota, p.pct);
    }

    let provider_names: Vec<String> = as_state.providers.keys().cloned().collect();
    for name in provider_names {
        if as_state.providers.get(&name) != Some(&ProviderState::Fresh) {
            continue;
        }
        let mut newest: Option<Timestamp> = None;
        for q in as_state.quotas.values() {
            if q.provider == name
                && q.known
                && let Some(r_at) = q.read_at
                && newest.is_none_or(|n| r_at > n)
            {
                newest = Some(r_at);
            }
        }
        let Some(newest_ts) = newest else {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Unknown);
            as_state
                .reasons
                .insert(name, "no account was measured".to_string());
            continue;
        };
        let age = now.duration_since(newest_ts);
        let newer_err = input
            .readings
            .get(&name)
            .map(|r| r.newer_err.as_str())
            .unwrap_or("");
        if !newer_err.is_empty() {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Stale);
            as_state.reasons.insert(
                name,
                format!(
                    "using the last known reading, {} old; newest read failed: {newer_err}",
                    age_text(age)
                ),
            );
        } else if age > SignedDuration::from_mins(cfg.stale_minutes(&name) as i64) {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Stale);
            as_state.reasons.insert(
                name,
                format!("using the last known reading, {} old", age_text(age)),
            );
        }
    }

    as_state
}

/// Use and pace line of one account at `now`, from one reading of it.
pub(crate) fn measure(w: &Window, target: f64, now: Timestamp) -> AccountPace {
    let mut ap = AccountPace {
        account: w.account.clone(),
        used: w.used_pct,
        line: 0.0,
        ahead: 0.0,
        speed: 0.0,
        resets_at: w.resets_at,
        length: w.length,
        stale: false,
        pooled: false,
        inactive: false,
    };
    if w.length <= SignedDuration::ZERO {
        ap.line = target;
        ap.ahead = ap.used - ap.line;
        ap.speed = needed_speed(target, ap.used, 0.0, w.resets_at, w.length, now);
        return ap;
    }
    ap.used = w.used_at(now);
    let elapsed = elapsed_fraction(w.resets_at, w.length, now);
    ap.line = target * elapsed;
    ap.ahead = ap.used - ap.line;
    ap.speed = needed_speed(target, ap.used, 0.0, w.resets_at, w.length, now);
    ap
}

/// How fast remaining quota (`target - used - pending`) must be spent over the
/// time until reset, as a multiple of the steady pace (`target / length`).
/// Returns `0.0` when target is non-positive or nothing remains, and stays finite
/// for tiny or past remaining times.
pub fn needed_speed(
    target: f64,
    used: f64,
    pending: f64,
    resets_at: Timestamp,
    length: SignedDuration,
    now: Timestamp,
) -> f64 {
    if !target.is_finite() || target <= 0.0 || !used.is_finite() || !pending.is_finite() {
        return 0.0;
    }
    let used_now = if now >= resets_at { 0.0 } else { used };
    let remaining = target - used_now - pending;
    if remaining <= 0.0 {
        return 0.0;
    }
    let length_secs = length.as_secs_f64();
    if length_secs <= 0.0 {
        return INVALID_WINDOW_SPEED;
    }
    // Past resets advance into the next window of `length`, matching `elapsed_fraction`.
    let rem_secs = if now < resets_at {
        resets_at.duration_since(now).as_secs_f64()
    } else {
        length_secs - now.duration_since(resets_at).as_secs_f64()
    };
    let rem_secs = rem_secs.max(MIN_TIME_LEFT_SECS);
    let speed = (remaining / rem_secs) / (target / length_secs);
    if speed.is_finite() {
        speed
    } else {
        INVALID_WINDOW_SPEED
    }
}

/// Share of a window (0..=1) that has passed at `at`; the one definition of where a window starts.
pub(crate) fn elapsed_fraction(resets_at: Timestamp, length: SignedDuration, at: Timestamp) -> f64 {
    let length_secs = length.as_secs_f64();
    let elapsed = if at < resets_at {
        1.0 - resets_at.duration_since(at).as_secs_f64() / length_secs
    } else {
        at.duration_since(resets_at).as_secs_f64() / length_secs
    };
    elapsed.clamp(0.0, 1.0)
}

fn age_text(d: SignedDuration) -> String {
    let m = d.as_secs() / 60;
    if m < 60 {
        format!("{m}m")
    } else {
        format!("{}h{:02}m", m / 60, m % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const DAY_SECS: f64 = 86_400.0;

    fn ts_now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    fn week() -> SignedDuration {
        SignedDuration::from_hours(7 * 24)
    }

    fn close(got: f64, want: f64, tol: f64, label: &str) {
        assert!(
            (got - want).abs() <= tol,
            "{label}: got {got:.6}, want {want:.6} (tol {tol})"
        );
    }

    #[test]
    fn needed_speed_table_matches_real_values() {
        let now = ts_now();
        let len = week();
        let cases = [
            ("target 90, used 11, 4.37d left", 90.0, 11.0, 4.37, 1.41),
            ("target 100, used 38.2, 3.02d left", 100.0, 38.2, 3.02, 1.43),
            ("target 100, used 54, 3.37d left", 100.0, 54.0, 3.37, 0.95),
            ("target 100, used 20, 3d left", 100.0, 20.0, 3.0, 1.87),
            ("target 100, used 20, 6d left", 100.0, 20.0, 6.0, 0.93),
        ];
        for (name, target, used, days_left, want) in cases {
            let left = SignedDuration::try_from_secs_f64(days_left * DAY_SECS).unwrap();
            let got = needed_speed(target, used, 0.0, now + left, len, now);
            close(got, want, 0.01, name);
        }
    }

    #[test]
    fn needed_speed_agrees_with_ahead_sign_over_random_values() {
        let now = ts_now();
        let len = week();
        let len_secs = len.as_secs_f64();
        // Deterministic xorshift64 so the sweep is reproducible without external RNG state.
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for _ in 0..2000 {
            let target = 1.0 + (next_u64() % 100) as f64;
            let used = ((next_u64() % 12000) as f64) / 100.0;
            let pending = ((next_u64() % 3000) as f64) / 100.0;
            let rem_secs = 1.0 + (next_u64() % (len_secs as u64 - 1)) as f64;
            let resets_at = now + SignedDuration::try_from_secs_f64(rem_secs).unwrap();

            let w = Window {
                quota: "weekly".to_string(),
                account: String::new(),
                used_pct: used,
                resets_at,
                length: len,
                read_at: now,
                ok: true,
                active: true,
            };
            let ap = measure(&w, target, now);
            let ahead = ap.ahead + pending;
            let speed = needed_speed(target, ap.used, pending, resets_at, len, now);
            assert!(speed.is_finite() && speed >= 0.0);

            if ahead < -1e-9 {
                assert!(speed > 1.0, "ahead={ahead}, speed={speed}");
            } else if ahead > 1e-9 {
                assert!(speed < 1.0, "ahead={ahead}, speed={speed}");
            } else {
                close(speed, 1.0, 1e-9, "on pace");
            }
        }
    }

    #[test]
    fn needed_speed_handles_edge_cases() {
        let now = ts_now();
        let len = week();

        // Reset in the past: treated like `ahead` (used becomes 0, elapsed measured into new window).
        let past_1h = now - SignedDuration::from_hours(1);
        let w_past = Window {
            quota: "weekly".to_string(),
            account: String::new(),
            used_pct: 95.0,
            resets_at: past_1h,
            length: len,
            read_at: now - SignedDuration::from_hours(2),
            ok: true,
            active: true,
        };
        let ap_past = measure(&w_past, 100.0, now);
        assert_eq!(ap_past.used, 0.0);
        assert!(ap_past.ahead < 0.0);
        assert!(ap_past.speed > 1.0);
        close(ap_past.speed, 168.0 / 167.0, 1e-9, "past reset 1h");

        // Reset more than a full window in the past: finite, no div by zero.
        let far_past = now - SignedDuration::from_hours(200);
        let s_far = needed_speed(100.0, 80.0, 0.0, far_past, len, now);
        assert!(s_far.is_finite() && s_far > 1.0);

        // Very little time left (1s, 1ms, 1ns, and zero-length window): finite, no div by zero.
        for d in [
            SignedDuration::from_secs(1),
            SignedDuration::from_millis(1),
            SignedDuration::from_nanos(1),
        ] {
            let s = needed_speed(100.0, 50.0, 0.0, now + d, len, now);
            assert!(s.is_finite() && s > 1.0, "d={d:?}: {s}");
        }
        let s_zero_len = needed_speed(
            100.0,
            50.0,
            0.0,
            now + SignedDuration::from_hours(1),
            SignedDuration::ZERO,
            now,
        );
        assert!(s_zero_len.is_finite() && s_zero_len > 1.0);

        // Target of 0: 0.0, finite.
        assert_eq!(
            needed_speed(
                0.0,
                10.0,
                0.0,
                now + SignedDuration::from_hours(24),
                len,
                now
            ),
            0.0
        );

        // Nothing left (exact and over target, including via pending): 0.0.
        assert_eq!(
            needed_speed(
                90.0,
                90.0,
                0.0,
                now + SignedDuration::from_hours(24),
                len,
                now
            ),
            0.0
        );
        assert_eq!(
            needed_speed(
                90.0,
                95.0,
                0.0,
                now + SignedDuration::from_hours(24),
                len,
                now
            ),
            0.0
        );
        assert_eq!(
            needed_speed(
                90.0,
                85.0,
                5.0,
                now + SignedDuration::from_hours(24),
                len,
                now
            ),
            0.0
        );

        // Unknown usage + fresh over stale + best pooled account via `assess`.
        let mut cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        cfg.providers.get_mut("claude").unwrap().reserve = Some(0.0);
        let reading_claude = Reading {
            provider: "claude".to_string(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![
                // Stale account with higher speed must be ignored when a fresh account exists.
                Window {
                    quota: "weekly".to_string(),
                    account: "stale".to_string(),
                    used_pct: 0.0,
                    resets_at: now + SignedDuration::from_hours(12),
                    length: len,
                    read_at: now - SignedDuration::from_hours(5),
                    ok: true,
                    active: false,
                },
                // Two fresh pooled accounts: best pooled speed (1.87x vs 0.93x) wins.
                Window {
                    quota: "weekly".to_string(),
                    account: "a1".to_string(),
                    used_pct: 20.0,
                    resets_at: now + SignedDuration::from_hours(3 * 24),
                    length: len,
                    read_at: now,
                    ok: true,
                    active: false,
                },
                Window {
                    quota: "weekly".to_string(),
                    account: "a2".to_string(),
                    used_pct: 20.0,
                    resets_at: now + SignedDuration::from_hours(6 * 24),
                    length: len,
                    read_at: now,
                    ok: true,
                    active: false,
                },
            ],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let reading_codex_unknown = Reading {
            provider: "codex".to_string(),
            taken_at: now,
            status: ReadingStatus::Failed,
            err: "timeout".to_string(),
            windows: vec![],
            credits: vec![],
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        };
        let mut readings = BTreeMap::new();
        readings.insert("claude".to_string(), reading_claude);
        readings.insert("codex".to_string(), reading_codex_unknown);
        let as_state = assess(&Input {
            config: &cfg,
            now,
            readings,
            pending: vec![],
            cursors: HashMap::new(),
            prefer: vec![],
            exclude: Default::default(),
        });
        let q = as_state.quota("claude", "weekly").unwrap();
        assert!(q.known);
        close(q.speed, 1.866_667, 1e-4, "best pooled fresh account");
        assert!(as_state.quota("codex", "weekly").is_none());
    }

    #[test]
    fn a_reset_that_has_passed_is_never_the_one_to_wait_for() {
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let hours = SignedDuration::from_hours;
        let account = |resets_at| AccountPace {
            account: String::new(),
            used: 0.0,
            line: 0.0,
            ahead: 0.0,
            speed: 0.0,
            resets_at,
            length: hours(5),
            stale: true,
            pooled: true,
            inactive: false,
        };
        for (reset, next) in [(1, 1), (0, 5), (-1, 4), (-5, 5), (-23, 2)] {
            let account = account(now + hours(reset));
            assert_eq!(account.next_reset(now), now + hours(next));
        }
        // Estimates after a reset can fill a window that nobody could read again.
        let full = QuotaPace {
            provider: "claude".into(),
            quota: "five_hour".into(),
            target: 90.0,
            known: true,
            read_at: Some(now - hours(3)),
            accounts: vec![account(now - hours(1))],
            pending: 96.0,
            ahead: 96.0,
            speed: 0.0,
            slack: 2.0,
            failed: false,
        };
        assert_eq!(full.stopped_until(now), Some(now + hours(4)));

        // Sub-second comparisons never truncate to whole seconds or return a past time.
        let ms = SignedDuration::from_millis;
        assert_eq!(account(now + ms(300)).next_reset(now), now + ms(300));
        assert_eq!(account(now + ms(1)).next_reset(now), now + ms(1));
        assert_eq!(
            account(now - ms(300)).next_reset(now),
            now + hours(5) - ms(300)
        );
        assert_eq!(account(now).next_reset(now), now + hours(5));
        for bad_len in [SignedDuration::ZERO, -hours(1)] {
            let mut a = account(now - hours(1));
            a.length = bad_len;
            assert_eq!(a.next_reset(now), now);
            a.resets_at = now + ms(300);
            assert_eq!(a.next_reset(now), now + ms(300));
        }
        let mut sub_sec_len = account(now - ms(700));
        sub_sec_len.length = ms(500);
        assert_eq!(sub_sec_len.next_reset(now), now + ms(300));
    }

    #[test]
    fn failed_provider_expires_after_24h_even_when_stale_minutes_exceeds_a_day() {
        let now: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let hours = SignedDuration::from_hours;
        let mut cfg = Config::from_yaml(crate::config::DEFAULT_YAML, "default").unwrap();
        cfg.providers.get_mut("claude").unwrap().stale_minutes = 2880;
        let make = |age: SignedDuration, newer_err: &str| {
            let read_at = now - age;
            let r = Reading {
                provider: "claude".into(),
                taken_at: read_at,
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![Window {
                    quota: "weekly".into(),
                    account: "a".into(),
                    used_pct: 20.0,
                    resets_at: now + hours(24),
                    length: hours(168),
                    read_at,
                    ok: true,
                    active: true,
                }],
                credits: vec![],
                available_credits: 0,
                newer_err: newer_err.into(),
                login: String::new(),
                plan: String::new(),
            };
            assess(&Input {
                config: &cfg,
                now,
                readings: BTreeMap::from([("claude".into(), r)]),
                pending: vec![],
                cursors: HashMap::new(),
                prefer: vec![],
                exclude: Default::default(),
            })
        };

        let failed_old = make(hours(25), "timeout");
        assert!(!failed_old.usage_known("claude"));
        assert!(!failed_old.quota("claude", "weekly").unwrap().usable(now));
        assert!(failed_old.quota("claude", "weekly").unwrap().accounts[0].stale);

        let failed_border = make(LAST_READING_LASTS - SignedDuration::from_secs(1), "timeout");
        let q = failed_border.quota("claude", "weekly").unwrap();
        assert!(q.usable(now));
        assert!(!q.usable(now + SignedDuration::from_secs(2)));

        let ok_old = make(hours(30), "");
        assert!(ok_old.usage_known("claude"));
        assert!(ok_old.quota("claude", "weekly").unwrap().usable(now));
        assert!(!ok_old.quota("claude", "weekly").unwrap().accounts[0].stale);
    }
}
