use super::*;
use crate::store::{SCHEMA_SQL, Store};
use serde_json::json;
use std::time::Instant;

fn now() -> Timestamp {
    "2026-12-18T12:00:00Z".parse().unwrap()
}

fn call(tool: &str, ago_hours: i64, error: Option<&'static str>) -> Call {
    Call {
        at: now() - SignedDuration::from_hours(ago_hours),
        tool: tool.to_string(),
        cli: "claude",
        project: "/work/app".to_string(),
        run_id: None,
        error,
        took: Duration::from_millis(12),
        op: String::new(),
        picks: Vec::new(),
    }
}

fn pick(kind: &str, model: &str, provider: &str) -> Pick {
    Pick {
        kind: kind.into(),
        difficulty: "medium".into(),
        model: model.into(),
        provider: provider.into(),
    }
}

fn file_store(dir: &tempfile::TempDir) -> Store {
    Store::open(dir.path().join("swarmyard.db")).unwrap()
}

#[test]
fn counts_calls_failures_tools_and_picks_of_the_last_days() {
    let log = UsageLog::inline(Store::open_memory().unwrap());
    log.record(call("plan", 1, None));
    let mut planned = call("plan", 2, None);
    planned.picks = vec![
        pick("implementation", "opus", "claude"),
        pick("implementation", "opus", "claude"),
        pick("docs", "sol", "codex"),
    ];
    log.record(planned);
    log.record(call("status", 3, Some("store")));
    log.record(call("status", 4, None));
    log.record(call("status", 5, None));
    // Older than a week: counted for 30 days, not for 7.
    log.record(call("advise", 24 * 10, None));

    let week = log.summary(true, 7, now());
    assert_eq!((week.calls, week.failed), (5, 1));
    assert_eq!(
        week.tools,
        [
            ToolCount {
                tool: "status".into(),
                calls: 3,
                failed: 1
            },
            ToolCount {
                tool: "plan".into(),
                calls: 2,
                failed: 0
            },
        ]
    );
    assert_eq!(
        week.picks,
        [
            PickCount {
                kind: "implementation".into(),
                model: "opus".into(),
                provider: "claude".into(),
                count: 2
            },
            PickCount {
                kind: "docs".into(),
                model: "sol".into(),
                provider: "codex".into(),
                count: 1
            },
        ]
    );
    assert_eq!(week.error, None);
    assert!(week.enabled);
    assert_eq!(log.summary(false, 30, now()).calls, 6);
    assert!(!log.summary(false, 30, now()).enabled);
}

#[test]
fn at_most_fifty_picks_are_shown() {
    let log = UsageLog::inline(Store::open_memory().unwrap());
    let mut big = call("plan", 1, None);
    big.picks = (0..60)
        .map(|i| pick(&format!("kind{i:02}"), "opus", "claude"))
        .collect();
    log.record(big);
    assert_eq!(log.summary(true, 7, now()).picks.len(), MAX_PICKS);
}

#[test]
fn old_records_are_pruned_and_clear_deletes_all() {
    let store = Store::open_memory().unwrap();
    let log = UsageLog::inline(store.clone());
    let mut old = call("plan", 24 * 91, None);
    old.picks = vec![pick("docs", "sol", "codex")];
    log.record(old);
    log.record(call("plan", 24 * 89, None));
    prune(&store, now()).unwrap();
    assert_eq!(log.summary(true, 90, now()).calls, 1);
    let leftovers: i64 = store
        .view::<_, _, StoreError>(|tx| {
            Ok(tx
                .conn()
                .query_row("SELECT COUNT(*) FROM tool_call_picks", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(leftovers, 0, "the picks of a pruned call go with it");

    let mut with_picks = call("plan", 1, None);
    with_picks.picks = vec![pick("docs", "sol", "codex")];
    log.record(with_picks);
    log.clear().unwrap();
    let after = log.summary(true, 90, now());
    assert_eq!(
        (after.calls, after.tools.len(), after.picks.len()),
        (0, 0, 0)
    );
}

#[test]
fn an_error_is_one_word_from_the_list() {
    assert_eq!(error_kind("store"), "store");
    assert_eq!(
        error_kind("could not open /home/me/secret: permission denied"),
        "other"
    );
    assert!(ERROR_KINDS.contains(&"other"));
}

#[test]
fn only_four_fields_of_a_plan_answer_are_kept() {
    let answer = json!({
        "coordinator_token": "TOP-SECRET-COORD",
        "run_id": 7,
        "steps": [
            {"kind": "docs", "difficulty": "low", "model": "sol", "provider": "codex",
             "token": "TOP-SECRET-STEP", "reason": "because of a prompt about secrets",
             "cli_model_id": "gpt", "cell": "docs/low"},
            {"kind": "x".repeat(500), "difficulty": "low", "model": "sol", "provider": "codex"},
            {"kind": "review", "difficulty": "low", "model": "", "provider": ""},
        ],
    });
    let picks = picks_of(&answer);
    assert_eq!(picks.len(), 2, "a step without a model is not a choice");
    assert_eq!(
        picks[0],
        pick("docs", "sol", "codex").with_difficulty("low")
    );
    assert_eq!(picks[1].kind.chars().count(), SHORT);
    let log = UsageLog::inline(Store::open_memory().unwrap());
    let mut c = call("plan", 1, None);
    c.run_id = run_id_of(&answer);
    c.picks = picks;
    log.record(c);
    let stored: String = log
        .store
        .view::<_, _, StoreError>(|tx| {
            Ok(tx.conn().query_row(
                "SELECT (SELECT group_concat(tool || cli || project || op || error_kind, '|') FROM tool_calls) \
                 || (SELECT group_concat(kind || difficulty || model || provider, '|') FROM tool_call_picks)",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    for secret in ["TOP-SECRET", "prompt about secrets", "gpt", "docs/low"] {
        assert!(!stored.contains(secret), "{secret} was stored: {stored}");
    }
}

impl Pick {
    fn with_difficulty(mut self, difficulty: &str) -> Self {
        self.difficulty = difficulty.into();
        self
    }
}

#[test]
fn the_run_comes_from_the_answer() {
    assert_eq!(run_id_of(&json!({"run_id": 4})), Some(4));
    assert_eq!(run_id_of(&json!({"swarm_id": 9, "started": true})), Some(9));
    assert_eq!(run_id_of(&json!({"id": 12, "goal": "g"})), Some(12));
    assert_eq!(run_id_of(&json!({"id": 0})), None);
    assert_eq!(run_id_of(&json!({"settings": []})), None);
}

#[test]
fn the_cli_comes_from_a_short_list_of_names() {
    assert_eq!(cli_of("claude-code"), "claude");
    assert_eq!(cli_of("Codex-MCP-Client"), "codex");
    assert_eq!(cli_of("antigravity"), "antigravity");
    assert_eq!(cli_of("agy"), "antigravity");
    assert_eq!(cli_of("something with /home/me in it"), "");
}

#[test]
fn only_a_known_kind_of_change_is_kept() {
    let args = |op: &str| {
        json!({"edit": {"op": op, "reserve": 20, "provider": "claude"}})
            .as_object()
            .cloned()
    };
    assert_eq!(op_of(args("set_reserve").as_ref()), "set_reserve");
    assert_eq!(op_of(args("set my own secret").as_ref()), "");
    assert_eq!(op_of(None), "");
}

#[test]
fn a_background_write_reaches_the_file_on_its_own_connection() {
    let dir = tempfile::tempdir().unwrap();
    let log = UsageLog::background(file_store(&dir));
    log.record(call("plan", 1, None));
    log.record(call("status", 1, Some("config")));
    log.flush();
    let seen = Store::open_read_only(dir.path().join("swarmyard.db")).unwrap();
    let summary = summary(&seen, true, 7, now());
    assert_eq!((summary.calls, summary.failed), (2, 1));
}

#[test]
fn a_locked_database_costs_the_call_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("swarmyard.db");
    let log = UsageLog::background(Store::open(&path).unwrap());
    // Another process holds the write lock for longer than a write waits.
    let holder = rusqlite::Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let started = Instant::now();
    for _ in 0..3 {
        log.record(call("plan", 1, None));
    }
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "recording waited for the database: {:?}",
        started.elapsed()
    );
    std::thread::sleep(WRITE_PATIENCE + Duration::from_millis(150));
    holder.execute_batch("ROLLBACK").unwrap();
    // The writer gave up on what it could not write and goes on.
    log.record(call("status", 0, None));
    log.flush();
    let seen = Store::open_read_only(&path).unwrap();
    let after = summary(&seen, true, 7, now());
    assert!(after.tools.iter().any(|t| t.tool == "status"), "{after:?}");
    assert!(
        after.calls < 4,
        "a write that timed out was kept: {after:?}"
    );
}

#[test]
fn a_database_without_the_table_reads_as_empty_and_an_older_one_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.db");
    {
        // What a Swarmyard from before the records wrote: version 1, no new tables.
        let conn = rusqlite::Connection::open(&old).unwrap();
        conn.execute_batch(SCHEMA_SQL).unwrap();
    }
    let reader = Store::open_read_only_or_empty(&old).unwrap();
    let empty = summary(&reader, true, 7, now());
    assert_eq!((empty.calls, empty.error.clone()), (0, None));
    assert!(clear(&reader).is_ok(), "nothing to clear is no error");

    // Opening it gives it the tables and keeps user_version at 1.
    let store = Store::open(&old).unwrap();
    UsageLog::inline(store.clone()).record(call("plan", 1, None));
    drop(store);
    let conn = rusqlite::Connection::open(&old).unwrap();
    let version: i32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, crate::store::SCHEMA_VERSION);
    // An older Swarmyard opens the same file and reads what it knows.
    let older = Store::open_read_only(&old).unwrap();
    assert!(
        older
            .view::<_, _, StoreError>(|tx| tx.latest_readings())
            .is_ok()
    );
}

#[test]
fn the_summary_reads_in_plain_words() {
    let log = UsageLog::inline(Store::open_memory().unwrap());
    log.record(call("plan", 1, None));
    let text = describe(&log.summary(false, 7, now()));
    assert!(text.contains("Usage records are off"), "{text}");
    assert!(text.contains("1 tool calls, 0 failed"), "{text}");
    assert!(text.contains("plan"), "{text}");
}

#[test]
fn the_summary_has_the_shape_the_page_reads() {
    let log = UsageLog::inline(Store::open_memory().unwrap());
    let mut c = call("plan", 1, Some("store"));
    c.picks = vec![pick("docs", "sol", "codex")];
    log.record(c);
    let json = serde_json::to_value(log.summary(true, 7, now())).unwrap();
    assert_eq!(
        json,
        json!({
            "enabled": true, "days": 7, "calls": 1, "failed": 1,
            "tools": [{"tool": "plan", "calls": 1, "failed": 1}],
            "picks": [{"kind": "docs", "model": "sol", "provider": "codex", "count": 1}],
            "error": null,
        })
    );
}
