//! The process that runs one swarm: starts workers within the limits, stores
//! what they answer and ends or pauses the swarm. It can be killed at any time;
//! the next engine goes on from what is stored.

use crate::cli::collect::read_all_concurrent;
use crate::config::Config;
use crate::foreign;
use crate::pace::why::{PassedOver, Reason, Why};
use crate::pace::{self, Assignment};
use crate::provider::local;
use crate::providers::is_local;
use crate::runner::tokens::Tokens;
use crate::runner::worker::{Access, Cli, RunningWorker, WorkerEnd, WorkerSpec};
use crate::server::{self, ServerError, ToolMode, plan::assign_with_exclude, plan::plan_input};
use crate::stats::Outcome;
use crate::stats::record::{self, AttemptId, NewAttempt, Owner};
use crate::store::{StoreError, Tx};
use crate::swarm::budget::{
    Blocked, Budget, NotStarting, Options, Standing, SwarmLimits, Usage, estimate, note_first_use,
};
use crate::swarm::flow::Flow;
use crate::swarm::git::{self, Change, Snapshot, swarm_dir};
use crate::swarm::hold::{Held, may_try_again, plan_of};
use crate::swarm::plan::{Plan, ReturnType};
use crate::swarm::store::{self, Swarm, SwarmState, SwarmView, Task, TaskState};
use crate::swarm::{SwarmDeps, SwarmError, answer, checks, prompt, report};
use crate::usage_turn::{self, Need};
use jiff::{SignedDuration, Timestamp};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Others look at a swarm only for a moment. Whoever holds it longer is its engine.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long one look at all workers takes, and so how soon a stop is seen.
const TURN: Duration = Duration::from_millis(200);
const STOP_GRACE: Duration = Duration::from_secs(5);
/// A worker ends itself at its deadline. After this much more time the engine
/// no longer counts on it.
const BACKSTOP_MS: i64 = 60_000;
/// How often a swarm looks whether the shared reading is still kept fresh.
const LOOK_AT_USAGE_EVERY: SignedDuration = SignedDuration::from_mins(5);
/// Longer than most providers take to answer somebody else.
const WAIT_FOR_OTHERS: Duration = Duration::from_secs(30);
/// When nobody knows when a provider is free again.
const LOOK_AGAIN: SignedDuration = SignedDuration::from_mins(30);
const CHOOSE_AGAIN: Duration = Duration::from_secs(30);
/// How often a swarm that waits for an agent looks what it could start.
const QUEUE_AGAIN: Duration = Duration::from_secs(3);
/// How often the token counts of running workers are saved. Every `agent_run`
/// has an engine of its own, and all of them write to one database.
const COUNT_AGAIN: Duration = Duration::from_secs(5);

enum Turn {
    /// Something changed, so look again.
    Again,
    /// Nothing can start. Empty when no task is held up.
    Nothing(Vec<Blocked>),
    /// Something could start, but the agents of this Mac are all taken.
    Full,
}

enum Refusal {
    Full,
    Recheck,
    Because(String),
}

/// What a task was given.
struct Chosen {
    model: Assignment,
    worker: store::Worker,
    /// None when it is not recorded.
    record: Option<AttemptId>,
}

/// One worker for one task.
struct Attempt {
    /// As it was before this attempt.
    task: Task,
    provider: String,
    agent: i64,
    token: String,
    record: Option<AttemptId>,
    worktree: PathBuf,
    /// Set once its files are there.
    place: Option<git::Place>,
}

struct Active {
    attempt: Attempt,
    worker: Box<dyn RunningWorker>,
    process_saved: bool,
    /// What it had used when that was last noted.
    counted: Tokens,
    /// On the clock that stands still while this Mac sleeps.
    overdue_at: i64,
}

struct Engine<'a> {
    held: &'a Held<'a>,
    deps: &'a SwarmDeps,
    plan: Plan,
    snapshot: Snapshot,
    limits: SwarmLimits,
    cfg: Arc<Config>,
    runtime: tokio::runtime::Runtime,
    active: Vec<Active>,
    /// They get no more work from this engine. A resume starts a new one, which
    /// asks them again.
    not_starting: NotStarting,
    /// Tasks whose last try ran out of time, as stored.
    timed_out: BTreeSet<i64>,
    /// Agent and number of each try that failed by itself, for the reason of the next.
    failed_tries: HashSet<(i64, u32)>,
    /// After a refusal, so that the chooser is not asked at every turn.
    choose_again: Instant,
    queue_again: Instant,
    count_again: Instant,
    /// Noted, and not in the database yet.
    unsaved: HashMap<AttemptId, Tokens>,
    usage: Usage,
    others: BTreeMap<String, f64>,
    usage_read_at: Timestamp,
    awake_ms: i64,
    clock_ms: i64,
}

/// Runs swarm `id` until it ends or pauses. Returns at once when another engine
/// has it.
pub fn run_engine(deps: &SwarmDeps, id: i64) -> Result<SwarmView, SwarmError> {
    if let Some(held) = Held::claim(deps, id, PATIENCE)?
        && held.may_go_on()?
    {
        // Counted before anything can fail, so that no failure repeats for ever.
        let count = "starts = starts + 1";
        deps.store
            .write_tx(|tx| store::update(tx, id, count, "1", &[]))?;
        if deps.keep_awake {
            keep_awake();
        }
        let run = Engine::new(&held).and_then(|mut engine| {
            let end = engine.run();
            engine.active.iter_mut().for_each(|a| a.worker.stop());
            engine.save_last_counts();
            end
        });
        if let Err(e) = run {
            let why = foreign::reason(&e.to_string());
            deps.store.write_tx(|tx| {
                store::update(
                    tx,
                    id,
                    "why = ?1, change = change + 1",
                    "state = 'running'",
                    &[&why],
                )
            })?;
            return Err(e);
        }
    }
    super::show_stored(deps, id)
}

/// Takes over what these workers have used since the last time.
fn note_counts<'a>(
    unsaved: &mut HashMap<AttemptId, Tokens>,
    workers: impl IntoIterator<Item = &'a mut Active>,
) {
    for a in workers {
        let tokens = a.worker.tokens();
        if let Some(id) = a.attempt.record
            && tokens != a.counted
        {
            unsaved.insert(id, tokens.clone());
            a.counted = tokens;
        }
    }
}

/// Only for text whose hidden characters are gone: they could split the token.
/// It is URL-safe, so it looks the same inside JSON.
fn without_token(text: &str, token: &str) -> String {
    text.replace(token, "[REDACTED]")
}

/// What a worker or its program said went wrong.
fn reason_to_store(why: &str, token: &str) -> String {
    foreign::reason(&without_token(&foreign::visible(why), token))
}

/// Keeps this Mac from idle sleep as long as this process lives.
fn keep_awake() {
    let _ = std::process::Command::new("/usr/bin/caffeinate")
        .args(["-i", "-w", &std::process::id().to_string()])
        .stdin(std::process::Stdio::null())
        .spawn();
}

/// Asks the providers that `wanted` names, unless the shared reading will do.
pub(super) fn ask_usage(
    deps: &SwarmDeps,
    cfg: &Config,
    need: Need,
    wanted: impl Fn(&str) -> bool,
) -> Result<(), SwarmError> {
    let names: Vec<String> = (cfg.providers.keys())
        .filter(|p| !is_local(p) && cfg.enabled(p) && deps.readers.contains_key(*p) && wanted(p))
        .cloned()
        .collect();
    let request = usage_turn::Request::new(need, (deps.now)());
    let mine = request.take(&deps.store, &names)?;
    if mine.is_empty() {
        return Ok(());
    }
    for claim in &mine {
        deps.readers[&claim.name].configure(cfg);
    }
    // On a thread of its own, because the caller may already be inside a runtime.
    let read = std::thread::scope(|s| {
        s.spawn(|| read_all_concurrent(&mine, &deps.readers, &mut Vec::new()))
            .join()
    });
    let read = read.ok().and_then(Result::ok).unwrap_or_default();
    request.give_back_missing(&deps.store, &mine, &read)?;
    for (reading, limits) in read {
        // Waiters may use the saved reading as soon as the turn finishes.
        let saved = deps.store.save_reading(&reading);
        request.finish(
            &deps.store,
            &reading,
            &limits,
            cfg.usage.enabled,
            (deps.now)(),
        )?;
        saved?;
    }
    Ok(())
}

impl<'a> Engine<'a> {
    fn new(held: &'a Held<'a>) -> Result<Self, SwarmError> {
        let deps = held.deps;
        let (swarm, _) = held.load()?;
        let plan = plan_of(&swarm)?;
        let limits = swarm.limits(plan.request.max_workers);
        let mut engine = Self {
            held,
            deps,
            snapshot: (swarm.snapshot)
                .ok_or_else(|| SwarmError::Invalid("the swarm was not set up".into()))?,
            limits,
            plan,
            cfg: (deps.config)()?,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            active: Vec::new(),
            not_starting: NotStarting::new(),
            timed_out: BTreeSet::new(),
            failed_tries: HashSet::new(),
            choose_again: Instant::now(),
            queue_again: Instant::now(),
            count_again: Instant::now(),
            unsaved: HashMap::new(),
            others: BTreeMap::new(),
            usage: swarm.usage,
            usage_read_at: (deps.now)(),
            awake_ms: swarm.awake_ms,
            clock_ms: (deps.awake_ms)(),
        };
        let state = pace::assess(&engine.input()?).providers;
        engine.read_usage(Need::SwarmStart, |p| {
            state.get(p) != Some(&pace::ProviderState::Fresh)
        })?;
        let names: Vec<String> = engine
            .cfg
            .providers
            .keys()
            .filter(|p| !is_local(p))
            .cloned()
            .collect();
        usage_turn::wait_for_others(&deps.store, &names, (deps.now)(), WAIT_FOR_OTHERS)?;
        Ok(engine)
    }

    fn run(&mut self) -> Result<(), SwarmError> {
        let mut sampler = super::pressure::Sampler::default();
        loop {
            // A configuration that is broken for a moment does not end a swarm.
            let cfg = (self.deps.config)();
            let can_log = cfg.is_ok();
            if let Ok(cfg) = cfg {
                self.cfg = cfg;
            }
            self.count_awake_time()?;
            if (self.deps.now)().duration_since(self.usage_read_at) >= LOOK_AT_USAGE_EVERY {
                self.usage_read_at = (self.deps.now)();
                self.read_usage(Need::Swarm, |_| true)?;
            }
            let (swarm, tasks) = self.held.load()?;
            if swarm.stop_requested {
                self.stop_workers()?;
                return self.held.finish_stopped();
            }
            if (self.deps.store).view(|tx| store::is_to_pause(tx, swarm.id))? {
                if self.active.is_empty() {
                    return self.held.pause(super::PAUSED, None);
                }
                self.look_at_workers()?;
                continue;
            }
            let new = Flow::new(&self.plan, &tasks).next();
            if !new.is_empty() {
                self.deps
                    .store
                    .write_tx(|tx| store::add_tasks(tx, swarm.id, &new))?;
                continue;
            }
            match self.start_waiting(&swarm, &tasks)? {
                Turn::Again => {}
                Turn::Full if self.active.is_empty() => {
                    std::thread::sleep(TURN);
                    // Only the time in which it can work counts.
                    self.clock_ms = (self.deps.awake_ms)();
                }
                Turn::Full => self.look_at_workers()?,
                Turn::Nothing(_) if !self.active.is_empty() => self.look_at_workers()?,
                Turn::Nothing(blocked) if blocked.is_empty() => {
                    let (state, mut why) = report::outcome(&self.plan, &tasks);
                    let failed = self.run_checks(&swarm)?;
                    if self.held.load()?.0.stop_requested {
                        continue;
                    }
                    if !failed.is_empty() {
                        let missing = if why.is_empty() { "" } else { "; " };
                        why.push_str(&format!("{missing}failed checks: {}", failed.join(", ")));
                    }
                    return self.held.finish(state, &why);
                }
                Turn::Nothing(blocked) => {
                    let again = (self.deps.now)() + LOOK_AGAIN;
                    let resume_at = blocked.iter().map(|(at, _)| at.unwrap_or(again)).min();
                    let whys: BTreeSet<String> = blocked.into_iter().map(|b| b.1).collect();
                    let whys: Vec<String> = whys.into_iter().collect();
                    let why = whys.join("; ");
                    if self.plan.request.one_shot {
                        // The chooser may have been refused because the user stopped it.
                        if self.held.load()?.0.stop_requested {
                            continue;
                        }
                        if let [task] = tasks.as_slice()
                            && task.attempt > 0
                        {
                            self.give_up(&[(task, why)])?;
                            continue;
                        }
                        return self.held.finish(SwarmState::Failed, &why);
                    }
                    return self.held.pause(&why, resume_at);
                }
            }
            // Even when the menu bar app is closed. A missed sample must never stop work.
            if can_log {
                sampler.observe(
                    &self.deps.store,
                    (self.deps.now)(),
                    &self.cfg.usage,
                    self.cfg.swarm.limits.at_once,
                );
            }
        }
    }

    /// Runs the checks of the plan on the merged result and saves what came out.
    /// Returns the ones that failed.
    fn run_checks(&self, swarm: &Swarm) -> Result<Vec<String>, SwarmError> {
        let commands = &self.plan.request.checks;
        let has_changes = self.snapshot.has_changes(self.held.id).unwrap_or(false);
        if commands.is_empty() || !has_changes {
            return Ok(Vec::new());
        }
        let work = swarm_dir(&self.deps.state_dir, self.held.id).join("work");
        let (top, temp) = (work.join("checks"), work.join("checks-temp"));
        let _ = std::fs::remove_dir_all(&temp);
        let place = (git::private_dir(&temp).map_err(git::Failure::from))
            .and_then(|()| self.snapshot.check_out(self.held.id, &top, true));
        let checked = match place {
            Ok(place) => {
                let place = checks::Place {
                    dir: &place.dir,
                    temp: &temp,
                    search_path: &swarm.search_path,
                };
                let limit = Duration::from_millis(self.limits.worker_deadline_ms);
                let (store, id) = (&self.deps.store, self.held.id);
                // Only for the live card: never a reason not to check.
                let starts = |number| {
                    let total = commands.len();
                    let now = Some(store::Checking { number, total });
                    let _ = store.write_tx(|tx| store::set_checking(tx, id, now));
                };
                checks::run(&place, commands, limit, &starts, &|| {
                    let swarm = store.view(|tx| store::swarm(tx, id));
                    matches!(swarm, Ok(Some(s)) if s.stop_requested)
                })
            }
            Err(e) => {
                vec![checks::Checked::NotTested(foreign::reason(&e.to_string())); commands.len()]
            }
        };
        git::remove(&top);
        let _ = std::fs::remove_dir_all(&temp);
        let text = report::tested(commands, &checked);
        self.deps.store.write_tx(|tx| {
            store::set_checking(tx, self.held.id, None)?;
            store::update(tx, self.held.id, "tested = ?1", "1", &[&text])
        })?;
        let failed = commands.iter().zip(&checked);
        Ok(failed
            .filter(|(_, c)| matches!(c, checks::Checked::Failed(_)))
            .map(|(command, _)| format!("`{command}`"))
            .collect())
    }

    fn count_awake_time(&mut self) -> Result<(), SwarmError> {
        let clock = (self.deps.awake_ms)();
        let passed = clock - self.clock_ms;
        // Not at every turn: a kill may lose a second.
        if passed >= 1000 {
            self.clock_ms = clock;
            self.awake_ms += passed;
            let awake = self.awake_ms;
            self.deps
                .store
                .write_tx(|tx| store::update(tx, self.held.id, "awake_ms = ?1", "1", &[&awake]))?;
        }
        Ok(())
    }

    fn input(&self) -> Result<pace::Input<'_>, SwarmError> {
        let now = (self.deps.now)();
        Ok(self
            .deps
            .store
            .view(|tx| plan_input(tx, &self.cfg, &[], now))?)
    }

    /// Asks the providers that `wanted` names, unless the shared reading will do.
    fn read_usage(&mut self, need: Need, wanted: impl Fn(&str) -> bool) -> Result<(), SwarmError> {
        ask_usage(self.deps, &self.cfg, need, wanted)?;
        let readings = self.deps.store.view(|tx| tx.latest_readings())?;
        if note_first_use(&mut self.usage, &readings) {
            let usage = &self.usage;
            self.deps
                .store
                .write_tx(|tx| store::set_usage(tx, self.held.id, usage))?;
        }
        Ok(())
    }

    fn budget<'b>(
        &'b self,
        input: &'b pace::Input<'b>,
        state: &'b pace::Assessment,
        spent: &'b BTreeMap<String, f64>,
    ) -> Budget<'b> {
        Budget {
            input,
            state,
            limits: self.limits,
            usage: &self.usage,
            spent,
            others: &self.others,
        }
    }

    /// Starts what may start now, and gives up what never will.
    fn start_waiting(&mut self, swarm: &Swarm, tasks: &[Task]) -> Result<Turn, SwarmError> {
        let waiting = || tasks.iter().filter(|t| t.state == TaskState::Waiting);
        // The first try of each step in the plan keeps its place, so a long list
        // cannot use up the worker for the final report. Items, further rounds
        // and second tries share the rest.
        let planned =
            |t: &Task| t.attempt == 0 && t.round == 1 && self.plan.step(&t.step).for_each.is_none();
        let most = self.limits.max_total_workers;
        let started: u32 = tasks.iter().map(|t| t.attempt).sum();
        let left = most.saturating_sub(started as usize);
        let not_created: usize = (self.plan.steps().iter())
            .filter(|s| !tasks.iter().any(|t| t.step == s.id))
            .map(|s| s.fixed_size())
            .sum();
        let kept = not_created + waiting().filter(|t| planned(t)).count();
        let mut extra = left.saturating_sub(kept);

        let mut cut: Vec<(&Task, String)> = Vec::new();
        if self.awake_ms >= self.limits.max_awake_ms {
            let hours = self.limits.max_awake_ms as f64 / 3_600_000.0;
            cut.extend(waiting().map(|t| (t, format!("the {hours}-hour limit was reached"))));
        } else if extra == 0 {
            let rest = waiting().filter(|t| !planned(t) || left == 0);
            cut.extend(rest.map(|t| (t, format!("all {most} workers are used"))));
        }
        if !cut.is_empty() {
            return self.give_up(&cut);
        }
        let refused = !self.active.is_empty() && Instant::now() < self.choose_again;
        if refused || waiting().next().is_none() {
            return Ok(Turn::Nothing(Vec::new()));
        }
        let (at_once, now) = (self.cfg.swarm.limits.at_once, (self.deps.now)());
        let places = (self.deps.store)
            .view(|tx| store::places(tx, swarm.id, at_once, waiting().count(), now))?;
        if places == 0 && Instant::now() < self.queue_again {
            return Ok(Turn::Full);
        }

        // A server can stop between steps. Refresh only the local reading
        // before the budget rules it in or out, outside any database lock.
        if waiting().any(|t| self.plan.step(&t.step).may_use_local(&self.cfg)) {
            local::refresh(&self.deps.store, &self.cfg, now)?;
        }
        self.others = (self.deps.store).view(|tx| store::spent_by_others(tx, swarm))?;
        (self.timed_out, self.failed_tries) = (self.deps.store).view(|tx| {
            let failed = record::failed_tries(tx, swarm.id);
            Ok::<_, StoreError>((store::timed_out(tx, swarm.id)?, failed))
        })?;
        let input = self.input()?;
        let state = pace::assess(&input);
        let budget = self.budget(&input, &state, &swarm.spent);
        let mut blocked = Vec::new();
        // Tasks for the same providers, so the chooser is asked once for all.
        let mut group: Vec<&Task> = Vec::new();
        let mut group_uses = BTreeSet::new();
        let mut could_start = 0;
        let mut passed_over = BTreeMap::new();
        for task in waiting() {
            match budget.options_without(self.plan.step(&task.step), &self.not_starting) {
                Options::Never(why) => cut.push((task, why)),
                Options::Wait(reasons) => blocked.extend(reasons),
                Options::Start(free) => {
                    let (uses, avoided) = self.preferred(tasks, task, free);
                    if group.is_empty() {
                        group_uses.clone_from(&uses);
                    }
                    if !planned(task) && extra == 0 {
                        continue;
                    }
                    extra -= usize::from(!planned(task));
                    could_start += 1;
                    if uses == group_uses && group.len() < places {
                        // What the swarm itself decided explains more than a quota.
                        let mut why = avoided;
                        let step = self.plan.step(&task.step);
                        for p in budget.passed_over(step, &self.not_starting) {
                            why.pass_over(&p.provider, p.reason);
                        }
                        passed_over.insert(task.id, why.passed_over);
                        group.push(task);
                    }
                }
            }
        }
        if !cut.is_empty() {
            return self.give_up(&cut);
        }
        if group.is_empty() {
            self.queue_again = Instant::now() + QUEUE_AGAIN;
            (self.deps.store).write_tx(|tx| store::queue(tx, swarm.id, could_start, false, now))?;
            return Ok(match could_start {
                0 => Turn::Nothing(blocked),
                _ => Turn::Full,
            });
        }
        let mut chosen = self.assign(swarm, &group, &group_uses, &passed_over, could_start);
        if matches!(chosen, Err(Refusal::Because(_))) && group.len() > 1 {
            // Together they may cost more than is left.
            group.truncate(1);
            chosen = self.assign(swarm, &group, &group_uses, &passed_over, could_start);
        }
        match chosen {
            Ok(chosen) => {
                for (task, chosen) in group.into_iter().zip(chosen) {
                    self.start_worker(tasks, task, chosen)?;
                }
                Ok(Turn::Again)
            }
            Err(Refusal::Full) => Ok(Turn::Full),
            Err(Refusal::Recheck) => Ok(Turn::Again),
            Err(Refusal::Because(why)) => {
                self.choose_again = Instant::now() + CHOOSE_AGAIN;
                Ok(Turn::Nothing(vec![(None, foreign::reason(&why))]))
            }
        }
    }

    fn give_up(&self, tasks: &[(&Task, String)]) -> Result<Turn, SwarmError> {
        self.deps.store.write_tx(|tx| {
            for (task, why) in tasks {
                let (state, why) = match task.attempt {
                    0 => (TaskState::Skipped, format!("not started: {why}")),
                    _ => (
                        TaskState::Failed,
                        format!("{}; no second try: {why}", task.error),
                    ),
                };
                store::end_task(tx, self.held.id, task.id, state, &why)?;
            }
            Ok(Turn::Again)
        })
    }

    /// Where another provider is free, a second try does not go to the one that
    /// failed, and nobody judges what the same provider found. Running out of time
    /// says nothing against the provider the user put first, so it keeps the task.
    /// Also returns whom that ruled out, and why.
    fn preferred(
        &self,
        tasks: &[Task],
        task: &Task,
        mut free: BTreeSet<String>,
    ) -> (BTreeSet<String>, Why) {
        let step = self.plan.step(&task.step);
        let found_by = step
            .for_each
            .as_deref()
            .filter(|_| step.returns == ReturnType::Verdict);
        let finder = found_by.and_then(|list| {
            Flow::new(&self.plan, tasks).tasks(list, None).find(|t| {
                t.item == task.item || answer::items(&t.output).iter().any(|i| i.key == task.item)
            })
        });
        let provider = task.provider.as_str();
        let keeps = self.timed_out.contains(&task.id)
            && (step.cell(&self.cfg))
                .is_ok_and(|cell| crate::priority::provider(&self.cfg, &cell) == Some(provider));
        let failed = (task.attempt > 0 && task.conflicts == 0 && !keeps).then_some(provider);
        // Another provider is worth a try too when the last one was cut off.
        let itself =
            (task.agent_id).is_some_and(|agent| self.failed_tries.contains(&(agent, task.attempt)));
        let failed = failed.map(|p| match itself {
            true => (p, Reason::FailedBefore),
            false => (p, Reason::UsedLastTime),
        });
        let finder = finder.map(|t| (t.provider.as_str(), Reason::FoundIt));
        let mut avoided = Why::default();
        for (avoid, reason) in failed.into_iter().chain(finder) {
            if free.len() > 1 && free.remove(avoid) {
                avoided.pass_over(avoid, reason);
            }
        }
        (free, avoided)
    }

    /// Chooses a model for each task from the providers in `uses` and saves the
    /// attempts, all or none. `could_start` is how many it would start if no other
    /// swarm needed agents.
    fn assign(
        &self,
        swarm: &Swarm,
        tasks: &[&Task],
        uses: &BTreeSet<String>,
        passed_over: &BTreeMap<i64, Vec<PassedOver>>,
        could_start: usize,
    ) -> Result<Vec<Chosen>, Refusal> {
        let mut steps = Vec::with_capacity(tasks.len());
        let mut cells = Vec::with_capacity(tasks.len());
        for task in tasks {
            let step = self.plan.step(&task.step);
            let cell = step
                .cell(&self.cfg)
                .map_err(|e| Refusal::Because(e.to_string()))?;
            cells.push(cell);
            let mut step = step.pace_step();
            step.why.passed_over.clone_from(&passed_over[&task.id]);
            steps.push(step);
        }
        let exclude = self
            .cfg
            .providers
            .keys()
            .filter(|p| !uses.contains(*p))
            .cloned()
            .collect();
        let deps = server::Deps {
            codex_advisor_available: None,
            config: Arc::clone(&self.deps.config),
            store: self.deps.store.clone(),
            now: Arc::clone(&self.deps.now),
            chooser: self.deps.chooser.clone(),
            start_advisor: None,
            mode: ToolMode::Full,
            state_dir: None,
        };
        let refuse = |why: String| Err(ServerError::Message(why));
        let mut chosen = Vec::new();
        let mut refusal = None;
        let at_once = self.cfg.swarm.limits.at_once;
        let assigned = assign_with_exclude(
            &deps,
            &self.cfg,
            &steps,
            &cells,
            &exclude,
            |tx, input, out, _| {
                // Choosing takes a while, so everything is checked again.
                if store::swarm(tx, swarm.id)?.is_none_or(|s| s.stop_requested) {
                    return refuse("the user stopped it".into());
                }
                // Another swarm may have been faster.
                let now = (self.deps.now)();
                if store::places(tx, swarm.id, at_once, could_start, now)? < tasks.len() {
                    refusal = Some(Refusal::Full);
                    return refuse("all agents are at work".into());
                }
                store::queue(tx, swarm.id, could_start - tasks.len(), true, now)?;
                let state = pace::assess(input);
                let mut spent = swarm.spent.clone();
                for (task, model) in tasks.iter().zip(out.assignments) {
                    let step = self.plan.step(&task.step);
                    let budget = self.budget(input, &state, &spent);
                    match budget.standing(step, &model.provider) {
                        Standing::Free if !model.unavailable => {}
                        Standing::Free => {
                            return refuse(format!("no model is free for {}", step.id));
                        }
                        Standing::Later(_, no)
                        | Standing::Used(no)
                        | Standing::Out(no)
                        | Standing::Unread(no) => {
                            // A provider that was free before the choice is now blocked.
                            // Roll back the pick and check all providers again.
                            if self.plan.request.one_shot && !model.unavailable {
                                refusal = Some(Refusal::Recheck);
                            }
                            return refuse(no.why);
                        }
                    }
                    if !is_local(&model.provider) {
                        *spent.entry(model.provider.clone()).or_default() +=
                            estimate(&self.cfg, step);
                    }
                    let worktree = self.worktree(task);
                    let worker = store::begin_attempt(
                        tx,
                        swarm.id,
                        task,
                        &self.agent(task),
                        &model,
                        &worktree.to_string_lossy(),
                        &spent,
                    )?;
                    let new = NewAttempt {
                        owner: Owner::Swarm {
                            run: swarm.id,
                            agent: worker.agent,
                        },
                        number: task.attempt + 1,
                        chosen: &model,
                        at: now,
                    };
                    let record = record::create(tx, &self.cfg.usage, &new);
                    chosen.push(Chosen {
                        model,
                        worker,
                        record,
                    });
                }
                Ok(())
            },
        );
        match self.runtime.block_on(assigned) {
            Ok(_) => Ok(chosen),
            Err(e) => Err(refusal.unwrap_or_else(|| Refusal::Because(e.to_string()))),
        }
    }

    /// Each attempt has a folder of its own.
    fn worktree(&self, task: &Task) -> PathBuf {
        swarm_dir(&self.deps.state_dir, self.held.id)
            .join("work")
            .join(format!("{}-{}", task.id, task.attempt + 1))
    }

    /// The name in the mailbox: the step, with the task where there are several.
    fn agent(&self, task: &Task) -> String {
        let one = self.plan.step(&task.step).is_single() && self.plan.loop_of(&task.step).is_none();
        match one {
            true => task.step.clone(),
            false => format!("{}:{}", task.step, task.id),
        }
    }

    fn start_worker(
        &mut self,
        tasks: &[Task],
        task: &Task,
        chosen: Chosen,
    ) -> Result<(), SwarmError> {
        let step = self.plan.step(&task.step);
        let model = &chosen.model;
        let mut attempt = Attempt {
            task: task.clone(),
            provider: model.provider.clone(),
            agent: chosen.worker.agent,
            token: chosen.worker.token,
            record: chosen.record,
            worktree: self.worktree(task),
            place: None,
        };
        // Another task of the same choice may just have been refused.
        if let Some(why) = self.not_starting.get(&model.provider).cloned() {
            return self.take_back(attempt, &why);
        }
        let mut prepare = || -> Result<WorkerSpec, String> {
            let cli = Cli::from_provider(&model.provider).ok_or("a provider without workers")?;
            let files = (self.snapshot)
                .check_out(self.held.id, &attempt.worktree, step.edits)
                .map_err(|e| e.to_string())?;
            let changed = self.snapshot.changed(&files).map_err(|e| e.to_string())?;
            let instructions = self.snapshot.instructions().map_err(|e| e.to_string())?;
            let (top, dir) = (files.top.clone(), files.dir.clone());
            let notes = files.notes.clone();
            attempt.place = Some(files);
            let place = prompt::Place {
                id: self.held.id,
                agent: &self.agent(task),
                empty: self.snapshot.empty,
                commands: &self.plan.request.checks,
                changed: &changed,
                notes: &notes,
                top: &top,
            };
            let prompt = prompt::build(&place, &self.plan, tasks, task);
            Ok(WorkerSpec {
                cli,
                cli_model_id: model.cli_model_id.clone(),
                effort: model.effort.clone(),
                server: match cli {
                    Cli::OpenCode => Some(local::server_for(&self.cfg, &model.cli_model_id)?),
                    _ => None,
                },
                access: if step.edits {
                    Access::Edit
                } else {
                    Access::Read
                },
                top,
                dir,
                checks: self.plan.request.checks.clone(),
                prompt,
                instructions,
                token: attempt.token.clone(),
                schema: answer::schema(step.returns),
                deadline: Duration::from_millis(self.limits.worker_deadline_ms),
            })
        };
        let spec = match prepare() {
            Ok(spec) => spec,
            Err(reason) => return self.end_attempt(attempt, WorkerEnd::Failed { reason }),
        };
        match self.deps.workers.start(spec) {
            Ok(worker) => {
                self.active.push(Active {
                    attempt,
                    worker,
                    process_saved: false,
                    counted: Tokens::default(),
                    overdue_at: (self.deps.awake_ms)()
                        + self.limits.worker_deadline_ms as i64
                        + BACKSTOP_MS,
                });
                self.save_processes()
            }
            // A local server can stop at any time. That costs a try, and the
            // server is looked at again.
            Err(reason) if is_local(&attempt.provider) => {
                self.end_attempt(attempt, WorkerEnd::Failed { reason })
            }
            Err(reason) => self.take_back(attempt, &reason),
        }
    }

    /// A worker that never started costs nothing: its task is as before, and its
    /// provider gets no more work.
    fn take_back(&mut self, attempt: Attempt, why: &str) -> Result<(), SwarmError> {
        let task = &attempt.task;
        let mut spent = self.held.load()?.0.spent;
        if let Some(used) = spent.get_mut(&attempt.provider) {
            *used = (*used - estimate(&self.cfg, self.plan.step(&task.step))).max(0.0);
        }
        let now = (self.deps.now)();
        (self.deps.store).write_tx(|tx| {
            if let Some(id) = attempt.record {
                record::end(tx, id, Outcome::Refused, now);
            }
            store::drop_attempt(tx, self.held.id, task, &spent)
        })?;
        git::remove(&attempt.worktree);
        let why = reason_to_store(why, &attempt.token);
        self.not_starting.entry(attempt.provider).or_insert(why);
        Ok(())
    }

    fn save_processes(&mut self) -> Result<(), SwarmError> {
        for a in self.active.iter_mut().filter(|a| !a.process_saved) {
            if let Some(process) = a.worker.process() {
                let now = (self.deps.now)();
                (self.deps.store).write_tx(|tx| {
                    if let Some(id) = a.attempt.record {
                        record::start(tx, id, now);
                    }
                    store::set_process(tx, a.attempt.task.id, &process)
                })?;
                a.process_saved = true;
            }
        }
        Ok(())
    }

    fn look_at_workers(&mut self) -> Result<(), SwarmError> {
        self.save_processes()?;
        let slice = TURN / self.active.len() as u32;
        let mut ended = Vec::new();
        let mut i = 0;
        while i < self.active.len() {
            let a = &mut self.active[i];
            let mut end = a.worker.wait(slice);
            if end.is_none() && (self.deps.awake_ms)() >= a.overdue_at {
                if let Some(process) = a.worker.process() {
                    (self.deps.end_leftover)(&process);
                }
                end = Some(WorkerEnd::TimedOut);
            }
            match end {
                None => i += 1,
                Some(end) => ended.push((self.active.swap_remove(i), end)),
            }
        }
        // One write for all of them, so that a turn waits for it only once.
        note_counts(&mut self.unsaved, ended.iter_mut().map(|(a, _)| a));
        let due = Instant::now() >= self.count_again;
        if due {
            self.count_again = Instant::now() + COUNT_AGAIN;
            note_counts(&mut self.unsaved, &mut self.active);
        }
        if due || !ended.is_empty() {
            self.save_counts();
        }
        for (a, end) in ended {
            self.end_attempt(a.attempt, end)?;
        }
        Ok(())
    }

    /// When the database is busy, they wait for the next time.
    fn save_counts(&mut self) {
        let saved = self.unsaved.is_empty()
            || record::briefly(&self.deps.store, |tx| self.write_counts(tx)).is_some();
        if saved {
            self.unsaved.clear();
        }
    }

    /// There is no next time, so this waits like any other write.
    fn save_last_counts(&mut self) {
        note_counts(&mut self.unsaved, &mut self.active);
        if !self.unsaved.is_empty() {
            let _ = (self.deps.store).write_tx(|tx| {
                self.write_counts(tx);
                Ok::<_, StoreError>(())
            });
        }
    }

    fn write_counts(&self, tx: &Tx<'_>) {
        let now = (self.deps.now)();
        for (id, tokens) in &self.unsaved {
            record::save_tokens(tx, *id, tokens, now);
        }
    }

    /// A worker that had finished when the stop came keeps its result.
    fn stop_workers(&mut self) -> Result<(), SwarmError> {
        self.active.iter_mut().for_each(|a| a.worker.stop());
        let until = Instant::now() + STOP_GRACE;
        let mut ended = Vec::new();
        for mut a in std::mem::take(&mut self.active) {
            let left = until.saturating_duration_since(Instant::now());
            let end = a.worker.wait(left);
            ended.push((a, end));
        }
        // Also of those that were cut off, or that do not even end now.
        note_counts(&mut self.unsaved, ended.iter_mut().map(|(a, _)| a));
        self.save_counts();
        for (a, end) in ended {
            if let Some(end @ WorkerEnd::Done { .. }) = end {
                self.end_attempt(a.attempt, end)?;
            }
        }
        Ok(())
    }

    fn end_attempt(&mut self, attempt: Attempt, end: WorkerEnd) -> Result<(), SwarmError> {
        let hide = |text: &str| without_token(text, &attempt.token);
        let task = &attempt.task;
        let step = self.plan.step(&task.step);
        let minutes = self.limits.worker_deadline_ms / 60_000;
        let late = matches!(end, WorkerEnd::TimedOut);
        let outcome = match end {
            WorkerEnd::TimedOut => Outcome::TimedOut,
            WorkerEnd::Stopped => Outcome::Stopped,
            // An answer can still have the wrong form.
            WorkerEnd::Done { .. } | WorkerEnd::Failed { .. } => Outcome::Failed,
        };
        let result = match end {
            WorkerEnd::Done { text, structured } => {
                (answer::check(step.returns, &text, structured.as_ref()))
                    .map(|stored| hide(&stored))
                    .map_err(|e| {
                        format!("its answer did not have the form that was asked for: {e}")
                    })
            }
            WorkerEnd::Failed { reason } => Err(reason),
            WorkerEnd::TimedOut => Err(format!("no answer within {minutes} minutes")),
            WorkerEnd::Stopped => Err("the worker was stopped".into()),
        };
        let result = result.and_then(|output| match &attempt.place {
            Some(place) if step.edits => self
                .collect(&attempt, place)
                .map(|change| (output, Some(change)))
                .map_err(|e| format!("its changes could not be taken over: {e}")),
            _ => Ok((output, None)),
        });
        let failed = result.is_err();
        let id = self.held.id;
        match result {
            Ok((output, change)) => {
                let change = change.unwrap_or_default();
                let left_out: Vec<String> = change.left_out.iter().map(|f| hide(f)).collect();
                let ended = Task {
                    agent_id: Some(attempt.agent),
                    commit: change.commit.unwrap_or_default(),
                    output,
                    ..task.clone()
                };
                self.deps.store.write_tx(|tx| {
                    self.write_counts(tx);
                    store::set_change(tx, task.id, &ended.commit, &left_out, &ended.output)
                })?;
                self.held.merge(&self.snapshot, &ended)?;
            }
            Err(why) => {
                let state = match may_try_again(task.attempt + 1, task.conflicts) {
                    true => TaskState::Waiting,
                    false => TaskState::Failed,
                };
                let now = (self.deps.now)();
                self.deps.store.write_tx(|tx| {
                    let why = reason_to_store(&why, &attempt.token);
                    self.write_counts(tx);
                    if let Some(id) = attempt.record {
                        record::end(tx, id, outcome, now);
                    }
                    if late {
                        store::note_timeout(tx, task.id)?;
                    }
                    store::end_task(tx, id, task.id, state, &why)?;
                    store::note_progress(tx, id, now)
                })?;
            }
        }
        // Whatever could not be saved at once went with the task.
        self.unsaved.clear();
        git::remove(&attempt.worktree);
        if failed && is_local(&attempt.provider) {
            local::recheck(&self.deps.store, &self.cfg, (self.deps.now)())?;
        } else if failed {
            // Perhaps its quota is used up. The reading knows, the message may not.
            self.read_usage(Need::AgentFailed, |p| p == attempt.provider)?;
        }
        Ok(())
    }

    /// Commits what the worker of `attempt` changed.
    fn collect(&self, attempt: &Attempt, place: &git::Place) -> Result<Change, git::Failure> {
        let t = &attempt.task;
        let name = format!("{}-{}", t.id, t.attempt + 1);
        let message = format!(
            "{}\n\nSwarmyard swarm {}",
            store::label(&t.step, t.round, &t.item),
            self.held.id
        );
        (self.snapshot).collect(self.held.id, place, &name, &message, &attempt.token)
    }
}
