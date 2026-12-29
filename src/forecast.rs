//! Projects when each quota reaches 100% of the subscription (not the pacer's target).

use crate::pace::elapsed_fraction;
use crate::provider::Reading;
use crate::server::StatusResult;
use crate::store::{Store, StoreError};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

/// Providers jitter `resets_at` by seconds; a larger move is a different window.
pub(crate) const SAME_WINDOW: SignedDuration = SignedDuration::from_mins(5);
const RECENT: SignedDuration = SignedDuration::from_hours(24);
/// Nearly a full day: a shorter span can be one quiet night or one busy morning.
const MIN_RECENT_SPAN: SignedDuration = SignedDuration::from_hours(20);
/// Shortest elapsed time worth averaging: 2 h of a 168 h window, scaled to the window length.
const MIN_ELAPSED_FRACTION: f64 = 2.0 / 168.0;
/// Running out this close to the reset is lasting until it: no estimate is that
/// exact. It is about 3 hours of a week.
const CLOSE_TO_RESET: i32 = 50;
/// Points ahead of even use that still count as on track, as routing sees it too.
pub const ON_TRACK: f64 = 2.0;
const DAY_SECS: f64 = 86_400.0;
/// The last day in steps of two hours.
const STEPS: usize = 12;
const STEP_SECS: f64 = DAY_SECS / STEPS as f64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Basis {
    #[serde(rename = "last_24h")]
    Last24h,
    #[serde(rename = "window_average")]
    WindowAverage,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Forecast {
    pub provider: String,
    pub quota: String,
    pub account: String,
    pub basis: Basis,
    pub pct_per_day: f64,
    /// `None` when the window resets first.
    pub hits_limit_at: Option<Timestamp>,
    pub projected_pct_at_reset: f64,
    /// Points used in each two hours of the day before the last reading, the
    /// newest last. `None` where there are no readings to tell.
    pub recent: Vec<Option<f64>>,
}

impl Forecast {
    /// Avoid acting on a burst just after reset when we lack a day of readings.
    pub fn provisional(&self, used: f64) -> bool {
        self.basis == Basis::WindowAverage
            && used < self.pct_per_day * MIN_RECENT_SPAN.as_secs_f64() / DAY_SECS
            && (self.recent.len() != STEPS || self.recent.iter().any(Option::is_none))
    }
}

/// Forecasts for the quotas in `status`, from the readings in `history` (any order).
/// A quota without enough data has no entry.
pub fn forecasts(status: &StatusResult, history: &[Reading]) -> Vec<Forecast> {
    let mut out = Vec::new();
    for p in status
        .providers
        .iter()
        .filter(|p| !crate::providers::is_local(&p.provider))
    {
        for q in &p.quotas {
            for a in &q.accounts {
                if let Some(f) = forecast_account(status.now, &p.provider, &q.quota, a, history) {
                    out.push(f);
                }
            }
        }
    }
    out
}

pub fn load(store: &Store, status: &StatusResult) -> Result<Vec<Forecast>, StoreError> {
    Ok(forecasts(status, &history(store, status)?))
}

/// Reads the history used by both quota forecasts and local output targets.
pub(crate) fn history(store: &Store, status: &StatusResult) -> Result<Vec<Reading>, StoreError> {
    let oldest = status
        .providers
        .iter()
        .filter(|p| !crate::providers::is_local(&p.provider))
        .filter_map(|p| p.reading_taken_at)
        .min()
        .unwrap_or(status.now);
    let since = oldest.checked_sub(RECENT).unwrap_or(oldest);
    store.view(|tx| tx.readings_since(since))
}

struct Point {
    read_at: Timestamp,
    used: f64,
}

fn window_points(
    provider: &str,
    quota: &str,
    a: &crate::server::AccountStatus,
    history: &[Reading],
) -> (SignedDuration, Vec<Point>) {
    let mut length = SignedDuration::ZERO;
    let mut points: Vec<Point> = Vec::new();
    for r in history.iter().filter(|r| r.provider == provider) {
        for w in &r.windows {
            if w.ok
                && w.quota == quota
                && w.account == a.account
                && w.resets_at.duration_since(a.resets_at).abs() <= SAME_WINDOW
            {
                points.push(Point {
                    read_at: w.read_at,
                    used: w.used_pct,
                });
                length = w.length;
            }
        }
    }
    points.sort_by_key(|p| p.read_at);
    points.dedup_by_key(|p| p.read_at);
    (length, points)
}

/// Matched endpoints for converting observed local output to quota usage.
/// Never extrapolate from a reset, a falling meter, or a single rounded point.
pub fn measured_usage(
    provider: &str,
    quota: &str,
    a: &crate::server::AccountStatus,
    history: &[Reading],
    since: Timestamp,
) -> Option<(Timestamp, Timestamp, f64)> {
    let (_, points) = window_points(provider, quota, a, history);
    let first = points.iter().position(|p| p.read_at >= since)?;
    let points = &points[first..];
    let (start, end) = (points.first()?, points.last()?);
    let delta = end.used - start.used;
    (end.read_at.duration_since(start.read_at) >= SignedDuration::from_hours(1)
        && end.used == a.used_pct
        && delta >= 2.0
        && points.windows(2).all(|p| p[0].used <= p[1].used))
    .then_some((start.read_at, end.read_at, delta))
}

/// When a given amount of this quota would be consumed at its own rate.
pub(crate) fn limit_at(start: Timestamp, left: f64, daily: f64) -> Option<Timestamp> {
    if left <= 0.0 {
        return Some(start);
    }
    if daily <= 0.0 {
        return None;
    }
    let duration = SignedDuration::try_from_secs_f64(left / daily * DAY_SECS).ok()?;
    start.checked_add(duration).ok()
}

fn forecast_account(
    now: Timestamp,
    provider: &str,
    quota: &str,
    a: &crate::server::AccountStatus,
    history: &[Reading],
) -> Option<Forecast> {
    let (length, points) = window_points(provider, quota, a, history);
    let last = points.last()?;
    // Measure from when the provider measured, so an old reading is not stretched.
    let (t0, used) = (last.read_at, last.used);
    if length <= SignedDuration::ZERO || a.resets_at <= now || a.resets_at <= t0 {
        return None;
    }

    let recent_from = t0.checked_sub(RECENT).unwrap_or(t0);
    let first = points.iter().find(|p| p.read_at >= recent_from)?;
    let span = t0.duration_since(first.read_at);
    let (basis, rate, small_lead) = if span >= MIN_RECENT_SPAN {
        // Clamped: a drop inside one window is rounding, never negative usage.
        let gained = (used - first.used).max(0.0);
        let rate = gained / (span.as_secs_f64() / DAY_SECS);
        (Basis::Last24h, rate, false)
    } else {
        let fraction = elapsed_fraction(a.resets_at, length, t0);
        if fraction < MIN_ELAPSED_FRACTION {
            return None;
        }
        let elapsed = fraction * length.as_secs_f64();
        // An average since the reset makes a big thing of a small lead: 3% on the first
        // day. Compared when it was measured, or a warning would fade as time passes.
        let small_lead = used - 100.0 * fraction <= ON_TRACK;
        let rate = used.max(0.0) / (elapsed / DAY_SECS);
        (Basis::WindowAverage, rate, small_lead)
    };
    if !rate.is_finite() {
        return None;
    }

    let to_reset_days = a.resets_at.duration_since(t0).as_secs_f64() / DAY_SECS;
    let projected = used + rate * to_reset_days;
    let hits_limit_at = if used >= 100.0 {
        Some(now)
    } else if small_lead {
        None
    } else {
        limit_at(t0, 100.0 - used, rate)
            .filter(|&t| a.resets_at.duration_since(t) > length / CLOSE_TO_RESET)
            .map(|t| t.max(now))
    };
    Some(Forecast {
        provider: provider.to_string(),
        quota: quota.to_string(),
        account: a.account.clone(),
        basis,
        pct_per_day: rate,
        hits_limit_at,
        projected_pct_at_reset: if projected.is_finite() {
            projected
        } else {
            used
        },
        recent: recent_use(provider, quota, &a.account, history, t0),
    })
}

/// Use between two readings is spread evenly over the time between them. Unlike the
/// rate, this goes back past a reset: what was used before it was used that day too.
fn recent_use(
    provider: &str,
    quota: &str,
    account: &str,
    history: &[Reading],
    end: Timestamp,
) -> Vec<Option<f64>> {
    let mut windows: Vec<_> = history
        .iter()
        .filter(|r| r.provider == provider)
        .flat_map(|r| &r.windows)
        .filter(|w| w.ok && w.quota == quota && w.account == account && w.read_at <= end)
        .collect();
    windows.sort_by_key(|w| w.read_at);
    windows.dedup_by_key(|w| w.read_at);
    let before_end = |t: Timestamp| end.duration_since(t).as_secs_f64();
    let mut steps = vec![None; STEPS];
    for pair in windows.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let same = b.resets_at.duration_since(a.resets_at).abs() <= SAME_WINDOW;
        let gained = if !same && b.used_pct < a.used_pct {
            b.used_pct
        } else if same {
            (b.used_pct - a.used_pct).max(0.0)
        } else {
            0.0
        };
        let (from, to) = (before_end(a.read_at), before_end(b.read_at));
        for (i, step) in steps.iter_mut().rev().enumerate() {
            let newest = i as f64 * STEP_SECS;
            let overlap = from.min(newest + STEP_SECS) - to.max(newest);
            if overlap > 0.0 {
                *step.get_or_insert(0.0) += gained * overlap / (from - to);
            }
        }
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ReadingStatus, Window};
    use crate::server::{AccountStatus, ProviderStatus, QuotaStatus};

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    const NOW: &str = "2026-12-18T12:00:00Z";
    const RESET: &str = "2026-12-21T12:00:00Z"; // 72 h away, 96 h into a 168 h window

    fn win(account: &str, used: f64, read_at: &str, resets: &str) -> Window {
        Window {
            quota: "weekly".into(),
            account: account.into(),
            used_pct: used,
            resets_at: ts(resets),
            length: SignedDuration::from_hours(168),
            read_at: ts(read_at),
            ok: true,
            active: true,
        }
    }

    fn reading(at: &str, windows: Vec<Window>) -> Reading {
        Reading {
            provider: "claude".into(),
            taken_at: ts(at),
            status: ReadingStatus::Ok,
            err: String::new(),
            windows,
            credits: Vec::new(),
            available_credits: 0,
            newer_err: String::new(),
            login: String::new(),
            plan: String::new(),
        }
    }

    fn status(now: &str, accounts: &[(&str, f64, &str)]) -> StatusResult {
        StatusResult {
            now: ts(now),
            prioritized: None,
            priority_state: None,
            reset_advice: Vec::new(),
            providers: vec![ProviderStatus {
                monitor_only: false,
                provider: "claude".into(),
                state: "fresh".into(),
                reason: String::new(),
                usage_limited: false,
                reading_taken_at: Some(ts(now)),
                credits: Vec::new(),
                available_credits: 0,
                quotas: vec![QuotaStatus {
                    monthly: false,
                    quota: "weekly".into(),
                    target_pct: 100.0,
                    ahead: None,
                    speed: None,
                    pending_pct: 0.0,
                    depleted: false,
                    free_at: None,
                    stopped_until: None,
                    accounts: accounts
                        .iter()
                        .map(|&(account, used, resets)| AccountStatus {
                            account: account.into(),
                            used_pct: used,
                            line_pct: 0.0,
                            ahead: 0.0,
                            resets_at: ts(resets),
                            stale: false,
                            inactive: false,
                        })
                        .collect(),
                }],
            }],
        }
    }

    fn series(points: &[(&str, f64)]) -> Vec<Reading> {
        points
            .iter()
            .map(|&(at, used)| reading(at, vec![win("", used, at, RESET)]))
            .collect()
    }

    fn one(st: &StatusResult, h: &[Reading]) -> Forecast {
        let f = forecasts(st, h);
        assert_eq!(f.len(), 1, "{f:?}");
        f.into_iter().next().unwrap()
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} != {b}");
    }

    #[test]
    fn output_conversion_requires_a_measured_change_in_one_window() {
        let start = "2026-12-18T10:00:00Z";
        let st = status(NOW, &[("", 40.0, RESET)]);
        let a = &st.providers[0].quotas[0].accounts[0];
        let measure =
            |history: &[Reading]| measured_usage("claude", "weekly", a, history, ts(start));
        let mut h = series(&[(start, 36.0), (NOW, 40.0)]);
        assert_eq!(measure(&h), Some((ts(start), ts(NOW), 4.0)));
        h[0].windows[0].resets_at = ts(NOW);
        assert!(measure(&h).is_none());
        assert!(measure(&series(&[(start, 39.0), (NOW, 40.0)])).is_none());
        assert!(measure(&series(&[("2026-12-18T11:40:00Z", 35.0), (NOW, 40.0)])).is_none());
        assert!(
            measure(&series(&[
                (start, 36.0),
                ("2026-12-18T11:00:00Z", 32.0),
                (NOW, 40.0)
            ]))
            .is_none()
        );
    }

    #[test]
    fn steady_use_over_the_last_day() {
        // 24 h apart, +12 points; 40 used, 72 h to reset.
        let h = series(&[
            ("2026-12-17T12:00:00Z", 28.0),
            ("2026-12-18T06:00:00Z", 37.0),
            ("2026-12-18T12:00:00Z", 40.0),
        ]);
        let f = one(&status(NOW, &[("", 40.0, RESET)]), &h);
        assert_eq!(f.basis, Basis::Last24h);
        close(f.pct_per_day, 12.0);
        close(f.projected_pct_at_reset, 76.0);
        assert_eq!(f.hits_limit_at, None);
    }

    #[test]
    fn hits_the_limit_before_the_reset() {
        let h = series(&[
            ("2026-12-17T12:00:00Z", 20.0),
            ("2026-12-18T12:00:00Z", 60.0),
        ]);
        // 40 points a day from 60%: 100% after exactly one day.
        let f = one(&status(NOW, &[("", 60.0, RESET)]), &h);
        close(f.pct_per_day, 40.0);
        assert_eq!(f.hits_limit_at, Some(ts("2026-12-19T12:00:00Z")));
        close(f.projected_pct_at_reset, 180.0);
    }

    #[test]
    fn idle_quota_never_hits() {
        let h = series(&[("2026-12-17T12:00:00Z", 0.0), ("2026-12-18T12:00:00Z", 0.0)]);
        let f = one(&status(NOW, &[("", 0.0, RESET)]), &h);
        assert_eq!(f.pct_per_day, 0.0);
        assert_eq!(f.hits_limit_at, None);
        assert_eq!(f.projected_pct_at_reset, 0.0);
    }

    #[test]
    fn a_reset_between_readings_is_not_negative_usage() {
        let old = "2026-12-20T09:00:00Z";
        let mut h = vec![
            reading(
                "2026-12-17T12:10:00Z",
                vec![win("", 95.0, "2026-12-17T12:10:00Z", old)],
            ),
            reading(
                "2026-12-17T14:00:00Z",
                vec![win("", 96.0, "2026-12-17T14:00:00Z", old)],
            ),
        ];
        // Window reset early: new resets_at, usage back to 5%.
        h.extend(series(&[
            ("2026-12-17T15:00:00Z", 5.0),
            ("2026-12-18T12:00:00Z", 6.0),
        ]));
        let f = one(&status(NOW, &[("", 6.0, RESET)]), &h);
        // Only the 21 h of the new window count: +1 point.
        assert_eq!(f.basis, Basis::Last24h);
        close(f.pct_per_day, 1.0 / (21.0 / 24.0));
        assert!(f.pct_per_day >= 0.0);
    }

    #[test]
    fn reset_with_too_few_new_readings_falls_back_to_the_average() {
        let mut h = vec![reading(
            "2026-12-17T20:00:00Z",
            vec![win(
                "",
                95.0,
                "2026-12-17T20:00:00Z",
                "2026-12-20T09:00:00Z",
            )],
        )];
        h.extend(series(&[("2026-12-18T12:00:00Z", 6.0)]));
        let f = one(&status(NOW, &[("", 6.0, RESET)]), &h);
        assert_eq!(f.basis, Basis::WindowAverage);
        close(f.pct_per_day, 6.0 / 4.0); // 96 h elapsed
    }

    #[test]
    fn jittered_resets_at_is_one_window() {
        let h = vec![
            reading(
                "2026-12-17T12:00:00Z",
                vec![win(
                    "",
                    24.0,
                    "2026-12-17T12:00:00Z",
                    "2026-12-21T12:00:01Z",
                )],
            ),
            reading(
                "2026-12-18T12:00:00Z",
                vec![win(
                    "",
                    36.0,
                    "2026-12-18T12:00:00Z",
                    "2026-12-21T11:59:59Z",
                )],
            ),
        ];
        let f = one(&status(NOW, &[("", 36.0, RESET)]), &h);
        assert_eq!(f.basis, Basis::Last24h);
        close(f.pct_per_day, 12.0);
    }

    #[test]
    fn a_quiet_night_does_not_hide_the_weekly_rate() {
        let h = series(&[
            ("2026-12-17T19:00:00Z", 40.0),
            ("2026-12-18T12:00:00Z", 40.0),
        ]);
        let f = one(&status(NOW, &[("", 40.0, RESET)]), &h);
        assert_eq!(f.basis, Basis::WindowAverage);
        close(f.pct_per_day, 10.0);
    }

    #[test]
    fn few_readings_use_the_window_average() {
        let h = series(&[
            ("2026-12-18T10:00:00Z", 38.0),
            ("2026-12-18T12:00:00Z", 40.0),
        ]);
        let f = one(&status(NOW, &[("", 40.0, RESET)]), &h);
        assert_eq!(f.basis, Basis::WindowAverage);
        close(f.pct_per_day, 10.0); // 40 over 4 days
        close(f.projected_pct_at_reset, 70.0);
    }

    #[test]
    fn too_early_in_the_window_gives_nothing() {
        // 1 h into a weekly window.
        let resets = "2026-12-25T11:00:00Z";
        let h = vec![reading(
            "2026-12-18T12:00:00Z",
            vec![win("", 3.0, "2026-12-18T12:00:00Z", resets)],
        )];
        assert!(forecasts(&status(NOW, &[("", 3.0, resets)]), &h).is_empty());
    }

    #[test]
    fn a_small_lead_on_the_first_day_predicts_no_limit() {
        // 4 h into the week, 2.4% is even use.
        let resets = "2026-12-25T08:00:00Z";
        let forecast = |used: f64| {
            let st = status(NOW, &[("", used, resets)]);
            one(&st, &[reading(NOW, vec![win("", used, NOW, resets)])])
        };
        let small = forecast(3.2);
        assert_eq!(small.basis, Basis::WindowAverage);
        assert_eq!(small.hits_limit_at, None);
        assert!(
            small.projected_pct_at_reset > 100.0,
            "the rate is still told"
        );
        assert!(forecast(9.0).hits_limit_at.is_some(), "a burst still warns");
        assert_eq!(forecast(100.0).hits_limit_at, Some(ts(NOW)));

        // The same reading an hour later, when even use has caught up with it.
        let mut w = win("", 40.0, "2026-12-18T11:00:00Z", "2026-12-18T15:00:00Z");
        w.length = SignedDuration::from_hours(5);
        let st = status(NOW, &[("", 40.0, "2026-12-18T15:00:00Z")]);
        let old = one(&st, &[reading("2026-12-18T11:00:00Z", vec![w])]);
        assert_eq!(old.basis, Basis::WindowAverage);
        assert!(old.hits_limit_at.is_some(), "time alone ends no warning");
    }

    #[test]
    fn short_windows_scale_the_minimum() {
        let resets = "2026-12-18T15:00:00Z";
        let mut w = win("", 10.0, "2026-12-18T12:00:00Z", resets);
        w.length = SignedDuration::from_hours(5); // 2 h in; minimum is 5 h / 84
        let st = status(NOW, &[("", 10.0, resets)]);
        let f = one(&st, &[reading("2026-12-18T12:00:00Z", vec![w.clone()])]);
        close(f.pct_per_day, 10.0 / (2.0 / 24.0));
        assert_eq!(f.hits_limit_at, None); // 18 h to 100% at this rate, window ends in 3 h
        // 2 minutes in is too short.
        let mut early = w;
        early.resets_at = ts("2026-12-18T16:58:00Z");
        let st = status(NOW, &[("", 10.0, "2026-12-18T16:58:00Z")]);
        assert!(forecasts(&st, &[reading("2026-12-18T12:00:00Z", vec![early])]).is_empty());
    }

    #[test]
    fn exhausted_quota_hits_now() {
        let h = series(&[
            ("2026-12-18T00:00:00Z", 100.0),
            ("2026-12-18T12:00:00Z", 100.0),
        ]);
        let f = one(&status(NOW, &[("", 100.0, RESET)]), &h);
        assert_eq!(f.hits_limit_at, Some(ts(NOW)));
        assert!(f.pct_per_day.is_finite());
    }

    #[test]
    fn stale_reading_is_projected_from_when_it_was_taken() {
        // Read 10 h ago at 50% with 12 points a day: hit is 4.17 days after, past the reset.
        let h = series(&[
            ("2026-12-17T02:00:00Z", 38.0),
            ("2026-12-18T02:00:00Z", 50.0),
        ]);
        let f = one(&status(NOW, &[("", 50.0, RESET)]), &h);
        close(f.pct_per_day, 12.0);
        // 82 h from the reading to the reset: 50 + 12 * 82/24.
        close(f.projected_pct_at_reset, 50.0 + 12.0 * 82.0 / 24.0);
        // Hit time is never before now.
        let h = series(&[
            ("2026-12-16T14:00:00Z", 10.0),
            ("2026-12-17T14:00:00Z", 90.0),
        ]);
        let f = one(&status(NOW, &[("", 90.0, RESET)]), &h);
        assert_eq!(f.hits_limit_at, Some(ts(NOW)));
    }

    #[test]
    fn several_accounts_are_separate() {
        let mk = |acct: &str, a: f64, b: f64| {
            reading(
                "2026-12-18T12:00:00Z",
                vec![win(acct, b, "2026-12-18T12:00:00Z", RESET)],
            )
            .tap(|r| {
                r.windows.push(win(acct, a, "2026-12-17T12:00:00Z", RESET));
            })
        };
        let mut h = vec![mk("work", 10.0, 34.0)];
        h.push(mk("home", 0.0, 0.0));
        let f = forecasts(
            &status(NOW, &[("work", 34.0, RESET), ("home", 0.0, RESET)]),
            &h,
        );
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].account, "work");
        close(f[0].pct_per_day, 24.0);
        assert_eq!(f[1].account, "home");
        assert_eq!(f[1].pct_per_day, 0.0);
    }

    #[test]
    fn unknown_window_gives_nothing() {
        let h = series(&[("2026-12-18T12:00:00Z", 40.0)]);
        let st = status(NOW, &[("other", 40.0, RESET)]);
        assert!(forecasts(&st, &h).is_empty());
        assert!(forecasts(&status(NOW, &[("", 40.0, RESET)]), &[]).is_empty());
    }

    #[test]
    fn serializes_to_the_popup_shape() {
        let f = Forecast {
            provider: "codex".into(),
            quota: "weekly".into(),
            account: String::new(),
            basis: Basis::Last24h,
            pct_per_day: 1.5,
            hits_limit_at: None,
            projected_pct_at_reset: 10.0,
            recent: vec![None, Some(0.5)],
        };
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(v["basis"], "last_24h");
        assert!(v["hits_limit_at"].is_null());
        assert_eq!(v["recent"], serde_json::json!([null, 0.5]));
    }

    #[test]
    fn the_last_day_in_steps_of_two_hours() {
        let h = series(&[
            ("2026-12-18T04:00:00Z", 30.0),
            ("2026-12-18T08:00:00Z", 34.0), // over two steps
            ("2026-12-18T10:00:00Z", 34.0), // none is not the same as unknown
            ("2026-12-18T11:00:00Z", 37.0),
            ("2026-12-18T12:00:00Z", 40.0),
        ]);
        let f = one(&status(NOW, &[("", 40.0, RESET)]), &h);
        let mut want = vec![None; 8];
        want.extend([Some(2.0), Some(2.0), Some(0.0), Some(6.0)]);
        assert_eq!(f.recent, want);
    }

    #[test]
    fn use_before_a_reset_counts_in_the_last_day() {
        let old = "2026-12-18T07:00:00Z";
        let h = vec![
            reading(NOW, vec![win("", 90.0, "2026-12-18T04:00:00Z", old)]),
            reading(NOW, vec![win("", 95.0, "2026-12-18T06:00:00Z", old)]),
            reading(NOW, vec![win("", 3.0, "2026-12-18T08:00:00Z", RESET)]),
            reading(NOW, vec![win("", 4.0, "2026-12-18T12:00:00Z", RESET)]),
        ];
        let f = one(&status(NOW, &[("", 4.0, RESET)]), &h);
        assert_eq!(f.recent[8..], [Some(5.0), Some(3.0), Some(0.5), Some(0.5)]);
    }

    #[test]
    fn loads_history_from_the_store() {
        let store = Store::open_memory().unwrap();
        for r in series(&[
            ("2026-12-17T12:00:00Z", 20.0),
            ("2026-12-18T12:00:00Z", 60.0),
        ]) {
            store.save_reading(&r).unwrap();
        }
        let f = load(&store, &status(NOW, &[("", 60.0, RESET)])).unwrap();
        assert_eq!(f.len(), 1);
        close(f[0].pct_per_day, 40.0);
    }

    trait Tap: Sized {
        fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
            f(&mut self);
            self
        }
    }
    impl Tap for Reading {}
}
