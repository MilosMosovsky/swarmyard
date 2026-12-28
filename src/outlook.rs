//! Forecast availability for each plan at its own pace. The only thing we
//! combine across providers is time: when is there no plan available?

use crate::forecast::{Forecast, limit_at};
use crate::provider::antigravity::QUOTA_GEMINI;
use crate::provider::claude::QUOTA_FIVE_HOUR;
use crate::provider::{QUOTA_WEEKLY, product_name};
use crate::server::{AccountStatus, ProviderStatus, QuotaStatus, StatusResult};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

const WEEK: SignedDuration = SignedDuration::from_hours(7 * 24);
/// A shorter time without any provider is within the error of the estimate.
const SHORTEST_GAP: SignedDuration = SignedDuration::from_hours(3);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Together {
    /// At least one plan has only a short sample or no measured rate.
    pub provisional: bool,
    /// The first time when every provider is used up.
    pub gap: Option<Gap>,
    /// Whether it lasts with time to spare: also at a faster rate than today's.
    pub room: bool,
    /// When the first provider is full again.
    pub next_reset: Timestamp,
    /// The providers counted, by product name.
    pub providers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Gap {
    pub from: Timestamp,
    /// When the first provider is back.
    pub until: Timestamp,
}

struct Plan {
    available_from: Timestamp,
    limit: Timestamp,
    reset: Timestamp,
    left: f64,
    daily: f64,
}

/// Use this much faster than today must still last for there to be room.
const ROOM: f64 = 1.25;

/// `None` with fewer than two providers to count, or without any rate yet.
/// Providers whose last reading failed are left out: they cannot be relied on.
pub fn together(status: &StatusResult, forecasts: &[Forecast]) -> Option<Together> {
    all_of(status, forecasts).filter(|t| t.providers.len() > 1)
}

/// As [`together`], also for someone with a single provider.
pub fn all_of(status: &StatusResult, forecasts: &[Forecast]) -> Option<Together> {
    let mut plans = Vec::new();
    let mut providers = Vec::new();
    let mut measured = false;
    let mut provisional = false;
    for p in status.providers.iter().filter(|p| {
        !p.monitor_only && p.state == "fresh" && !crate::providers::is_local(&p.provider)
    }) {
        let Some((q, a)) = week(p) else { continue };
        if !a.used_pct.is_finite() || !a.line_pct.is_finite() || a.resets_at <= status.now {
            continue;
        }
        let forecast = forecasts
            .iter()
            .find(|f| f.provider == p.provider && f.quota == q.quota && f.account == a.account);
        measured |= forecast.is_some();
        provisional |= forecast.is_none_or(|f| f.provisional(a.used_pct));
        providers.push(product_name(&p.provider).to_string());
        let available_from = quota(p, QUOTA_FIVE_HOUR)
            .and_then(account)
            .filter(|a| a.used_pct >= 100.0)
            .map_or(status.now, |a| a.resets_at.max(status.now));
        plans.push(Plan {
            available_from,
            // Use exactly the limit time shown on this provider's row.
            limit: if a.used_pct >= 100.0 {
                status.now
            } else {
                forecast
                    .and_then(|f| f.hits_limit_at)
                    .unwrap_or(a.resets_at)
            },
            reset: a.resets_at,
            left: (100.0 - a.used_pct).max(0.0),
            daily: forecast.map_or(0.0, |f| f.pct_per_day),
        });
    }
    if !measured {
        return None;
    }
    let gap = first_gap(&plans, status.now, 1.0);
    Some(Together {
        provisional,
        room: !provisional && gap.is_none() && first_gap(&plans, status.now, ROOM).is_none(),
        next_reset: plans.iter().map(|plan| plan.reset).min()?,
        gap,
        providers,
    })
}

/// The quota that stands for a provider's week, and the account in use.
fn week(p: &ProviderStatus) -> Option<(&QuotaStatus, &AccountStatus)> {
    let q = quota(p, QUOTA_GEMINI).or_else(|| quota(p, QUOTA_WEEKLY))?;
    Some((q, account(q)?))
}

fn quota<'a>(p: &'a ProviderStatus, name: &str) -> Option<&'a QuotaStatus> {
    p.quotas.iter().find(|q| q.quota == name)
}

fn account(q: &QuotaStatus) -> Option<&AccountStatus> {
    q.accounts
        .iter()
        .filter(|a| !a.inactive && !a.stale)
        .min_by(|a, b| a.ahead.total_cmp(&b.ahead))
}

/// Merge the intervals covered by each plan, before and after its next reset.
/// Once every known reset has passed we have no reliable time for a return.
fn first_gap(plans: &[Plan], now: Timestamp, speed: f64) -> Option<Gap> {
    let horizon = now.checked_add(WEEK).ok()?;
    let mut coverage = Vec::new();
    for plan in plans {
        let rate = plan.daily * speed;
        let limit = if speed == 1.0 {
            plan.limit
        } else {
            limit_at(now, plan.left, rate)
                .unwrap_or(plan.limit)
                .min(plan.limit)
        };
        coverage.push((plan.available_from, limit));
        coverage.push((
            plan.reset.max(plan.available_from),
            limit_at(plan.reset, 100.0, rate).unwrap_or(Timestamp::MAX),
        ));
    }
    coverage.sort_unstable();
    let mut from = now;
    for (start, end) in coverage {
        if start >= end {
            continue;
        }
        if from >= horizon {
            break;
        }
        // Already out is a fact, so it has no tolerance.
        if start > from && (from == now || start.duration_since(from) >= SHORTEST_GAP) {
            return Some(Gap { from, until: start });
        }
        from = from.max(end);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forecast::Basis;

    fn now() -> Timestamp {
        "2026-12-18T12:00:00Z".parse().unwrap()
    }

    fn hours(h: i64) -> Timestamp {
        now().checked_add(SignedDuration::from_hours(h)).unwrap()
    }

    fn quota_of(name: &str, used: f64, line: f64, resets_in: i64) -> QuotaStatus {
        QuotaStatus {
            monthly: false,
            quota: name.into(),
            target_pct: 100.0,
            ahead: Some(used - line),
            speed: None,
            pending_pct: 0.0,
            depleted: false,
            free_at: None,
            stopped_until: None,
            accounts: vec![AccountStatus {
                account: String::new(),
                used_pct: used,
                line_pct: line,
                ahead: used - line,
                resets_at: hours(resets_in),
                stale: false,
                inactive: false,
            }],
        }
    }

    /// Name, used, line, hours to the reset, percent per day.
    type Case<'a> = (&'a str, f64, f64, i64, f64);

    fn world(cases: &[Case]) -> (StatusResult, Vec<Forecast>) {
        let week_of = |name: &str| match name {
            "antigravity" => QUOTA_GEMINI,
            _ => QUOTA_WEEKLY,
        };
        let providers = cases
            .iter()
            .map(|&(name, used, line, resets_in, _)| ProviderStatus {
                monitor_only: false,
                provider: name.into(),
                state: "fresh".into(),
                reason: String::new(),
                reading_taken_at: Some(now()),
                quotas: vec![quota_of(week_of(name), used, line, resets_in)],
                credits: vec![],
                available_credits: 0,
            })
            .collect();
        let forecasts = cases
            .iter()
            .map(|&(name, used, _, reset, rate)| Forecast {
                provider: name.into(),
                quota: week_of(name).into(),
                account: String::new(),
                basis: Basis::Last24h,
                pct_per_day: rate,
                hits_limit_at: (rate > 0.0)
                    .then(|| hours(((100.0 - used) * 24.0 / rate).round() as i64))
                    .filter(|&t| t < hours(reset)),
                projected_pct_at_reset: 0.0,
                recent: vec![],
            })
            .collect();
        let status = StatusResult {
            now: now(),
            prioritized: None,
            priority_state: None,
            providers,
            reset_advice: vec![],
        };
        (status, forecasts)
    }

    fn gap(cases: &[Case]) -> Option<(i64, i64)> {
        let (s, f) = world(cases);
        let h = |t: Timestamp| (t.duration_since(now()).as_secs_f64() / 3600.0).round() as i64;
        together(&s, &f)
            .unwrap()
            .gap
            .map(|g| (h(g.from), h(g.until)))
    }

    #[test]
    fn a_busy_provider_leaves_other_plans_unchanged() {
        let (s, mut f) = world(&[
            ("antigravity", 7.27, 70.0, 49, 5.8),
            ("claude", 9.0, 46.0, 81, 8.0),
            ("codex", 17.0, 3.4, 162, 70.6),
        ]);
        f[2].basis = Basis::WindowAverage;
        f[2].recent = vec![Some(53.0 / 12.0); 12];
        let t = together(&s, &f).unwrap();
        assert!(!t.provisional);
        assert_eq!(t.gap, None);
        assert_eq!(t.next_reset, hours(49));
        assert_eq!(t.providers.len(), 3);
    }

    #[test]
    fn local_models_never_change_the_weekly_outlook_or_cover_a_gap() {
        let (mut status, forecasts) =
            world(&[("codex", 99., 3.4, 162, 95.), ("claude", 96., 46., 81, 92.)]);
        let expected = together(&status, &forecasts).unwrap();
        assert!(expected.gap.is_some());
        let mut local = status.providers[0].clone();
        local.provider = "opencode".into();
        local.quotas.clear();
        for state in ["no_quota", "unknown", "unavailable"] {
            local.state = state.into();
            status.providers.push(local.clone());
            assert_eq!(together(&status, &forecasts).unwrap(), expected);
            assert_eq!(all_of(&status, &forecasts).unwrap(), expected);
            status.providers.pop();
        }
    }

    #[test]
    fn a_monitor_cannot_cover_a_gap_or_move_the_next_reset() {
        let (mut s, f) = world(&[
            ("codex", 99.0, 3.4, 162, 95.0),
            ("grok", 1.0, 46.0, 81, 0.0),
        ]);
        s.providers[1].monitor_only = true;
        let t = all_of(&s, &f).unwrap();
        assert_eq!(t.providers, ["Codex"]);
        assert_eq!(t.next_reset, hours(162));
        assert!(t.gap.is_some());
        assert!(together(&s, &f).is_none());
    }

    #[test]
    fn one_idle_provider_keeps_access_open() {
        assert_eq!(
            gap(&[
                ("claude", 9.0, 46.0, 81, 0.0),
                ("codex", 99.0, 3.4, 162, 95.0),
            ]),
            None
        );
    }

    #[test]
    fn a_burst_after_reset_does_not_set_the_pace_for_every_plan() {
        let (s, mut f) = world(&[
            ("antigravity", 6.0, 68.0, 53, 4.5),
            ("claude", 7.0, 49.0, 85, 7.0),
            ("codex", 7.0, 1.3, 166, 77.0),
        ]);
        f[2].basis = Basis::WindowAverage;
        f[2].recent = vec![None; 12];
        f[2].recent[11] = Some(7.0);
        let early = together(&s, &f).unwrap();
        assert!(early.provisional);
        assert!(!early.room);

        f[2].recent[..11].fill(Some(0.5));
        let full = together(&s, &f).unwrap();
        assert!(!full.provisional);
        assert_eq!(full.gap, None);
        assert_eq!(f[2].pct_per_day, 77.0);
    }

    #[test]
    fn room_means_it_lasts_at_a_faster_rate_too() {
        let room = |cases: &[Case]| {
            let (s, f) = world(cases);
            let t = all_of(&s, &f).unwrap();
            (t.gap.is_none(), t.room)
        };
        // 50 left for 5 days: 8 a day lasts with room, 9.5 a day only just.
        assert_eq!(room(&[("codex", 50.0, 30.0, 120, 8.0)]), (true, true));
        assert_eq!(room(&[("codex", 50.0, 30.0, 120, 9.5)]), (true, false));
        assert_eq!(room(&[("codex", 50.0, 30.0, 120, 12.0)]), (false, false));
        let (s, f) = world(&[("codex", 50.0, 30.0, 120, 8.0)]);
        assert!(together(&s, &f).is_none());
    }

    #[test]
    fn a_larger_allowance_on_one_plan_can_prevent_a_gap() {
        let at_rate = |rate| {
            gap(&[
                ("claude", 40.0, 40.0, 120, rate),
                ("codex", 80.0, 50.0, 96, 20.0),
            ])
        };
        assert_eq!(at_rate(20.0), Some((72, 96)));
        assert_eq!(at_rate(10.0), None);
    }

    #[test]
    fn no_gap_when_another_provider_lasts_at_its_own_pace() {
        // Codex runs out after 24 h. Claude keeps using 5% per day.
        assert_eq!(
            gap(&[
                ("claude", 45.0, 40.0, 120, 5.0),
                ("codex", 80.0, 50.0, 96, 20.0),
            ]),
            None
        );
    }

    #[test]
    fn a_gap_starts_when_the_last_provider_hits_its_own_limit() {
        let (s, mut f) = world(&[
            ("claude", 40.0, 40.0, 120, 20.0),
            ("codex", 80.0, 50.0, 96, 20.0),
        ]);
        // The last reading was half an hour ago.
        let limit = hours(72) - SignedDuration::from_mins(30);
        f[0].hits_limit_at = Some(limit);
        assert_eq!(
            together(&s, &f).unwrap().gap,
            Some(Gap {
                from: limit,
                until: hours(96)
            })
        );
    }

    #[test]
    fn a_reset_before_the_end_prevents_the_gap() {
        assert_eq!(
            gap(&[
                ("claude", 40.0, 40.0, 120, 20.0),
                ("codex", 80.0, 50.0, 60, 20.0),
            ]),
            None
        );
    }

    #[test]
    fn a_gap_after_the_first_reset_is_found() {
        assert_eq!(
            gap(&[
                ("claude", 0.0, 0.0, 12, 50.0),
                ("codex", 0.0, 0.0, 12, 50.0),
            ]),
            None,
            "nothing is known about the reset after next"
        );
        assert_eq!(
            gap(&[
                ("claude", 50.0, 0.0, 24, 50.0),
                ("codex", 50.0, 0.0, 150, 50.0),
            ]),
            Some((72, 150)),
            "Claude is full again after a day, then lasts two more days at its own pace"
        );
    }

    #[test]
    fn a_gap_of_under_three_hours_is_within_the_error() {
        let case = |reset| {
            gap(&[
                ("claude", 50.0, 0.0, reset, 50.0),
                ("codex", 50.0, 0.0, reset, 50.0),
            ])
        };
        assert_eq!(case(26), None);
        assert_eq!(case(28), Some((24, 28)));
    }

    #[test]
    fn out_now_is_said_whatever_the_length() {
        assert_eq!(
            gap(&[
                ("claude", 100.0, 90.0, 2, 5.0),
                ("codex", 100.0, 90.0, 30, 5.0),
            ]),
            Some((0, 2))
        );
    }

    #[test]
    fn a_full_five_hour_window_stops_a_provider_for_a_while() {
        let (mut s, f) = world(&[
            ("claude", 10.0, 40.0, 96, 5.0),
            ("codex", 100.0, 50.0, 72, 5.0),
        ]);
        s.providers[0]
            .quotas
            .push(quota_of(QUOTA_FIVE_HOUR, 100.0, 50.0, 4));
        let gap = together(&s, &f).unwrap().gap.unwrap();
        assert_eq!((gap.from, gap.until), (now(), hours(4)));
    }

    #[test]
    fn nothing_is_said_without_two_readings_or_a_rate() {
        let two = [
            ("claude", 10.0, 40.0, 96, 5.0),
            ("codex", 60.0, 50.0, 72, 5.0),
        ];
        let (s, f) = world(&two[..1]);
        assert_eq!(together(&s, &f), None);
        let (mut s, f) = world(&two);
        assert_eq!(together(&s, &[]), None);
        s.providers[1].state = "stale".into();
        assert_eq!(together(&s, &f), None);
    }

    #[test]
    fn an_added_provider_is_one_more_way_to_go_on() {
        let main = [
            ("claude", 80.0, 50.0, 84, 40.0),
            ("codex", 80.0, 50.0, 84, 40.0),
        ];
        assert!(gap(&main).is_some());
        let cases = [main[0], main[1], ("grok", 10.0, 50.0, 84, 5.0)];
        assert_eq!(gap(&cases), None);
        let (mut s, f) = world(&cases);
        assert_eq!(together(&s, &f).unwrap().providers[2], "Grok");
        // One that cannot be read promises nothing.
        s.providers[2].state = "unknown".into();
        let t = together(&s, &f).unwrap();
        assert!(t.gap.is_some() && t.providers.len() == 2);
    }
}
