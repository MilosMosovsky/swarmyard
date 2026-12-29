//! What the menu bar item shows, as a pure function of the last status reading.
//!
//! Kept free of Tauri types so it is unit-testable without a GUI runtime. The
//! popup owns every other detail of the status.
//!
//! `judge` estimates whether a quota will last. `pace_color` shows how far
//! usage is from even pace, independently of a forecast based on a short burst.

// The drawing is for macOS; elsewhere only the words are used.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use swarmyard::config::AppTheme;
use swarmyard::forecast::{Basis, Forecast, ON_TRACK};
use swarmyard::provider::antigravity::QUOTA_GEMINI;
use swarmyard::provider::claude::QUOTA_FIVE_HOUR;
use swarmyard::provider::{QUOTA_WEEKLY, product_name};
use swarmyard::server::{AccountStatus, ProviderStatus, QuotaStatus, StatusResult};

/// The quotas that count against every model of a provider, the headline one
/// first. A quota reserved for a single model is not among them.
const PROVIDER_WIDE: [&str; 3] = [QUOTA_GEMINI, QUOTA_WEEKLY, QUOTA_FIVE_HOUR];

/// A run-out this close, and before the reset, is the worst kind of warning.
const SOON: SignedDuration = SignedDuration::from_hours(24);

/// The providers with a place in the menu bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brand {
    Claude,
    Codex,
    Antigravity,
    Grok,
}

impl Brand {
    pub const ALL: [Brand; 4] = [Brand::Claude, Brand::Codex, Brand::Antigravity, Brand::Grok];

    fn key(self) -> &'static str {
        match self {
            Brand::Claude => "claude",
            Brand::Codex => "codex",
            Brand::Antigravity => "antigravity",
            Brand::Grok => swarmyard::provider::GROK,
        }
    }

    fn of(provider: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|brand| brand.key() == provider)
    }

    pub fn name(self) -> &'static str {
        product_name(self.key())
    }
}

/// Forecast severity for ordering and identifying individual limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Heat {
    /// Expected to last.
    Fine,
    /// Likely to run out before the reset, or too fast without a forecast.
    Warm,
    /// At the limit, or likely to run out within a day.
    Hot,
    /// Missing or stale reading.
    Dim,
}

/// Why a provider has the heat it has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outlook {
    /// No reading, or no pace yet.
    Unknown,
    /// The last reading failed; the numbers are old.
    Stale,
    /// A quota that applies to all models is full until `until`.
    AtLimit {
        until: Timestamp,
    },
    /// The forecast says a quota runs out at `at`, before it resets.
    RunsOut {
        at: Timestamp,
        within_a_day: bool,
    },
    /// Ahead of even use, with no forecast to say whether it lasts.
    AheadOfPace,
    Fine,
}

impl Outlook {
    pub fn heat(self) -> Heat {
        match self {
            Outlook::Unknown | Outlook::Stale => Heat::Dim,
            Outlook::AtLimit { .. } => Heat::Hot,
            Outlook::RunsOut {
                within_a_day: true, ..
            } => Heat::Hot,
            Outlook::RunsOut { .. } | Outlook::AheadOfPace => Heat::Warm,
            Outlook::Fine => Heat::Fine,
        }
    }

    /// How bad: the worst of several causes is the one shown.
    fn severity(self) -> u8 {
        match self {
            Outlook::AtLimit { .. } => 3,
            Outlook::RunsOut {
                within_a_day: true, ..
            } => 2,
            Outlook::RunsOut { .. } => 1,
            _ => 0,
        }
    }

    /// The moment the cause is about; the earlier one is worse.
    fn when(self) -> Option<Timestamp> {
        match self {
            Outlook::AtLimit { until, .. } => Some(until),
            Outlook::RunsOut { at, .. } => Some(at),
            _ => None,
        }
    }
}

/// What one provider's icon is drawn from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Assessment {
    pub outlook: Outlook,
    /// The share used of the quota the outlook is about, for the level mark.
    pub used_pct: Option<f64>,
    /// Whether that quota is the provider's headline one.
    pub headline: bool,
    /// The quota, for the words of the tooltip.
    pub quota: &'static str,
}

/// How likely a provider is to run out, from its status and the forecasts.
///
/// In order: no reading or an old one is dimmed, whatever else is true. Then the
/// worst warning among the provider-wide quotas decides: at its limit, or
/// forecast to run out within 24 hours and before the reset (hot), or forecast to
/// run out later but before the reset (warm). With none, the headline quota
/// decides. Only accounts that are not inactive count.
pub fn assess(p: &ProviderStatus, forecasts: &[Forecast], now: Timestamp) -> Assessment {
    let quotas: Vec<&QuotaStatus> = PROVIDER_WIDE
        .iter()
        .filter_map(|name| p.quotas.iter().find(|q| q.quota == *name))
        .collect();
    let headline = quotas.first().copied();
    let used = |q: Option<&QuotaStatus>| {
        q.and_then(primary_account)
            .map(|a| a.used_pct)
            .filter(|pct| pct.is_finite())
    };
    let headline_name = headline
        .and_then(|q| PROVIDER_WIDE.iter().find(|n| **n == q.quota).copied())
        .unwrap_or("");
    let plain = |outlook| Assessment {
        outlook,
        used_pct: used(headline),
        headline: true,
        quota: headline_name,
    };

    match p.state.as_str() {
        "unknown" => return plain(Outlook::Unknown),
        "stale" => return plain(Outlook::Stale),
        _ => {}
    }

    let worst = (quotas.iter())
        .flat_map(|q| {
            counted_accounts(q)
                .into_iter()
                .map(|a| (judge(&p.provider, q, a, forecasts, now), *q))
        })
        .filter(|(outlook, _)| outlook.severity() > 0)
        .max_by(|(a, _), (b, _)| {
            a.severity()
                .cmp(&b.severity())
                .then_with(|| b.when().cmp(&a.when()))
        });
    if let Some((outlook, q)) = worst {
        return Assessment {
            outlook,
            used_pct: used(Some(q)),
            headline: headline.is_some_and(|h| h.quota == q.quota),
            quota: (PROVIDER_WIDE.iter().find(|n| **n == q.quota)).map_or("", |n| *n),
        };
    }

    plain(
        headline
            .and_then(|q| Some(judge(&p.provider, q, primary_account(q)?, forecasts, now)))
            .unwrap_or(Outlook::Unknown),
    )
}

/// When the quota an assessment is about is full again.
pub fn resets_at(p: &ProviderStatus, quota: &str) -> Option<Timestamp> {
    let q = p.quotas.iter().find(|q| q.quota == quota)?;
    Some(primary_account(q)?.resets_at)
}

/// The user's choice goes first, then providers that last, those likely to run
/// out, those at their limit, and those with nothing to go by. Equal ones keep
/// the order in which they get work.
pub fn best_first(status: &mut StatusResult, forecasts: &[Forecast]) {
    let now = status.now;
    status.providers.sort_by_cached_key(|p| {
        if status.prioritized.as_deref() == Some(&p.provider) {
            return 0;
        }
        if p.monitor_only {
            return 5;
        }
        // The list names these below all others.
        if p.state == "unknown" && p.reason == "no reading yet" {
            return 6;
        }
        match assess(p, forecasts, now).outlook.heat() {
            Heat::Fine => 1,
            Heat::Warm => 2,
            Heat::Hot => 3,
            Heat::Dim => 4,
        }
    });
}

fn forecast_of<'f>(
    provider: &str,
    q: &QuotaStatus,
    a: &AccountStatus,
    forecasts: &'f [Forecast],
) -> Option<&'f Forecast> {
    (forecasts.iter())
        .find(|f| f.provider == provider && f.quota == q.quota && f.account == a.account)
}

/// Whether one account's quota lasts until its reset. The only place that
/// decides. The forecast counts, as it knows how fast the last day was; being
/// ahead of even use is a warning only while there is none.
fn judge(
    provider: &str,
    q: &QuotaStatus,
    a: &AccountStatus,
    forecasts: &[Forecast],
    now: Timestamp,
) -> Outlook {
    if let Some(until) = q.stopped_until.filter(|t| *t > now) {
        return Outlook::AtLimit { until };
    }
    if a.resets_at <= now || !a.used_pct.is_finite() {
        return Outlook::Unknown;
    }
    if a.used_pct >= 100.0 {
        return Outlook::AtLimit { until: a.resets_at };
    }
    match forecast_of(provider, q, a, forecasts) {
        Some(f) => match f.hits_limit_at.filter(|at| *at < a.resets_at) {
            Some(at) => Outlook::RunsOut {
                at,
                within_a_day: at <= now.checked_add(SOON).unwrap_or(Timestamp::MAX),
            },
            None => Outlook::Fine,
        },
        None if q.ahead.is_none() => Outlook::Unknown,
        None if a.used_pct - a.line_pct > ON_TRACK => Outlook::AheadOfPace,
        None if a.line_pct.is_finite() => Outlook::Fine,
        None => Outlook::Unknown,
    }
}

/// Used evenly, less than that, or a little more.
fn on_pace(a: &AccountStatus) -> bool {
    a.used_pct - a.line_pct <= ON_TRACK
}

/// The short words beside a quota. They never contradict the verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trend {
    /// Less used than evenly, and it lasts.
    ToSpare,
    OnTrack,
    /// More used than evenly, and it does not last.
    TooFast,
    /// Not more used than evenly, but too much in the last day to last.
    Faster,
    /// More used than evenly, but little enough in the last day to last.
    Slower,
    Unknown,
}

/// The same sRGB values go to AppKit and the popup. Keep the two appearances
/// separate because a dark menu bar can sit above a light window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PaceColor {
    pub light: [u8; 3],
    pub dark: [u8; 3],
}

impl PaceColor {
    pub const LILAC: Self = Self {
        light: [135, 82, 205],
        dark: [189, 154, 250],
    };
    pub const BLUE: Self = Self {
        light: [57, 91, 212],
        dark: [144, 184, 255],
    };
    pub const TEAL: Self = Self {
        light: [0, 132, 119],
        dark: [100, 210, 191],
    };
    pub const YELLOW: Self = Self {
        light: [186, 139, 12],
        dark: [241, 215, 118],
    };
    pub const ORANGE: Self = Self {
        light: [212, 94, 21],
        dark: [255, 153, 89],
    };
    pub const RED: Self = Self {
        light: [211, 59, 65],
        dark: [255, 120, 125],
    };

    fn mix(self, other: Self, weight: f64) -> Self {
        let blend = |a: [u8; 3], b: [u8; 3]| {
            std::array::from_fn(|i| {
                (a[i] as f64 * (1.0 - weight) + b[i] as f64 * weight).round() as u8
            })
        };
        Self {
            light: blend(self.light, other.light),
            dark: blend(self.dark, other.dark),
        }
    }
}

fn pace_color(
    theme: AppTheme,
    p: &ProviderStatus,
    q: &QuotaStatus,
    a: &AccountStatus,
    now: Timestamp,
) -> Option<PaceColor> {
    if p.state != "fresh" || a.stale || !a.used_pct.is_finite() {
        return None;
    }
    if q.stopped_until.is_some_and(|until| until > now) {
        return Some(PaceColor::RED);
    }
    if a.resets_at <= now {
        return None;
    }
    if a.used_pct >= 100.0 {
        return Some(PaceColor::RED);
    }
    // Percentage points from the even-use line, not time to a predicted limit.
    let cool = match theme {
        AppTheme::Plum => PaceColor::LILAC,
        AppTheme::Blue => PaceColor::BLUE,
    };
    let off = a.used_pct - a.line_pct;
    Some(if !off.is_finite() || off <= -25.0 {
        cool
    } else if off < -10.0 {
        cool.mix(PaceColor::TEAL, (off + 25.0) / 15.0)
    } else if on_pace(a) {
        PaceColor::TEAL
    } else {
        // No blend from teal: a warning must not start out green.
        PaceColor::YELLOW.mix(PaceColor::ORANGE, ((off - ON_TRACK) / 22.0).min(1.0))
    })
}

/// What the popup shows about one account's quota.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Verdict {
    pub provider: String,
    pub quota: String,
    pub account: String,
    pub heat: Heat,
    pub color: Option<PaceColor>,
    pub trend: Trend,
    /// Points above (+) or below (-) even use, as measured.
    pub off: Option<f64>,
}

/// A verdict for every quota of every account, also those of a single model.
pub fn verdicts(status: &StatusResult, forecasts: &[Forecast], theme: AppTheme) -> Vec<Verdict> {
    let mut out = Vec::new();
    for p in &status.providers {
        for q in &p.quotas {
            for a in &q.accounts {
                let outlook = judge(&p.provider, q, a, forecasts, status.now);
                let off = Some(a.used_pct - a.line_pct).filter(|off| off.is_finite());
                let basis = forecast_of(&p.provider, q, a, forecasts).map(|f| f.basis);
                let old = a.stale || p.state != "fresh";
                out.push(Verdict {
                    provider: p.provider.clone(),
                    quota: q.quota.clone(),
                    account: a.account.clone(),
                    heat: if old { Heat::Dim } else { outlook.heat() },
                    color: pace_color(theme, p, q, a, status.now),
                    trend: trend(outlook, off, basis),
                    off,
                });
            }
        }
    }
    out
}

fn trend(outlook: Outlook, off: Option<f64>, basis: Option<Basis>) -> Trend {
    let Some(off) = off else {
        return Trend::Unknown;
    };
    match outlook {
        Outlook::Unknown | Outlook::Stale => Trend::Unknown,
        Outlook::AtLimit { .. } | Outlook::AheadOfPace => Trend::TooFast,
        Outlook::RunsOut { .. } if off >= 0.5 => Trend::TooFast,
        Outlook::RunsOut { .. } => Trend::Faster,
        Outlook::Fine if off <= -0.5 => Trend::ToSpare,
        Outlook::Fine if off > ON_TRACK && basis == Some(Basis::Last24h) => Trend::Slower,
        Outlook::Fine => Trend::OnTrack,
    }
}

/// The accounts whose limits matter: the inactive ones are not being used.
fn counted_accounts(q: &QuotaStatus) -> Vec<&AccountStatus> {
    let active: Vec<&AccountStatus> = q.accounts.iter().filter(|a| !a.inactive).collect();
    if active.is_empty() {
        q.accounts.iter().collect()
    } else {
        active
    }
}

/// The account the popup leads with: active before inactive, fresh before
/// stale, then the one furthest under pace.
fn primary_account(q: &QuotaStatus) -> Option<&AccountStatus> {
    let active: Vec<&AccountStatus> = q.accounts.iter().filter(|a| !a.inactive).collect();
    if !active.is_empty() {
        let has_fresh = active.iter().any(|a| !a.stale);
        return active
            .into_iter()
            .filter(|a| !has_fresh || !a.stale)
            .min_by(|a, b| a.ahead.total_cmp(&b.ahead));
    }
    q.accounts.first()
}

/// How an icon in the menu bar is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tone {
    /// No reading, or an old one: faded.
    Unknown,
    /// Nothing to act on: like every other icon there, white on a dark menu bar.
    Calm,
    /// Ahead of pace or at the limit: the colour of its bar in the popup.
    Alert(PaceColor),
}

/// One icon in the menu bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mark {
    pub brand: Brand,
    pub tone: Tone,
    /// For the level mark under the icon; `None` draws an empty one.
    pub used_pct: Option<f64>,
}

/// The verdict that orders the list and writes the tooltip decides here too. `ahead`
/// is the colour of the main bar while it is ahead of pace.
fn tone(outlook: Outlook, ahead: impl Fn() -> Option<PaceColor>) -> Tone {
    match outlook {
        Outlook::Unknown | Outlook::Stale => Tone::Unknown,
        Outlook::Fine => Tone::Calm,
        Outlook::AtLimit { .. } => Tone::Alert(PaceColor::RED),
        Outlook::RunsOut {
            within_a_day: true, ..
        } => Tone::Alert(ahead().unwrap_or(PaceColor::ORANGE)),
        Outlook::RunsOut { .. } | Outlook::AheadOfPace => {
            Tone::Alert(ahead().unwrap_or(PaceColor::YELLOW))
        }
    }
}

/// Everything the menu bar item shows and says.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// One per provider that is switched on. None: show the Swarmyard mark.
    pub marks: Vec<Mark>,
    /// The tooltip, and what a screen reader says.
    pub words: String,
}

/// The menu bar item for the last reading. `zone` is where the times in the
/// words are told.
pub fn view(
    reading: &Result<StatusResult, String>,
    forecasts: &[Forecast],
    zone: &TimeZone,
    theme: AppTheme,
) -> View {
    let res = match reading {
        Ok(res) => res,
        Err(err) => {
            let why = err.lines().next().unwrap_or_default().trim();
            return View {
                marks: Vec::new(),
                words: format!("Swarmyard: usage could not be read. {why}")
                    .trim_end()
                    .to_string(),
            };
        }
    };

    let mut marks = Vec::new();
    let mut sentences = Vec::new();
    // The popup lists them in this order too.
    let mut sorted = res.clone();
    best_first(&mut sorted, forecasts);
    for p in &sorted.providers {
        let Some(brand) = Brand::of(&p.provider) else {
            continue;
        };
        if p.state == "unavailable" {
            continue;
        }
        let a = assess(p, forecasts, res.now);
        // The fill follows the main bar, the colour the worst of all quotas.
        let primary = PROVIDER_WIDE
            .iter()
            .find_map(|name| p.quotas.iter().find(|q| q.quota == *name))
            .and_then(|q| primary_account(q).map(|account| (q, account)));
        marks.push(Mark {
            brand,
            tone: tone(a.outlook, || {
                let (q, account) = primary.filter(|(_, account)| !on_pace(account))?;
                pace_color(theme, p, q, account, res.now)
            }),
            used_pct: primary
                .map(|(_, account)| account.used_pct)
                .filter(|v| v.is_finite()),
        });
        sentences.push(sentence(brand, &a, res.now, zone));
    }
    if marks.is_empty() {
        let local = res
            .providers
            .iter()
            .find(|p| swarmyard::providers::is_local(&p.provider));
        let words = match local {
            Some(p) if p.state == "unavailable" => {
                format!("{} is unavailable.", product_name(&p.provider))
            }
            Some(p) if p.state == "unknown" => {
                format!(
                    "{} is checked before work starts.",
                    product_name(&p.provider)
                )
            }
            Some(p) => format!(
                "{} runs on this computer without a quota.",
                product_name(&p.provider)
            ),
            None => "Swarmyard: no provider is switched on".to_string(),
        };
        return View { marks, words };
    }
    View {
        marks,
        words: sentences.join(" "),
    }
}

/// `Codex: 54% used, likely to run out Mon 10:58.`
fn sentence(brand: Brand, a: &Assessment, now: Timestamp, zone: &TimeZone) -> String {
    let window = match (a.headline, a.quota) {
        (true, _) | (_, "") => String::new(),
        (false, QUOTA_FIVE_HOUR) => "5-hour window ".to_string(),
        (false, other) => format!("{other} quota "),
    };
    let used = match a.used_pct {
        Some(pct) => format!("{window}{}% used", pct.round()),
        None => String::new(),
    };
    let verdict = match a.outlook {
        Outlook::Unknown => "usage unknown".to_string(),
        Outlook::Stale => "reading out of date".to_string(),
        Outlook::AtLimit { until, .. } => {
            format!("at its limit until {}", day_time(until, now, zone))
        }
        Outlook::RunsOut { at, .. } => format!("likely to run out {}", day_time(at, now, zone)),
        Outlook::AheadOfPace => "a bit too fast".to_string(),
        Outlook::Fine => "fine".to_string(),
    };
    // Without a number, "usage unknown" says it all.
    match (used.is_empty(), a.outlook) {
        (true, _) => format!("{}: {verdict}.", brand.name()),
        (false, Outlook::Unknown) => format!("{}: {used}.", brand.name()),
        (false, _) => format!("{}: {used}, {verdict}.", brand.name()),
    }
}

/// `today 10:58`, `Mon 10:58` within six days, `Dec 24 10:58` later; the same
/// reading of the calendar as the popup.
fn day_time(at: Timestamp, now: Timestamp, zone: &TimeZone) -> String {
    let local = at.to_zoned(zone.clone());
    let format = if local.date() == now.to_zoned(zone.clone()).date() {
        return format!("today {}", local.strftime("%H:%M"));
    } else if at.duration_since(now) < SignedDuration::from_hours(6 * 24) {
        "%a %H:%M"
    } else {
        "%b %-d %H:%M"
    };
    local.strftime(format).to_string()
}

#[cfg(test)]
pub(crate) mod fixtures {
    //! Statuses to test with, shared by the tests of the menu bar drawing.

    use super::*;

    pub fn ts(s: &str) -> Timestamp {
        s.parse().expect("valid timestamp")
    }

    /// A Friday morning.
    pub fn now() -> Timestamp {
        ts("2026-12-18T08:30:00Z")
    }

    pub fn account(name: &str, used: f64, ahead: f64, resets: &str) -> AccountStatus {
        AccountStatus {
            account: name.to_string(),
            used_pct: used,
            line_pct: used - ahead,
            ahead,
            resets_at: ts(resets),
            stale: false,
            inactive: false,
        }
    }

    pub fn quota(name: &str, used: f64, ahead: f64) -> QuotaStatus {
        QuotaStatus {
            monthly: false,
            quota: name.to_string(),
            target_pct: 100.0,
            ahead: Some(ahead),
            speed: None,
            pending_pct: 0.0,
            depleted: false,
            free_at: None,
            stopped_until: None,
            accounts: vec![account("", used, ahead, "2026-12-24T08:00:00Z")],
        }
    }

    pub fn provider(name: &str, state: &str, quotas: Vec<QuotaStatus>) -> ProviderStatus {
        ProviderStatus {
            monitor_only: false,
            provider: name.to_string(),
            state: state.to_string(),
            reason: String::new(),
            usage_limited: false,
            reading_taken_at: Some(now()),
            quotas,
            credits: vec![],
            available_credits: 0,
        }
    }

    pub fn status(providers: Vec<ProviderStatus>) -> StatusResult {
        StatusResult {
            now: now(),
            prioritized: None,
            priority_state: None,
            providers,
            reset_advice: vec![],
        }
    }

    pub fn forecast(provider: &str, quota: &str, account: &str, hits: Option<&str>) -> Forecast {
        Forecast {
            provider: provider.to_string(),
            quota: quota.to_string(),
            account: account.to_string(),
            basis: swarmyard::forecast::Basis::Last24h,
            pct_per_day: 10.0,
            hits_limit_at: hits.map(ts),
            projected_pct_at_reset: 100.0,
            recent: vec![],
        }
    }

    /// What the machine showed on 2026-12-18: Claude 8% used and 24 under pace,
    /// Codex 54% used and 4 ahead with a run-out forecast before the reset,
    /// Antigravity 37% used and 18 under pace.
    pub fn real_day() -> (StatusResult, Vec<Forecast>) {
        let mut codex = quota("weekly", 54.0, 4.0);
        codex.accounts[0].resets_at = ts("2026-12-22T14:00:00Z");
        (
            status(vec![
                provider(
                    "claude",
                    "fresh",
                    vec![quota("five_hour", 12.0, -9.0), quota("weekly", 8.0, -24.0)],
                ),
                provider("codex", "fresh", vec![codex]),
                provider("antigravity", "fresh", vec![quota("gemini", 37.0, -18.0)]),
            ]),
            vec![forecast(
                "codex",
                "weekly",
                "",
                Some("2026-12-21T10:58:00Z"),
            )],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn heat_of(p: &ProviderStatus, forecasts: &[Forecast]) -> Heat {
        assess(p, forecasts, now()).outlook.heat()
    }

    fn weekly(used: f64, ahead: f64) -> ProviderStatus {
        provider("codex", "fresh", vec![quota("weekly", used, ahead)])
    }

    #[test]
    fn under_pace_is_fine() {
        assert_eq!(heat_of(&weekly(8.0, -24.0), &[]), Heat::Fine);
    }

    #[test]
    fn being_ahead_is_warm_only_without_a_forecast_that_it_lasts() {
        assert_eq!(heat_of(&weekly(50.0, 0.0), &[]), Heat::Fine);
        assert_eq!(heat_of(&weekly(50.0, 0.2), &[]), Heat::Fine);
        assert_eq!(heat_of(&weekly(54.0, 4.0), &[]), Heat::Warm);
        let lasts = [forecast("codex", "weekly", "", None)];
        assert_eq!(heat_of(&weekly(54.0, 4.0), &lasts), Heat::Fine);
    }

    #[test]
    fn the_words_never_contradict_the_colour() {
        let told = |used: f64, off: f64, hits: Option<&str>| {
            let status = status(vec![weekly(used, off)]);
            let forecasts = [forecast("codex", "weekly", "", hits)];
            let v = verdicts(&status, &forecasts, AppTheme::Plum).remove(0);
            let icon = assess(&status.providers[0], &forecasts, now());
            assert_eq!(v.heat, icon.outlook.heat(), "the menu bar agrees");
            (v.heat, v.trend)
        };
        let later = Some("2026-12-21T07:49:00Z");
        let soon = Some("2026-12-18T20:00:00Z");
        // Little used so far, but too much in the last day: never "to spare".
        assert_eq!(told(34.0, -10.0, later), (Heat::Warm, Trend::Faster));
        assert_eq!(told(70.0, 8.0, later), (Heat::Warm, Trend::TooFast));
        assert_eq!(told(90.0, 8.0, soon), (Heat::Hot, Trend::TooFast));
        // It lasts: never "too fast".
        assert_eq!(told(63.0, -1.0, None), (Heat::Fine, Trend::ToSpare));
        assert_eq!(told(63.0, 0.4, None), (Heat::Fine, Trend::OnTrack));
        assert_eq!(told(63.0, 6.0, None), (Heat::Fine, Trend::Slower));
        assert_eq!(told(100.0, 30.0, None), (Heat::Hot, Trend::TooFast));

        let mut old = weekly(63.0, 6.0);
        old.state = "stale".to_string();
        assert_eq!(
            verdicts(&status(vec![old]), &[], AppTheme::Plum)[0].heat,
            Heat::Dim
        );
    }

    #[test]
    fn a_quota_at_its_limit_is_hot() {
        let mut p = weekly(96.0, 20.0);
        p.quotas[0].stopped_until = Some(ts("2026-12-22T14:00:00Z"));
        let a = assess(&p, &[], now());
        assert_eq!(
            a.outlook,
            Outlook::AtLimit {
                until: ts("2026-12-22T14:00:00Z")
            }
        );
        assert_eq!(a.outlook.heat(), Heat::Hot);
    }

    #[test]
    fn a_limit_that_has_passed_is_not_hot() {
        let mut p = weekly(10.0, -30.0);
        p.quotas[0].stopped_until = Some(ts("2026-12-18T08:00:00Z"));
        assert_eq!(heat_of(&p, &[]), Heat::Fine);
    }

    #[test]
    fn a_full_account_is_hot_even_when_nothing_says_it_is_stopped() {
        let mut p = weekly(100.0, 30.0);
        p.quotas[0].accounts[0].used_pct = 100.0;
        assert_eq!(heat_of(&p, &[]), Heat::Hot);
    }

    #[test]
    fn a_run_out_within_a_day_is_hot_and_one_later_is_warm() {
        let p = weekly(60.0, -5.0);
        let at = |t| vec![forecast("codex", "weekly", "", Some(t))];
        assert_eq!(heat_of(&p, &at("2026-12-18T20:00:00Z")), Heat::Hot);
        // The edge: exactly 24 hours is within a day, a second more is not.
        assert_eq!(heat_of(&p, &at("2026-12-19T08:30:00Z")), Heat::Hot);
        assert_eq!(heat_of(&p, &at("2026-12-19T08:30:01Z")), Heat::Warm);
        assert_eq!(heat_of(&p, &at("2026-12-21T10:58:00Z")), Heat::Warm);
    }

    #[test]
    fn a_run_out_after_the_reset_means_nothing() {
        // The window resets on Dec 24 at 08:00.
        let p = weekly(60.0, -5.0);
        let late = [forecast(
            "codex",
            "weekly",
            "",
            Some("2026-12-24T09:00:00Z"),
        )];
        assert_eq!(heat_of(&p, &late), Heat::Fine);
        let none = [forecast("codex", "weekly", "", None)];
        assert_eq!(heat_of(&p, &none), Heat::Fine);
    }

    #[test]
    fn a_forecast_for_something_else_is_not_used() {
        let p = weekly(60.0, -5.0);
        let other_provider = forecast("claude", "weekly", "", Some("2026-12-18T20:00:00Z"));
        let other_quota = forecast("codex", "five_hour", "", Some("2026-12-18T20:00:00Z"));
        let other_account = forecast("codex", "weekly", "work", Some("2026-12-18T20:00:00Z"));
        assert_eq!(
            heat_of(&p, &[other_provider, other_quota, other_account]),
            Heat::Fine
        );
    }

    #[test]
    fn a_warning_beats_the_pace_and_the_worst_warning_wins() {
        // Under pace, yet forecast to run out soon.
        let p = weekly(60.0, -10.0);
        let soon = forecast("codex", "weekly", "", Some("2026-12-18T20:00:00Z"));
        assert_eq!(heat_of(&p, &[soon]), Heat::Hot);
        // Ahead of pace and a later run-out: warm, and the words are about the run-out.
        let later = forecast("codex", "weekly", "", Some("2026-12-21T10:58:00Z"));
        let a = assess(&weekly(54.0, 4.0), &[later], now());
        assert!(matches!(
            a.outlook,
            Outlook::RunsOut {
                within_a_day: false,
                ..
            }
        ));
    }

    #[test]
    fn a_quota_for_one_model_never_heats_the_provider() {
        let mut fable = quota("fable", 99.0, 60.0);
        fable.stopped_until = Some(ts("2026-12-22T14:00:00Z"));
        let p = provider("claude", "fresh", vec![quota("weekly", 8.0, -24.0), fable]);
        let soon = forecast("claude", "fable", "", Some("2026-12-18T20:00:00Z"));
        assert_eq!(heat_of(&p, &[soon]), Heat::Fine);
        // Nor does it stand in for the headline quota.
        let only = provider("claude", "fresh", vec![quota("fable", 99.0, 60.0)]);
        assert_eq!(heat_of(&only, &[]), Heat::Dim);
    }

    #[test]
    fn the_five_hour_quota_counts_but_the_weekly_one_leads() {
        let mut five = quota("five_hour", 96.0, 40.0);
        five.stopped_until = Some(ts("2026-12-18T11:00:00Z"));
        let p = provider("claude", "fresh", vec![five, quota("weekly", 8.0, -24.0)]);
        let a = assess(&p, &[], now());
        assert_eq!(a.outlook.heat(), Heat::Hot);
        assert_eq!(a.used_pct, Some(96.0));
        assert!(!a.headline);
        // Ahead of pace in the five-hour window alone does not colour the icon.
        let calm = provider(
            "claude",
            "fresh",
            vec![quota("five_hour", 50.0, 10.0), quota("weekly", 8.0, -24.0)],
        );
        assert_eq!(heat_of(&calm, &[]), Heat::Fine);
    }

    #[test]
    fn antigravity_leads_with_gemini() {
        let p = provider(
            "antigravity",
            "fresh",
            vec![quota("weekly", 90.0, 30.0), quota("gemini", 37.0, -18.0)],
        );
        let a = assess(&p, &[], now());
        assert_eq!(a.outlook.heat(), Heat::Fine);
        assert_eq!(a.used_pct, Some(37.0));
    }

    #[test]
    fn old_or_missing_readings_are_dimmed_whatever_else_is_true() {
        let mut stale = weekly(99.0, 40.0);
        stale.state = "stale".to_string();
        stale.quotas[0].stopped_until = Some(ts("2026-12-22T14:00:00Z"));
        let a = assess(&stale, &[], now());
        assert_eq!(a.outlook, Outlook::Stale);
        assert_eq!(a.outlook.heat(), Heat::Dim);
        assert_eq!(a.used_pct, Some(99.0));

        let unknown = provider("codex", "unknown", vec![]);
        let a = assess(&unknown, &[], now());
        assert_eq!(a.outlook, Outlook::Unknown);
        assert_eq!(a.used_pct, None);

        // A fresh provider that has no quota yet, or no pace yet.
        assert_eq!(heat_of(&provider("codex", "fresh", vec![]), &[]), Heat::Dim);
        let mut unpaced = weekly(5.0, 0.0);
        unpaced.quotas[0].ahead = None;
        assert_eq!(heat_of(&unpaced, &[]), Heat::Dim);
    }

    #[test]
    fn an_inactive_account_does_not_count() {
        let mut p = weekly(30.0, -10.0);
        let quota = &mut p.quotas[0];
        let mut idle = account("work", 99.0, 40.0, "2026-12-24T08:00:00Z");
        idle.inactive = true;
        let mut main = account("main", 30.0, -10.0, "2026-12-24T08:00:00Z");
        main.inactive = false;
        quota.accounts = vec![idle, main];
        let idle_run_out = forecast("codex", "weekly", "work", Some("2026-12-18T12:00:00Z"));
        assert_eq!(heat_of(&p, std::slice::from_ref(&idle_run_out)), Heat::Fine);
        // The active one running out counts, and the level is the active one's.
        let main_run_out = forecast("codex", "weekly", "main", Some("2026-12-18T12:00:00Z"));
        let a = assess(&p, &[idle_run_out, main_run_out], now());
        assert_eq!(a.outlook.heat(), Heat::Hot);
        assert_eq!(a.used_pct, Some(30.0));
    }

    #[test]
    fn with_two_active_accounts_the_one_that_runs_out_counts() {
        let mut p = weekly(30.0, -10.0);
        p.quotas[0].accounts = vec![
            account("a", 30.0, -10.0, "2026-12-24T08:00:00Z"),
            account("b", 80.0, 20.0, "2026-12-24T08:00:00Z"),
        ];
        let soon = forecast("codex", "weekly", "b", Some("2026-12-19T00:00:00Z"));
        assert_eq!(heat_of(&p, &[soon]), Heat::Hot);
    }

    #[test]
    fn the_level_is_the_used_share_of_the_account_the_popup_leads_with() {
        let mut p = weekly(0.0, 0.0);
        p.quotas[0].accounts = vec![
            account("idle", 12.0, -38.0, "2026-12-24T08:00:00Z"),
            account("main", 66.0, -5.0, "2026-12-24T08:00:00Z"),
        ];
        p.quotas[0].accounts[0].inactive = true;
        assert_eq!(assess(&p, &[], now()).used_pct, Some(66.0));
    }

    #[test]
    fn the_marks_stand_in_the_order_of_the_popup_and_leave_out_what_is_off() {
        let (mut res, forecasts) = real_day();
        for priority in [None, Some("codex"), Some("antigravity")] {
            res.prioritized = priority.map(String::from);
            let v = view(&Ok(res.clone()), &forecasts, &TimeZone::UTC, AppTheme::Plum);
            let marks: Vec<_> = v.marks.iter().map(|m| m.brand.key()).collect();
            let mut popup = res.clone();
            best_first(&mut popup, &forecasts);
            assert_eq!(marks.join(" "), names(&popup));
            // Codex runs out before its reset, so it stands last unless it has priority.
            assert_eq!(marks[2] == "codex", priority != Some("codex"));
        }

        let (mut res, forecasts) = real_day();
        res.providers[2].state = "unavailable".to_string();
        res.providers.remove(0);
        let v = view(&Ok(res), &forecasts, &TimeZone::UTC, AppTheme::Plum);
        let brands: Vec<_> = v.marks.iter().map(|m| m.brand).collect();
        assert_eq!(brands, [Brand::Codex]);
    }

    fn names(s: &StatusResult) -> String {
        let names: Vec<_> = s.providers.iter().map(|p| p.provider.as_str()).collect();
        names.join(" ")
    }

    #[test]
    fn priority_beats_heat_until_switched_off() {
        let (mut res, forecasts) = real_day();
        res.providers[1].quotas[0].accounts[0].used_pct = 100.0;
        res.providers[2].state = "stale".into();
        res.prioritized = Some("codex".into());
        best_first(&mut res, &forecasts);
        assert_eq!(names(&res), "codex claude antigravity");
        res.prioritized = Some("antigravity".into());
        best_first(&mut res, &forecasts);
        assert_eq!(names(&res), "antigravity claude codex");
        res.prioritized = None;
        best_first(&mut res, &forecasts);
        assert_eq!(names(&res), "claude codex antigravity");
    }

    #[test]
    fn providers_that_last_come_first() {
        let runs_out = |p, q| forecast(p, q, "", Some("2026-12-21T10:58:00Z"));
        // Work goes to the first two first, but only the last one is likely to last.
        let (mut res, _) = real_day();
        res.providers.swap(1, 2);
        assert_eq!(names(&res), "claude antigravity codex");
        let day = [
            runs_out("claude", "weekly"),
            runs_out("antigravity", "gemini"),
        ];
        let mut sorted = res.clone();
        sorted.providers[2].quotas[0].accounts[0].used_pct = 50.0;
        sorted.providers[2].quotas[0].accounts[0].line_pct = 50.0;
        best_first(&mut sorted, &day);
        assert_eq!(names(&sorted), "codex claude antigravity");
        // At its limit, then without a fresh reading.
        res.providers[0].quotas[1].accounts[0].used_pct = 100.0;
        res.providers[1].state = "stale".to_string();
        best_first(&mut res, &[runs_out("codex", "weekly")]);
        assert_eq!(names(&res), "codex claude antigravity");
    }

    #[test]
    fn on_pace_is_teal_and_calm_and_a_warning_starts_yellow() {
        let paint = |used, ahead| {
            let res = status(vec![weekly(used, ahead)]);
            let color = verdicts(&res, &[], AppTheme::Plum)[0].color.unwrap();
            let tone = view(&Ok(res), &[], &TimeZone::UTC, AppTheme::Plum).marks[0].tone;
            (color, tone)
        };
        assert_eq!(paint(3.2, 0.8), (PaceColor::TEAL, Tone::Calm));
        let (color, tone) = paint(50.0, 2.1);
        assert_eq!(tone, Tone::Alert(color));
        let [r, g, _] = color.dark;
        assert!(r >= g, "not a shade of green: {color:?}");
    }

    #[test]
    fn icon_and_popup_share_pace_even_when_the_forecast_is_urgent() {
        let soon = [forecast(
            "codex",
            "weekly",
            "",
            Some("2026-12-18T20:15:00Z"),
        )];
        for (used, off) in [(6.0, -60.0), (12.0, 10.1), (76.0, 22.0), (100.0, 1.0)] {
            let mut p = weekly(used, off);
            p.quotas.push(quota("five_hour", 100.0, 85.0));
            let reading = status(vec![p]);
            for (theme, below) in [
                (AppTheme::Plum, PaceColor::LILAC),
                (AppTheme::Blue, PaceColor::BLUE),
            ] {
                let row = &verdicts(&reading, &soon, theme)[0];
                let mark = view(&Ok(reading.clone()), &soon, &TimeZone::UTC, theme).marks[0];
                if off <= -25.0 {
                    assert_eq!(row.color, Some(below));
                }
                assert_eq!(mark.used_pct, Some(used));
                // The full 5-hour window stops all work, whatever the week says.
                let expected = Tone::Alert(PaceColor::RED);
                assert_eq!(mark.tone, expected);
                assert_eq!(row.color == Some(PaceColor::RED), used == 100.0);
            }
        }
    }

    #[test]
    fn the_icon_says_the_same_as_the_verdict() {
        let tone = |p, forecasts: &[Forecast]| {
            let view = view(
                &Ok(status(vec![p])),
                forecasts,
                &TimeZone::UTC,
                AppTheme::Plum,
            );
            view.marks[0].tone
        };
        // Far below pace this week, but the 5-hour window is full.
        let mut paused = weekly(8.0, -24.0);
        paused.quotas.push(quota("five_hour", 100.0, 40.0));
        assert_eq!(tone(paused, &[]), Tone::Alert(PaceColor::RED));
        // Runs out within a day: in the colour of the main bar, unless that is calm.
        let soon = [forecast(
            "codex",
            "weekly",
            "",
            Some("2026-12-18T20:15:00Z"),
        )];
        let ahead = status(vec![weekly(76.0, 22.0)]);
        let row = verdicts(&ahead, &soon, AppTheme::Plum)[0].color.unwrap();
        assert_eq!(tone(weekly(76.0, 22.0), &soon), Tone::Alert(row));
        assert_eq!(
            tone(weekly(55.0, -2.0), &soon),
            Tone::Alert(PaceColor::ORANGE)
        );
        // Ahead of even use, but slow enough lately to last.
        let lasts = [forecast("codex", "weekly", "", None)];
        assert_eq!(tone(weekly(63.0, 9.0), &lasts), Tone::Calm);
    }

    #[test]
    fn the_real_day_in_words() {
        let (res, forecasts) = real_day();
        let v = view(&Ok(res), &forecasts, &TimeZone::UTC, AppTheme::Plum);
        assert_eq!(
            v.words,
            "Claude: 8% used, fine. Antigravity: 37% used, fine. \
             Codex: 54% used, likely to run out Mon 10:58."
        );
        assert_eq!(
            v.marks[..2].iter().map(|m| m.tone).collect::<Vec<_>>(),
            [Tone::Calm; 2]
        );
        assert!(matches!(v.marks[2].tone, Tone::Alert(_)));
        let used: Vec<_> = v.marks.iter().map(|m| m.used_pct).collect();
        assert_eq!(used, [Some(8.0), Some(37.0), Some(54.0)]);
    }

    #[test]
    fn the_words_for_every_outlook() {
        let zone = TimeZone::UTC;
        let words = |p: ProviderStatus, f: Vec<Forecast>| {
            view(&Ok(status(vec![p])), &f, &zone, AppTheme::Plum).words
        };

        let mut limit = weekly(96.0, 20.0);
        limit.quotas[0].stopped_until = Some(ts("2026-12-22T14:00:00Z"));
        assert_eq!(
            words(limit, vec![]),
            "Codex: 96% used, at its limit until Tue 14:00."
        );

        let soon = forecast("codex", "weekly", "", Some("2026-12-18T20:15:00Z"));
        assert_eq!(
            words(weekly(60.0, -5.0), vec![soon]),
            "Codex: 60% used, likely to run out today 20:15."
        );
        let far = forecast("codex", "weekly", "", Some("2026-12-23T20:15:00Z"));
        assert_eq!(
            words(weekly(60.0, -5.0), vec![far]),
            "Codex: 60% used, likely to run out Wed 20:15."
        );

        assert_eq!(
            words(weekly(54.0, 4.0), vec![]),
            "Codex: 54% used, a bit too fast."
        );

        let mut stale = weekly(37.0, -3.0);
        stale.state = "stale".to_string();
        assert_eq!(
            words(stale, vec![]),
            "Codex: 37% used, reading out of date."
        );

        let unknown = provider("codex", "unknown", vec![]);
        assert_eq!(words(unknown, vec![]), "Codex: usage unknown.");

        let mut five = quota("five_hour", 96.0, 40.0);
        five.stopped_until = Some(ts("2026-12-18T11:00:00Z"));
        let claude = provider("claude", "fresh", vec![five, quota("weekly", 8.0, -24.0)]);
        assert_eq!(
            words(claude, vec![]),
            "Claude: 5-hour window 96% used, at its limit until today 11:00."
        );
    }

    #[test]
    fn times_are_told_where_the_user_is() {
        let zone = TimeZone::get("Europe/Bratislava").expect("a zone");
        let soon = forecast("codex", "weekly", "", Some("2026-12-18T20:15:00Z"));
        let v = view(
            &Ok(status(vec![weekly(60.0, -5.0)])),
            &[soon],
            &zone,
            AppTheme::Plum,
        );
        assert_eq!(v.words, "Codex: 60% used, likely to run out today 21:15.");
        // A week out, the date stands in for the weekday.
        let mut far = weekly(60.0, -5.0);
        far.quotas[0].accounts[0].resets_at = ts("2026-12-30T08:00:00Z");
        let at = forecast("codex", "weekly", "", Some("2026-12-27T09:00:00Z"));
        let v = view(&Ok(status(vec![far])), &[at], &zone, AppTheme::Plum);
        assert_eq!(v.words, "Codex: 60% used, likely to run out Dec 27 10:00.");
    }

    #[test]
    fn nothing_to_show_falls_back_to_the_mark_with_a_reason() {
        let zone = TimeZone::UTC;
        let v = view(
            &Err("database is locked\nsecond line".to_string()),
            &[],
            &zone,
            AppTheme::Plum,
        );
        assert!(v.marks.is_empty());
        assert_eq!(
            v.words,
            "Swarmyard: usage could not be read. database is locked"
        );

        let v = view(&Ok(status(vec![])), &[], &zone, AppTheme::Plum);
        assert!(v.marks.is_empty());
        assert_eq!(v.words, "Swarmyard: no provider is switched on");

        let off = provider("claude", "unavailable", vec![]);
        let v = view(&Ok(status(vec![off])), &[], &zone, AppTheme::Plum);
        assert!(v.marks.is_empty());
        assert_eq!(v.words, "Swarmyard: no provider is switched on");
    }

    #[test]
    fn local_models_never_get_an_empty_quota_mark_or_percentage() {
        let local = provider("opencode", "no_quota", vec![]);
        let only = view(
            &Ok(status(vec![local.clone()])),
            &[],
            &TimeZone::UTC,
            AppTheme::Plum,
        );
        assert!(only.marks.is_empty());
        assert!(only.words.contains("OpenCode") && !only.words.contains('%'));
        let unread = status(vec![provider("opencode", "unknown", vec![])]);
        let unread = view(&Ok(unread), &[], &TimeZone::UTC, AppTheme::Plum);
        assert!(unread.words.contains("checked before work starts"));
        let main = provider("codex", "fresh", vec![quota("weekly", 25.0, 0.0)]);
        let together = view(
            &Ok(status(vec![main, local])),
            &[],
            &TimeZone::UTC,
            AppTheme::Plum,
        );
        assert_eq!(together.marks.len(), 1);
        assert_eq!(together.marks[0].brand, Brand::Codex);
    }

    #[test]
    fn providers_not_read_yet_still_get_a_dim_icon() {
        let none = |name| provider(name, "unknown", vec![]);
        let res = status(vec![none("claude"), none("codex"), none("antigravity")]);
        let v = view(&Ok(res), &[], &TimeZone::UTC, AppTheme::Plum);
        assert_eq!(v.marks.len(), 3);
        assert!(
            v.marks
                .iter()
                .all(|m| m.tone == Tone::Unknown && m.used_pct.is_none())
        );
        assert_eq!(
            v.words,
            "Claude: usage unknown. Codex: usage unknown. Antigravity: usage unknown."
        );
    }
}
