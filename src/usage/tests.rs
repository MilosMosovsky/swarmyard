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
        unknown_kinds: Vec::new(),
        texts: None,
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

    let week = log.summary(&crate::config::UsageConfig::default(), 7, now());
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
    assert_eq!(
        log.summary(
            &crate::config::UsageConfig {
                enabled: false,
                ..Default::default()
            },
            30,
            now()
        )
        .calls,
        6
    );
    assert!(
        !log.summary(
            &crate::config::UsageConfig {
                enabled: false,
                ..Default::default()
            },
            30,
            now()
        )
        .enabled
    );
}

#[test]
fn only_the_cli_limits_picks_to_fifty() {
    let log = UsageLog::inline(Store::open_memory().unwrap());
    let mut big = call("plan", 1, None);
    big.picks = (0..60)
        .map(|i| pick(&format!("kind{i:02}"), "opus", "claude"))
        .collect();
    log.record(big);
    let full = activity(&log.store, &crate::config::UsageConfig::default(), 7, now());
    assert_eq!(full.picks.len(), 60);
    assert_eq!(
        log.summary(&crate::config::UsageConfig::default(), 7, now())
            .picks
            .len(),
        MAX_PICKS
    );
}

#[test]
fn old_records_are_pruned_and_clear_deletes_all() {
    let store = Store::open_memory().unwrap();
    let log = UsageLog::inline(store.clone());
    let mut old = call("plan", 24 * 91, None);
    old.picks = vec![pick("docs", "sol", "codex")];
    log.record(old);
    log.record(call("plan", 24 * 89, None));
    prune(&store, now(), 90).unwrap();
    assert_eq!(
        log.summary(&crate::config::UsageConfig::default(), 90, now())
            .calls,
        1
    );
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
    let after = log.summary(&crate::config::UsageConfig::default(), 90, now());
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
    assert_eq!(cli_of(Host::of_client("claude-code")), "claude");
    assert_eq!(cli_of(Host::of_client("Codex-MCP-Client")), "codex");
    assert_eq!(cli_of(Host::of_client("antigravity")), "antigravity");
    assert_eq!(cli_of(Host::of_client("agy")), "antigravity");
    assert_eq!(cli_of(Host::of_client("something with /home/me in it")), "");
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
    let summary = summary(&seen, &crate::config::UsageConfig::default(), 7, now());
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
    // Until the writer gave up on all three, however slow this computer is.
    log.flush();
    holder.execute_batch("ROLLBACK").unwrap();
    // And it goes on with the next one.
    log.record(call("status", 0, None));
    log.flush();
    let seen = Store::open_read_only(&path).unwrap();
    let after = summary(&seen, &crate::config::UsageConfig::default(), 7, now());
    let tools: Vec<&str> = after.tools.iter().map(|t| t.tool.as_str()).collect();
    assert_eq!(tools, ["status"], "{after:?}");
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
    let empty = summary(&reader, &crate::config::UsageConfig::default(), 7, now());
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
    let text = describe(&log.summary(
        &crate::config::UsageConfig {
            enabled: false,
            ..Default::default()
        },
        7,
        now(),
    ));
    assert!(
        text.contains("The log is off; what it holds is kept 90 days"),
        "{text}"
    );
    assert!(text.contains("1 tool calls, 0 failed"), "{text}");
    assert!(text.contains("plan"), "{text}");
}

#[test]
fn the_summary_has_the_shape_the_page_reads() {
    let log = UsageLog::inline(Store::open_memory().unwrap());
    let mut c = call("plan", 1, Some("store"));
    c.picks = vec![pick("docs", "sol", "codex")];
    log.record(c);
    let json = serde_json::to_value(log.summary(&crate::config::UsageConfig::default(), 7, now()))
        .unwrap();
    assert_eq!(
        json,
        json!({
            "enabled": true, "text": true, "keep_days": 90, "db_bytes": 0,
            "days": 7, "calls": 1, "failed": 1,
            "tools": [{"tool": "plan", "calls": 1, "failed": 1}],
            "picks": [{"kind": "docs", "model": "sol", "provider": "codex", "count": 1}],
            "texts": 0, "unknown_kinds": [],
            "error": null,
        })
    );
}

#[test]
fn every_token_is_hidden_wherever_it_appears() {
    let request = json!({
        "token": "STEP-TOKEN-123456",
        "question": "why does [swarmyard run=4 step=2 token=HEADER-TOKEN-1] fail? job_id=JOB-77",
        "nested": [{"coordinator_token": "COORD-TOKEN-ABCDEF", "api_key": "sk-live-xyz"}],
        "prompt": "keep this text",
    });
    let answer = json!({
        "steps": [{"token": "WORKER-TOKEN-999999", "prompt": "header token=WORKER-TOKEN-999999 ok"}],
        "said": "STEP-TOKEN-123456 was echoed back",
    });
    let texts = texts_of(
        request.as_object(),
        Some(&answer),
        Some("refused COORD-TOKEN-ABCDEF"),
    );
    let all = format!("{}{}{}", texts.request, texts.answer, texts.error);
    for secret in [
        "STEP-TOKEN-123456",
        "HEADER-TOKEN-1",
        "JOB-77",
        "COORD-TOKEN-ABCDEF",
        "sk-live-xyz",
        "WORKER-TOKEN-999999",
    ] {
        assert!(!all.contains(secret), "{secret} leaked: {all}");
    }
    assert!(
        all.contains("keep this text") && all.contains("[hidden]"),
        "{all}"
    );
    assert!(texts.error.starts_with("refused"), "{}", texts.error);
}

#[test]
fn a_long_text_is_cut() {
    let long = "x".repeat(MAX_TEXT * 2);
    let texts = texts_of(None, Some(&json!(long)), None);
    assert!(texts.answer.chars().count() < MAX_TEXT + 20);
    assert!(texts.answer.ends_with("…[cut]"));
}

#[test]
fn the_kinds_of_a_plan_or_a_swarm_are_found() {
    let plan = json!({"steps": [{"kind": "docs"}, {"kind": "review"}, {"kind": "docs"}]});
    assert_eq!(kinds_named(plan.as_object()), ["docs", "review"]);
    let swarm = json!({"plan": {"goal": "g", "steps": [{"id": "a", "kind": "translation-qa"}]}});
    assert_eq!(kinds_named(swarm.as_object()), ["translation-qa"]);
    assert!(kinds_named(json!({"kind": "loose"}).as_object()).is_empty());
}

fn advise_job(store: &Store, key: &str, state: &str, days_ago: i64) {
    let at = (now() - SignedDuration::from_hours(24 * days_ago)).as_millisecond();
    store
        .write_tx(|tx| {
            tx.conn().execute(
                "INSERT INTO advise_jobs(job_key, model, state, question, rationale, evidence, answer, created_at) \
                 VALUES (?1, 'opus', ?2, 'Is X safe?', 'unsure', '[]', 'Yes, because Y.', ?3)",
                params![key, state, at],
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

fn count(store: &Store, table: &str) -> i64 {
    store
        .view::<_, _, StoreError>(|tx| {
            Ok(tx
                .conn()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?)
        })
        .unwrap()
}

#[test]
fn the_log_is_kept_as_many_days_as_the_user_says() {
    let store = Store::open_memory().unwrap();
    let log = UsageLog::inline(store.clone());
    for days in [1, 20, 40] {
        let mut c = call("plan", 24 * days, None);
        c.unknown_kinds = vec!["odd".into()];
        c.texts = Some(Texts {
            request: "{}".into(),
            ..Texts::default()
        });
        log.record(c);
    }
    advise_job(&store, "old-done", "done", 40);
    advise_job(&store, "old-running", "running", 40);
    advise_job(&store, "new-done", "done", 1);

    prune(&store, now(), 30).unwrap();
    for table in ["tool_calls", "call_texts", "call_unknown_kinds"] {
        assert_eq!(count(&store, table), 2, "{table}");
    }
    assert_eq!(
        count(&store, "advise_jobs"),
        2,
        "an unfinished question stays"
    );

    clear(&store).unwrap();
    for table in ["tool_calls", "call_texts", "call_unknown_kinds"] {
        assert_eq!(count(&store, table), 0, "{table}");
    }
}

#[test]
fn the_summary_names_unknown_kinds_texts_and_the_size() {
    let dir = tempfile::tempdir().unwrap();
    let store = file_store(&dir);
    let log = UsageLog::inline(store.clone());
    let mut c = call("plan", 1, Some("bad_input"));
    c.unknown_kinds = vec!["translation-qa".into()];
    c.texts = Some(Texts::default());
    log.record(c);
    let s = summary(&store, &crate::config::UsageConfig::default(), 7, now());
    assert_eq!(s.texts, 1);
    assert_eq!(
        s.unknown_kinds,
        [KindCount {
            kind: "translation-qa".into(),
            calls: 1
        }]
    );
    assert!(s.db_bytes > 0);
    let text = describe(&s);
    assert!(text.contains("translation-qa"), "{text}");
    assert!(text.contains("KB") || text.contains("MB"), "{text}");
}

fn exported(store: &Store, texts: bool) -> Vec<Value> {
    let mut meta = Map::new();
    meta.insert("note".into(), json!("from /Users/someone/work"));
    let opts = export::ExportOptions {
        days: 30,
        texts,
        home: Some("/Users/someone".into()),
        meta,
        now: now(),
    };
    let mut out = Vec::new();
    export::export(store, &mut out, &opts).unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn an_export_is_one_line_each_with_the_home_folder_as_a_tilde() {
    let store = Store::open_memory().unwrap();
    let log = UsageLog::inline(store.clone());
    let mut c = call("plan", 2, None);
    c.project = "/Users/someone/work/app".into();
    c.picks = vec![pick("docs", "sol", "codex")];
    c.unknown_kinds = vec!["translation-qa".into()];
    c.texts = Some(texts_of(
        json!({"steps": [{"kind": "docs", "prompt": "write the guide"}], "token": "TOKEN-ABCDEFG"})
            .as_object(),
        Some(&json!({"steps": [{"model": "sol"}]})),
        None,
    ));
    log.record(c);
    log.record(call("status", 24 * 60, None));
    advise_job(&store, "job", "done", 1);

    let lines = exported(&store, true);
    assert_eq!(
        lines.len(),
        3,
        "meta, one call in 30 days, one advice: {lines:?}"
    );
    assert_eq!(lines[0]["type"], "meta");
    assert_eq!(lines[0]["texts"], true);
    assert_eq!(lines[0]["note"], "from ~/work");
    let call = &lines[1];
    assert_eq!(call["type"], "call");
    assert_eq!(call["project"], "~/work/app");
    assert_eq!(call["picks"][0]["model"], "sol");
    assert_eq!(call["unknown_kinds"], json!(["translation-qa"]));
    assert_eq!(call["request"]["steps"][0]["prompt"], "write the guide");
    assert_eq!(call["request"]["token"], "[hidden]");
    assert_eq!(lines[2]["type"], "advice");
    assert_eq!(lines[2]["question"], "Is X safe?");
    assert_eq!(lines[2]["answer"], "Yes, because Y.");

    let bare = exported(&store, false);
    let all = serde_json::to_string(&bare).unwrap();
    for said in ["write the guide", "Is X safe?", "Yes, because Y."] {
        assert!(
            !all.contains(said),
            "{said} in an export without texts: {all}"
        );
    }
    assert_eq!(bare[1]["picks"][0]["kind"], "docs", "what was chosen stays");
}

#[test]
fn attempts_follow_the_retention_the_clear_and_the_export() {
    use crate::pace::why::{Cause, Reason, Why};
    use crate::runner::tokens::{Counts, Tokens};
    use crate::stats::{Outcome, record};

    let store = Store::open_memory().unwrap();
    let mut chosen = crate::pace::Assignment {
        kind: "docs".into(),
        difficulty: "low".into(),
        cell: String::new(),
        model: "sol".into(),
        cli_model_id: "gpt-6.2-sol".into(),
        effort: "medium".into(),
        wrapper: String::new(),
        provider: "codex".into(),
        reason: "a sentence".into(),
        warning: String::new(),
        fallback: false,
        unavailable: false,
        why: Why {
            cause: Cause::MostUnused,
            ..Why::default()
        },
    };
    chosen.why.pass_over("claude", Reason::CannotEdit);
    let days_ago = |days: i64| now() - SignedDuration::from_hours(24 * days);
    let add = |chosen_at, started: Option<Timestamp>| {
        store
            .write_tx::<_, _, StoreError>(|tx| {
                let new = record::NewAttempt {
                    owner: record::Owner::Plan { run: 7, agent: 9 },
                    number: 1,
                    chosen: &chosen,
                    at: chosen_at,
                };
                record::create(tx, &crate::config::UsageConfig::default(), &new).unwrap();
                if let Some(at) = started {
                    let id = record::start_planned(tx, 9, record::Starter::Exec, at).unwrap();
                    let used = Counts {
                        input: 5,
                        output: 2,
                        ..Counts::default()
                    };
                    let tokens = Tokens::complete([("gpt-6.2-sol".to_string(), used)].into());
                    record::save_tokens(tx, id, &tokens, at);
                    record::end(tx, id, Outcome::Done, at);
                }
                Ok(())
            })
            .unwrap();
    };
    add(days_ago(40), Some(days_ago(40)));
    // Its start counts, not its choice.
    add(days_ago(31), Some(days_ago(29)));
    // Never started.
    add(days_ago(35), None);
    add(days_ago(1), None);

    let lines = exported(&store, false);
    assert_eq!(lines.len(), 3, "{lines:?}");
    let run = &lines[1];
    assert_eq!(run["type"], "attempt");
    assert_eq!(
        (&run["source"], &run["outcome"]),
        (&json!("exec"), &json!("done"))
    );
    assert_eq!(run["why"]["cause"], "most_unused");
    assert_eq!(run["why"]["passed_over"][0]["reason"]["is"], "cannot_edit");
    assert_eq!(run["counted"], "complete");
    assert_eq!(
        run["tokens"],
        json!([{"model_id": "gpt-6.2-sol", "input": 5, "cache_read": 0, "cache_write": 0,
                "cache_write_long": 0, "output": 2, "largest_prompt": null}])
    );
    assert_eq!(
        (&lines[2]["started_at"], &lines[2]["source"]),
        (&Value::Null, &json!("plan"))
    );
    assert!(
        !serde_json::to_string(&lines)
            .unwrap()
            .contains("a sentence")
    );

    prune(&store, now(), 30).unwrap();
    assert_eq!(count(&store, "attempts"), 2);
    assert_eq!(count(&store, "attempt_tokens"), 1);
    clear(&store).unwrap();
    assert_eq!(count(&store, "attempts"), 0);
    assert_eq!(count(&store, "attempt_tokens"), 0);
}

/// The first look after an update, before anything of the new version wrote.
#[test]
fn a_database_of_the_version_before_is_exported_pruned_and_cleared() {
    let old = || {
        let store = Store::open_memory().unwrap();
        let log = UsageLog::inline(store.clone());
        let mut c = call("plan", 2, None);
        c.picks = vec![pick("docs", "sol", "codex")];
        log.record(c);
        log.record(call("status", 24 * 60, None));
        store
            .write_tx(|tx| -> Result<_, StoreError> {
                tx.conn().execute_batch(
                    "DROP TABLE call_texts; DROP TABLE call_unknown_kinds; \
                     DROP TABLE attempt_tokens; DROP TABLE attempts;",
                )?;
                Ok(())
            })
            .unwrap();
        store
    };

    let lines = exported(&old(), true);
    assert_eq!(lines.len(), 2, "meta and the call of this month: {lines:?}");
    assert_eq!(lines[1]["tool"], "plan");
    assert_eq!(lines[1]["picks"][0]["model"], "sol");

    let store = old();
    prune(&store, now(), 30).unwrap();
    assert_eq!(count(&store, "tool_calls"), 1);

    let store = old();
    clear(&store).unwrap();
    assert_eq!(count(&store, "tool_calls"), 0);
}

#[test]
fn new_databases_omit_usage_refusals_and_existing_ones_stay_open_and_cleanable() {
    let dir = tempfile::tempdir().unwrap();
    let fresh_path = dir.path().join("fresh.db");
    let fresh = Store::open(&fresh_path).unwrap();
    let has_table = |store: &Store| {
        store
            .view(|tx| -> Result<bool, StoreError> {
                let mut stmt = tx.conn().prepare(
                    "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'usage_refusals'",
                )?;
                Ok(stmt.exists([])?)
            })
            .unwrap()
    };
    assert!(!has_table(&fresh));
    prune(&fresh, now(), 30).unwrap();
    clear(&fresh).unwrap();

    // An older database with `usage_refusals` opens cleanly, keeps the table for
    // older processes, and still lets `prune` and `clear` empty its rows.
    let legacy_path = dir.path().join("legacy.db");
    let legacy = Store::open(&legacy_path).unwrap();
    legacy
        .write_tx(|tx| -> Result<(), StoreError> {
            tx.conn().execute_batch(
                "CREATE TABLE usage_refusals (
                    provider TEXT NOT NULL,
                    at INTEGER NOT NULL,
                    source TEXT NOT NULL,
                    retry_after_s INTEGER,
                    retry_at INTEGER NOT NULL,
                    request_limit INTEGER,
                    requests_remaining INTEGER,
                    requests_reset INTEGER
                );",
            )?;
            let old_at = (now() - SignedDuration::from_hours(40 * 24)).as_millisecond();
            let recent_at = (now() - SignedDuration::from_hours(2 * 24)).as_millisecond();
            for at in [old_at, recent_at] {
                tx.conn().execute(
                    "INSERT INTO usage_refusals(provider, at, source, retry_at)
                     VALUES ('claude', ?1, 'app_timer', ?1)",
                    rusqlite::params![at],
                )?;
            }
            Ok(())
        })
        .unwrap();
    drop(legacy);

    let reopened = Store::open(&legacy_path).unwrap();
    assert!(has_table(&reopened));
    assert_eq!(count(&reopened, "usage_refusals"), 2);
    prune(&reopened, now(), 30).unwrap();
    assert_eq!(count(&reopened, "usage_refusals"), 1);
    clear(&reopened).unwrap();
    assert_eq!(count(&reopened, "usage_refusals"), 0);
    assert!(has_table(&reopened));
}
