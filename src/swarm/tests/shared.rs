//! Several swarms that share the agents of this Mac.

use super::*;
use std::thread::JoinHandle;

pub(super) fn at_once(env: &TestEnv, at_once: usize) {
    env.config.lock().unwrap().swarm.limits.at_once = at_once;
}

/// Runs the engine of `id` in a thread, as its own process would.
fn engine(env: &TestEnv, id: i64) -> JoinHandle<SwarmView> {
    let deps = env.deps();
    std::thread::spawn(move || run_engine(&deps, id).unwrap())
}

pub(super) fn until(what: &str, mut is_so: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !is_so() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn count(env: &TestEnv, id: i64, state: TaskState) -> usize {
    let view = env.stored(id);
    view.tasks.iter().filter(|t| t.state == state).count()
}

fn steps(prefix: &str, n: usize) -> Vec<PlanStepSpec> {
    (0..n).map(|i| step(&format!("{prefix}{i}"))).collect()
}

/// Is one of the steps that `steps` made.
fn of(spec: &WorkerSpec, prefix: &str) -> bool {
    spec.prompt.contains(&format!("Step: {prefix}"))
}

#[test]
fn a_swarm_waits_for_an_agent_without_ending_or_using_its_time() {
    waits_for_a_slot(|env| env.begin(vec![step("b")]));
}

#[test]
fn a_one_shot_agent_waits_for_a_shared_slot() {
    waits_for_a_slot(|env| env.begin_agent("best"));
}

fn waits_for_a_slot(second: impl FnOnce(&TestEnv) -> i64) {
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let env = TestEnv::new(move |n, _| match n {
        0 => Fake::Runs(Arc::clone(&flag)),
        _ => end("ok"),
    });
    at_once(&env, 1);
    env.config.lock().unwrap().swarm.limits.hours = 0.5;
    let first = env.begin(vec![step("a")]);
    let one = engine(&env, first);
    until("the first has the agent", || env.started().len() == 1);
    let second = second(&env);
    let two = engine(&env, second);
    let waits = "SELECT COUNT(*) FROM swarm_queue WHERE run_id = ?1 AND wants = 1";
    until("the second waits", || {
        let rows = env.store.view::<_, _, crate::store::StoreError>(|tx| {
            Ok(tx
                .conn()
                .query_row(waits, [second], |r| r.get::<_, i64>(0))?)
        });
        rows.unwrap() == 1
    });
    // Past the limit of the swarm, and before the one of the first worker.
    for _ in 0..4 {
        env.awake.fetch_add(61 * 30 * 1000 / 4, SeqCst);
        std::thread::sleep(Duration::from_millis(500));
    }
    let view = env.stored(second);
    assert_eq!((view.state, view.done), (SwarmState::Running, 0));
    assert_eq!(count(&env, second, TaskState::Waiting), 1);

    done.store(true, SeqCst);
    assert_eq!(one.join().unwrap().done, 1);
    let view = two.join().unwrap();
    assert_eq!(
        (view.state, view.done),
        (SwarmState::Done, 1),
        "{}",
        view.why
    );
    assert_eq!(env.workers.most_active.load(SeqCst), 1);
}

#[test]
fn a_waiting_swarm_can_be_stopped() {
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let env = TestEnv::new(move |_, _| Fake::Runs(Arc::clone(&flag)));
    at_once(&env, 1);
    let first = env.begin(vec![step("a")]);
    let one = engine(&env, first);
    until("the first has the agent", || env.started().len() == 1);
    let second = env.begin(vec![step("b")]);
    let two = engine(&env, second);
    std::thread::sleep(Duration::from_millis(300));
    control(&env.deps(), second, Action::Stop).unwrap();
    assert_eq!(two.join().unwrap().state, SwarmState::Stopped);
    done.store(true, SeqCst);
    assert_eq!(one.join().unwrap().state, SwarmState::Done);
}

#[test]
fn swarms_share_the_agents_and_none_takes_them_all() {
    // Each worker ends only when the test says so.
    let gates: Arc<Mutex<Vec<Arc<AtomicBool>>>> = Arc::default();
    let opened = Arc::clone(&gates);
    let env = TestEnv::new(move |_, _| {
        let gate = Arc::new(AtomicBool::new(false));
        opened.lock().unwrap().push(Arc::clone(&gate));
        Fake::Runs(gate)
    });
    at_once(&env, 4);
    let first = env.begin(steps("a", 10));
    let one = engine(&env, first);
    until("alone it has all", || env.started().len() == 4);
    let second = env.begin(steps("b", 10));
    let two = engine(&env, second);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(env.started().len(), 4);

    // Two places that become free go to the second, though the first has more to do.
    gates.lock().unwrap()[0].store(true, SeqCst);
    gates.lock().unwrap()[1].store(true, SeqCst);
    until("the second has its half", || {
        count(&env, second, TaskState::Running) == 2
    });
    assert_eq!(count(&env, first, TaskState::Running), 2);

    let (opener, over) = (Arc::clone(&gates), Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&over);
    let opening = std::thread::spawn(move || {
        while !stop.load(SeqCst) {
            (opener.lock().unwrap().iter()).for_each(|g| g.store(true, SeqCst));
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let views = [one.join().unwrap(), two.join().unwrap()];
    over.store(true, SeqCst);
    opening.join().unwrap();
    for view in views {
        assert_eq!(
            (view.state, view.done),
            (SwarmState::Done, 10),
            "{}",
            view.why
        );
    }
    assert!(env.workers.most_active.load(SeqCst) <= 4);
    let workers = env.started();
    assert_eq!(workers.iter().filter(|w| of(w, "b")).count(), 10);
}

#[test]
fn a_higher_or_lower_limit_counts_for_swarms_that_run() {
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let env = TestEnv::new(move |_, _| Fake::Runs(Arc::clone(&flag)));
    at_once(&env, 1);
    let id = env.begin(steps("a", 3));
    let one = engine(&env, id);
    until("one works", || env.started().len() == 1);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(env.started().len(), 1);
    at_once(&env, 2);
    until("two work", || env.started().len() == 2);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(env.started().len(), 2);
    done.store(true, SeqCst);
    assert_eq!(one.join().unwrap().done, 3);
}

#[test]
fn the_next_agent_goes_to_the_swarm_with_the_fewest_and_then_the_longest_wait() {
    let env = TestEnv::new(|_, _| end("ok"));
    let [a, b, c] = ["a", "b", "c"].map(|s| env.begin(vec![step(s)]));
    let places = |id, at_once, wants, at| {
        (env.store)
            .view(|tx| store::places(tx, id, at_once, wants, at))
            .unwrap()
    };
    let queue = |id, wants, got, at| {
        (env.store)
            .write_tx(|tx| store::queue(tx, id, wants, got, at))
            .unwrap();
    };
    let sec = SignedDuration::from_secs;
    // Nobody else waits, so one may have all it can use.
    assert_eq!((places(a, 6, 9, t0()), places(a, 6, 2, t0())), (6, 2));
    queue(b, 1, false, t0());
    queue(c, 9, false, t0() + sec(1));
    let at = t0() + sec(2);
    assert_eq!(places(a, 6, 9, at), 2);
    assert_eq!(places(b, 1, 1, at), 1);
    assert_eq!(places(c, 1, 9, at), 0);
    // Who got one waits behind the others from then on.
    queue(b, 1, true, at);
    assert_eq!((places(b, 1, 1, at), places(c, 1, 9, at)), (0, 1));
    // One whose engine is gone, or that is paused, holds nothing back.
    assert_eq!(places(b, 1, 1, at + sec(16)), 1);
    queue(c, 9, false, at + sec(16));
    control(&env.deps(), c, Action::Pause).unwrap();
    assert_eq!(places(b, 1, 1, at + sec(16)), 1);
}

#[test]
fn what_other_swarms_use_does_not_stop_a_swarm() {
    let env = TestEnv::new(|_, _| end("ok"));
    let spend = |id: i64, used: f64| {
        let spent = format!(r#"{{"claude":{used},"codex":{used}}}"#);
        let sql = "UPDATE swarms SET spent_json = ?1 WHERE run_id = ?2";
        env.store
            .write_tx::<_, _, crate::store::StoreError>(|tx| {
                tx.conn().execute(sql, rusqlite::params![spent, id])?;
                Ok(())
            })
            .unwrap();
    };
    for (used_by_others, state) in [(9.0, SwarmState::Done), (0.0, SwarmState::Failed)] {
        for provider in ["claude", "codex"] {
            env.read(fresh(provider, t0(), 10.0, 10.0));
        }
        let other = env.begin(vec![step("other")]);
        let id = env.begin(vec![step("a")]);
        spend(other, used_by_others);
        // More than twice the share of 10%.
        for provider in ["claude", "codex"] {
            env.read(fresh(provider, t0(), 10.0, 35.0));
        }
        let view = finish(&env, id);
        assert_eq!(view.state, state, "{used_by_others}: {}", view.why);
        control(&env.deps(), other, Action::Stop).unwrap();
        env.later(SignedDuration::from_secs(60));
    }
}

#[test]
fn swarms_that_edit_the_same_project_get_a_branch_each() {
    let env = TestEnv::new(|_, spec| {
        let name = if of(spec, "a") { "a.txt" } else { "b.txt" };
        std::fs::write(spec.dir.join(name), "new\n").unwrap();
        end("ok")
    });
    let edit = |id: &str| PlanStepSpec {
        edits: true,
        kind: "implementation".into(),
        ..step(id)
    };
    let ids = ["a", "b"].map(|s| env.begin(vec![edit(s)]));
    let views = ids.map(|id| engine(&env, id)).map(|e| e.join().unwrap());
    for (view, (mine, other)) in views.iter().zip([("a.txt", "b.txt"), ("b.txt", "a.txt")]) {
        assert_eq!(view.state, SwarmState::Done, "{}", view.why);
        let files = git(&env.repo, &["ls-tree", "--name-only", &view.branch]);
        assert!(files.contains(mine) && !files.contains(other), "{files}");
    }
    assert_ne!(views[0].branch, views[1].branch);
}
