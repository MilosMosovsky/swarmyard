//! Adaptive modes: what to tell and to suggest when the pace changes, and the
//! switches the app makes by itself when the user allowed that.
//!
//! [`step`] decides, as a pure function of what is seen now and what was told
//! before. A change counts only when two readings in a row show it, and the same
//! thing is said at most every six hours. Burn is never suggested.

use crate::summary::{self, Outlook};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use swarmyard::forecast::Forecast;
use swarmyard::modes::{self, Active, By};
use swarmyard::outlook::{Gap, Together, all_of};
use swarmyard::provider::product_name;
use swarmyard::server::StatusResult;

const AGAIN: SignedDuration = SignedDuration::from_hours(6);
/// A larger plan than the settings are made for is not news every day.
const UPGRADE_AGAIN: SignedDuration = SignedDuration::from_hours(7 * 24);

/// How a provider stands, as far as the user is told about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stand {
    Lasts,
    RunsOut,
    AtLimit,
}

/// A switch that would fit the pace better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// All providers are likely to run out.
    Save,
    /// There is room again for the user's own settings.
    Room,
    /// The plans allow more than the user's own settings use.
    Upgrade,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wish {
    pub why: Why,
    /// The mode to switch to.
    pub to: String,
}

/// One thing to tell. The page writes the words.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Notice {
    Suggest {
        wish: Wish,
        /// The mode it leaves.
        from: String,
        gap: Option<Gap>,
        hours_left: Option<f64>,
        next_reset: Timestamp,
    },
    /// The app switched by itself.
    Switched {
        wish: Wish,
        gap: Option<Gap>,
        hours_left: Option<f64>,
    },
    Provider {
        provider: String,
        name: String,
        stand: Stand,
        /// When the limit is likely to be hit, if that can be told.
        limit_at: Option<Timestamp>,
        resets_at: Option<Timestamp>,
    },
    BurnEnded {
        /// The mode that is on again.
        to: String,
    },
}

/// What was told, kept in the database so that a restart repeats nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Watch {
    providers: BTreeMap<String, Told>,
    /// A wish that one reading showed, and which one.
    wish: Option<(Wish, Timestamp)>,
    /// When something was last said, by what it was.
    said: BTreeMap<String, Timestamp>,
    /// The mode whose upgrade the user does not want.
    pub no_upgrade: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Told {
    stand: Stand,
    /// Another stand that one reading showed, and which one.
    next: Option<(Stand, Timestamp)>,
}

impl Watch {
    /// Whether `what` may be said now; notes that it was.
    fn say(&mut self, what: String, again: SignedDuration, now: Timestamp) -> bool {
        let quiet = |at: &Timestamp| now.duration_since(*at) < again;
        if self.said.get(&what).is_some_and(quiet) {
            return false;
        }
        self.said.insert(what, now);
        true
    }
}

/// What is seen at one look.
pub struct Seen<'a> {
    pub status: &'a StatusResult,
    pub forecasts: &'a [Forecast],
    /// The mode of the user's own settings.
    pub home: &'a str,
    /// The mode that fits the user's plans.
    pub recommended: &'a str,
    pub active: Option<&'a Active>,
    /// The app may switch by itself.
    pub auto: bool,
    /// Changes of a provider are told.
    pub warn: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub notices: Vec<Notice>,
    /// The mode to switch to now, the user's own being the one that is `home`.
    pub switch: Option<String>,
    /// What would fit now; a question about anything else is out of date.
    pub wish: Option<Wish>,
}

pub fn step(watch: &mut Watch, seen: &Seen) -> Outcome {
    let mut out = Outcome::default();
    let now = seen.status.now;
    let fresh = seen.status.providers.iter().filter(|p| p.state == "fresh");
    let Some(reading) = fresh.filter_map(|p| p.reading_taken_at).max() else {
        return out;
    };
    let all = all_of(seen.status, seen.forecasts);
    out.wish = all.as_ref().and_then(|all| wish(seen, all));
    let settled = match (&out.wish, &watch.wish) {
        (Some(wish), Some((before, at))) if wish == before => *at != reading,
        _ => {
            watch.wish = out.wish.clone().map(|wish| (wish, reading));
            false
        }
    };
    if let (true, Some(wish), Some(all)) = (settled, out.wish.clone(), all) {
        advise(watch, seen, wish, all, now, &mut out);
    }
    providers(watch, seen, now, &mut out);
    out
}

/// Which switch fits, if any. Only one step down at a time, and back up at most
/// to the user's own settings.
fn wish(seen: &Seen, all: &Together) -> Option<Wish> {
    // A burst just after reset isn't enough to suggest or switch modes.
    if all.provisional || seen.active.is_some_and(Active::is_burn) {
        return None;
    }
    let home = modes::rank(seen.home)?;
    let on = match seen.active {
        Some(active) => modes::rank(&active.mode)?,
        None => home,
    };
    let to = |why, rank: usize| {
        Some(Wish {
            why,
            to: modes::all()[rank].id.clone(),
        })
    };
    if let Some(gap) = &all.gap {
        // Nothing is left to save once everything is used up.
        return if on > 0 && gap.from > seen.status.now {
            to(Why::Save, on - 1)
        } else {
            None
        };
    }
    if !all.room {
        return None;
    }
    if on < home {
        return to(Why::Room, on + 1);
    }
    let recommended = modes::rank(seen.recommended)?;
    (seen.active.is_none() && recommended > home)
        .then(|| to(Why::Upgrade, recommended))
        .flatten()
}

fn advise(
    watch: &mut Watch,
    seen: &Seen,
    wish: Wish,
    all: Together,
    now: Timestamp,
    out: &mut Outcome,
) {
    let upgrade = wish.why == Why::Upgrade;
    if upgrade && watch.no_upgrade.as_ref() == Some(&wish.to) {
        return;
    }
    let again = if upgrade { UPGRADE_AGAIN } else { AGAIN };
    if !watch.say(format!("{:?} {}", wish.why, wish.to), again, now) {
        return;
    }
    // What the user chose by hand, and the settings themselves, are theirs.
    let by_hand = seen.active.is_some_and(|a| a.by == By::User);
    if seen.auto && !upgrade && !by_hand {
        out.switch = Some(wish.to.clone());
        out.notices.push(Notice::Switched {
            wish,
            gap: all.gap,
            hours_left: all.hours_left,
        });
        return;
    }
    let from = seen.active.map_or(seen.home, |a| &a.mode).to_string();
    out.notices.push(Notice::Suggest {
        wish,
        from,
        gap: all.gap,
        hours_left: all.hours_left,
        next_reset: all.next_reset,
    });
}

fn providers(watch: &mut Watch, seen: &Seen, now: Timestamp, out: &mut Outcome) {
    for p in &seen.status.providers {
        let Some(reading) = p.reading_taken_at else {
            continue;
        };
        let found = summary::assess(p, seen.forecasts, now);
        let stand = match found.outlook {
            Outlook::Unknown | Outlook::Stale => continue,
            Outlook::AtLimit { .. } => Stand::AtLimit,
            Outlook::RunsOut { .. } | Outlook::AheadOfPace => Stand::RunsOut,
            Outlook::Fine => Stand::Lasts,
        };
        let first = Told { stand, next: None };
        let told = watch.providers.entry(p.provider.clone()).or_insert(first);
        if told.stand == stand {
            told.next = None;
            continue;
        }
        // Being at the limit is a fact, not an estimate.
        let settled = stand == Stand::AtLimit
            || matches!(told.next, Some((next, at)) if next == stand && at != reading);
        if !settled {
            if !matches!(told.next, Some((next, _)) if next == stand) {
                told.next = Some((stand, reading));
            }
            continue;
        }
        *told = Told { stand, next: None };
        let what = format!("{} {stand:?}", p.provider);
        if !seen.warn || !watch.say(what, AGAIN, now) {
            continue;
        }
        let resets_at = summary::resets_at(p, found.quota);
        out.notices.push(Notice::Provider {
            provider: p.provider.clone(),
            name: product_name(&p.provider).to_string(),
            stand,
            limit_at: match found.outlook {
                Outlook::RunsOut { at, .. } => Some(at),
                _ => None,
            },
            resets_at: match found.outlook {
                Outlook::AtLimit { until } => Some(until),
                _ => resets_at,
            },
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarmyard::forecast::Basis;
    use swarmyard::provider::QUOTA_WEEKLY;
    use swarmyard::server::{AccountStatus, ProviderStatus, QuotaStatus};

    fn at(minutes: i64) -> Timestamp {
        let start: Timestamp = "2026-12-19T10:00:00Z".parse().unwrap();
        start
            .checked_add(SignedDuration::from_mins(minutes))
            .unwrap()
    }

    /// A day's rate at which one provider with half its week left for 5 days
    /// lasts with room, only just, or not.
    const ROOM: f64 = 6.0;
    const JUST: f64 = 9.5;
    const FAST: f64 = 20.0;

    struct World {
        watch: Watch,
        home: &'static str,
        recommended: &'static str,
        active: Option<Active>,
        auto: bool,
        warn: bool,
        basis: Basis,
    }

    impl World {
        fn new() -> Self {
            Self {
                watch: Watch::default(),
                home: "ultra",
                recommended: "ultra",
                active: None,
                auto: false,
                warn: false,
                basis: Basis::Last24h,
            }
        }

        fn on(mut self, mode: &str, by: By) -> Self {
            self.active = Some(Active {
                mode: mode.into(),
                since: at(0),
                until: (mode == modes::BURN).then(|| at(60)),
                by,
            });
            self
        }

        /// Codex with 50% left and five days to go, used at `rate` a day.
        fn look(&mut self, minutes: i64, rate: f64) -> Outcome {
            self.look_at(minutes, rate, 50.0)
        }

        fn look_at(&mut self, minutes: i64, rate: f64, used: f64) -> Outcome {
            let now = at(minutes);
            let resets_at = now.checked_add(SignedDuration::from_hours(120)).unwrap();
            let status = StatusResult {
                now,
                prioritized: None,
                priority_state: None,
                providers: vec![ProviderStatus {
                    provider: "codex".into(),
                    state: "fresh".into(),
                    reason: String::new(),
                    reading_taken_at: Some(now),
                    quotas: vec![QuotaStatus {
                        monthly: false,
                        quota: QUOTA_WEEKLY.into(),
                        target_pct: 100.0,
                        ahead: Some(0.0),
                        speed: None,
                        pending_pct: 0.0,
                        depleted: false,
                        free_at: None,
                        stopped_until: None,
                        accounts: vec![AccountStatus {
                            account: String::new(),
                            used_pct: used,
                            line_pct: 50.0,
                            ahead: 0.0,
                            resets_at,
                            stale: false,
                            inactive: false,
                        }],
                    }],
                    credits: vec![],
                    available_credits: 0,
                }],
                reset_advice: vec![],
            };
            let hours = (100.0 - used) / rate * 24.0;
            let forecasts = [Forecast {
                provider: "codex".into(),
                quota: QUOTA_WEEKLY.into(),
                account: String::new(),
                basis: self.basis,
                pct_per_day: rate,
                hits_limit_at: (hours < 120.0)
                    .then(|| now.checked_add(SignedDuration::from_secs_f64(hours * 3600.0)))
                    .and_then(Result::ok),
                projected_pct_at_reset: 0.0,
                recent: vec![],
            }];
            let seen = Seen {
                status: &status,
                forecasts: &forecasts,
                home: self.home,
                recommended: self.recommended,
                active: self.active.as_ref(),
                auto: self.auto,
                warn: self.warn,
            };
            step(&mut self.watch, &seen)
        }
    }

    fn suggested(out: &Outcome) -> Option<(Why, &str)> {
        out.notices.iter().find_map(|n| match n {
            Notice::Suggest { wish, .. } => Some((wish.why, wish.to.as_str())),
            _ => None,
        })
    }

    #[test]
    fn it_suggests_to_save_after_two_readings_and_then_stays_quiet() {
        let mut w = World::new();
        let first = w.look(0, FAST);
        assert_eq!(first.notices, []);
        assert!(first.wish.is_some());
        assert_eq!(w.look(0, FAST).notices, [], "the same reading again");
        assert_eq!(suggested(&w.look(10, FAST)), Some((Why::Save, "power")));
        assert_eq!(suggested(&w.look(20, FAST)), None);
        assert_eq!(suggested(&w.look(9 + 360, FAST)), None);
        assert!(suggested(&w.look(11 + 360, FAST)).is_some());
    }

    #[test]
    fn short_post_reset_samples_do_not_switch_modes() {
        let mut w = World::new();
        w.auto = true;
        w.basis = Basis::WindowAverage;
        for minutes in [0, 10, 20] {
            assert_eq!(w.look_at(minutes, 77.0, 7.0), Outcome::default());
        }
    }

    #[test]
    fn one_odd_reading_says_nothing() {
        let mut w = World::new();
        for (minutes, rate) in [(0, FAST), (10, ROOM), (20, FAST), (30, ROOM)] {
            assert_eq!(w.look(minutes, rate).notices, []);
        }
    }

    #[test]
    fn it_suggests_to_go_back_only_with_room() {
        let mut w = World::new().on("power", By::User);
        for minutes in [0, 10, 20] {
            assert_eq!(w.look(minutes, JUST), Outcome::default());
        }
        w.look(30, ROOM);
        assert_eq!(suggested(&w.look(40, ROOM)), Some((Why::Room, "ultra")));
    }

    #[test]
    fn the_lowest_mode_has_nothing_below_and_the_own_one_nothing_above() {
        let mut w = World::new().on("occasional", By::App);
        w.look(0, FAST);
        assert_eq!(w.look(10, FAST), Outcome::default());
        let mut w = World::new();
        w.look(0, ROOM);
        assert_eq!(w.look(10, ROOM), Outcome::default());
    }

    #[test]
    fn it_switches_by_itself_only_when_allowed_and_not_over_the_user() {
        let mut w = World::new();
        w.auto = true;
        w.look(0, FAST);
        let out = w.look(10, FAST);
        assert_eq!(out.switch.as_deref(), Some("power"));
        assert!(matches!(out.notices[..], [Notice::Switched { .. }]));

        let mut w = World::new().on("power", By::User);
        w.auto = true;
        w.look(0, ROOM);
        let out = w.look(10, ROOM);
        assert_eq!(out.switch, None);
        assert!(suggested(&out).is_some());
    }

    #[test]
    fn a_larger_plan_is_suggested_never_taken() {
        let mut w = World::new();
        (w.home, w.auto) = ("power", true);
        w.look(0, ROOM);
        let out = w.look(10, ROOM);
        assert_eq!(suggested(&out), Some((Why::Upgrade, "ultra")));
        assert_eq!(out.switch, None);
        assert_eq!(suggested(&w.look(10 + 24 * 60, ROOM)), None);
        w.watch.no_upgrade = Some("ultra".into());
        assert_eq!(suggested(&w.look(10 + 24 * 60 * 8, ROOM)), None);
    }

    #[test]
    fn burn_is_never_suggested_nor_disturbed() {
        let mut w = World::new().on(modes::BURN, By::User);
        w.auto = true;
        for minutes in [0, 10, 20] {
            assert_eq!(w.look(minutes, FAST), Outcome::default());
        }
        for home in ["occasional", "power", "ultra"] {
            let mut w = World::new();
            w.home = home;
            for minutes in [0, 10, 20] {
                let wish = w.look(minutes, ROOM).wish;
                assert!(wish.is_none_or(|w| w.to != modes::BURN));
            }
        }
    }

    #[test]
    fn a_provider_that_changes_is_told_once_and_not_at_the_start() {
        let told = |out: Outcome| {
            out.notices.into_iter().find_map(|n| match n {
                Notice::Provider {
                    stand,
                    limit_at,
                    resets_at,
                    ..
                } => Some((stand, limit_at.is_some(), resets_at.is_some())),
                _ => None,
            })
        };
        let mut w = World::new();
        w.warn = true;
        assert_eq!(told(w.look(0, FAST)), None);
        assert_eq!(told(w.look(10, ROOM)), None);
        assert_eq!(told(w.look(20, ROOM)), Some((Stand::Lasts, false, true)));
        assert_eq!(told(w.look(30, FAST)), None);
        assert_eq!(told(w.look(40, FAST)), Some((Stand::RunsOut, true, true)));
        let full = w.look_at(50, FAST, 100.0);
        assert_eq!(told(full), Some((Stand::AtLimit, false, true)));
        // Back and forth within six hours is not news.
        w.look(60, ROOM);
        assert_eq!(told(w.look(70, ROOM)), None);

        w.warn = false;
        w.look(800, FAST);
        assert_eq!(told(w.look(810, FAST)), None);
    }

    #[test]
    fn what_was_told_survives_a_restart() {
        let mut w = World::new();
        w.look(0, FAST);
        let text = serde_json::to_string(&w.watch).unwrap();
        w.watch = serde_json::from_str(&text).unwrap();
        assert!(suggested(&w.look(10, FAST)).is_some());
        assert_eq!(
            serde_json::from_str::<Watch>("{}").unwrap(),
            Watch::default()
        );
    }
}
