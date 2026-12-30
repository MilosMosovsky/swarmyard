//! What the Stats tab reads and saves. The page asks when it needs it; nothing of
//! it is in the snapshot, because a report reads more than every tick should.

use jiff::Zoned;
use std::path::{Path, PathBuf};
use swarmyard::config::Config;
use swarmyard::installed;
use swarmyard::stats::report::{self, Period, Report};
use swarmyard::stats::{prices, record};
use swarmyard::store::Store;

/// The report of one period up to now, in the time zone of this computer, with the
/// newest `pages` pages of runs.
pub fn load(period: &str, provider: Option<&str>, pages: u32) -> Result<Report, String> {
    let cfg = settings_at(&swarmyard::config::default_path(), &installed::path_dirs())?;
    load_at(&database(), &cfg, period, provider, pages, &Zoned::now())
}

fn load_at(
    db: &Path,
    cfg: &Config,
    period: &str,
    provider: Option<&str>,
    pages: u32,
    now: &Zoned,
) -> Result<Report, String> {
    let period = period_of(period)?;
    let store = Store::open_read_only_or_empty(db).map_err(|e| e.to_string())?;
    report::report(&store, cfg, period, provider, pages, now).map_err(|e| e.to_string())
}

/// Saves the model that runs are compared with.
pub fn compare_with(model: &str) -> Result<(), String> {
    compare_with_at(&database(), model)
}

fn compare_with_at(db: &Path, model: &str) -> Result<(), String> {
    if !prices::all().models().iter().any(|m| m.id == model) {
        return Err("Runs can’t be compared with this model.".into());
    }
    let store = Store::open_existing(db).map_err(|e| e.to_string())?;
    store
        .write_tx(|tx| record::set_comparison_model(tx, model))
        .map_err(|e| e.to_string())
}

fn period_of(word: &str) -> Result<Period, String> {
    Period::from_word(word).ok_or_else(|| format!("There is no period {word:?}."))
}

fn database() -> PathBuf {
    swarmyard::store::default_db_path()
}

/// The settings, where a provider without a CLI in these folders is off.
fn settings_at(path: &Path, dirs: &[PathBuf]) -> Result<Config, String> {
    Config::load_or_builtin(path)
        .map(|cfg| cfg.with_missing(installed::missing_in(dirs)))
        .map_err(|e| format!("The settings could not be read: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin() -> Config {
        Config::from_yaml(swarmyard::config::DEFAULT_YAML, "default").unwrap()
    }

    #[test]
    fn without_a_database_there_is_a_report_without_runs_and_no_new_file() {
        let dir = std::env::temp_dir().join(format!("swarmyard-stats-none-{}", std::process::id()));
        let db = dir.join("swarmyard.db");
        let seen = load_at(&db, &builtin(), "day", None, 1, &Zoned::now()).unwrap();
        assert!(seen.recording && seen.agents.iter().all(Option::is_none));
        assert!(seen.work.is_none_or(|w| w.page.runs.is_empty()));
        assert!(compare_with_at(&db, "sol").is_err());
        assert!(!db.exists());
        assert!(load_at(&db, &builtin(), "year", None, 1, &Zoned::now()).is_err());
    }

    #[test]
    fn the_comparison_model_is_there_after_a_restart_and_an_unknown_one_is_opus() {
        let dir = std::env::temp_dir().join(format!("swarmyard-stats-pick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("swarmyard.db");
        drop(Store::open(&db).unwrap());
        // Each call opens the database anew, as after a restart.
        let picked = || {
            let seen = load_at(&db, &builtin(), "week", None, 1, &Zoned::now()).unwrap();
            seen.work.unwrap().comparison.with.id
        };
        assert_eq!(picked(), "opus");
        compare_with_at(&db, "sol").unwrap();
        assert_eq!(picked(), "sol");
        assert!(compare_with_at(&db, "gone").is_err());
        assert_eq!(picked(), "sol");
        let store = Store::open(&db).unwrap();
        store
            .write_tx(|tx| record::set_comparison_model(tx, "gone"))
            .unwrap();
        assert_eq!(picked(), "opus");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_provider_that_is_not_installed_has_no_limit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("swarmyard-stats-one-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, claude) = (dir.join("config.yaml"), dir.join("claude"));
        std::fs::write(&path, swarmyard::config::DEFAULT_YAML).unwrap();
        std::fs::write(&claude, "").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = settings_at(&path, std::slice::from_ref(&dir)).unwrap();
        let seen = load_at(&dir.join("none.db"), &cfg, "day", None, 1, &Zoned::now()).unwrap();
        let named: Vec<_> = seen.limits.iter().map(|l| l.provider.as_str()).collect();
        assert_eq!(named, ["claude"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The words of `pub enum {name}` in `why.rs`, as they are saved.
    fn words_of(name: &str) -> Vec<String> {
        let source = include_str!("../../src/pace/why.rs");
        let body = source.split(&format!("pub enum {name} {{")).nth(1).unwrap();
        let body = body.split("\n}").next().unwrap();
        // Variants are indented by four, their fields by eight.
        let variants = (body.lines())
            .filter_map(|line| line.strip_prefix("    "))
            .filter(|line| line.starts_with(|c: char| c.is_ascii_uppercase()));
        let snake = |variant: &str| {
            let mut word = String::new();
            for c in variant.chars().take_while(|c| c.is_ascii_alphanumeric()) {
                if c.is_ascii_uppercase() && !word.is_empty() {
                    word.push('_');
                }
                word.push(c.to_ascii_lowercase());
            }
            word
        };
        variants.map(snake).collect()
    }

    #[test]
    fn the_page_has_a_sentence_for_every_reason() {
        let page = include_str!("../dist/stats.js");
        for (name, table, some) in [
            ("Scope", "statsScopes", "same_company"),
            ("Cause", "statsCauses", "all_ahead_of_pace"),
            ("Reason", "statsReasons", "five_hour_window"),
        ] {
            let words = words_of(name);
            assert!(words.iter().any(|w| w == some), "{name}: {words:?}");
            let start = format!("const {table} = {{");
            let table = page.split(&start).nth(1).expect(&start);
            let table = table.split("\n};").next().unwrap();
            for word in words {
                assert!(table.contains(&format!("\n  {word}: ")), "{name} {word}");
            }
        }
    }
}
