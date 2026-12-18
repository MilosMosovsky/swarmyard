//! What the popup shows of the usage records, and the way to delete them.

use jiff::Timestamp;
use std::path::Path;
use swarmyard::store::Store;
use swarmyard::usage::{self, DEFAULT_DAYS, Summary};

/// Counts of the last week. Cheap: one aggregate read of an indexed table,
/// done when the minute poll or a change of the config reads everything, never
/// every second. A missing database reads as no records.
pub fn load(enabled: bool) -> Summary {
    load_at(
        &swarmyard::store::default_db_path(),
        enabled,
        Timestamp::now(),
    )
}

fn load_at(path: &Path, enabled: bool, now: Timestamp) -> Summary {
    match Store::open_read_only_or_empty(path) {
        Ok(store) => usage::summary(&store, enabled, DEFAULT_DAYS, now),
        Err(err) => Summary {
            enabled,
            days: DEFAULT_DAYS,
            calls: 0,
            failed: 0,
            tools: Vec::new(),
            picks: Vec::new(),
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
        });
    }

    #[test]
    fn a_missing_database_is_no_records_and_stays_missing() {
        let dir = TempDir::new("missing");
        let path = dir.0.join("swarmyard.db");
        let seen = load_at(&path, true, Timestamp::now());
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
        let seen = load_at(&path, false, Timestamp::now());
        assert_eq!((seen.calls, seen.days, seen.enabled), (2, 7, false));
        assert_eq!(seen.tools[0].tool, "plan");
        clear_at(&path).unwrap();
        assert_eq!(load_at(&path, true, Timestamp::now()).calls, 0);
    }
}
