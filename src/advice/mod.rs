//! Evaluates free reset credit advice and sends once-per-situation desktop notifications.

pub mod notify;

pub use notify::{DesktopNotifier, Notifier};

use crate::config::ResetAdviceConfig;
use crate::provider::claude::QUOTA_FIVE_HOUR;
use crate::provider::{CREDIT_AVAILABLE, Credit, Reading, ReadingStatus};
use crate::store::{Store, StoreError};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdviceError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("notify {key}: {reason}")]
    Notify { key: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AdviceKind {
    Redeem,
    Expiry,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Advice {
    pub provider: String,
    pub kind: AdviceKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_expires_at: Option<Timestamp>,
    pub used_pct: f64,
    pub resets_at: Timestamp,
    #[schemars(description = "for the user to run; an agent must never run it")]
    pub command: String,
    pub message: String,
    #[serde(skip)]
    pub key: String,
}

pub trait Claimer: Send + Sync {
    fn claim_notification(&self, key: &str, at: Timestamp) -> Result<bool, StoreError>;
    fn release_notification(&self, key: &str) -> Result<(), StoreError>;
}

impl Claimer for Store {
    fn claim_notification(&self, key: &str, at: Timestamp) -> Result<bool, StoreError> {
        Store::claim_notification(self, key, at)
    }

    fn release_notification(&self, key: &str) -> Result<(), StoreError> {
        Store::release_notification(self, key)
    }
}

/// Evaluates reset credit advice for one provider reading.
pub fn evaluate(th: &ResetAdviceConfig, r: &Reading, now: Timestamp) -> Vec<Advice> {
    if r.status != ReadingStatus::Ok {
        return Vec::new();
    }
    let Some((used, resets_at)) = usage(r, now) else {
        return Vec::new();
    };
    let (avail, _) = available_credits(r, now);

    let mut out = Vec::new();
    let to_reset = resets_at.duration_since(now);
    if why_not_redeem(th, r, now).is_none() {
        // The command carries no `--credit`: redeem re-checks this advice against
        // a fresh reading and spends the same soonest-expiring credit.
        let command = redeem_command(&r.provider, "");
        let (credit_id, credit_expires_at, credit_desc) = if let Some(first) = avail.first() {
            (
                first.id.clone(),
                Some(first.expires_at),
                format!(
                    "the free reset credit {} (expires {})",
                    first.id,
                    local_time(first.expires_at)
                ),
            )
        } else {
            (String::new(), None, "a free reset credit".to_string())
        };
        let message = format!(
            "{} is at {:.0}% with {} until its natural reset. Redeem {}: {}",
            r.provider,
            used,
            span(to_reset),
            credit_desc,
            command
        );
        let key = format!(
            "{}|{}|redeem|{}",
            r.provider,
            credit_id,
            resets_at.as_second()
        );
        out.push(Advice {
            provider: r.provider.clone(),
            kind: AdviceKind::Redeem,
            credit_id,
            credit_expires_at,
            used_pct: used,
            resets_at,
            command,
            message,
            key,
        });
    }

    for c in avail {
        let left = c.expires_at.duration_since(now);
        if left.as_secs_f64() / 3600.0 > th.expiry_warning_hours {
            continue;
        }
        let command = redeem_command(&r.provider, &c.id);
        let message = format!(
            "A free {} reset credit expires in {} ({}). Usage is {:.0}%, natural reset in {}. To use it: {}",
            r.provider,
            span(left),
            local_time(c.expires_at),
            used,
            span(to_reset),
            command
        );
        let key = format!("{}|{}|expiry", r.provider, c.id);
        out.push(Advice {
            provider: r.provider.clone(),
            kind: AdviceKind::Expiry,
            credit_id: c.id,
            credit_expires_at: Some(c.expires_at),
            used_pct: used,
            resets_at,
            command,
            message,
            key,
        });
    }

    out
}

/// Command line that redeems a credit of `provider`.
pub fn redeem_command(provider: &str, credit_id: &str) -> String {
    let mut cmd = format!("{} redeem {provider}", crate::APP_NAME);
    if !credit_id.is_empty() {
        cmd.push_str(" --credit ");
        cmd.push_str(credit_id);
    }
    cmd
}

/// Returns `None` when a reset is worth a credit now, otherwise the reason `evaluate` gives no redeem advice.
pub fn why_not_redeem(th: &ResetAdviceConfig, r: &Reading, now: Timestamp) -> Option<String> {
    if r.status != ReadingStatus::Ok {
        return Some("usage could not be read".to_string());
    }
    let (_, has_credit) = available_credits(r, now);
    if !has_credit {
        return Some("no reset credits are available".to_string());
    }
    let Some((used, resets_at)) = usage(r, now) else {
        return Some("usage is not measured".to_string());
    };
    if used < th.usage_threshold {
        return Some(format!(
            "usage is below the {:.0}% threshold",
            th.usage_threshold
        ));
    }
    if resets_at.duration_since(now).as_secs_f64() / 3600.0 <= th.min_hours_to_reset {
        return Some(format!(
            "the natural reset is within {:.0} hours",
            th.min_hours_to_reset
        ));
    }
    None
}

/// Sends each advice once per situation; failed deliveries are released so the next run retries.
pub fn dispatch(
    claimer: &dyn Claimer,
    notifier: &dyn Notifier,
    advs: &[Advice],
    now: Timestamp,
) -> Vec<AdviceError> {
    let mut errs = Vec::new();
    for a in advs {
        match claimer.claim_notification(&a.key, now) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                errs.push(AdviceError::Store(e));
                continue;
            }
        }
        let title = match a.kind {
            AdviceKind::Redeem => format!("Swarmyard: free {} reset", a.provider),
            AdviceKind::Expiry => format!("Swarmyard: {} reset credit expiring", a.provider),
        };
        if let Err(err) = notifier.notify(&title, &a.message) {
            errs.push(AdviceError::Notify {
                key: a.key.clone(),
                reason: err.to_string(),
            });
            if let Err(rerr) = claimer.release_notification(&a.key) {
                errs.push(AdviceError::Store(rerr));
            }
        }
    }
    errs
}

fn available_credits(r: &Reading, now: Timestamp) -> (Vec<Credit>, bool) {
    let mut avail: Vec<Credit> = r
        .credits
        .iter()
        .filter(|c| c.status == CREDIT_AVAILABLE && c.expires_at > now)
        .cloned()
        .collect();
    avail.sort_by_key(|c| c.expires_at);
    let has_credit = !avail.is_empty() || (r.credits.is_empty() && r.available_credits > 0);
    (avail, has_credit)
}

/// The fullest window a reset is worth spending on. The short one is free again
/// within hours.
fn usage(r: &Reading, now: Timestamp) -> Option<(f64, Timestamp)> {
    let mut best: Option<(f64, Timestamp)> = None;
    for w in &r.windows {
        if !w.ok || w.quota == QUOTA_FIVE_HOUR {
            continue;
        }
        let u = w.used_at(now);
        if best.is_none_or(|(b, _)| u > b) {
            best = Some((u, w.resets_at));
        }
    }
    best
}

fn span(d: SignedDuration) -> String {
    let secs = d.as_secs().max(0);
    let total_mins = secs / 60;
    let total_hours = total_mins / 60;
    let days = total_hours / 24;
    let hours = total_hours % 24;
    if days > 0 {
        format!("{days}d {hours}h")
    } else {
        format!("{hours}h {}m", total_mins % 60)
    }
}

fn local_time(t: Timestamp) -> String {
    t.to_zoned(TimeZone::system())
        .strftime("%a %b %-d %H:%M")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{QUOTA_WEEKLY, Window};
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    fn fixed_now() -> Timestamp {
        "2026-12-07T17:30:00Z".parse().unwrap()
    }

    fn thresholds() -> ResetAdviceConfig {
        ResetAdviceConfig {
            usage_threshold: 95.0,
            min_hours_to_reset: 12.0,
            expiry_warning_hours: 48.0,
        }
    }

    fn dec12() -> Credit {
        Credit {
            id: "credit-dec12".to_string(),
            status: "available".to_string(),
            expires_at: "2026-12-12T23:51:00Z".parse().unwrap(),
        }
    }

    fn dec26() -> Credit {
        Credit {
            id: "credit-dec26".to_string(),
            status: "available".to_string(),
            expires_at: "2026-12-26T07:24:00Z".parse().unwrap(),
        }
    }

    fn codex_reading(used: f64, reset_in: SignedDuration, credits: Vec<Credit>) -> Reading {
        let now = fixed_now();
        Reading {
            provider: "codex".to_string(),
            taken_at: now,
            status: ReadingStatus::Ok,
            err: String::new(),
            windows: vec![Window {
                quota: QUOTA_WEEKLY.to_string(),
                account: String::new(),
                used_pct: used,
                resets_at: now + reset_in,
                length: SignedDuration::from_hours(7 * 24),
                read_at: now,
                ok: true,
                active: false,
            }],
            available_credits: credits.len() as i64,
            credits,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        }
    }

    fn by_kind(advs: Vec<Advice>) -> HashMap<&'static str, Advice> {
        advs.into_iter()
            .map(|a| {
                let k = match a.kind {
                    AdviceKind::Redeem => "redeem",
                    AdviceKind::Expiry => "expiry",
                };
                (k, a)
            })
            .collect()
    }

    #[test]
    fn full_quota_days_from_reset_advises_soonest_expiring_credit() {
        let advs = evaluate(
            &thresholds(),
            &codex_reading(
                100.0,
                SignedDuration::from_hours(62),
                vec![dec26(), dec12()],
            ),
            fixed_now(),
        );
        assert_eq!(advs.len(), 1);
        let map = by_kind(advs);
        let r = &map["redeem"];
        assert_eq!(r.credit_id, "credit-dec12");
        assert_eq!(r.command, "swarmyard redeem codex");
        assert!(r.message.contains("100%"));
        assert!(r.message.contains(&r.command));
    }

    #[test]
    fn a_full_short_window_neither_hides_nor_causes_the_advice() {
        for (week, advised) in [(97.0, true), (40.0, false)] {
            let mut reading = codex_reading(week, SignedDuration::from_hours(62), vec![dec12()]);
            reading.windows.push(Window {
                quota: QUOTA_FIVE_HOUR.to_string(),
                used_pct: 100.0,
                resets_at: fixed_now() + SignedDuration::from_hours(2),
                length: SignedDuration::from_hours(5),
                ..reading.windows[0].clone()
            });
            let advs = by_kind(evaluate(&thresholds(), &reading, fixed_now()));
            assert_eq!(advs.contains_key("redeem"), advised, "{week}");
        }
    }

    #[test]
    fn no_advice_near_natural_reset() {
        let advs = evaluate(
            &thresholds(),
            &codex_reading(100.0, SignedDuration::from_hours(6), vec![dec12(), dec26()]),
            fixed_now(),
        );
        assert!(advs.is_empty());
    }

    #[test]
    fn no_advice_below_threshold_or_without_credits() {
        let advs = evaluate(
            &thresholds(),
            &codex_reading(60.0, SignedDuration::from_hours(62), vec![dec12(), dec26()]),
            fixed_now(),
        );
        assert!(advs.is_empty());

        let advs = evaluate(
            &thresholds(),
            &codex_reading(100.0, SignedDuration::from_hours(62), vec![]),
            fixed_now(),
        );
        assert!(advs.is_empty());
    }

    #[test]
    fn credit_expiring_soon_warns_whatever_the_usage() {
        let now = fixed_now();
        let soon = Credit {
            id: "credit-soon".to_string(),
            status: "available".to_string(),
            expires_at: now + SignedDuration::from_hours(24),
        };
        let advs = evaluate(
            &thresholds(),
            &codex_reading(60.0, SignedDuration::from_hours(62), vec![soon]),
            now,
        );
        assert_eq!(advs.len(), 1);
        let map = by_kind(advs);
        assert!(!map.contains_key("redeem"));
        let e = &map["expiry"];
        assert_eq!(e.credit_id, "credit-soon");
        assert!(e.message.contains("60%"));
    }

    #[test]
    fn available_count_without_credit_list_still_advises() {
        let mut r = codex_reading(100.0, SignedDuration::from_hours(48), vec![]);
        r.available_credits = 1;
        let advs = evaluate(&thresholds(), &r, fixed_now());
        assert_eq!(advs.len(), 1);
        assert_eq!(advs[0].kind, AdviceKind::Redeem);
        assert_eq!(advs[0].credit_id, "");
        assert_eq!(advs[0].command, "swarmyard redeem codex");
    }

    #[derive(Default)]
    struct FakeClaims {
        keys: Mutex<HashSet<String>>,
    }

    impl Claimer for FakeClaims {
        fn claim_notification(&self, key: &str, _at: Timestamp) -> Result<bool, StoreError> {
            Ok(self.keys.lock().unwrap().insert(key.to_string()))
        }

        fn release_notification(&self, key: &str) -> Result<(), StoreError> {
            self.keys.lock().unwrap().remove(key);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeNotifier {
        sent: Mutex<Vec<String>>,
        err: Mutex<Option<String>>,
    }

    impl Notifier for FakeNotifier {
        fn notify(&self, _title: &str, message: &str) -> Result<(), AdviceError> {
            if let Some(reason) = self.err.lock().unwrap().clone() {
                return Err(AdviceError::Notify {
                    key: "fake".to_string(),
                    reason,
                });
            }
            self.sent.lock().unwrap().push(message.to_string());
            Ok(())
        }
    }

    #[test]
    fn same_situation_notifies_once() {
        let claims = FakeClaims::default();
        let notifier = FakeNotifier::default();
        let now = fixed_now();
        let mut reading = codex_reading(
            100.0,
            SignedDuration::from_hours(62),
            vec![dec12(), dec26()],
        );
        let errs = dispatch(
            &claims,
            &notifier,
            &evaluate(&thresholds(), &reading, now),
            now,
        );
        assert!(errs.is_empty());

        let later = now + SignedDuration::from_mins(30);
        reading.taken_at = later;
        let errs = dispatch(
            &claims,
            &notifier,
            &evaluate(&thresholds(), &reading, later),
            later,
        );
        assert!(errs.is_empty());
        assert_eq!(notifier.sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn failed_notification_is_retried_and_not_fatal() {
        let claims = FakeClaims::default();
        let notifier = FakeNotifier {
            sent: Mutex::new(Vec::new()),
            err: Mutex::new(Some("terminal-notifier missing".to_string())),
        };
        let now = fixed_now();
        let advs = evaluate(
            &thresholds(),
            &codex_reading(100.0, SignedDuration::from_hours(62), vec![dec12()]),
            now,
        );
        let errs = dispatch(&claims, &notifier, &advs, now);
        assert_eq!(errs.len(), 1);

        *notifier.err.lock().unwrap() = None;
        let errs = dispatch(&claims, &notifier, &advs, now);
        assert!(errs.is_empty());
        assert_eq!(notifier.sent.lock().unwrap().len(), 1);
    }
}
