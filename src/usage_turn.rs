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
    fn source(self) -> &'static str {
        match self {
            Self::Schedule => "app_timer",
            Self::ScheduledJob => "scheduled_job",
            Self::AppRefresh => "app_refresh",
            Self::Setup => "app_setup",
            Self::Collect => "cli_collect",
            Self::AgentFailed => "agent_failed",
            Self::SwarmStart => "swarm_start",
            Self::Swarm => "swarm",
        }
    }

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
    /// The raw usage endpoint refused to answer before this. Never blocks the CLI check.
    #[serde(default, alias = "until")]
    raw_until: Option<Timestamp>,
    #[serde(default, alias = "refusals")]
    raw_refusals: u32,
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

    fn raw_wait(&self, now: Timestamp) -> Option<Timestamp> {
        self.raw_until.filter(|until| *until > now)
    }
}

/// One provider claimed for reading, and whether raw fallback is allowed now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Claim {
    pub name: String,
    pub allow_raw: bool,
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
    pub fn take(self, store: &Store, names: &[String]) -> Result<Vec<Claim>, StoreError> {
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
                let raw_until = last.as_ref().and_then(|turn| turn.raw_wait(now));
                let allow_raw = raw_until.is_none();
                let turn = Turn {
                    at: now,
                    done: false,
                    good: false,
                    raw_until,
                    raw_refusals: last.map_or(0, |turn| turn.raw_refusals),
                };
                modes::write(tx, &key(name), &turn)?;
                mine.push(Claim {
                    name: name.clone(),
                    allow_raw,
                });
            }
            Ok(mine)
        })
    }

    /// Do not leave waiters blocked when a reader was missing or stopped.
    pub fn give_back_missing(
        self,
        store: &Store,
        claims: &[Claim],
        readings: &[(Reading, Vec<Limited>)],
    ) -> Result<(), StoreError> {
        for claim in claims
            .iter()
            .filter(|claim| !readings.iter().any(|(r, _)| r.provider == claim.name))
        {
            store.write_tx(|tx| {
                let Some(turn) = modes::read::<Turn>(tx, &key(&claim.name))? else {
                    return Ok(());
                };
                if turn.at != self.at || turn.done {
                    return Ok(());
                }
                modes::write(tx, &key(&claim.name), &Turn { done: true, ..turn })
            })?;
        }
        Ok(())
    }

    pub fn finish(
        self,
        store: &Store,
        reading: &Reading,
        limits: &[Limited],
        log_enabled: bool,
        now: Timestamp,
    ) -> Result<(), StoreError> {
        let key = key(&reading.provider);
        store.write_tx(|tx| {
            let Some(mut turn) = modes::read::<Turn>(tx, &key)? else {
                return Ok(());
            };
            // A late refusal still extends the raw wait, but must never
            // close a replacement's turn or shorten an existing cooldown.
            if self.at == turn.at && !turn.done {
                turn.done = true;
                turn.good = reading.status == ReadingStatus::Ok
                    && (reading.windows.iter().any(|w| w.ok) || is_local(&reading.provider));
                if limits.is_empty() && turn.good && turn.raw_wait(now).is_none() {
                    turn.raw_until = None;
                    turn.raw_refusals = 0;
                }
            }
            if !limits.is_empty() {
                // Several accounts can refuse in a single turn. Keep every hint,
                // but advance the backoff just once and honor the longest wait.
                turn.raw_refusals = turn.raw_refusals.saturating_add(1);
                turn.raw_until = limits
                    .iter()
                    .map(|limit| {
                        let until = now + wait(*limit, turn.raw_refusals);
                        match (limit.requests_remaining, limit.requests_reset) {
                            (Some(0), Some(reset)) => until.max(reset.min(now + LONGEST_ASKED)),
                            _ => until,
                        }
                    })
                    .chain(turn.raw_until)
                    .max();
                if log_enabled {
                    for limit in limits {
                        tx.conn().execute(
                            "INSERT INTO usage_refusals(provider, at, source, retry_after_s, retry_at,
                                request_limit, requests_remaining, requests_reset)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            rusqlite::params![
                                reading.provider,
                                now.as_millisecond(),
                                self.need.source(),
                                limit.retry_after.map(|d| d.as_secs()),
                                turn.raw_until.map(|t| t.as_millisecond()),
                                limit.request_limit,
                                limit.requests_remaining,
                                limit.requests_reset.map(|t| t.as_millisecond())
                            ],
                        )?;
                    }
                }
            }
            modes::write(tx, &key, &turn)
        })
    }
}

fn wait(limited: Limited, refusals: u32) -> SignedDuration {
    match limited
        .retry_after
        .filter(|delay| *delay > SignedDuration::ZERO)
    {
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

/// When the provider's raw usage endpoint may be asked again, after it refused.
pub fn raw_refused_until(
    store: &Store,
    name: &str,
    now: Timestamp,
) -> Result<Option<Timestamp>, StoreError> {
    let turn: Option<Turn> = store.view(|tx| modes::read(tx, &key(name)))?;
    Ok(turn.and_then(|turn| turn.raw_wait(now)))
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

    fn claim(store: &Store, need: Need, now: Timestamp) -> Option<Claim> {
        Request::new(need, now)
            .take(store, &["claude".into()])
            .unwrap()
            .into_iter()
            .next()
    }

    fn may(store: &Store, need: Need, now: Timestamp) -> bool {
        claim(store, need, now).is_some()
    }

    const REFUSED: &[Limited] = &[Limited {
        retry_after: None,
        request_limit: None,
        requests_remaining: None,
        requests_reset: None,
    }];

    #[test]
    fn another_provider_being_due_does_not_refresh_claude() {
        let (_dir, store) = store();
        let names = ["codex".to_owned(), "claude".to_owned()];
        assert!(may(&store, Need::AppRefresh, t(0)));
        Request::new(Need::AppRefresh, t(0))
            .finish(&store, &reading(true), &[], true, t(0))
            .unwrap();
        assert!(due(&store, &names, t(3)).unwrap());
        assert_eq!(
            Request::new(Need::Schedule, t(3))
                .take(&store, &names)
                .unwrap()
                .into_iter()
                .map(|c| c.name)
                .collect::<Vec<_>>(),
            ["codex"]
        );
        assert!(!may(&store, Need::ScheduledJob, t(4)));
        assert!(!may(&store, Need::Collect, t(5)));
        assert!(may(&store, Need::AppRefresh, t(5)));
    }

    #[test]
    fn every_refusal_keeps_its_source_and_hint_but_the_longest_wait_wins() {
        let (_dir, store) = store();
        let limits = [
            Limited {
                retry_after: Some(SignedDuration::from_secs(1800)),
                ..Default::default()
            },
            REFUSED[0],
        ];
        for (i, need) in [
            Need::Schedule,
            Need::ScheduledJob,
            Need::Setup,
            Need::AppRefresh,
            Need::Collect,
            Need::SwarmStart,
            Need::Swarm,
            Need::AgentFailed,
        ]
        .into_iter()
        .enumerate()
        {
            let at = t(120 * i as i64);
            assert_eq!(
                claim(&store, need, at),
                Some(Claim {
                    name: "claude".into(),
                    allow_raw: true
                })
            );
            Request::new(need, at)
                .finish(&store, &reading(true), &limits, true, at)
                .unwrap();
            let until = at + SignedDuration::from_mins(30);
            assert_eq!(
                raw_refused_until(&store, "claude", at).unwrap(),
                Some(until)
            );
            let hints = store
                .view(|tx| -> Result<Vec<Option<i64>>, StoreError> {
                    let mut stmt = tx.conn().prepare(
                        "SELECT retry_after_s FROM usage_refusals WHERE provider='claude'
                     AND source=?1 AND at=?2 AND retry_at=?3 ORDER BY rowid",
                    )?;
                    let rows = stmt.query_map(
                        rusqlite::params![
                            need.source(),
                            at.as_millisecond(),
                            until.as_millisecond()
                        ],
                        |row| row.get(0),
                    )?;
                    Ok(rows.collect::<Result<_, _>>()?)
                })
                .unwrap();
            assert_eq!(hints, [Some(1800), None]);
            assert_eq!(
                claim(&store, Need::AppRefresh, until),
                Some(Claim {
                    name: "claude".into(),
                    allow_raw: true
                })
            );
            Request::new(Need::AppRefresh, until)
                .finish(&store, &reading(true), &[], true, until)
                .unwrap();
        }
        let count = || {
            store
                .view(|tx| -> Result<i64, StoreError> {
                    Ok(tx
                        .conn()
                        .query_row("SELECT count(*) FROM usage_refusals", [], |row| row.get(0))?)
                })
                .unwrap()
        };
        assert_eq!(count(), 16);
        crate::usage::prune(&store, t(1441), 1).unwrap();
        assert_eq!(count(), 14);
        crate::usage::clear(&store).unwrap();
        assert!(may(&store, Need::Schedule, t(1500)));
        Request::new(Need::Schedule, t(1500))
            .finish(&store, &reading(false), REFUSED, false, t(1500))
            .unwrap();
        assert_eq!(count(), 0);
        // Raw is delayed, while the CLI check stays available on normal cadence.
        assert_eq!(
            claim(&store, Need::AppRefresh, t(1501)),
            Some(Claim {
                name: "claude".into(),
                allow_raw: false
            })
        );
    }

    #[test]
    fn a_late_429_keeps_its_source_and_cannot_finish_the_replacement() {
        let (_dir, store) = store();
        let slow = Request::new(Need::Collect, t(0));
        let timer = Request::new(Need::Schedule, t(3));
        let names = ["claude".to_owned()];
        let claims = slow.take(&store, &names).unwrap();
        assert_eq!(claims[0].name, "claude");
        assert_eq!(timer.take(&store, &names).unwrap()[0].name, "claude");
        slow.finish(&store, &reading(false), REFUSED, true, t(4))
            .unwrap();
        slow.give_back_missing(&store, &claims, &[]).unwrap();
        let current = store
            .view(|tx| modes::read::<Turn>(tx, &key("claude")))
            .unwrap()
            .unwrap();
        assert_eq!(current.at, timer.at);
        assert!(!current.done);
        let source = store
            .view(|tx| -> Result<String, StoreError> {
                Ok(tx
                    .conn()
                    .query_row("SELECT source FROM usage_refusals", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(source, "cli_collect");
        timer
            .finish(&store, &reading(true), &[], true, t(5))
            .unwrap();
        // Normal AppRefresh cadence (2m) allows CLI check with allow_raw = false.
        assert_eq!(
            claim(&store, Need::AppRefresh, t(18)),
            Some(Claim {
                name: "claude".into(),
                allow_raw: false
            })
        );
        assert_eq!(
            raw_refused_until(&store, "claude", t(6)).unwrap(),
            Some(t(19))
        );
    }

    #[test]
    fn an_intervening_network_error_does_not_restart_the_refusal_count() {
        let (_dir, store) = store();
        for (start, limits, want_after_raw) in [
            (0, REFUSED, false),
            (15, REFUSED, false),
            (45, &[][..], true),
            (47, REFUSED, false),
        ] {
            let press = Request::new(Need::AppRefresh, t(start));
            let got = press.take(&store, &["claude".into()]).unwrap();
            assert_eq!(
                got,
                [Claim {
                    name: "claude".into(),
                    allow_raw: true
                }]
            );
            press
                .finish(&store, &reading(false), limits, true, t(start))
                .unwrap();
            // CLI retry is still allowed immediately after 15s (not blocked by raw 429).
            assert_eq!(
                claim(&store, Need::AppRefresh, t(start + 1)),
                Some(Claim {
                    name: "claude".into(),
                    allow_raw: want_after_raw
                })
            );
            Request::new(Need::AppRefresh, t(start + 1))
                .finish(&store, &reading(false), &[], true, t(start + 1))
                .unwrap();
        }
        assert_eq!(
            raw_refused_until(&store, "claude", t(48)).unwrap(),
            Some(t(107))
        );
    }

    #[test]
    fn spent_request_budget_delays_only_raw_until_reset() {
        let (_dir, store) = store();
        let limits = [Limited {
            request_limit: Some(17),
            requests_remaining: Some(0),
            requests_reset: Some(t(53)),
            ..Default::default()
        }];
        assert!(may(&store, Need::Schedule, t(0)));
        Request::new(Need::Schedule, t(0))
            .finish(&store, &reading(false), &limits, true, t(0))
            .unwrap();
        assert_eq!(
            claim(&store, Need::AppRefresh, t(52)),
            Some(Claim {
                name: "claude".into(),
                allow_raw: false
            })
        );
        Request::new(Need::AppRefresh, t(52))
            .finish(&store, &reading(false), &[], true, t(52))
            .unwrap();
        assert_eq!(
            claim(&store, Need::AppRefresh, t(53)),
            Some(Claim {
                name: "claude".into(),
                allow_raw: true
            })
        );
    }

    #[test]
    fn older_app_state_json_parses_and_delays_only_raw() {
        let (_dir, store) = store();
        let old = serde_json::json!({
            "at": t(0).to_string(),
            "done": true,
            "good": false,
            "until": t(30).to_string(),
            "refusals": 2,
            "recovery": 2
        });
        store
            .write_tx(|tx| modes::write(tx, &key("claude"), &old))
            .unwrap();
        // CLI checks are not delayed by the legacy until/recovery fields.
        assert!(due(&store, &["claude".into()], t(20)).unwrap());
        assert_eq!(
            claim(&store, Need::AppRefresh, t(10)),
            Some(Claim {
                name: "claude".into(),
                allow_raw: false
            })
        );
        assert_eq!(
            raw_refused_until(&store, "claude", t(10)).unwrap(),
            Some(t(30))
        );
        Request::new(Need::AppRefresh, t(10))
            .finish(&store, &reading(true), &[], true, t(10))
            .unwrap();
        // Succeeding via CLI while raw cooldown is active keeps the cooldown and refusal count.
        assert_eq!(
            raw_refused_until(&store, "claude", t(12)).unwrap(),
            Some(t(30))
        );
        assert_eq!(
            claim(&store, Need::AppRefresh, t(30)),
            Some(Claim {
                name: "claude".into(),
                allow_raw: true
            })
        );
        // Even older JSON without recovery still parses.
        let oldest = serde_json::json!({
            "at": t(0).to_string(),
            "done": true,
            "good": false,
            "until": null,
            "refusals": 0
        });
        store
            .write_tx(|tx| modes::write(tx, &key("codex"), &oldest))
            .unwrap();
        assert_eq!(
            Request::new(Need::AppRefresh, t(1))
                .take(&store, &["codex".into()])
                .unwrap(),
            [Claim {
                name: "codex".into(),
                allow_raw: true
            }]
        );
    }

    #[test]
    fn raw_refusal_is_shared_across_processes_and_backs_off_exponentially() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        let proc_a = Store::open(&path).unwrap();
        let proc_b = Store::open(&path).unwrap();

        let mut now = t(0);
        for mins in [15, 30, 60, 60] {
            let taken = claim(&proc_a, Need::AppRefresh, now).unwrap();
            assert!(taken.allow_raw);
            Request::new(Need::AppRefresh, now)
                .finish(&proc_a, &reading(false), REFUSED, true, now)
                .unwrap();
            let until = now + SignedDuration::from_mins(mins);
            assert_eq!(
                raw_refused_until(&proc_b, "claude", now).unwrap(),
                Some(until)
            );
            // Process B can still run CLI checks on normal cadence, with raw disabled.
            let before = until - SignedDuration::from_secs(20);
            assert!(
                due(
                    &proc_b,
                    &["claude".into()],
                    now + SignedDuration::from_mins(20)
                )
                .unwrap()
            );
            assert_eq!(
                claim(&proc_b, Need::AppRefresh, before),
                Some(Claim {
                    name: "claude".into(),
                    allow_raw: false
                })
            );
            Request::new(Need::AppRefresh, before)
                .finish(&proc_b, &reading(false), &[], true, before)
                .unwrap();
            now = until;
        }
        assert_eq!(
            claim(&proc_b, Need::AppRefresh, now),
            Some(Claim {
                name: "claude".into(),
                allow_raw: true
            })
        );
        Request::new(Need::AppRefresh, now)
            .finish(&proc_b, &reading(true), &[], true, now)
            .unwrap();
        assert_eq!(raw_refused_until(&proc_a, "claude", now).unwrap(), None);
        // After a good reading, backoff starts over at 15 minutes.
        now += SignedDuration::from_mins(30);
        assert!(claim(&proc_a, Need::Schedule, now).unwrap().allow_raw);
        Request::new(Need::Schedule, now)
            .finish(&proc_a, &reading(false), REFUSED, true, now)
            .unwrap();
        assert_eq!(
            raw_refused_until(&proc_b, "claude", now).unwrap(),
            Some(now + SignedDuration::from_mins(15))
        );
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
                .finish(&store, &reading(true), &[], true, t(mins))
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
            .finish(&store, &reading(true), &[], true, t(0))
            .unwrap();
        assert!(!may(&store, Need::AppRefresh, t(1)) && !may(&store, Need::AgentFailed, t(1)));
        assert!(may(&store, Need::AppRefresh, t(2)));
        Request::new(Need::AppRefresh, t(2))
            .finish(&store, &reading(false), &[], true, t(2))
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
                let read = |mine: Vec<Claim>| {
                    for claim in &mine {
                        let provider = claim.name.clone();
                        let there = Reading {
                            windows: match is_local(&provider) {
                                true => Vec::new(),
                                false => reading(true).windows,
                            },
                            provider,
                            ..reading(true)
                        };
                        Request::new(Need::Schedule, now)
                            .finish(&store, &there, &[], true, now)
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
                        )
                        .into_iter()
                        .map(|c| c.name)
                        .collect::<Vec<_>>(),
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
                    if mine.iter().any(|c| c.name == "claude") {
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
    fn the_wait_a_provider_asks_for_counts() {
        let asks = |secs| {
            let retry_after = Some(SignedDuration::from_secs(secs));
            wait(
                Limited {
                    retry_after,
                    ..Default::default()
                },
                3,
            )
            .as_secs()
        };
        assert_eq!(asks(1200), 1200);
        assert_eq!(asks(5), 600);
        assert_eq!(asks(0), 3600);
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
