//! All providers together: does the work keep going at today's rate, or is there
//! a time when every one of them is used up?
//!
//! Plays the coming week forward. Each provider is used at its own rate. When one
//! is empty its work moves to the others, and it is full again at its reset. A
//! percent of one provider's week counts as much as a percent of another's, as
//! nobody publishes how large the plans are.

use crate::forecast::Forecast;
use crate::provider::antigravity::QUOTA_GEMINI;
use crate::provider::claude::QUOTA_FIVE_HOUR;
use crate::provider::{QUOTA_WEEKLY, product_name};
use crate::server::{AccountStatus, ProviderStatus, QuotaStatus, StatusResult};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

const HORIZON_DAYS: f64 = 7.0;
/// A shorter time without any provider is within the error of the estimate.
const SHORTEST_GAP_DAYS: f64 = 3.0 / 24.0;
const DAY_SECS: f64 = 86_400.0;
/// Below this a tank counts as empty, and two moments as one.
const TINY: f64 = 1e-9;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Together {
    /// Points above (+) or below (-) even use, averaged over the providers.
    pub ahead: f64,
    /// Daily share of the combined quota, counting each plan equally.
    pub pct_per_day: f64,
    /// At least one plan has only a short sample or no measured rate.
    pub provisional: bool,
    /// The first time when every provider is used up.
    pub gap: Option<Gap>,
    /// How long everything left lasts at today's rate of all providers, without
    /// counting any reset. `None` when nothing is being used.
    pub hours_left: Option<f64>,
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

struct Tank {
    left: f64,
    /// Percent of the week per day.
    rate: f64,
    refill_in: f64,
    /// A full 5-hour window stops the provider although its week has room.
    blocked_for: f64,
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
    let days = |t: Timestamp| t.duration_since(status.now).as_secs_f64() / DAY_SECS;
    let mut tanks = Vec::new();
    let mut providers = Vec::new();
    let (mut ahead, mut measured) = (0.0, false);
    let mut provisional = false;
    for p in status.providers.iter().filter(|p| p.state == "fresh") {
        let Some((q, a)) = week(p) else { continue };
        if !a.used_pct.is_finite() || !a.line_pct.is_finite() || a.resets_at <= status.now {
            continue;
        }
        let rate = forecasts
            .iter()
            .find(|f| f.provider == p.provider && f.quota == q.quota && f.account == a.account)
            .map(|f| f.daily_pace(a.used_pct));
        measured |= rate.is_some();
        let (rate, early) = rate.unwrap_or((0.0, true));
        provisional |= early;
        ahead += a.used_pct - a.line_pct;
        providers.push(product_name(&p.provider).to_string());
        let blocked_for = quota(p, QUOTA_FIVE_HOUR)
            .and_then(account)
            .filter(|a| a.used_pct >= 100.0)
            .map_or(0.0, |a| days(a.resets_at).max(0.0));
        tanks.push(Tank {
            left: (100.0 - a.used_pct).max(0.0),
            rate: rate.max(0.0),
            refill_in: days(a.resets_at),
            blocked_for,
        });
    }
    if !measured {
        return None;
    }
    let at = |d: f64| {
        SignedDuration::try_from_secs_f64(d * DAY_SECS)
            .ok()
            .and_then(|d| status.now.checked_add(d).ok())
    };
    let left: f64 = tanks.iter().map(|t| t.left).sum();
    let rate: f64 = tanks.iter().map(|t| t.rate).sum();
    let faster = tanks.iter().map(|t| Tank {
        rate: t.rate * ROOM,
        ..*t
    });
    let faster = faster.collect();
    let next_reset = tanks
        .iter()
        .map(|t| t.refill_in)
        .fold(f64::INFINITY, f64::min);
    Some(Together {
        ahead: ahead / tanks.len() as f64,
        pct_per_day: rate / tanks.len() as f64,
        provisional,
        hours_left: (rate > TINY).then_some(left / rate * 24.0),
        room: first_gap(faster).is_none(),
        next_reset: at(next_reset)?,
        gap: first_gap(tanks).and_then(|(from, until)| {
            Some(Gap {
                from: at(from)?,
                until: at(until)?,
            })
        }),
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

/// In days from now.
fn first_gap(mut tanks: Vec<Tank>) -> Option<(f64, f64)> {
    let mut now = 0.0;
    while now < HORIZON_DAYS {
        for t in &mut tanks {
            if t.refill_in <= now + TINY {
                t.left = 100.0;
                t.refill_in = f64::INFINITY;
            }
        }
        let open = |t: &Tank| t.left > TINY && t.blocked_for <= now + TINY;
        let back = |t: &Tank| {
            if t.left > TINY {
                t.blocked_for
            } else {
                t.refill_in.max(t.blocked_for)
            }
        };
        let working = tanks.iter().filter(|t| open(t)).count();
        let next_back = tanks
            .iter()
            .filter(|t| !open(t))
            .map(back)
            .fold(f64::INFINITY, f64::min);
        if working == 0 {
            // Already out is a fact, not an estimate, so it has no tolerance.
            if now == 0.0 || next_back - now >= SHORTEST_GAP_DAYS {
                return next_back.is_finite().then_some((now, next_back));
            }
            now = next_back;
            continue;
        }
        let moved: f64 = tanks.iter().filter(|t| !open(t)).map(|t| t.rate).sum();
        let extra = moved / working as f64;
        let mut next = next_back.min(HORIZON_DAYS);
        for t in &tanks {
            if t.refill_in > now {
                next = next.min(t.refill_in);
            }
            if open(t) && t.rate + extra > 0.0 {
                next = next.min(now + t.left / (t.rate + extra));
            }
        }
        let next = next.max(now + TINY);
        for t in tanks.iter_mut().filter(|t| open(t)) {
            t.left -= (t.rate + extra) * (next - now);
            if t.left < 1e-6 {
                t.left = 0.0;
            }
        }
        now = next;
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
            .map(|&(name, .., rate)| Forecast {
                provider: name.into(),
                quota: week_of(name).into(),
                account: String::new(),
                basis: Basis::Last24h,
                pct_per_day: rate,
                hits_limit_at: None,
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
    fn ahead_is_the_average_of_the_providers() {
        let (s, f) = world(&[
            ("claude", 10.0, 40.0, 96, 5.0),
            ("codex", 60.0, 50.0, 72, 5.0),
        ]);
        let t = together(&s, &f).unwrap();
        assert!((t.ahead + 10.0).abs() < 1e-9);
        assert_eq!(t.gap, None);
        assert_eq!(t.providers.len(), 2);
    }

    #[test]
    fn what_is_left_lasts_this_long_at_the_rate_of_all() {
        // 42 + 64 + 37 points left, 62 used per day.
        let (s, f) = world(&[
            ("antigravity", 58.0, 69.0, 52, 24.0),
            ("claude", 36.0, 44.0, 85, 29.0),
            ("codex", 63.0, 64.0, 61, 9.0),
        ]);
        let t = together(&s, &f).unwrap();
        assert!((t.hours_left.unwrap() - 143.0 / 62.0 * 24.0).abs() < 1e-9);
        assert_eq!(t.next_reset, hours(52));

        let (s, f) = world(&[
            ("claude", 5.0, 40.0, 96, 0.0),
            ("codex", 9.0, 50.0, 72, 0.0),
        ]);
        assert_eq!(together(&s, &f).unwrap().hours_left, None);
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
        assert!(early.gap.is_some());
        assert_eq!(early.pct_per_day, 29.5);

        f[2].recent[..11].fill(Some(0.5));
        let full = together(&s, &f).unwrap();
        assert!(!full.provisional);
        assert_eq!(full.gap, None);
        assert_eq!(full.pct_per_day, 8.0);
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
    fn one_running_out_is_no_gap_while_the_other_can_take_over() {
        assert_eq!(
            gap(&[
                ("claude", 5.0, 40.0, 96, 2.0),
                ("codex", 90.0, 50.0, 96, 10.0),
            ]),
            None
        );
    }

    #[test]
    fn work_moves_to_the_others_and_empties_them_sooner() {
        // Codex is out after 24 h. Claude then has 50% left and takes 20% + 5%
        // a day: out 48 h later, where alone it would have lasted 10 days more.
        assert_eq!(
            gap(&[
                ("claude", 45.0, 40.0, 120, 5.0),
                ("codex", 80.0, 50.0, 96, 20.0),
            ]),
            Some((72, 96))
        );
    }

    #[test]
    fn a_reset_before_the_end_prevents_the_gap() {
        assert_eq!(
            gap(&[
                ("claude", 45.0, 40.0, 120, 5.0),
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
            Some((48, 150)),
            "Claude is full again after a day, then empties in one more with both loads"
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
}
