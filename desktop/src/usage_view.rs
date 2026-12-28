//! What the popup shows of the local log, and the ways to export or delete it.

use jiff::Timestamp;
use serde_json::{Map, json};
use std::path::{Path, PathBuf};
use swarmyard::config::UsageConfig;
use swarmyard::store::Store;
use swarmyard::usage::export::{ExportOptions, export};
use swarmyard::usage::{self, DEFAULT_DAYS, Summary};

/// Counts of the last week. Cheap: aggregate reads of indexed tables, done
/// when the minute poll or a change of the config reads everything, never
/// every second. A missing database reads as no records.
pub fn load(settings: &UsageConfig) -> Summary {
    load_at(
        &swarmyard::store::default_db_path(),
        settings,
        Timestamp::now(),
    )
}

fn load_at(path: &Path, settings: &UsageConfig, now: Timestamp) -> Summary {
    match Store::open_read_only_or_empty(path) {
        Ok(store) => usage::activity(&store, settings, DEFAULT_DAYS, now),
        Err(err) => Summary {
            enabled: settings.enabled,
            text: settings.keeps_text(),
            keep_days: settings.days(),
            db_bytes: 0,
            days: DEFAULT_DAYS,
            calls: 0,
            failed: 0,
            tools: Vec::new(),
            picks: Vec::new(),
            texts: 0,
            unknown_kinds: Vec::new(),
            error: Some(format!("The usage records could not be read: {err}")),
        },
    }
}

/// Deletes every record. The error is a sentence for the user.
pub fn clear() -> Result<(), String> {
    clear_at(&swarmyard::store::default_db_path())
}

fn clear_at(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let store =
        Store::open_existing(path).map_err(|e| format!("Deleting the records failed: {e}"))?;
    usage::clear(&store).map_err(|e| format!("Deleting the records failed: {e}"))
}

/// Writes the log of the days it is kept to a new file on the Desktop, shows it
/// in the Finder, and gives its path.
pub fn export_to_desktop() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "Your home folder is unknown.".to_string())?;
    let cfg = swarmyard::config::Config::load_or_builtin(&swarmyard::config::default_path())
        .map_err(|e| format!("The settings could not be read: {e}"))?;
    let now = Timestamp::now();
    let folder = Path::new(&home).join("Desktop");
    let name = format!("swarmyard-log-{}.jsonl", now.strftime("%Y-%m-%d-%H%M%S"));
    let path = export_at(
        &swarmyard::store::default_db_path(),
        &folder.join(name),
        &cfg,
        &home,
        now,
    )?;
    reveal(&path);
    Ok(path)
}

fn export_at(
    db: &Path,
    out: &Path,
    cfg: &swarmyard::config::Config,
    home: &str,
    now: Timestamp,
) -> Result<PathBuf, String> {
    let store = Store::open_read_only_or_empty(db)
        .map_err(|e| format!("The log could not be read: {e}"))?;
    let shipped = swarmyard::config::Config::from_yaml(swarmyard::config::DEFAULT_YAML, "default")
        .map(|d| d.kind_names())
        .unwrap_or_default();
    let kinds: Vec<_> = (cfg.kind_names().into_iter())
        .map(|kind| json!({"own": !shipped.contains(&kind), "kind": kind}))
        .collect();
    let mut meta = Map::new();
    meta.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    meta.insert("os".into(), json!(std::env::consts::OS));
    meta.insert("kinds".into(), json!(kinds));
    let opts = ExportOptions {
        days: cfg.usage.days(),
        texts: true,
        home: Some(home.to_string()),
        meta,
        now,
    };
    // A new file only: an export never writes over one.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(|e| format!("The file could not be made: {e}"))?;
    let mut file = std::io::BufWriter::new(file);
    export(&store, &mut file, &opts).map_err(|e| format!("Exporting failed: {e}"))?;
    Ok(out.to_path_buf())
}

fn reveal(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg(path)
        .status();
    #[cfg(not(target_os = "macos"))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;
    use swarmyard::usage::{Call, UsageLog};

    /// A folder of its own under the system temp folder, removed afterwards.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "swarmyard-usage-view-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn record(store: &Store, tool: &str) {
        UsageLog::inline(store.clone()).record(Call {
            at: Timestamp::now(),
            tool: tool.to_string(),
            cli: "claude",
            project: String::new(),
            run_id: None,
            error: None,
            took: Duration::ZERO,
            op: String::new(),
            picks: Vec::new(),
            unknown_kinds: vec!["translation-qa".to_string()],
            texts: Some(swarmyard::usage::texts_of(
                serde_json::json!({"prompt": "write it", "token": "SECRET-TOKEN-1"}).as_object(),
                None,
                None,
            )),
        });
    }

    #[test]
    fn a_missing_database_is_no_records_and_stays_missing() {
        let dir = TempDir::new("missing");
        let path = dir.0.join("swarmyard.db");
        let seen = load_at(&path, &UsageConfig::default(), Timestamp::now());
        assert_eq!(
            (seen.calls, seen.error.clone(), seen.enabled),
            (0, None, true)
        );
        assert!(!path.exists());
        assert!(clear_at(&path).is_ok());
        assert!(!path.exists());
    }

    #[test]
    fn it_reads_the_last_week_and_clear_empties_it() {
        let dir = TempDir::new("week");
        let path = dir.0.join("swarmyard.db");
        let store = Store::open(&path).unwrap();
        record(&store, "plan");
        record(&store, "plan");
        let seen = load_at(
            &path,
            &UsageConfig {
                enabled: false,
                ..Default::default()
            },
            Timestamp::now(),
        );
        assert_eq!((seen.calls, seen.days, seen.enabled), (2, 7, false));
        assert_eq!(seen.tools[0].tool, "plan");
        assert_eq!(seen.unknown_kinds[0].kind, "translation-qa");
        assert!(seen.db_bytes > 0);
        clear_at(&path).unwrap();
        assert_eq!(
            load_at(&path, &UsageConfig::default(), Timestamp::now()).calls,
            0
        );
    }

    #[test]
    fn an_export_is_a_new_file_with_the_home_folder_as_a_tilde() {
        let dir = TempDir::new("export");
        let path = dir.0.join("swarmyard.db");
        let store = Store::open(&path).unwrap();
        record(&store, "plan");
        let cfg =
            swarmyard::config::Config::from_yaml(swarmyard::config::DEFAULT_YAML, "t").unwrap();
        let out = dir.0.join("log.jsonl");
        let home = dir.0.display().to_string();
        export_at(&path, &out, &cfg, &home, Timestamp::now()).unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.contains("write it") && !text.contains("SECRET-TOKEN-1"),
            "{text}"
        );
        assert!(!text.contains(&home), "{text}");
        assert!(
            export_at(&path, &out, &cfg, &home, Timestamp::now()).is_err(),
            "an export never writes over a file"
        );
    }
}
