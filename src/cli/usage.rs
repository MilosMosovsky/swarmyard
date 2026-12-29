//! `swarmyard usage [--days N] [--json] [--clear]`: what the local log holds,
//! or delete it; `swarmyard usage export`: write it to one file to read or send.

use crate::cli::{CliEnv, Flag, parse_flags, resolve_default_db_path};
use crate::config::{Config, KEEP_DAYS_RANGE};
use crate::store::Store;
use crate::usage::export::{ExportOptions, export};
use crate::usage::{self, DEFAULT_DAYS};
use serde_json::{Map, Value, json};
use std::io::Write;
use std::path::PathBuf;

const USAGE: &str = "usage: swarmyard usage [--days N] [--json] [--clear]\n       \
                     swarmyard usage export [--out FILE] [--days N] [--no-text] [--note TEXT]";

fn days_of(env: &mut CliEnv, given: Option<&String>, default: u32) -> Result<u32, i32> {
    let most = *KEEP_DAYS_RANGE.end();
    match given.map(|d| d.parse::<u32>()) {
        None => Ok(default),
        Some(Ok(d)) if (1..=most).contains(&d) => Ok(d),
        Some(_) => {
            let _ = writeln!(env.stderr, "usage: --days takes a number from 1 to {most}");
            Err(2)
        }
    }
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    if args.first().map(String::as_str) == Some("export") {
        return run_export(env, &args[1..]);
    }
    let flags = [Flag::Bool("json"), Flag::Bool("clear"), Flag::Value("days")];
    let set = match parse_flags(env, args, true, &flags) {
        Ok((pos, set)) if pos.is_empty() => set,
        Ok(_) => {
            let _ = writeln!(env.stderr, "{USAGE}");
            return 2;
        }
        Err(code) => return code,
    };
    let days = match days_of(env, set.get("days"), DEFAULT_DAYS) {
        Ok(days) => days,
        Err(code) => return code,
    };
    let db = db_of(env);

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

    // Only the settings are needed, so no provider adapters are required here.
    let cfg = match Config::load_or_builtin(&env.config_file()) {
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
    let summary = usage::summary(&store, &cfg.usage, days, (env.now)());
    if set.contains_key("json") {
        let wrote = serde_json::to_writer_pretty(&mut env.stdout, &summary);
        let _ = writeln!(env.stdout);
        return if wrote.is_ok() { 0 } else { 1 };
    }
    let _ = write!(env.stdout, "{}", usage::describe(&summary));
    0
}

fn db_of(env: &CliEnv) -> PathBuf {
    if env.db_path.as_os_str().is_empty() {
        resolve_default_db_path()
    } else {
        env.db_path.clone()
    }
}

/// The task kinds of the config, each marked when Swarmyard does not ship it.
fn kinds_of(cfg: &Config) -> Value {
    let shipped = Config::from_yaml(crate::config::DEFAULT_YAML, "default")
        .map(|d| d.kind_names())
        .unwrap_or_default();
    let kinds = cfg.kind_names().into_iter().map(|kind| {
        let own = !shipped.contains(&kind);
        json!({"kind": kind, "own": own})
    });
    Value::Array(kinds.collect())
}

fn run_export(env: &mut CliEnv, args: &[String]) -> i32 {
    let flags = [
        Flag::Value("out"),
        Flag::Value("days"),
        Flag::Bool("no-text"),
        Flag::Value("note"),
    ];
    let set = match parse_flags(env, args, true, &flags) {
        Ok((pos, set)) if pos.is_empty() => set,
        Ok(_) => {
            let _ = writeln!(env.stderr, "{USAGE}");
            return 2;
        }
        Err(code) => return code,
    };
    let cfg = match Config::load_or_builtin(&env.config_file()) {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = writeln!(env.stderr, "{err}");
            return 1;
        }
    };
    let days = match days_of(env, set.get("days"), cfg.usage.days()) {
        Ok(days) => days,
        Err(code) => return code,
    };
    let now = (env.now)();
    let out = match set.get("out") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(format!(
            "swarmyard-log-{}.jsonl",
            now.strftime("%Y-%m-%d-%H%M")
        )),
    };
    let store = match Store::open_read_only_or_empty(db_of(env)) {
        Ok(store) => store,
        Err(err) => {
            let _ = writeln!(env.stderr, "usage export: {err}");
            return 1;
        }
    };
    let mut meta = Map::new();
    meta.insert("version".into(), json!(env!("CARGO_PKG_VERSION")));
    meta.insert("os".into(), json!(std::env::consts::OS));
    meta.insert("kinds".into(), kinds_of(&cfg));
    if let Some(note) = set.get("note").filter(|n| !n.trim().is_empty()) {
        meta.insert("note".into(), json!(note));
    }
    let opts = ExportOptions {
        days,
        texts: !set.contains_key("no-text"),
        home: std::env::var("HOME").ok(),
        meta,
        now,
    };
    let written = std::fs::File::create(&out)
        .map_err(|e| e.to_string())
        .and_then(|file| {
            let mut file = std::io::BufWriter::new(file);
            export(&store, &mut file, &opts).map_err(|e| e.to_string())
        });
    match written {
        Ok(counts) => {
            let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let _ = writeln!(
                env.stdout,
                "Wrote {} tool calls, {} questions to the advisor, {} swarms and {} attempts to run an agent of the last {days} days to {} ({}).",
                counts.calls,
                counts.advice,
                counts.swarms,
                counts.attempts,
                out.display(),
                usage::size_text(size),
            );
            if opts.texts {
                let _ = writeln!(
                    env.stdout,
                    "It holds what your agents asked and answered, with tokens hidden and your home folder as ~. \
                     Read it before you send it, or export with --no-text."
                );
            }
            0
        }
        Err(err) => {
            let _ = writeln!(env.stderr, "usage export: {err}");
            1
        }
    }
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
                unknown_kinds: Vec::new(),
                texts: None,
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
    fn export_writes_one_file_with_the_kinds_and_the_note() {
        let w = World::new();
        w.record("plan", 1);
        w.record("status", 200);
        let out_file = w.dir.path().join("log.jsonl");
        let (mut env, out, err) = test_cli_env("");
        env.db_path = w.db();
        env.config_path = w.dir.path().join("config.yaml");
        env.now = std::sync::Arc::new(now);
        let args: Vec<String> = [
            "export",
            "--out",
            out_file.to_str().unwrap(),
            "--note",
            "plan picked haiku for reviews",
        ]
        .map(String::from)
        .to_vec();
        let code = run(&mut env, &args);
        let (out, err) = (out.to_string_lossy(), err.to_string_lossy());
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("Wrote 1 tool calls"), "kept 90 days: {out}");
        assert!(out.contains("Read it before you send it"), "{out}");
        let text = std::fs::read_to_string(&out_file).unwrap();
        let meta: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(meta["note"], "plan picked haiku for reviews");
        assert!(
            (meta["kinds"].as_array().unwrap().iter())
                .any(|k| k["kind"] == "docs" && k["own"] == false),
            "{meta}"
        );
        assert_eq!(text.lines().count(), 2);

        let (code, _, err) = w.run("export --days 0");
        assert_eq!(code, 2, "{err}");
    }

    #[test]
    fn bad_input_is_refused() {
        let w = World::new();
        for args in [
            "--days 0",
            "--days 3651",
            "--days many",
            "extra",
            "--nonsense",
        ] {
            let (code, _, err) = w.run(args);
            assert_eq!(code, 2, "{args}: {err}");
        }
    }
}
