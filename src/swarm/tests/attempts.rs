//! What Stats keeps of every try: its reason, its counts and how it ended.

use super::edits::{edit, same_line};
use super::shared::{at_once, until};
use super::*;
use crate::hub::StartedBy;
use crate::pace::why::{Reason, Why};
use crate::runner::tokens::Counts as Used;
use crate::stats::record;
use crate::usage::WRITE_PATIENCE;

/// One try as stored. `input` adds up all its models.
#[derive(Debug, Clone, PartialEq)]
struct Try {
    number: u32,
    provider: String,
    started: bool,
    outcome: Option<String>,
    tokens: String,
    input: Option<i64>,
    why: Why,
}

impl Try {
    /// Try, provider and outcome.
    fn end(&self) -> (u32, &str, &str) {
        let outcome = self.outcome.as_deref().unwrap_or("open");
        (self.number, &self.provider, outcome)
    }

    fn counted(&self) -> (&str, Option<i64>) {
        (&self.tokens, self.input)
    }

    fn passed_over(&self) -> Vec<(&str, Reason)> {
        (self.why.passed_over.iter())
            .map(|p| (p.provider.as_str(), p.reason))
            .collect()
    }
}

/// The tries of a swarm in the order in which they were chosen.
fn tries(env: &TestEnv, run: i64) -> Vec<Try> {
    let sql = "SELECT number, provider, started_at IS NOT NULL, outcome, tokens, \
                 (SELECT SUM(input) FROM attempt_tokens WHERE attempt_id = id), why_json \
               FROM attempts WHERE run_id = ?1 AND source = 'swarm' ORDER BY id";
    env.store
        .view::<_, _, StoreError>(|tx| {
            let mut stmt = tx.conn().prepare(sql)?;
            let rows = stmt.query_map([run], |r| {
                Ok(Try {
                    number: r.get(0)?,
                    provider: r.get(1)?,
                    started: r.get(2)?,
                    outcome: r.get(3)?,
                    tokens: r.get(4)?,
                    input: r.get(5)?,
                    why: serde_json::from_str(&r.get::<_, String>(6)?).unwrap(),
                })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

fn sql(env: &TestEnv, sql: &str) {
    env.store
        .write_tx::<_, _, StoreError>(|tx| Ok(tx.conn().execute_batch(sql)?))
        .unwrap();
}

fn used(input: u64) -> BTreeMap<String, Used> {
    let counts = Used {
        input,
        ..Used::default()
    };
    BTreeMap::from([("some-model".to_string(), counts)])
}

fn partial(input: u64) -> Tokens {
    Tokens::partial(used(input))
}

fn complete(input: u64) -> Tokens {
    Tokens::complete(used(input))
}

fn prioritize(env: &TestEnv, provider: &str) {
    let mut cfg = env.config.lock().unwrap();
    *cfg = crate::priority::applied(&cfg, provider);
}

#[test]
fn a_check_names_the_finder_although_that_one_has_priority() {
    let env = TestEnv::new(|_, spec| {
        if is_step(spec, "find") {
            answer(items(&["k"]))
        } else {
            answer(verdict("confirmed"))
        }
    });
    prioritize(&env, "claude");
    let plan = || {
        vec![
            returns("find", ReturnType::List),
            each("check", "find", ReturnType::Verdict),
        ]
    };
    let id = env.begin(plan());
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    let ends: Vec<_> = all.iter().map(Try::end).collect();
    assert_eq!(ends, [(1, "claude", "done"), (1, "codex", "done")]);
    assert_eq!(all[1].passed_over()[0], ("claude", Reason::FoundIt));

    // Nobody else is free, so it checks its own finding and nothing is said.
    env.read(no_reading("codex", t0(), ReadingStatus::Unavailable));
    let id = env.begin(plan());
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let check = &tries(&env, id)[1];
    assert_eq!(check.provider, "claude");
    assert!(!check.passed_over().iter().any(|p| p.0 == "claude"));
}

#[test]
fn a_timeout_and_a_second_try_are_two_rows_with_their_own_counts() {
    let env = TestEnv::new(|n, _| match n {
        0 => Fake::Ends(WorkerEnd::TimedOut),
        _ => end("ok"),
    });
    env.counts(|n| match n {
        0 => partial(40_000),
        _ => complete(100_000),
    });
    let id = env.begin(vec![step("a")]);
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    let first = all[0].provider.clone();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].end(), (1, first.as_str(), "timed_out"));
    assert_eq!(all[0].counted(), ("partial", Some(40_000)));
    assert_eq!((all[1].number, all[1].end().2), (2, "done"));
    assert_eq!(all[1].counted(), ("complete", Some(100_000)));
    assert!(all.iter().all(|t| t.started));
    assert_eq!(
        all[1].passed_over()[0],
        (first.as_str(), Reason::FailedBefore)
    );
}

#[test]
fn an_answer_in_the_wrong_form_is_failed_whatever_a_hook_said() {
    let env = TestEnv::new(|_, _| end("no list"));
    let hub = Hub::new(env.store.clone(), env.deps().now);
    env.on(move |_, spec| {
        // Even a hook that takes the worker for one of the session's own.
        let worker = hub.resolve(&spec.token).unwrap();
        hub.mark_done(&worker, StartedBy::Session).unwrap();
        end("no list")
    });
    env.counts(|_| complete(7));
    let id = env.begin(vec![returns("a", ReturnType::List)]);
    assert_eq!(finish(&env, id).state, SwarmState::Failed);
    let all = tries(&env, id);
    assert_eq!(all.len(), 2);
    for (t, number) in all.iter().zip(1..) {
        assert_eq!((t.number, t.end().2), (number, "failed"));
        assert_eq!(t.counted(), ("complete", Some(7)));
    }
}

#[test]
fn a_conflict_ends_the_try_as_failed_and_the_redo_is_a_new_one() {
    let env = TestEnv::new(|_, spec| same_line(spec));
    env.counts(|n| complete(n as u64 + 1));
    let id = env.begin(vec![edit("a"), edit("b")]);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let all = tries(&env, id);
    let mut first: Vec<_> = all[..2].iter().map(|t| (t.number, t.end().2)).collect();
    first.sort();
    assert_eq!(first, [(1, "done"), (1, "failed")]);
    assert_eq!((all[2].number, all[2].end().2), (2, "done"));
    let inputs: Vec<_> = all.iter().map(|t| t.input).collect();
    assert_eq!(inputs, [Some(1), Some(2), Some(3)]);
    // Its worker did well, so nothing is said against its provider.
    let blamed = |t: &Try| t.passed_over().iter().any(|p| p.1 == Reason::FailedBefore);
    assert!(!blamed(&all[2]), "{:?}", all[2]);
}

#[test]
fn a_refused_start_is_no_run_and_later_tries_say_who_did_not_start() {
    let env = TestEnv::new(codex_refuses(|n| match n {
        0 => fail("broken"),
        _ => end("ok"),
    }));
    let id = env.begin(vec![step("a"), after("b", &["a"])]);
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    let ends: Vec<_> = all.iter().map(Try::end).collect();
    assert_eq!(
        ends,
        [
            (1, "claude", "failed"),
            (2, "codex", "refused"),
            // The same try again, as the refusal cost none.
            (2, "claude", "done"),
            (1, "claude", "done"),
        ]
    );
    let started: Vec<bool> = all.iter().map(|t| t.started).collect();
    assert_eq!(started, [true, false, true, true]);
    assert_eq!(all[1].passed_over()[0], ("claude", Reason::FailedBefore));
    for t in &all[2..] {
        assert_eq!(t.passed_over()[0], ("codex", Reason::DidNotStart));
    }
}

#[test]
fn a_failure_before_the_start_costs_a_try_and_is_no_run() {
    let env = TestEnv::new(|_, _| end("ok"));
    let id = env.begin(vec![step("a")]);
    // No worker can get a folder of its own in there.
    let work = git::swarm_dir(&env.state_dir, id).join("work");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::write(&work, "").unwrap();
    assert_eq!(finish(&env, id).state, SwarmState::Failed);
    assert!(env.started().is_empty());
    check_two_failures_before_the_start(&tries(&env, id));

    // The server of a local model stops just before its worker starts.
    let (cfg, _server) = crate::providers::test_support::with_local_server();
    let env = TestEnv::new(|_, _| Fake::Refuses);
    *env.config.lock().unwrap() = cfg;
    let id = env.begin(vec![PlanStepSpec {
        kind: "triage".into(),
        ..step("a")
    }]);
    assert_eq!(finish(&env, id).state, SwarmState::Failed);
    assert_eq!(env.started().len(), 2);
    check_two_failures_before_the_start(&tries(&env, id));
}

fn check_two_failures_before_the_start(all: &[Try]) {
    let ends: Vec<_> = all
        .iter()
        .map(|t| (t.number, t.started, t.end().2))
        .collect();
    assert_eq!(ends, [(1, false, "failed"), (2, false, "failed")]);
}

#[test]
fn two_tasks_that_are_chosen_together_keep_their_own_reasons() {
    let env = TestEnv::new(|_, _| end("ok"));
    prioritize(&env, "claude");
    let store = env.store.clone();
    let rows_at_third = Arc::new(AtomicUsize::new(0));
    let rows = Arc::clone(&rows_at_third);
    env.on(move |n, spec| {
        if n == 2 {
            let count = "SELECT COUNT(*) FROM attempts";
            let count = store.view::<_, i64, StoreError>(|tx| {
                Ok(tx.conn().query_row(count, [], |r| r.get(0))?)
            });
            rows.store(count.unwrap() as usize, SeqCst);
        }
        match n {
            _ if is_step(spec, "find") => answer(items(&["k"])),
            _ if is_step(spec, "check") => answer(verdict("confirmed")),
            0 | 1 => fail("broken"),
            _ => end("ok"),
        }
    });
    let id = env.begin(vec![
        returns("find", ReturnType::List),
        step("other"),
        each("check", "find", ReturnType::Verdict),
    ]);
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    assert_eq!(rows_at_third.load(SeqCst), 4, "chosen one after the other");
    let all = tries(&env, id);
    assert!(all[2..].iter().all(|t| t.provider == "codex"), "{all:?}");
    let mut reasons: Vec<_> = (all[2..].iter())
        .map(|t| (t.number, t.passed_over()[0]))
        .collect();
    reasons.sort_by_key(|r| r.0);
    assert_eq!(
        reasons,
        [
            (1, ("claude", Reason::FoundIt)),
            (2, ("claude", Reason::FailedBefore)),
        ]
    );
}

#[test]
fn a_stopped_worker_keeps_its_counts_and_a_resume_is_a_new_try() {
    let env = TestEnv::new(|n, _| match n {
        0 => Fake::Runs(Arc::default()),
        1 => Fake::Hangs,
        _ => end("ok"),
    });
    // The last word of the first one comes only with the stop.
    let said = Arc::new(AtomicUsize::new(1));
    let says = Arc::clone(&said);
    env.counts(move |n| match n {
        0 => partial(says.load(SeqCst) as u64),
        1 => partial(5),
        _ => complete(9),
    });
    let id = env.begin(vec![step("a"), step("b")]);
    let deps = env.deps();
    let engine = std::thread::spawn(move || run_engine(&deps, id).unwrap());
    until("live counts of both", || {
        let all = tries(&env, id);
        all.len() == 2 && all.iter().all(|t| t.input.is_some())
    });
    assert!(tries(&env, id).iter().all(|t| t.outcome.is_none()));
    said.store(3, SeqCst);
    control(&env.deps(), id, Action::Stop).unwrap();
    assert_eq!(engine.join().unwrap().state, SwarmState::Stopped);
    control(&env.deps(), id, Action::Resume).unwrap();
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    let ends: Vec<_> = all.iter().map(|t| (t.number, t.end().2, t.input)).collect();
    assert_eq!(
        ends,
        [
            (1, "stopped", Some(3)),
            (1, "stopped", Some(5)),
            (2, "done", Some(9)),
            (2, "done", Some(9)),
        ]
    );
    // They were cut off, which is no failure of theirs.
    for (first, second) in all[..2].iter().zip(&all[2..]) {
        let last = (first.provider.as_str(), Reason::UsedLastTime);
        assert_eq!(second.passed_over()[0], last);
    }
}

#[test]
fn a_failure_is_not_blamed_on_a_later_try_without_a_record() {
    let env = TestEnv::new(|_, _| end("ok"));
    let (by_user, config) = (env.deps(), Arc::clone(&env.config));
    let id = env.begin(vec![step("a")]);
    env.on(move |n, _| match n {
        0 => {
            config.lock().unwrap().usage.enabled = false;
            fail("broken")
        }
        1 => cut_off(&by_user, id),
        _ => end("ok"),
    });
    assert_eq!(finish(&env, id).state, SwarmState::Stopped);
    env.config.lock().unwrap().usage.enabled = true;
    control(&env.deps(), id, Action::Resume).unwrap();
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    let numbers: Vec<_> = all.iter().map(|t| (t.number, t.end().2)).collect();
    assert_eq!(numbers, [(1, "failed"), (3, "done")]);
    assert_eq!(all[1].passed_over()[0].1, Reason::UsedLastTime);
}

#[test]
fn a_killed_engine_keeps_the_counts_it_saved() {
    let env = TestEnv::new(|n, _| match n {
        0 => Fake::Runs(Arc::default()),
        _ => end("ok"),
    });
    env.counts(|n| if n == 0 { partial(4) } else { complete(9) });
    let id = env.begin(vec![step("a")]);
    let mut deps = env.deps();
    let (config, store) = (Arc::clone(&deps.config), env.store.clone());
    deps.config = Arc::new(move || {
        let counted = "SELECT COUNT(*) FROM attempt_tokens";
        let counted = store
            .view::<_, i64, StoreError>(|tx| Ok(tx.conn().query_row(counted, [], |r| r.get(0))?));
        assert_eq!(counted.unwrap(), 0, "killed");
        config()
    });
    assert!(run(&deps, id).is_none());
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    assert_eq!(tries(&env, id)[1].passed_over()[0].1, Reason::UsedLastTime);
    let ends: Vec<_> = (tries(&env, id).iter())
        .map(|t| (t.number, t.end().2.to_string(), t.input))
        .collect();
    assert_eq!(
        ends,
        [
            (1, "interrupted".into(), Some(4)),
            (2, "done".into(), Some(9))
        ]
    );
}

#[test]
fn an_answer_that_a_dead_engine_had_saved_is_done() {
    let env = TestEnv::new(|_, _| end("ok"));
    env.counts(|_| complete(9));
    let id = env.begin(vec![step("a")]);
    let mut deps = env.deps();
    let (now, store) = (Arc::clone(&deps.now), env.store.clone());
    deps.now = Arc::new(move || {
        let tasks = store.view(|tx| store::tasks(tx, id)).unwrap();
        assert!(!tasks.iter().any(store::Task::is_to_be_merged), "killed");
        now()
    });
    assert!(run(&deps, id).is_none());
    assert_eq!(tries(&env, id)[0].outcome, None);
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].end().2, all[0].input), ("done", Some(9)));
}

#[test]
fn an_engine_that_ends_with_an_error_saves_the_last_counts() {
    let env = TestEnv::new(|n, _| match n {
        0 => Fake::Runs(Arc::default()),
        _ => end("ok"),
    });
    let said = Arc::new(AtomicUsize::new(1));
    let says = Arc::clone(&said);
    env.counts(move |_| partial(says.load(SeqCst) as u64));
    let id = env.begin(vec![step("a")]);
    let deps = env.deps();
    let engine = std::thread::spawn(move || run_engine(&deps, id));
    until("live counts", || {
        tries(&env, id).iter().any(|t| t.input.is_some())
    });
    said.store(8, SeqCst);
    sql(
        &env,
        "CREATE TRIGGER broken BEFORE UPDATE OF awake_ms ON swarms \
         BEGIN SELECT RAISE(ABORT, 'broken'); END",
    );
    env.awake.fetch_add(2000, SeqCst);
    assert!(engine.join().unwrap().is_err());
    assert_eq!(tries(&env, id)[0].counted(), ("partial", Some(8)));
    sql(&env, "DROP TRIGGER broken");
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    let all = tries(&env, id);
    assert_eq!((all[0].end().2, all[0].input), ("interrupted", Some(8)));
    assert_eq!((all[1].number, all[1].end().2), (2, "done"));
}

#[test]
fn a_worker_that_never_comes_back_keeps_its_last_counts() {
    let env = TestEnv::new(|n, _| if n == 0 { Fake::Hangs } else { end("ok") });
    env.counts(|n| if n == 0 { partial(4) } else { complete(9) });
    let id = env.begin(vec![step("a")]);
    let deps = env.deps();
    let engine = std::thread::spawn(move || run_engine(&deps, id).unwrap());
    until("it started", || !env.started().is_empty());
    until("it is given up", || {
        env.awake.fetch_add(10 * 60 * 1000, SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        env.started().len() == 2 || engine.is_finished()
    });
    engine.join().unwrap();
    let first = &tries(&env, id)[0];
    assert_eq!((first.end().2, first.input), ("timed_out", Some(4)));
}

#[test]
fn final_counts_that_met_a_busy_database_are_saved_with_the_outcome() {
    let env = TestEnv::new(|_, _| end("no list"));
    let path = env.store.path().to_path_buf();
    env.counts(move |_| {
        // Longer than counts wait, and shorter than other writes do.
        let busy = Store::open_existing(&path).unwrap();
        let (locked, is_locked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            busy.write_tx::<_, _, StoreError>(|_| {
                locked.send(()).unwrap();
                std::thread::sleep(WRITE_PATIENCE * 4);
                Ok(())
            })
        });
        is_locked.recv().unwrap();
        complete(9)
    });
    let id = env.begin(vec![returns("a", ReturnType::List)]);
    assert_eq!(finish(&env, id).state, SwarmState::Failed);
    let all = tries(&env, id);
    assert_eq!(all.len(), 2);
    for t in all {
        assert_eq!((t.end().2, t.input), ("failed", Some(9)));
    }
}

#[test]
fn a_swarm_ends_the_same_when_nothing_can_be_recorded() {
    let result = |broken: &str| {
        let env = TestEnv::new(|n, _| if n == 0 { fail("broken") } else { end("ok") });
        env.counts(|_| complete(9));
        sql(&env, broken);
        let id = env.begin(vec![step("a"), after("b", &["a"])]);
        let view = finish(&env, id);
        let states: Vec<_> = view
            .tasks
            .iter()
            .map(|t| (t.state, t.model.clone()))
            .collect();
        (view.state, view.why, states, clis(&env))
    };
    let usual = result("");
    assert_eq!(usual.0, SwarmState::Done);
    let fails = |when: &str| {
        format!("CREATE TRIGGER broken BEFORE {when} BEGIN SELECT RAISE(ABORT, 'broken'); END")
    };
    for broken in [
        "DROP TABLE attempt_tokens; DROP TABLE attempts".to_string(),
        fails("INSERT ON attempts"),
        fails("UPDATE ON attempts"),
        fails("INSERT ON attempt_tokens"),
    ] {
        assert_eq!(result(&broken), usual, "{broken}");
    }
}

#[test]
fn the_end_of_a_task_is_saved_as_a_whole_or_not_at_all() {
    for ends in [fail("broken"), end("ok")] {
        let Fake::Ends(first) = ends else {
            unreachable!("it ends")
        };
        let env = TestEnv::new(move |_, _| Fake::Ends(first.clone()));
        let id = env.begin(vec![step("a")]);
        sql(
            &env,
            "CREATE TRIGGER broken BEFORE UPDATE OF outcome ON attempts \
             WHEN NEW.outcome IN ('done', 'failed') \
             BEGIN SELECT RAISE(ROLLBACK, 'disk full'); END",
        );
        let error = run(&env.deps(), id).unwrap().unwrap_err();
        assert!(error.to_string().contains("nothing of it was saved"));
        let task = env.store.view(|tx| store::tasks(tx, id)).unwrap().remove(0);
        assert_eq!((task.state, task.error.as_str()), (TaskState::Running, ""));
        assert!(task.process.is_some(), "a part of its end was saved");
        assert_eq!(tries(&env, id)[0].outcome, None);

        // The next engine goes on from there.
        sql(&env, "DROP TRIGGER broken");
        env.on(|_, _| super::end("ok"));
        assert_eq!(finish(&env, id).state, SwarmState::Done);
    }
}

#[test]
fn with_recording_off_a_swarm_leaves_no_row() {
    let env = TestEnv::new(|_, _| end("ok"));
    env.counts(|_| complete(9));
    env.config.lock().unwrap().usage.enabled = false;
    let id = env.begin(vec![step("a")]);
    assert_eq!(finish(&env, id).state, SwarmState::Done);
    assert_eq!(tries(&env, id), []);
}

thread_local! {
    /// When the engine of this thread asked its worker for counts.
    static ASKED: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Takes about a minute, and what it measures depends on how busy this Mac is:
/// `cargo test --lib twenty_engines -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
fn twenty_engines_at_once_hardly_wait_for_stats() {
    const ENGINES: usize = 20;
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let env = TestEnv::new(move |_, _| Fake::Runs(Arc::clone(&flag)));
    at_once(&env, ENGINES);
    // Every look at the counts finds more, so every engine has something to save.
    let looks: Arc<Vec<AtomicUsize>> = Arc::new((0..ENGINES).map(|_| 0.into()).collect());
    let looked = Arc::clone(&looks);
    env.counts(move |n| {
        ASKED.set(Some(Instant::now()));
        partial(looked[n].fetch_add(1, SeqCst) as u64 + 1)
    });
    // An engine saves right after it asked, and reads its settings after that.
    let saves: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let ids: Vec<i64> = (0..ENGINES)
        .map(|n| {
            let request = AgentRequest {
                prompt: format!("Check module {n}"),
                ..env.agent("auto")
            };
            let started = start_agent(&env.deps(), request, Starter::default());
            started.unwrap().swarm_id.unwrap()
        })
        .collect();
    let path = env.store.path().to_path_buf();
    // As a hook does it, on a connection of its own.
    let hook = |wait: &Duration| {
        let store = Store::open_existing_with_wait(&path, WRITE_PATIENCE).unwrap();
        let mut waits = Vec::new();
        let mut missed = 0;
        while !done.load(SeqCst) {
            let asked = Instant::now();
            let begun = record::briefly(&store, |_| asked.elapsed());
            missed += usize::from(begun.is_none());
            waits.push(begun.unwrap_or_else(|| asked.elapsed()));
            std::thread::sleep(*wait);
        }
        waits.sort();
        (waits, missed)
    };
    // Four look like hooks, and one asks without a pause, like an engine that
    // happens to come at every moment.
    let pauses = [20, 20, 20, 20, 1].map(Duration::from_millis);
    // The turn in which a worker ends does more than save.
    let over = Arc::new(AtomicBool::new(false));
    let results = std::thread::scope(|scope| {
        let engines: Vec<_> = (ids.iter())
            .map(|id| {
                // Its own connection, as every engine is a process.
                let deps = env.deps();
                let (config, saves) = (Arc::clone(&deps.config), Arc::clone(&saves));
                let over = Arc::clone(&over);
                let deps = SwarmDeps {
                    store: Store::open_existing(&path).unwrap(),
                    config: Arc::new(move || {
                        if let Some(asked) = ASKED.take().filter(|_| !over.load(SeqCst)) {
                            saves.lock().unwrap().push(asked.elapsed());
                        }
                        config()
                    }),
                    ..deps
                };
                scope.spawn(move || run_engine(&deps, *id).unwrap())
            })
            .collect();
        until("all are at work", || env.started().len() == ENGINES);
        let hooks: Vec<_> = pauses.iter().map(|p| scope.spawn(|| hook(p))).collect();
        // Every engine also saves each second how long this Mac was awake.
        for _ in 0..26 {
            std::thread::sleep(Duration::from_secs(1));
            env.awake.fetch_add(1000, SeqCst);
        }
        over.store(true, SeqCst);
        done.store(true, SeqCst);
        for engine in engines {
            assert_eq!(engine.join().unwrap().state, SwarmState::Done);
        }
        hooks
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut longest = Duration::ZERO;
    for ((waits, missed), pause) in results.iter().zip(pauses) {
        let last = *waits.last().unwrap();
        longest = longest.max(last);
        println!(
            "every {pause:?}: {} writes, median {:?}, longest {last:?}, {missed} not saved",
            waits.len(),
            waits[waits.len() / 2],
        );
    }
    let mut saves = saves.lock().unwrap().clone();
    saves.sort();
    let slowest = *saves.last().unwrap();
    println!(
        "engines: {} saves with their own write, median {:?}, longest {slowest:?}",
        saves.len(),
        saves[saves.len() / 2],
    );
    let looks: Vec<usize> = looks.iter().map(|n| n.load(SeqCst)).collect();
    println!("longest wait of a hook: {longest:?}; looks at the counts by engine: {looks:?}");
    assert!(looks.iter().all(|n| *n >= 5), "{looks:?}");
    for id in ids {
        let all = tries(&env, id);
        assert_eq!((all.len(), all[0].end().2), (1, "done"));
        assert!(all[0].input.is_some_and(|n| n >= 5), "{all:?}");
    }
    // The rest is for a thread that wakes up late.
    let longest = longest.max(slowest);
    assert!(
        longest <= WRITE_PATIENCE + Duration::from_millis(50),
        "{longest:?}"
    );
}
