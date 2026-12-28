//! The provider the user put first until they switch it off.

use crate::config::{Cell, CellSource, Config, Entry, ModelUse};
use crate::modes;
use crate::providers::is_main;
use crate::store::{StoreError, Tx};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::Path;

const KEY: &str = "priority";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Active {
    pub provider: String,
    pub since: Timestamp,
}

pub fn stored(tx: &Tx<'_>) -> Result<Option<Active>, StoreError> {
    modes::read(tx, KEY)
}

pub fn store(tx: &Tx<'_>, active: Option<&Active>) -> Result<(), StoreError> {
    match active {
        Some(active) => modes::write(tx, KEY, active),
        None => modes::clear(tx, KEY),
    }
}

pub(crate) fn current(tx: &Tx<'_>) -> Result<Option<String>, StoreError> {
    Ok(stored(tx)?.map(|a| a.provider))
}

pub fn now_on(db: &Path) -> Option<String> {
    modes::read_state(db, current).flatten()
}

pub fn applied(cfg: &Config, provider: &str) -> Config {
    let mut out = cfg.clone();
    out.prioritized = cfg
        .providers
        .contains_key(provider)
        .then(|| provider.to_owned());
    out
}

const WEIGHT: i32 = i32::MAX;

pub(crate) fn raised(entry: &Entry) -> bool {
    entry.weight == WEIGHT && entry.prioritize
}

pub(crate) fn provider<'a>(cfg: &'a Config, cell: &Cell) -> Option<&'a str> {
    cell.entries
        .iter()
        .find(|e| raised(e))
        .map(|e| cfg.models[&e.model].provider.as_str())
}

pub(crate) fn raise(cfg: &Config, mut cell: Cell) -> Cell {
    let Some(provider) = cfg.prioritized() else {
        return cell;
    };
    let by_level = cell.source == CellSource::Levels;
    let first_level = cell
        .entries
        .iter()
        .filter(|_| by_level)
        // Backups cannot change which level a main provider star applies to.
        .filter(|e| !is_main(provider) || is_main(&cfg.models[&e.model].provider))
        .max_by_key(|e| e.weight)
        .map(|e| e.level.clone());
    let matches = |e: &Entry| {
        let m = &cfg.models[&e.model];
        m.provider == provider
            && m.model_use == ModelUse::Tasks
            && first_level.as_ref().is_none_or(|level| e.level == *level)
    };
    let rank = |e: &Entry| (e.prioritize, e.weight);
    let Some(best) = cell.entries.iter().filter(|e| matches(e)).map(rank).max() else {
        return cell;
    };
    for e in &mut cell.entries {
        if matches(e) && rank(e) == best {
            e.weight = WEIGHT;
            e.prioritize = true;
        } else if e.weight == WEIGHT {
            e.weight -= 1;
        }
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_YAML;
    use crate::store::Store;

    #[test]
    fn one_provider_stays_on_until_replaced_or_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("swarmyard.db");
        assert_eq!(now_on(&db), None);
        let store_db = Store::open(&db).unwrap();
        for provider in ["codex", "claude"] {
            let active = Active {
                provider: provider.into(),
                since: Timestamp::UNIX_EPOCH,
            };
            store_db.write_tx(|tx| store(tx, Some(&active))).unwrap();
            assert_eq!(store_db.view(stored).unwrap(), Some(active));
            assert_eq!(now_on(&db).as_deref(), Some(provider));
        }
        store_db.write_tx(|tx| store(tx, None)).unwrap();
        assert_eq!(store_db.view(stored).unwrap(), None);
        assert_eq!(now_on(&db), None);
    }

    #[test]
    fn unavailable_providers_and_cells_without_the_provider_keep_their_order() {
        let cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let cell = |cfg: &Config| cfg.cell("exploration", "low").unwrap();
        let mut off = cfg.clone();
        off.providers.get_mut("claude").unwrap().enabled = Some(false);
        let missing = cfg.clone().with_missing(["claude".into()].into());
        for (own, provider) in [(&off, "claude"), (&missing, "claude"), (&cfg, "unknown")] {
            let active = applied(own, provider);
            assert_eq!(active.prioritized(), None);
            assert_eq!(cell(&active), cell(own));
        }
        let active = applied(&cfg, "claude");
        assert_eq!(
            active.cell("image", "low").unwrap(),
            cfg.cell("image", "low").unwrap()
        );
        assert_eq!(
            active.advisor_entries("ultrahard"),
            cfg.advisor_entries("ultrahard")
        );
        assert_eq!(
            active.cell_for("review", "low", "fable", "").unwrap(),
            cfg.cell_for("review", "low", "fable", "").unwrap()
        );
    }

    #[test]
    fn a_missing_light_model_does_not_promote_a_stronger_one() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        cfg.levels
            .get_mut("light")
            .unwrap()
            .retain(|e| e.model != "haiku");
        let active = applied(&cfg, "claude");
        assert_eq!(
            active.cell("exploration", "low").unwrap(),
            cfg.cell("exploration", "low").unwrap()
        );
        assert!(
            active
                .cell("implementation", "low")
                .unwrap()
                .entries
                .iter()
                .any(|e| raised(e) && e.model == "sonnet")
        );
    }

    #[test]
    fn only_the_best_fitting_entries_go_first() {
        let mut cfg = Config::from_yaml(DEFAULT_YAML, "default").unwrap();
        let first = |cfg: &Config, provider: &str, kind: &str| {
            applied(cfg, provider)
                .cell(kind, "low")
                .unwrap()
                .entries
                .into_iter()
                .filter(raised)
                .map(|e| (e.model, e.level))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            first(&cfg, "codex", "exploration"),
            [("luna".into(), "light".into())]
        );
        assert_eq!(
            first(&cfg, "antigravity", "implementation"),
            [
                ("helium".into(), "standard".into()),
                ("neon".into(), "standard".into())
            ]
        );
        cfg.levels
            .get_mut("standard")
            .unwrap()
            .iter_mut()
            .find(|e| e.model == "neon")
            .unwrap()
            .prioritize = true;
        assert_eq!(
            first(&cfg, "antigravity", "implementation"),
            [("neon".into(), "standard".into())]
        );
    }

    #[test]
    fn an_added_backup_does_not_move_the_star_of_a_main_provider() {
        let mut cfg = crate::providers::test_support::added(DEFAULT_YAML, "grok");
        let first = |cfg: &Config, provider: &str, kind: &str| {
            let cell = applied(cfg, provider).cell(kind, "low").unwrap();
            let raised = cell.entries.into_iter().filter(raised);
            raised.map(|e| e.model).collect::<Vec<_>>()
        };
        assert_eq!(first(&cfg, "grok", "implementation"), ["grok-4-7"]);
        assert_eq!(first(&cfg, "grok", "exploration"), ["grok-4-7"]);
        // Without a light model, a star does not promote a stronger one.
        let light = cfg.levels.get_mut("light").unwrap();
        light.retain(|e| e.model != "grok-4-7");
        assert!(first(&cfg, "grok", "exploration").is_empty());

        let standard = cfg.levels.get_mut("standard").unwrap();
        standard.retain(|e| e.model == "grok-4-7");
        assert_eq!(first(&cfg, "claude", "implementation"), ["opus"]);
        assert_eq!(first(&cfg, "grok", "implementation"), ["grok-4-7"]);
    }
}
