//! Who may ask a provider for its usage now. The app, the scheduled job and every
//! swarm share one reading in the database, so that ten swarms do not ask ten times.

use crate::modes;
use crate::provider::{Reading, ReadingStatus};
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
    ScheduledJob,
    AppRefresh,
    Setup,
    SwarmStart,
    /// `swarmyard collect` (also used by older scheduled jobs).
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
        // The same Claude usage budget can be consumed outside this process.
        // Older scheduled jobs use plain collect, so include those here too.
        if provider == "claude" && !matches!(self, Self::AppRefresh) {
            return SignedDuration::from_mins(20);
        }
        match self {
            Self::Schedule | Self::ScheduledJob => SignedDuration::from_mins(10),
            // Somebody who has just signed in should not have to wait.
            Self::Collect | Self::AppRefresh | Self::Setup | Self::SwarmStart if !good => {
                SignedDuration::from_secs(15)
            }
            Self::Collect
            | Self::AppRefresh
            | Self::Setup
            | Self::SwarmStart
            | Self::AgentFailed => SignedDuration::from_mins(2),
            Self::Swarm => SignedDuration::from_mins(15),
        }
    }
}

/// Longer than any reader takes. After that, its process has ended.
const READING_TAKES: SignedDuration = SignedDuration::from_secs(150);

/// The last time somebody asked one provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Turn {
    at: Timestamp,
    done: bool,
    /// It answered with numbers.
    good: bool,
}

impl Turn {
    fn delay(&self, need: Need, provider: &str) -> SignedDuration {
        let mut age = need.age(self.good || !self.done, provider);
        if !self.done && !is_local(provider) {
            age = READING_TAKES;
        }
        age
    }

    fn is_over(&self, need: Need, now: Timestamp, provider: &str) -> bool {
        // A clock that was set back must not stop the readings.
        self.at > now || now.duration_since(self.at) >= self.delay(need, provider)
    }
}

fn key(provider: &str) -> String {
    format!("usage-turn:{provider}")
}

/// Keep the caller with the request. A slow reader can finish after a new
/// reader has taken over the shared turn.
#[derive(Clone, Copy)]
pub(crate) struct Request {
    need: Need,
    at: Timestamp,
}

impl Request {
    pub fn new(need: Need, at: Timestamp) -> Self {
        Self { need, at }
    }

    /// Those of `names` that the caller has to read now. Nobody else gets them
    /// meanwhile, and the caller tells `finish` what came of it.
    pub fn take(self, store: &Store, names: &[String]) -> Result<Vec<String>, StoreError> {
        let Request { need, at: now } = self;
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
                };
                modes::write(tx, &key(name), &turn)?;
                mine.push(name.clone());
            }
            Ok(mine)
        })
    }

    /// Do not leave waiters blocked when a reader was missing or stopped.
    pub fn give_back_missing(
        self,
        store: &Store,
        names: &[String],
        readings: &[Reading],
    ) -> Result<(), StoreError> {
        for name in names
            .iter()
            .filter(|name| !readings.iter().any(|r| r.provider == **name))
        {
            store.write_tx(|tx| {
                let Some(turn) = modes::read::<Turn>(tx, &key(name))? else {
                    return Ok(());
                };
                if turn.at != self.at || turn.done {
                    return Ok(());
                }
                modes::write(tx, &key(name), &Turn { done: true, ..turn })
            })?;
        }
        Ok(())
    }

    pub fn finish(self, store: &Store, reading: &Reading) -> Result<(), StoreError> {
        let key = key(&reading.provider);
        store.write_tx(|tx| {
            let Some(mut turn) = modes::read::<Turn>(tx, &key)? else {
                return Ok(());
            };
            // A slow reader must never close a replacement's turn.
            if self.at == turn.at && !turn.done {
                turn.done = true;
                turn.good = reading.status == ReadingStatus::Ok
                    && (reading.windows.iter().any(|w| w.ok) || is_local(&reading.provider));
                modes::write(tx, &key, &turn)?;
            }
            Ok(())
        })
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
            login: String::new(),
        }
    }

    fn may(store: &Store, need: Need, now: Timestamp) -> bool {
        !Request::new(need, now)
            .take(store, &["claude".into()])
            .unwrap()
            .is_empty()
    }

    #[test]
    fn another_provider_being_due_does_not_refresh_claude() {
        let (_dir, store) = store();
        let names = ["codex".to_owned(), "claude".to_owned()];
        assert!(may(&store, Need::AppRefresh, t(0)));
        Request::new(Need::AppRefresh, t(0))
            .finish(&store, &reading(true))
            .unwrap();
        assert!(due(&store, &names, t(3)).unwrap());
        assert_eq!(
            Request::new(Need::Schedule, t(3))
                .take(&store, &names)
                .unwrap(),
            ["codex"]
        );
        assert!(!may(&store, Need::ScheduledJob, t(4)));
        assert!(!may(&store, Need::Collect, t(5)));
        assert!(may(&store, Need::AppRefresh, t(5)));
    }

    #[test]
    fn a_late_finish_cannot_close_the_replacement() {
        let (_dir, store) = store();
        let slow = Request::new(Need::Collect, t(0));
        let timer = Request::new(Need::Schedule, t(3));
        let names = ["claude".to_owned()];
        let taken = slow.take(&store, &names).unwrap();
        assert_eq!(taken, ["claude"]);
        assert_eq!(timer.take(&store, &names).unwrap(), ["claude"]);
        slow.finish(&store, &reading(false)).unwrap();
        slow.give_back_missing(&store, &taken, &[]).unwrap();
        let current = store
            .view(|tx| modes::read::<Turn>(tx, &key("claude")))
            .unwrap()
            .unwrap();
        assert_eq!(current.at, timer.at);
        assert!(!current.done);
        timer.finish(&store, &reading(true)).unwrap();
        assert!(may(&store, Need::AppRefresh, t(18)));
    }

    #[test]
    fn older_app_state_json_with_removed_raw_fields_still_parses() {
        let (_dir, store) = store();
        for (provider, json) in [
            (
                "claude",
                serde_json::json!({
                    "at": t(0).to_string(),
                    "done": true,
                    "good": false,
                    "raw_until": t(30).to_string(),
                    "raw_refusals": 2,
                }),
            ),
            (
                "codex",
                serde_json::json!({
                    "at": t(0).to_string(),
                    "done": true,
                    "good": false,
                    "until": t(30).to_string(),
                    "refusals": 2,
                    "recovery": 2,
                }),
            ),
        ] {
            store
                .write_tx(|tx| modes::write(tx, &key(provider), &json))
                .unwrap();
            assert!(due(&store, &[provider.into()], t(20)).unwrap());
            assert_eq!(
                Request::new(Need::AppRefresh, t(1))
                    .take(&store, &[provider.into()])
                    .unwrap(),
                [provider]
            );
        }
    }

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
        for mins in [0, 20, 40] {
            assert!(may(&store, Need::Schedule, t(mins)));
            Request::new(Need::Schedule, t(mins))
                .finish(&store, &reading(true))
                .unwrap();
            assert!(!may(&store, Need::Schedule, t(mins + 9)));
            assert!(!may(&store, Need::Swarm, t(mins + 10)));
        }
        assert!(!may(&store, Need::Swarm, t(59)));
        assert!(may(&store, Need::Swarm, t(60)));
    }

    #[test]
    fn a_refresh_after_a_failure_does_not_have_to_wait() {
        let (_dir, store) = store();
        assert!(may(&store, Need::Collect, t(0)));
        Request::new(Need::Collect, t(0))
            .finish(&store, &reading(true))
            .unwrap();
        assert!(!may(&store, Need::AppRefresh, t(1)) && !may(&store, Need::AgentFailed, t(1)));
        assert!(may(&store, Need::AppRefresh, t(2)));
        Request::new(Need::AppRefresh, t(2))
            .finish(&store, &reading(false))
            .unwrap();
        assert!(!may(&store, Need::AgentFailed, t(3)));
        assert!(may(&store, Need::AppRefresh, t(3)));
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
                        let there = Reading {
                            windows: match is_local(provider) {
                                true => Vec::new(),
                                false => reading(true).windows,
                            },
                            provider: provider.clone(),
                            ..reading(true)
                        };
                        Request::new(Need::Schedule, now)
                            .finish(&store, &there)
                            .unwrap();
                    }
                    mine
                };
                // Somebody plans work and needs the local server.
                if names.contains(&local) {
                    let alone = std::slice::from_ref(&local);
                    assert_eq!(
                        read(
                            Request::new(Need::Collect, now)
                                .take(&store, alone)
                                .unwrap()
                        ),
                        std::slice::from_ref(&local)
                    );
                }
                if due(&store, &names, now).unwrap() {
                    started.push(secs);
                    let mine = read(
                        Request::new(Need::Schedule, now)
                            .take(&store, &names)
                            .unwrap(),
                    );
                    if mine.iter().any(|name| name == "claude") {
                        asked.push(secs);
                    }
                }
            }
            (started, asked)
        }
        let without = times(&["claude"]);
        assert_eq!(without.0, [0, 1200, 2400]);
        assert_eq!(without.0, without.1);
        assert_eq!(times(&["claude", providers::OPENCODE.name]), without);
        assert!(times(&[providers::OPENCODE.name]).0.is_empty());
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
