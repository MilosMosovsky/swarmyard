//! Who may ask a provider for its usage now. The app, the scheduled job and every
//! swarm share one reading in the database, so that ten swarms do not ask ten times.

use crate::modes;
use crate::provider::{Limited, Reading, ReadingStatus};
use crate::providers::is_local;
use crate::store::{Store, StoreError};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// How old the shared reading may get before the caller asks for a new one.
#[derive(Debug, Clone, Copy)]
pub enum Need {
    /// The app keeps the reading fresh for all others.
    Schedule,
    /// `swarmyard collect` and the refresh button.
    Collect,
    /// An agent failed; perhaps its quota is used up.
    AgentFailed,
    /// A swarm asks by itself only when nothing else keeps the reading fresh.
    Swarm,
}

impl Need {
    fn age(self, good: bool, provider: &str) -> SignedDuration {
        // Check local availability more often than subscription usage.
        if is_local(provider) {
            // Asking costs nothing, and a failed worker may mean a stopped server.
            return match self {
                Self::AgentFailed => SignedDuration::ZERO,
                _ => SignedDuration::from_secs(15),
            };
        }
        match self {
            Self::Schedule => SignedDuration::from_mins(10),
            // Somebody who has just signed in should not have to wait.
            Self::Collect if !good => SignedDuration::from_secs(15),
            Self::Collect | Self::AgentFailed => SignedDuration::from_mins(2),
            Self::Swarm => SignedDuration::from_mins(15),
        }
    }
}

const FIRST_WAIT: SignedDuration = SignedDuration::from_mins(15);
const LONGEST_WAIT: SignedDuration = SignedDuration::from_hours(1);
/// Longer than a provider says is more likely a mistake than a wish.
const LONGEST_ASKED: SignedDuration = SignedDuration::from_hours(24);
/// Longer than any reader takes. After that, its process has ended.
const READING_TAKES: SignedDuration = SignedDuration::from_secs(150);

/// The last time somebody asked one provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Turn {
    at: Timestamp,
    done: bool,
    /// It answered with numbers.
    good: bool,
    /// The provider refused to answer before this.
    until: Option<Timestamp>,
    refusals: u32,
}

impl Turn {
    fn is_over(&self, need: Need, now: Timestamp, provider: &str) -> bool {
        // A clock that was set back must not stop the readings.
        self.at > now
            || (self.until.is_none_or(|until| until <= now)
                && now.duration_since(self.at) >= need.age(self.good || !self.done, provider))
    }
}

fn key(provider: &str) -> String {
    format!("usage-turn:{provider}")
}

/// Those of `names` that the caller has to read now. Nobody else gets them
/// meanwhile, and the caller tells `finish` what came of it.
pub fn take(
    store: &Store,
    names: &[String],
    need: Need,
    now: Timestamp,
) -> Result<Vec<String>, StoreError> {
    store.write_tx(|tx| {
        let mut mine = Vec::new();
        for name in names {
            let last: Option<Turn> = modes::read(tx, &key(name))?;
            if last
                .as_ref()
                .is_some_and(|turn| !turn.is_over(need, now, name))
            {
                continue;
            }
            let turn = Turn {
                at: now,
                done: false,
                good: false,
                until: None,
                refusals: last.map_or(0, |turn| turn.refusals),
            };
            modes::write(tx, &key(name), &turn)?;
            mine.push(name.clone());
        }
        Ok(mine)
    })
}

/// The provider was not asked after all.
pub fn give_back(store: &Store, name: &str) -> Result<(), StoreError> {
    store.write_tx(|tx| {
        let Some(turn) = modes::read::<Turn>(tx, &key(name))? else {
            return Ok(());
        };
        modes::write(tx, &key(name), &Turn { done: true, ..turn })
    })
}

pub fn finish(
    store: &Store,
    reading: &Reading,
    limited: Option<Limited>,
    now: Timestamp,
) -> Result<(), StoreError> {
    let key = key(&reading.provider);
    store.write_tx(|tx| {
        let last: Option<Turn> = modes::read(tx, &key)?;
        let refusals = match limited {
            Some(_) => last.as_ref().map_or(0, |turn| turn.refusals) + 1,
            None => 0,
        };
        let turn = Turn {
            at: last.map_or(now, |turn| turn.at),
            done: true,
            good: reading.status == ReadingStatus::Ok
                && (reading.windows.iter().any(|w| w.ok) || is_local(&reading.provider)),
            until: limited.map(|limited| now + wait(limited, refusals)),
            refusals,
        };
        modes::write(tx, &key, &turn)
    })
}

fn wait(limited: Limited, refusals: u32) -> SignedDuration {
    match limited.retry_after {
        Some(asked) => asked.clamp(Need::Schedule.age(true, ""), LONGEST_ASKED),
        None => (FIRST_WAIT * 2_i32.pow(refusals.saturating_sub(1).min(2))).min(LONGEST_WAIT),
    }
}

/// Local checks run on demand. Their shorter interval must not trigger a
/// collection for every provider.
pub fn due(store: &Store, names: &[String], now: Timestamp) -> Result<bool, StoreError> {
    store.view(|tx| -> Result<bool, StoreError> {
        for name in names.iter().filter(|name| !is_local(name)) {
            let last: Option<Turn> = modes::read(tx, &key(name))?;
            if last.is_none_or(|turn| turn.is_over(Need::Schedule, now, name)) {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// When the provider may be asked again, after it refused.
pub fn refused_until(
    store: &Store,
    name: &str,
    now: Timestamp,
) -> Result<Option<Timestamp>, StoreError> {
    let turn: Option<Turn> = store.view(|tx| modes::read(tx, &key(name)))?;
    Ok(turn
        .and_then(|turn| turn.until)
        .filter(|until| *until > now))
}

/// Waits while somebody else reads any of `names`, but not for long.
pub fn wait_for_others(
    store: &Store,
    names: &[String],
    now: Timestamp,
    longest: Duration,
) -> Result<(), StoreError> {
    let start = Instant::now();
    loop {
        let busy = store.view(|tx| -> Result<bool, StoreError> {
            for name in names {
                let turn: Option<Turn> = modes::read(tx, &key(name))?;
                if turn.is_some_and(|t| !t.done && now.duration_since(t.at) < READING_TAKES) {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        if !busy || start.elapsed() >= longest {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{QUOTA_WEEKLY, Window};
    use crate::providers;

    fn t(mins: i64) -> Timestamp {
        "2026-12-27T12:00:00Z".parse::<Timestamp>().unwrap() + SignedDuration::from_mins(mins)
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        (dir, store)
    }

    fn reading(ok: bool) -> Reading {
        Reading {
            provider: "claude".into(),
            taken_at: t(0),
            status: match ok {
                true => ReadingStatus::Ok,
                false => ReadingStatus::Failed,
            },
            err: String::new(),
            windows: vec![Window {
                quota: QUOTA_WEEKLY.into(),
                account: String::new(),
                used_pct: 1.0,
                resets_at: t(600),
                length: SignedDuration::from_hours(168),
                read_at: t(0),
                ok,
                active: true,
            }],
            credits: vec![],
            available_credits: 0,
            plan: String::new(),
            newer_err: String::new(),
        }
    }

    fn may(store: &Store, need: Need, now: Timestamp) -> bool {
        !take(store, &["claude".into()], need, now)
            .unwrap()
            .is_empty()
    }

    const REFUSED: Option<Limited> = Some(Limited { retry_after: None });

    #[test]
    fn many_swarms_at_once_ask_one_time() {
        let (_dir, store) = store();
        let asked: usize = std::thread::scope(|scope| {
            let swarms: Vec<_> = (0..12)
                .map(|_| scope.spawn(|| usize::from(may(&store, Need::Swarm, t(0)))))
                .collect();
            swarms.into_iter().map(|s| s.join().unwrap()).sum()
        });
        assert_eq!(asked, 1);
    }

    #[test]
    fn swarms_live_on_the_scheduled_reading_and_step_in_when_it_stops() {
        let (_dir, store) = store();
        for mins in [0, 10, 20] {
            assert!(may(&store, Need::Schedule, t(mins)));
            finish(&store, &reading(true), None, t(mins)).unwrap();
            assert!(!may(&store, Need::Schedule, t(mins + 9)));
            assert!(!may(&store, Need::Swarm, t(mins + 10)));
        }
        assert!(!may(&store, Need::Swarm, t(34)));
        assert!(may(&store, Need::Swarm, t(35)));
    }

    #[test]
    fn a_refresh_after_a_failure_does_not_have_to_wait() {
        let (_dir, store) = store();
        assert!(may(&store, Need::Collect, t(0)));
        finish(&store, &reading(true), None, t(0)).unwrap();
        assert!(!may(&store, Need::Collect, t(1)) && !may(&store, Need::AgentFailed, t(1)));
        assert!(may(&store, Need::Collect, t(2)));
        finish(&store, &reading(false), None, t(2)).unwrap();
        assert!(!may(&store, Need::AgentFailed, t(3)));
        assert!(may(&store, Need::Collect, t(3)));
    }

    #[test]
    fn a_local_model_changes_no_time_of_another_provider() {
        /// The seconds at which the app starts a collection, and at which it asks
        /// the main provider, in 45 minutes with a look every 15 seconds.
        fn times(names: &[&str]) -> (Vec<i64>, Vec<i64>) {
            let (_dir, store) = store();
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            let local = providers::OPENCODE.name.to_string();
            let (mut started, mut asked) = (Vec::new(), Vec::new());
            for secs in (0..45 * 60).step_by(15) {
                let now = t(0) + SignedDuration::from_secs(secs);
                let read = |mine: Vec<String>| {
                    for provider in &mine {
                        let provider = provider.clone();
                        let there = Reading {
                            windows: match is_local(&provider) {
                                true => Vec::new(),
                                false => reading(true).windows,
                            },
                            provider,
                            ..reading(true)
                        };
                        finish(&store, &there, None, now).unwrap();
                    }
                    mine
                };
                // Somebody plans work and needs the local server.
                if names.contains(&local) {
                    let alone = std::slice::from_ref(&local);
                    assert_eq!(
                        read(take(&store, alone, Need::Collect, now).unwrap()),
                        std::slice::from_ref(&local)
                    );
                }
                if due(&store, &names, now).unwrap() {
                    started.push(secs);
                    let mine = read(take(&store, &names, Need::Collect, now).unwrap());
                    if mine.contains(&"claude".to_string()) {
                        asked.push(secs);
                    }
                }
            }
            (started, asked)
        }
        let without = times(&["claude"]);
        assert_eq!(without.0, [0, 600, 1200, 1800, 2400]);
        assert_eq!(without.0, without.1);
        assert_eq!(times(&["claude", providers::OPENCODE.name]), without);
        assert!(times(&[providers::OPENCODE.name]).0.is_empty());
    }

    #[test]
    fn nobody_asks_a_provider_that_refuses() {
        let (_dir, store) = store();
        let mut now = t(0);
        for mins in [15, 30, 60, 60] {
            assert!(may(&store, Need::Collect, now));
            finish(&store, &reading(false), REFUSED, now).unwrap();
            let until = now + SignedDuration::from_mins(mins);
            assert_eq!(refused_until(&store, "claude", now).unwrap(), Some(until));
            let before = until - SignedDuration::from_secs(1);
            for need in [
                Need::Collect,
                Need::AgentFailed,
                Need::Schedule,
                Need::Swarm,
            ] {
                assert!(!may(&store, need, before), "{need:?}");
            }
            assert!(!due(&store, &["claude".into()], before).unwrap());
            now = until;
        }
        assert!(may(&store, Need::Collect, now));
        finish(&store, &reading(true), None, now).unwrap();
        assert_eq!(refused_until(&store, "claude", now).unwrap(), None);
        now += SignedDuration::from_mins(10);
        assert!(may(&store, Need::Schedule, now));
        finish(&store, &reading(false), REFUSED, now).unwrap();
        let again = now + SignedDuration::from_mins(15);
        assert_eq!(refused_until(&store, "claude", now).unwrap(), Some(again));
    }

    #[test]
    fn the_wait_a_provider_asks_for_counts() {
        let asks = |secs| {
            let retry_after = Some(SignedDuration::from_secs(secs));
            wait(Limited { retry_after }, 3).as_secs()
        };
        assert_eq!(asks(1200), 1200);
        assert_eq!(asks(5), 600);
        assert_eq!(asks(i64::MAX), 24 * 3600);
    }

    #[test]
    fn a_reader_that_died_and_a_clock_set_back_block_nobody_for_long() {
        let (_dir, store) = store();
        assert!(may(&store, Need::Swarm, t(0)));
        wait_for_others(&store, &["claude".into()], t(3), Duration::from_secs(60)).unwrap();
        assert!(may(&store, Need::Collect, t(3)));
        assert!(may(&store, Need::Collect, t(-600)));
    }
}
