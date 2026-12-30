use super::*;
use crate::pace::why::Cause;
use crate::store::{SCHEMA_SQL, SCHEMA_VERSION};
use std::time::{Duration, Instant};

const RUN: i64 = 3;
const AGENT: i64 = 5;
const PLAN: Owner = Owner::Plan {
    run: RUN,
    agent: AGENT,
};
const SWARM: Owner = Owner::Swarm {
    run: RUN,
    agent: AGENT,
};

const AGAIN: ExecAgain<'static> = ExecAgain {
    run: RUN,
    agent: AGENT,
    provider: "claude",
    model: "opus",
    cli_model_id: "opus",
    effort: "high",
    at: Timestamp::constant(1_798_000_002, 0),
};

fn at(second: i64) -> Timestamp {
    Timestamp::from_second(1_798_000_000 + second).unwrap()
}

fn chosen(provider: &str, model: &str, cli_model_id: &str) -> Assignment {
    Assignment {
        kind: "review".into(),
        difficulty: "medium".into(),
        cell: String::new(),
        model: model.into(),
        cli_model_id: cli_model_id.into(),
        effort: "high".into(),
        wrapper: String::new(),
        provider: provider.into(),
        reason: String::new(),
        warning: String::new(),
        fallback: false,
        unavailable: false,
        why: Why {
            cause: Cause::Priority,
            ..Why::default()
        },
    }
}

fn write<T>(store: &Store, f: impl FnOnce(&Tx<'_>) -> T) -> T {
    store.write_tx(|tx| Ok::<_, StoreError>(f(tx))).unwrap()
}

fn add_with(store: &Store, owner: Owner, chosen: &Assignment) -> Option<AttemptId> {
    let new = NewAttempt {
        owner,
        number: 1,
        chosen,
        at: at(0),
    };
    write(store, |tx| create(tx, &UsageConfig::default(), &new))
}

fn add(store: &Store, owner: Owner) -> AttemptId {
    add_with(store, owner, &chosen("claude", "opus", "claude-opus-5-6")).unwrap()
}

fn input(n: u64) -> Counts {
    Counts {
        input: n,
        ..Counts::default()
    }
}

fn models(list: &[(&str, u64)]) -> BTreeMap<String, Counts> {
    (list.iter())
        .map(|(id, n)| (id.to_string(), input(*n)))
        .collect()
}

/// Model and input of each stored count.
fn counted(store: &Store, id: AttemptId) -> Vec<(String, i64)> {
    store
        .view::<_, _, StoreError>(|tx| {
            let mut stmt = tx.conn().prepare(
                "SELECT model_id, input FROM attempt_tokens WHERE attempt_id = ?1 ORDER BY 1",
            )?;
            let rows = stmt.query_map([id.0], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

/// Source, start and end in seconds after `at(0)`, and outcome.
type State = (String, Option<i64>, Option<i64>, Option<String>);

fn state(store: &Store, id: AttemptId) -> State {
    let after = |ms: Option<i64>| ms.map(|ms| ms / 1000 - at(0).as_second());
    store
        .view::<_, _, StoreError>(|tx| {
            Ok(tx.conn().query_row(
                "SELECT source, started_at, ended_at, outcome FROM attempts WHERE id = ?1",
                [id.0],
                |r| Ok((r.get(0)?, after(r.get(1)?), after(r.get(2)?), r.get(3)?)),
            )?)
        })
        .unwrap()
}

fn is(source: &str, started: Option<i64>, ended: Option<i64>, outcome: Option<&str>) -> State {
    (source.into(), started, ended, outcome.map(String::from))
}

fn one<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    store
        .view::<_, _, StoreError>(|tx| Ok(tx.conn().query_row(sql, [], |r| r.get(0))?))
        .unwrap()
}

fn advise_job(store: &Store, created: Timestamp) -> i64 {
    write(store, |tx| {
        tx.conn()
            .execute(
                "INSERT INTO advise_jobs(job_key, model, state, question, evidence, created_at) \
                 VALUES ('job', 'opus', 'done', 'q', 'e', ?1)",
                [created.as_millisecond()],
            )
            .unwrap();
        tx.conn().last_insert_rowid()
    })
}

/// A database of a version before Stats, which nobody gave the new tables.
fn old_database(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("old.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(SCHEMA_SQL).unwrap();
    path
}

#[test]
fn an_existing_database_gains_the_tables_and_keeps_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = old_database(&dir);
    let store = Store::open(&path).unwrap();
    add(&store, SWARM);
    assert_eq!(one::<i64>(&store, "SELECT COUNT(*) FROM attempts"), 1);
    assert_eq!(one::<i32>(&store, "PRAGMA user_version"), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 1);
}

#[test]
fn without_the_tables_every_call_succeeds_and_the_caller_keeps_its_work() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_existing(old_database(&dir)).unwrap();
    let id = AttemptId(1);
    let tokens = Tokens::complete(models(&[("claude-opus-5-6", 1)]));
    let opus = chosen("claude", "opus", "opus");
    assert_eq!(add_with(&store, SWARM, &opus), None);
    write(&store, |tx| {
        tx.set_cursor("cell", "before").unwrap();
        start(tx, id, at(1));
        assert_eq!(start_planned(tx, AGENT, Starter::Native, at(1)), None);
        let log = UsageConfig::default();
        assert_eq!(create_again(tx, &log, &AGAIN), None);
        assert_eq!(newest_native(tx, AGENT), None);
        assert_eq!(of_advice(tx, 1), None);
        save_tokens(tx, id, &tokens, at(1));
        end(tx, id, Outcome::Done, at(1));
        end_open(tx, OpenRows::Swarm { run: RUN }, Outcome::Stopped, at(1));
        assert_eq!(comparison_model(tx), None);
    });
    assert!(briefly(&store, |tx| save_tokens(tx, id, &tokens, at(1))).is_some());
    let kept = store.view(|tx| tx.cursor("cell")).unwrap();
    assert_eq!(kept.as_deref(), Some("before"));

    let mut out = Vec::new();
    let opts = crate::usage::export::ExportOptions {
        days: 30,
        texts: true,
        home: None,
        meta: serde_json::Map::new(),
        now: at(0),
    };
    let exported = crate::usage::export::export(&store, &mut out, &opts).unwrap();
    assert_eq!(exported.attempts, 0);
    crate::usage::prune(&store, at(0), 1).unwrap();
    crate::usage::clear(&store).unwrap();
}

#[test]
fn an_old_question_to_the_advisor_takes_its_attempt_and_tokens_along() {
    let store = Store::open_memory().unwrap();
    let job = advise_job(&store, at(-86_400 * 40));
    let owner = Owner::Advice {
        job,
        run: None,
        asker: None,
    };
    // Its own time is new, so only the job can take it along.
    let id = add(&store, owner);
    write(&store, |tx| {
        assert_eq!(of_advice(tx, job), Some(id));
        start(tx, id, at(1));
        save_tokens(tx, id, &Tokens::partial(models(&[("m", 4)])), at(2));
    });
    assert_eq!(counted(&store, id).len(), 1);
    crate::usage::prune(&store, at(0), 30).unwrap();
    assert_eq!(one::<i64>(&store, "SELECT COUNT(*) FROM attempts"), 0);
    assert_eq!(one::<i64>(&store, "SELECT COUNT(*) FROM attempt_tokens"), 0);
}

#[test]
fn late_tokens_after_a_clear_reach_no_later_attempt() {
    let store = Store::open_memory().unwrap();
    let old = add(&store, SWARM);
    crate::usage::clear(&store).unwrap();
    let new = add(&store, SWARM);
    write(&store, |tx| {
        save_tokens(tx, old, &Tokens::complete(models(&[("m", 9)])), at(1));
        end(tx, old, Outcome::Done, at(1));
    });
    assert_eq!(counted(&store, new), []);
    assert_eq!(state(&store, new), is("swarm", None, None, None));
    assert_eq!(one::<i64>(&store, "SELECT COUNT(*) FROM attempt_tokens"), 0);
}

#[test]
fn a_failing_insert_keeps_the_counts_and_the_rest_of_the_transaction() {
    let store = Store::open_memory().unwrap();
    let id = add(&store, SWARM);
    let first = Tokens::partial(models(&[("a", 1), ("b", 2)]));
    write(&store, |tx| {
        save_tokens(tx, id, &first, at(1));
        tx.conn()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON attempt_tokens WHEN NEW.model_id = 'd' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END",
            )
            .unwrap();
    });
    write(&store, |tx| {
        tx.set_cursor("cell", "kept").unwrap();
        let next = Tokens::complete(models(&[("c", 5), ("d", 6)]));
        save_tokens(tx, id, &next, at(2));
    });
    assert_eq!(counted(&store, id), [("a".into(), 1), ("b".into(), 2)]);
    let coverage: String = one(&store, "SELECT tokens FROM attempts");
    assert_eq!(coverage, "partial");
    let kept = store.view(|tx| tx.cursor("cell")).unwrap();
    assert_eq!(kept.as_deref(), Some("kept"));
}

#[test]
fn a_save_replaces_all_models_and_partial_never_replaces_complete() {
    let store = Store::open_memory().unwrap();
    let id = add(&store, SWARM);
    let save = |tokens: Tokens| write(&store, |tx| save_tokens(tx, id, &tokens, at(1)));
    save(Tokens::partial(models(&[("live-name", 1)])));
    save(Tokens::default());
    assert_eq!(counted(&store, id), [("live-name".into(), 1)]);
    save(Tokens::complete(models(&[("final-name", 7)])));
    save(Tokens::complete(models(&[("final-name", 7)])));
    save(Tokens::partial(models(&[("live-name", 3)])));
    assert_eq!(counted(&store, id), [("final-name".into(), 7)]);
    let coverage: String = one(&store, "SELECT tokens FROM attempts");
    assert_eq!(coverage, "complete");
}

#[test]
fn a_model_id_that_could_be_a_path_or_a_text_is_not_stored() {
    let store = Store::open_memory().unwrap();
    let long = "x".repeat(500);
    let bad = ["/models/me/secret.gguf", "two words", long.as_str()];
    for id in bad {
        let row = add_with(&store, SWARM, &chosen("claude", "opus", id)).unwrap();
        let tokens = Tokens::partial(models(&[(id, 2), ("claude-opus-5-6[1m]", 3)]));
        write(&store, |tx| save_tokens(tx, row, &tokens, at(1)));
        assert_eq!(
            counted(&store, row),
            [("claude-opus-5-6[1m]".into(), 3), (UNNAMED.into(), 2)]
        );
    }
    let sql = "SELECT COUNT(*) FROM attempts WHERE cli_model_id = 'unnamed'";
    assert_eq!(one::<i64>(&store, sql), 3);
    // The name in the config would be the ID of a model with a price.
    let priced = |id| crate::stats::prices::all().of_cli_model(id).is_some();
    assert!(priced("opus") && !priced(UNNAMED));

    // IDs that end up under one name add up, and a local ID is never kept.
    let local = chosen(crate::providers::OPENCODE.name, "small", "qwen3:8b");
    let row = add_with(&store, SWARM, &local).unwrap();
    let tokens = Tokens::partial(models(&[("qwen3:8b", 2), ("/models/q", 3)]));
    write(&store, |tx| save_tokens(tx, row, &tokens, at(1)));
    assert_eq!(counted(&store, row), [("small".into(), 5)]);

    // The name in the config cannot be stored either.
    let row = add_with(&store, SWARM, &chosen("claude", "a/b", "c/d")).unwrap();
    write(&store, |tx| {
        save_tokens(tx, row, &Tokens::partial(models(&[("c/d", 1)])), at(1));
        assert!(set_comparison_model(tx, "a/b").is_err());
    });
    assert_eq!(counted(&store, row), [(UNNAMED.into(), 1)]);
}

#[test]
fn a_locked_database_costs_a_live_save_a_moment_and_the_caller_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("swarmyard.db");
    let store = Store::open(&path).unwrap();
    let id = add(&store, SWARM);
    let holder = Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let live = || {
        briefly(&store, |tx| {
            save_tokens(tx, id, &Tokens::partial(models(&[("m", 1)])), at(1));
        })
    };
    let started = Instant::now();
    assert_eq!(live(), None);
    // The store itself waits 10 seconds. The rest is room for a busy computer.
    assert!(started.elapsed() < WRITE_PATIENCE + Duration::from_secs(4));
    assert_eq!(WRITE_PATIENCE, Duration::from_millis(250));
    holder.execute_batch("ROLLBACK").unwrap();
    assert_eq!(live(), Some(()));
    assert_eq!(counted(&store, id), [("m".into(), 1)]);
}

#[test]
fn with_recording_off_no_row_is_added_and_an_open_one_still_ends() {
    let store = Store::open_memory().unwrap();
    let open = add(&store, SWARM);
    let off = UsageConfig {
        enabled: false,
        ..UsageConfig::default()
    };
    let opus = chosen("claude", "opus", "opus");
    let new = NewAttempt {
        owner: SWARM,
        number: 2,
        chosen: &opus,
        at: at(0),
    };
    write(&store, |tx| {
        assert_eq!(create(tx, &off, &new), None);
        assert_eq!(create_again(tx, &off, &AGAIN), None);
        start(tx, open, at(1));
        end(tx, open, Outcome::TimedOut, at(2));
    });
    assert_eq!(one::<i64>(&store, "SELECT COUNT(*) FROM attempts"), 1);
    assert_eq!(
        state(&store, open),
        is("swarm", Some(1), Some(2), Some("timed_out"))
    );
}

#[test]
fn an_attempt_starts_and_ends_once_unless_a_native_agent_goes_on() {
    let store = Store::open_memory().unwrap();
    let swarm = add(&store, SWARM);
    let refused = add(&store, SWARM);
    write(&store, |tx| {
        for second in [1, 2] {
            start(tx, swarm, at(second));
        }
        end(tx, swarm, Outcome::Failed, at(3));
        end(tx, swarm, Outcome::Done, at(4));
        start(tx, swarm, at(5));
        end(tx, refused, Outcome::Refused, at(3));
        start(tx, refused, at(5));
    });
    assert_eq!(
        state(&store, swarm),
        is("swarm", Some(1), Some(3), Some("failed"))
    );
    assert_eq!(
        state(&store, refused),
        is("swarm", None, Some(3), Some("refused"))
    );

    let planned = add(&store, PLAN);
    write(&store, |tx| {
        // Only whoever starts it makes it a run.
        start(tx, planned, at(1));
        assert_eq!(newest_native(tx, AGENT), None);
        let native = start_planned(tx, AGENT, Starter::Native, at(2));
        assert_eq!(native, Some(planned));
        assert_eq!(start_planned(tx, AGENT, Starter::Native, at(3)), None);
        end(tx, planned, Outcome::Done, at(4));
        let ended = Native {
            id: planned,
            ended: true,
        };
        assert_eq!(newest_native(tx, AGENT), Some(ended));
        start(tx, planned, at(5));
        assert_eq!(newest_native(tx, AGENT).map(|n| n.ended), Some(false));
        end(tx, planned, Outcome::Done, at(6));
    });
    assert_eq!(
        state(&store, planned),
        is("native", Some(2), Some(6), Some("done"))
    );
}

#[test]
fn a_hook_finds_no_row_of_another_way_of_running() {
    let store = Store::open_memory().unwrap();
    let swarm = add(&store, SWARM);
    let first = add(&store, PLAN);
    let second = write(&store, |tx| {
        let exec = start_planned(tx, AGENT, Starter::Exec, at(1));
        assert_eq!(exec, Some(first));
        // A second `exec` finds nothing planned and adds a row of its own.
        assert_eq!(start_planned(tx, AGENT, Starter::Exec, at(2)), None);
        let second = create_again(tx, &UsageConfig::default(), &AGAIN).unwrap();
        start(tx, second, at(2));
        assert_eq!(newest_native(tx, AGENT), None);
        end_open(tx, OpenRows::Native { run: RUN }, Outcome::Done, at(3));
        end_open(tx, OpenRows::Swarm { run: RUN + 1 }, Outcome::Done, at(3));
        second
    });
    for (id, source, started) in [(first, "exec", 1), (second, "exec", 2)] {
        assert_eq!(state(&store, id), is(source, Some(started), None, None));
    }
    assert_eq!(state(&store, swarm), is("swarm", None, None, None));
    write(&store, |tx| {
        end_open(
            tx,
            OpenRows::Swarm { run: RUN },
            Outcome::Interrupted,
            at(4),
        );
    });
    assert_eq!(
        state(&store, swarm),
        is("swarm", None, Some(4), Some("interrupted"))
    );
    assert_eq!(state(&store, second), is("exec", Some(2), None, None));
}

#[test]
fn a_worker_ends_only_its_own_open_row_of_a_swarm() {
    let store = Store::open_memory().unwrap();
    let ended = add(&store, SWARM);
    write(&store, |tx| end(tx, ended, Outcome::TimedOut, at(1)));
    let planned = add(&store, PLAN);
    let open = add(&store, SWARM);
    let of = |agent| {
        write(&store, |tx| {
            end_open(tx, OpenRows::Worker { agent }, Outcome::Done, at(2));
        });
    };
    of(AGENT + 1);
    assert_eq!(state(&store, open), is("swarm", None, None, None));
    of(AGENT);
    assert_eq!(
        state(&store, open),
        is("swarm", None, Some(2), Some("done"))
    );
    assert_eq!(
        state(&store, ended),
        is("swarm", None, Some(1), Some("timed_out"))
    );
    assert_eq!(state(&store, planned), is("plan", None, None, None));
}

#[test]
fn the_reason_and_the_comparison_model_read_back() {
    let store = Store::open_memory().unwrap();
    add(&store, SWARM);
    let why: String = one(&store, "SELECT why_json FROM attempts");
    let why: Why = serde_json::from_str(&why).unwrap();
    assert_eq!(why.cause, Cause::Priority);
    write(&store, |tx| {
        assert_eq!(comparison_model(tx), None);
        set_comparison_model(tx, "claude-opus-5-6").unwrap();
    });
    crate::usage::clear(&store).unwrap();
    let picked = write(&store, comparison_model);
    assert_eq!(picked.as_deref(), Some("claude-opus-5-6"));
}

/// Number, kind, difficulty and cause of a row.
fn choice(store: &Store, id: AttemptId) -> (i64, String, String, Cause) {
    store
        .view::<_, _, StoreError>(|tx| {
            Ok(tx.conn().query_row(
                "SELECT number, kind, difficulty, why_json FROM attempts WHERE id = ?1",
                [id.0],
                |r| {
                    let why: Why = serde_json::from_str(&r.get::<_, String>(3)?).unwrap();
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, why.cause))
                },
            )?)
        })
        .unwrap()
}

#[test]
fn a_repeated_exec_copies_the_choice_and_nothing_that_happened() {
    let store = Store::open_memory().unwrap();
    let first = add(&store, PLAN);
    write(&store, |tx| {
        start_planned(tx, AGENT, Starter::Exec, at(1));
        save_tokens(tx, first, &Tokens::complete(models(&[("m", 8)])), at(1));
        end(tx, first, Outcome::Failed, at(1));
    });
    // The agent also asked for advice, which was another choice.
    let mut advisor = chosen("codex", "sol", "gpt-6.2-sol");
    advisor.kind = "advise".into();
    advisor.why = Why::default();
    let asked = Owner::Advice {
        job: advise_job(&store, at(0)),
        run: Some(RUN),
        asker: Some(AGENT),
    };
    add_with(&store, asked, &advisor).unwrap();

    let log = UsageConfig::default();
    let second = write(&store, |tx| create_again(tx, &log, &AGAIN)).unwrap();
    let copied = (2, "review".into(), "medium".into(), Cause::Priority);
    assert_eq!(choice(&store, second), copied);
    assert_eq!(state(&store, second), is("exec", None, None, None));
    assert_eq!(counted(&store, second), []);
    let sql = "SELECT tokens FROM attempts ORDER BY id DESC LIMIT 1";
    assert_eq!(one::<String>(&store, sql), "unknown");
    let sql = "SELECT chosen_at FROM attempts ORDER BY id DESC LIMIT 1";
    assert_eq!(one::<i64>(&store, sql), AGAIN.at.as_millisecond());
}

#[test]
fn a_repeated_exec_without_an_earlier_row_has_no_recorded_reason() {
    let store = Store::open_memory().unwrap();
    let log = UsageConfig::default();
    let unknown = || (1, String::new(), String::new(), Cause::Unrecorded);
    let id = write(&store, |tx| create_again(tx, &log, &AGAIN)).unwrap();
    assert_eq!(choice(&store, id), unknown());
    add(&store, PLAN);
    crate::usage::clear(&store).unwrap();
    let id = write(&store, |tx| create_again(tx, &log, &AGAIN)).unwrap();
    assert_eq!(choice(&store, id), unknown());
}

#[test]
fn a_largest_prompt_is_saved_and_one_that_is_not_known_is_null() {
    let store = Store::open_memory().unwrap();
    let id = add(&store, SWARM);
    let known = |list: &[(&str, u64)]| list.iter().map(|(m, n)| (m.to_string(), *n)).collect();
    let largest = |prompts: &[(&str, u64)]| {
        // Both IDs with a space cannot be stored, so they are one.
        let tokens = Tokens::partial(models(&[("a", 9), ("b c", 5), ("c d", 7)]));
        let tokens = tokens.with_largest_prompts(known(prompts));
        write(&store, |tx| save_tokens(tx, id, &tokens, at(1)));
        ["a", UNNAMED].map(|model| {
            let sql =
                format!("SELECT largest_prompt FROM attempt_tokens WHERE model_id = '{model}'");
            one::<Option<i64>>(&store, &sql)
        })
    };
    assert_eq!(largest(&[]), [None, None]);
    assert_eq!(largest(&[("a", 4), ("b c", 3)]), [Some(4), None]);
    assert_eq!(largest(&[("b c", 3), ("c d", 6)]), [None, Some(6)]);
}

#[test]
fn when_sqlite_ends_the_transaction_nothing_of_the_caller_is_saved() {
    let store = Store::open_memory().unwrap();
    let id = add(&store, SWARM);
    let note = |tx: &Tx<'_>, key: &str| modes::write(tx, key, &1);
    write(&store, |tx| {
        let broken = "CREATE TRIGGER broken BEFORE UPDATE ON attempts \
                      BEGIN SELECT RAISE(ROLLBACK, 'disk full'); END";
        tx.conn().execute_batch(broken).unwrap();
    });
    let work = |tx: &Tx<'_>| {
        note(tx, "before")?;
        end(tx, id, Outcome::Done, at(1));
        // A caller that goes on whatever happens.
        let _ = note(tx, "after");
        end(tx, id, Outcome::Done, at(1));
        let _ = tx.conn().execute_batch("BEGIN");
        let _ = note(tx, "last");
        Ok::<_, StoreError>(())
    };
    assert!(matches!(store.write_tx(work), Err(StoreError::Lost)));
    let within = store.write_tx_within(Duration::from_secs(5), work);
    assert!(matches!(within, Err(StoreError::Lost)));
    // What the caller says went wrong only follows from it.
    let fails = store.write_tx(|tx| {
        work(tx)?;
        Err::<(), _>(StoreError::Invalid("not found".into()))
    });
    assert!(matches!(fails, Err(StoreError::Lost)));
    let kept = "SELECT COUNT(*) FROM app_state WHERE key IN ('before', 'after', 'last')";
    assert_eq!(one::<i64>(&store, kept), 0);
    assert_eq!(state(&store, id), is("swarm", None, None, None));

    // The connection is as good as before.
    write(&store, |tx| {
        tx.conn().execute_batch("DROP TRIGGER broken").unwrap();
        note(tx, "after").unwrap();
        end(tx, id, Outcome::Done, at(1));
    });
    assert_eq!(one::<i64>(&store, kept), 1);
    assert_eq!(state(&store, id).3.as_deref(), Some("done"));
}
