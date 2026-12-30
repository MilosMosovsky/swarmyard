//! Modes: a profile that is on for now, over the user's own settings.
//!
//! The settings file never changes for a mode. Which one is on is kept in the
//! database, and [`applied`] puts it over the settings each time they are read, so
//! every session follows a switch at once and a mode ends by the clock even while
//! the app is closed. Only the app switches modes: no chat tool does, because a
//! higher mode raises what a swarm may use.

use crate::config::{Config, TIERS};
use crate::pace::why::Mode;
use crate::profiles::{self, Limits, Profile};
use crate::store::{Store, StoreError, Tx};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::Path;
use std::sync::LazyLock;

pub const BURN: &str = "burn";
/// Burn always ends by itself, at the latest after this time.
pub const LONGEST_BURN: SignedDuration = SignedDuration::from_hours(48);

const MODE_KEY: &str = "mode";

/// Who switched: what the app did by itself it may also take back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    User,
    App,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Active {
    pub mode: String,
    pub since: Timestamp,
    /// `None` until someone switches. Burn always has an end.
    pub until: Option<Timestamp>,
    pub by: By,
}

impl Active {
    pub fn is_over(&self, now: Timestamp) -> bool {
        self.until.is_some_and(|until| until <= now)
    }

    pub fn is_burn(&self) -> bool {
        self.mode == BURN
    }
}

/// The profiles of the setup, weakest first, then Burn. Burn is no profile: the
/// setup does not offer it and it cannot be saved.
pub fn all() -> &'static [Profile] {
    static MODES: LazyLock<Vec<Profile>> = LazyLock::new(|| {
        let mut modes = profiles::all().to_vec();
        let mut burn = modes.last().expect("a strongest profile").clone();
        burn.id = BURN.into();
        burn.name = "Burn".into();
        burn.about = "Uses as much as it can, for a set time".into();
        burn.limits = Limits {
            at_once: 8,
            agents: 32,
            hours: 4.0,
            weekly_share: 25.0,
        };
        for level in burn.kinds.values_mut() {
            *level = TIERS[(tier(level) + 1).min(TIERS.len() - 1)].to_string();
        }
        modes.push(burn);
        modes
    });
    &MODES
}

/// The place of a mode in [`all`].
pub fn rank(id: &str) -> Option<usize> {
    all().iter().position(|m| m.id == id)
}

fn tier(name: &str) -> usize {
    TIERS.iter().position(|t| *t == name).unwrap_or(0)
}

/// The profile the user's own settings are closest to, by what a swarm may use.
pub fn home(cfg: &Config) -> &'static Profile {
    let own = profiles::of_config(cfg).limits;
    let numbers = |l: &Limits| [l.at_once as f64, l.agents as f64, l.hours, l.weekly_share];
    let distance = |p: &Profile| -> f64 {
        (numbers(&own).iter().zip(numbers(&p.limits)))
            // Capped, so that one unusual number does not decide alone.
            .map(|(a, b)| ((a - b).abs() / b).min(1.0))
            .sum()
    };
    (profiles::all().iter())
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        .expect("there are profiles")
}

/// `cfg` with a mode over it. A lower mode takes nothing up and a higher one
/// takes nothing down, whatever the user set by hand. A lower one also lets each
/// model think a step less. Models chosen for one kind of job stay.
pub fn applied(cfg: &Config, id: &str) -> Config {
    let mut out = cfg.clone();
    let own = rank(&home(cfg).id).unwrap_or(0);
    let Some(wanted) = rank(id).filter(|wanted| *wanted != own) else {
        return out;
    };
    let up = wanted > own;
    let mode = &all()[wanted];
    fn pick<T: PartialOrd>(up: bool, own: T, mode: T) -> T {
        if (mode > own) == up { mode } else { own }
    }
    for (kind, level) in &mut out.kinds {
        if let Some(theirs) = mode.kinds.get(kind) {
            *level = TIERS[pick(up, tier(level), tier(theirs))].to_string();
        }
    }
    let limits = &mut out.swarm.limits;
    limits.at_once = pick(up, limits.at_once, mode.limits.at_once);
    limits.agents = pick(up, limits.agents, mode.limits.agents);
    limits.hours = pick(up, limits.hours, mode.limits.hours);
    out.swarm.weekly_share = pick(up, out.swarm.weekly_share, mode.limits.weekly_share);
    out.think_less(!up);
    out.mode = Mode::from_id(id);
    out
}

/// What `key` was last set to; `None` also when an older version cannot read it.
pub fn read<T: DeserializeOwned>(tx: &Tx<'_>, key: &str) -> Result<Option<T>, StoreError> {
    let found = "SELECT value FROM app_state WHERE key = ?1";
    let text = match tx.conn().query_row(found, [key], |r| r.get::<_, String>(0)) {
        Ok(text) => text,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    Ok(serde_json::from_str(&text).ok())
}

pub fn write<T: Serialize>(tx: &Tx<'_>, key: &str, value: &T) -> Result<(), StoreError> {
    let text = serde_json::to_string(value).map_err(|e| StoreError::Invalid(e.to_string()))?;
    tx.conn().execute(
        "INSERT INTO app_state(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [key, &text],
    )?;
    Ok(())
}

/// The mode last switched on, also when its time is over.
pub fn stored(tx: &Tx<'_>) -> Result<Option<Active>, StoreError> {
    Ok(read::<Active>(tx, MODE_KEY)?.filter(|a| rank(&a.mode).is_some()))
}

/// Switches a mode on, or with `None` back to the user's own settings.
pub fn store(tx: &Tx<'_>, active: Option<&Active>) -> Result<(), StoreError> {
    if let Some(a) = active {
        let limited = (a.until).is_some_and(|u| u.duration_since(a.since) <= LONGEST_BURN);
        if rank(&a.mode).is_none() || (a.is_burn() && !limited) {
            return Err(StoreError::Invalid(format!("not a mode: {a:?}")));
        }
        return write(tx, MODE_KEY, a);
    }
    clear(tx, MODE_KEY)
}

pub(crate) fn clear(tx: &Tx<'_>, key: &str) -> Result<(), StoreError> {
    tx.conn()
        .execute("DELETE FROM app_state WHERE key = ?1", [key])?;
    Ok(())
}

pub(crate) fn current(tx: &Tx<'_>, now: Timestamp) -> Result<Option<String>, StoreError> {
    Ok(stored(tx)?.filter(|a| !a.is_over(now)).map(|a| a.mode))
}

pub(crate) fn read_state<T>(
    db: &Path,
    read: impl FnOnce(&Tx<'_>) -> Result<T, StoreError>,
) -> Option<T> {
    Store::open_read_only_or_empty(db).ok()?.view(read).ok()
}

/// The mode that is on now. A database that is missing, older or busy means the
/// user's own settings: work must not stop for a mode.
pub fn now_on(db: &Path, now: Timestamp) -> Option<String> {
    read_state(db, |tx| current(tx, now)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_YAML;

    fn cfg() -> Config {
        Config::from_yaml(DEFAULT_YAML, "default").unwrap()
    }

    /// The default config with the limits of a profile.
    fn own(id: &str) -> Config {
        let mut cfg = cfg();
        let profile = &all()[rank(id).unwrap()];
        cfg.swarm.limits.at_once = profile.limits.at_once;
        cfg.swarm.limits.agents = profile.limits.agents;
        cfg.swarm.limits.hours = profile.limits.hours;
        cfg.swarm.weekly_share = profile.limits.weekly_share;
        cfg.kinds.clone_from(&profile.kinds);
        cfg
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn burn(since: &str, until: Option<&str>) -> Active {
        Active {
            mode: BURN.into(),
            since: at(since),
            until: until.map(at),
            by: By::User,
        }
    }

    #[test]
    fn burn_is_a_mode_but_never_a_profile() {
        assert_eq!(all().len(), profiles::all().len() + 1);
        assert!(profiles::all().iter().all(|p| p.id != BURN));
        let burn = all().last().unwrap();
        assert_eq!(burn.kinds["mechanical"], "standard");
        assert_eq!(burn.kinds["implementation"], "frontier");
        assert_eq!(burn.kinds["review"], "frontier");
    }

    #[test]
    fn home_is_the_closest_profile() {
        assert_eq!(home(&cfg()).id, "power");
        for profile in profiles::all() {
            assert_eq!(home(&own(&profile.id)).id, profile.id);
        }
    }

    #[test]
    fn every_mode_over_every_profile_is_a_valid_config() {
        for profile in profiles::all() {
            for mode in all() {
                let after = applied(&own(&profile.id), &mode.id);
                let l = after.swarm.limits;
                assert!(l.at_once > 0 && (1..=40).contains(&l.agents));
                assert!((0.5..=6.0).contains(&l.hours));
                for kind in after.kind_names() {
                    for difficulty in ["low", "medium", "ultrahard"] {
                        assert!(!after.cell(&kind, difficulty).unwrap().entries.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn a_lower_mode_takes_nothing_up() {
        let mut mine = own("ultra");
        mine.swarm.limits.hours = 0.5;
        mine.kinds.insert("research".into(), "light".into());
        let less = applied(&mine, "power");
        assert_eq!(less.swarm.limits.hours, 0.5);
        assert_eq!(less.swarm.limits.agents, 14);
        assert_eq!(less.kinds["research"], "light");
        assert_eq!(less.kinds["verification"], "standard");
    }

    #[test]
    fn a_higher_mode_takes_nothing_down() {
        let mut mine = own("power");
        mine.swarm.weekly_share = 40.0;
        mine.kinds.insert("docs".into(), "frontier".into());
        let more = applied(&mine, "ultra");
        assert_eq!(more.swarm.weekly_share, 40.0);
        assert_eq!(more.swarm.limits.at_once, 6);
        assert_eq!(more.kinds["docs"], "frontier");
        assert_eq!(more.kinds["verification"], "frontier");
    }

    #[test]
    fn a_lower_mode_thinks_a_step_less_and_the_own_one_changes_nothing() {
        let mine = own("ultra");
        assert_eq!(applied(&mine, "ultra"), mine);
        let efforts = |cfg: &Config| -> Vec<(String, String)> {
            let cell = cfg.cell("architecture", "medium").unwrap();
            (cell.entries.into_iter().map(|e| (e.model, e.effort))).collect()
        };
        let (before, after) = (efforts(&mine), efforts(&applied(&mine, "power")));
        assert_ne!(before, after);
        assert!(after.iter().all(|(_, e)| e != "low"));
        let same = efforts(&applied(&mine, BURN));
        assert_eq!(before, same);
    }

    #[test]
    fn burn_needs_an_end_and_ends_by_the_clock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("swarmyard.db");
        assert_eq!(now_on(&db, Timestamp::now()), None);
        let store_ = Store::open(&db).unwrap();
        let save = |a: Option<&Active>| store_.write_tx(|tx| store(tx, a));
        let start = "2026-12-19T10:00:00Z";
        assert!(save(Some(&burn(start, None))).is_err());
        assert!(save(Some(&burn(start, Some("2026-12-22T10:00:00Z")))).is_err());

        save(Some(&burn(start, Some("2026-12-19T11:00:00Z")))).unwrap();
        let on = |t: &str| now_on(&db, at(t));
        assert_eq!(on("2026-12-19T10:59:59Z").as_deref(), Some(BURN));
        assert_eq!(on("2026-12-19T11:00:00Z"), None);

        save(None).unwrap();
        assert_eq!(on("2026-12-19T10:30:00Z"), None);
    }

    #[test]
    fn a_mode_of_a_newer_version_is_ignored() {
        let store_ = Store::open_memory().unwrap();
        store_
            .write_tx(|tx| write(tx, MODE_KEY, &"something else"))
            .unwrap();
        assert_eq!(store_.view(stored).unwrap(), None);
    }
}
