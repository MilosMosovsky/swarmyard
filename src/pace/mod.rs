//! Measures each quota against its straight-line pace to reset and picks a model per step.

pub mod select;

pub use select::{
    Assignment, ModelOption, Output, PaceError, Planned, Step, cells, plan, plan_cells,
};

use crate::config::Config;
use crate::provider::{Reading, ReadingStatus, Window};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderState {
    Fresh,
    Stale,
    Unknown,
    Unavailable,
}

impl ProviderState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountPace {
    pub account: String,
    pub used: f64,
    pub line: f64,
    pub ahead: f64,
    pub resets_at: Timestamp,
    pub length: SignedDuration,
    pub stale: bool,
    pub pooled: bool,
    pub inactive: bool,
}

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
    pub slack: f64,
}

impl QuotaPace {
    pub fn depleted(&self) -> bool {
        self.known && self.ahead > self.slack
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
            let mut reset = a.resets_at;
            if reset <= now
                && let Ok(t) = reset.checked_add(a.length)
            {
                reset = t;
            }
            if at > reset {
                at = reset;
            }
            if best.is_none_or(|b| at < b) {
                best = Some(at);
            }
        }
        best
    }

    fn pool(&mut self, measured: &[(usize, Timestamp)]) {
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

    pub fn stale_providers(&self) -> Vec<String> {
        self.providers
            .iter()
            .filter(|(_, st)| matches!(st, ProviderState::Stale | ProviderState::Unknown))
            .map(|(name, _)| name.clone())
            .collect()
    }

    pub(crate) fn add_pending(&mut self, prov: &str, quota: &str, pct: f64) {
        if let Some(q) = self.quota_mut(prov, quota) {
            q.pending += pct;
            if q.known {
                q.ahead += pct;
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
        if !cfg.enabled(name) {
            as_state
                .providers
                .insert(name.clone(), ProviderState::Unavailable);
            as_state
                .reasons
                .insert(name.clone(), "disabled in config".to_string());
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
            ReadingStatus::Ok => {
                as_state
                    .providers
                    .insert(name.clone(), ProviderState::Fresh);
            }
        }

        let stale_after = SignedDuration::from_mins(cfg.stale_minutes(name) as i64);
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
                slack: cfg.pace_slack,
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
                q.pool(&ms);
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

fn measure(w: &Window, target: f64, now: Timestamp) -> AccountPace {
    let mut ap = AccountPace {
        account: w.account.clone(),
        used: w.used_pct,
        line: 0.0,
        ahead: 0.0,
        resets_at: w.resets_at,
        length: w.length,
        stale: false,
        pooled: false,
        inactive: false,
    };
    if w.length <= SignedDuration::ZERO {
        ap.line = target;
        ap.ahead = ap.used - ap.line;
        return ap;
    }
    ap.used = w.used_at(now);
    let length_secs = w.length.as_secs_f64();
    let elapsed = if now < w.resets_at {
        1.0 - w.resets_at.duration_since(now).as_secs_f64() / length_secs
    } else {
        now.duration_since(w.resets_at).as_secs_f64() / length_secs
    };
    let elapsed = elapsed.clamp(0.0, 1.0);
    ap.line = target * elapsed;
    ap.ahead = ap.used - ap.line;
    ap
}

fn age_text(d: SignedDuration) -> String {
    let m = d.as_secs() / 60;
    if m < 60 {
        format!("{m}m")
    } else {
        format!("{}h{:02}m", m / 60, m % 60)
    }
}
