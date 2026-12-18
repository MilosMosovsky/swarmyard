//! `swarmyard usage [--days N] [--json] [--clear]`: what the tool calls of
//! Swarmyard's MCP server were, or delete the records.

use crate::cli::{CliEnv, Flag, parse_flags, resolve_default_db_path};
use crate::store::Store;
use crate::usage::{self, DEFAULT_DAYS, KEEP_DAYS};
use std::io::Write;

const USAGE: &str = "usage: swarmyard usage [--days N] [--json] [--clear]";

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let flags = [Flag::Bool("json"), Flag::Bool("clear"), Flag::Value("days")];
    let set = match parse_flags(env, args, true, &flags) {
        Ok((pos, set)) if pos.is_empty() => set,
        Ok(_) => {
            let _ = writeln!(env.stderr, "{USAGE}");
            return 2;
        }
        Err(code) => return code,
    };
    let days = match set.get("days").map(|d| d.parse::<u32>()) {
        None => DEFAULT_DAYS,
        Some(Ok(d)) if (1..=KEEP_DAYS as u32).contains(&d) => d,
        Some(_) => {
            let _ = writeln!(
                env.stderr,
                "usage: --days takes a number from 1 to {KEEP_DAYS}"
            );
            return 2;
        }
    };
    let db = if env.db_path.as_os_str().is_empty() {
        resolve_default_db_path()
    } else {
        env.db_path.clone()
    };

    if set.contains_key("clear") {
        if !db.exists() {
            let _ = writeln!(env.stdout, "There are no usage records to delete.");
            return 0;
        }
        let cleared = Store::open_existing(&db)
            .map_err(|e| e.to_string())
            .and_then(|store| usage::clear(&store).map_err(|e| e.to_string()));
        return match cleared {
            Ok(()) => {
                let _ = writeln!(env.stdout, "Deleted all usage records.");
                0
            }
            Err(err) => {
                let _ = writeln!(env.stderr, "usage: {err}");
                1
            }
        };
    }

    // Only the switch is needed, so no provider adapters are required here.
    let cfg = match crate::config::Config::load_or_builtin(&env.config_file()) {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = writeln!(env.stderr, "{err}");
            return 1;
        }
    };
    let store = match Store::open_read_only_or_empty(&db) {
        Ok(store) => store,
        Err(err) => {
            let _ = writeln!(env.stderr, "usage: {err}");
            return 1;
        }
    };
    let summary = usage::summary(&store, cfg.usage.enabled, days, (env.now)());
    if set.contains_key("json") {
        let wrote = serde_json::to_writer_pretty(&mut env.stdout, &summary);
        let _ = writeln!(env.stdout);
        return if wrote.is_ok() { 0 } else { 1 };
    }
    let _ = write!(env.stdout, "{}", usage::describe(&summary));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;
    use crate::usage::{Call, UsageLog};
    use jiff::{SignedDuration, Timestamp};
    use std::path::PathBuf;
    use std::time::Duration;

    fn now() -> Timestamp {
        "2026-12-18T12:00:00Z".parse().unwrap()
    }

    struct World {
        dir: tempfile::TempDir,
    }

    impl World {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.yaml"), crate::config::DEFAULT_YAML).unwrap();
            Self { dir }
        }

        fn db(&self) -> PathBuf {
            self.dir.path().join("swarmyard.db")
        }

        fn record(&self, tool: &str, days_ago: i64) {
            let log = UsageLog::inline(Store::open(self.db()).unwrap());
            log.record(Call {
                at: now() - SignedDuration::from_hours(days_ago * 24),
                tool: tool.to_string(),
                cli: "claude",
                project: String::new(),
                run_id: None,
                error: None,
                took: Duration::from_millis(3),
                op: String::new(),
                picks: Vec::new(),
            });
        }

        fn run(&self, args: &str) -> (i32, String, String) {
            let (mut env, out, err) = test_cli_env("");
            env.db_path = self.db();
            env.config_path = self.dir.path().join("config.yaml");
            env.now = std::sync::Arc::new(now);
            let args: Vec<String> = args.split_whitespace().map(String::from).collect();
            let code = run(&mut env, &args);
            (code, out.to_string_lossy(), err.to_string_lossy())
        }
    }

    #[test]
    fn it_reads_the_last_days_in_words_and_as_json() {
        let w = World::new();
        w.record("plan", 1);
        w.record("plan", 2);
        w.record("status", 20);
        let (code, out, _) = w.run("");
        assert_eq!(code, 0);
        assert!(
            out.contains("2 tool calls, 0 failed") && out.contains("plan"),
            "{out}"
        );
        assert!(!out.contains("status"), "{out}");

        let (code, out, _) = w.run("--days 30 --json");
        assert_eq!(code, 0);
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            (json["calls"].as_i64(), json["tools"][0]["tool"].as_str()),
            (Some(3), Some("plan"))
        );
    }

    #[test]
    fn it_reads_a_missing_database_as_empty_and_makes_none() {
        let w = World::new();
        let (code, out, _) = w.run("");
        assert_eq!(code, 0);
        assert!(out.contains("0 tool calls"), "{out}");
        assert!(!w.db().exists(), "reading must not create the database");
        let (code, out, _) = w.run("--clear");
        assert_eq!(code, 0);
        assert!(out.contains("no usage records"), "{out}");
        assert!(!w.db().exists());
    }

    #[test]
    fn clear_deletes_every_record() {
        let w = World::new();
        w.record("plan", 1);
        let (code, out, _) = w.run("--clear");
        assert_eq!((code, out.trim()), (0, "Deleted all usage records."));
        let (_, out, _) = w.run("--days 90");
        assert!(out.contains("0 tool calls"), "{out}");
    }

    #[test]
    fn bad_input_is_refused() {
        let w = World::new();
        for args in [
            "--days 0",
            "--days 91",
            "--days many",
            "extra",
            "--nonsense",
        ] {
            let (code, _, err) = w.run(args);
            assert_eq!(code, 2, "{args}: {err}");
        }
    }
}
