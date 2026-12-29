//! Swarmyard Swarm: several workers of different providers on one plan.
//!
//! `start` records the project and starts a process of its own (`run_engine`),
//! which does all the work. The other functions look at a swarm or tell it what
//! the user wants.

mod agent;
mod answer;
mod autorun;
mod budget;
mod checks;
mod engine;
mod flow;
pub mod git;
mod hold;
mod plan;
pub mod pressure;
mod prompt;
mod report;
pub mod saved;
mod store;

pub use agent::{AgentRequest, AgentResult, agent_result, start_agent};
pub use answer::{Item, Judgement, Verdict};
pub use budget::SwarmLimits;
pub use engine::run_engine;
pub use plan::{PlanStepSpec, RepeatSpec, RepeatUntil, ReturnType, StartRequest};
pub(crate) use store::any_running;
pub(crate) use store::checking;
pub use store::{Checking, FinishedNotice, SwarmState, SwarmView, TaskState, TaskView, name_of};

use crate::advice::Notifier;
use crate::chooser::Chooser;
use crate::config::{Config, ConfigError};
use crate::hub::{self, HubError, Participant};
use crate::pace;
use crate::provider::ProviderReader;
use crate::runner::worker::{ProcessId, Workers};
use crate::store::{Store, StoreError};
use crate::usage_turn;
use hold::{Held, UNATTENDED};
use jiff::{SignedDuration, Timestamp};
use plan::Plan;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;

/// Worktrees and the snapshot stay this long after the end.
const KEEP_FILES: SignedDuration = SignedDuration::from_hours(7 * 24);
const LOOK_EVERY: Duration = Duration::from_millis(200);

#[derive(Debug, Error)]
pub enum SwarmError {
    #[error("there is no swarm {0}")]
    NotFound(i64),
    #[error("swarm {0} is doing exactly this already; wait for it or stop it first")]
    AlreadyRunning(i64),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Hub(#[from] HubError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// The session that gets the note about the end. Empty for a person's terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Starter {
    pub cli: String,
    pub session: String,
}

/// Why a swarm waits that was asked to.
const PAUSED: &str = "paused on request";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// At once: running workers are cut off.
    Stop,
    /// Running workers may finish, and nothing new starts.
    Pause,
    Resume,
}

#[derive(Clone, PartialEq, Serialize)]
pub struct Started {
    /// None after a dry run.
    pub swarm_id: Option<i64>,
    /// For the lead's mailbox. Whoever answers the lead adds it on purpose;
    /// printing this struct does not show it.
    #[serde(skip)]
    pub coordinator_token: String,
    /// Workers the plan needs at least. Lists and rounds add more.
    pub workers_planned: usize,
    pub limits: SwarmLimits,
    pub warnings: Vec<String>,
}

impl std::fmt::Debug for Started {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Started")
            .field("swarm_id", &self.swarm_id)
            .field("workers_planned", &self.workers_planned)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

pub type ChooserSource = Arc<dyn Fn(&Config) -> Option<Arc<dyn Chooser>> + Send + Sync>;

/// The world around a swarm, so tests can bring their own.
#[derive(Clone)]
pub struct SwarmDeps {
    pub store: Store,
    /// Files of the swarms are in `swarms/<id>` below it.
    pub state_dir: PathBuf,
    pub config: Arc<dyn Fn() -> Result<Arc<Config>, ConfigError> + Send + Sync>,
    pub readers: HashMap<String, Arc<dyn ProviderReader>>,
    pub notifier: Arc<dyn Notifier>,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    /// A clock that stands still while this Mac sleeps.
    pub awake_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub chooser: Option<ChooserSource>,
    pub workers: Arc<dyn Workers>,
    pub end_leftover: Arc<dyn Fn(&ProcessId) + Send + Sync>,
    /// Starts `run_engine` for a swarm in a process of its own.
    pub launch_engine: Arc<dyn Fn(i64) -> Result<(), String> + Send + Sync>,
    pub keep_awake: bool,
}

impl SwarmDeps {
    /// A system notification, unless the app's card shows the same already.
    fn tell(&self, title: &str, text: &str) {
        if !crate::live::card_is_on(&self.state_dir) {
            let _ = self.notifier.notify(title, text);
        }
    }
}

/// A little longer than a backup takes to answer.
const WAIT_FOR_USAGE: Duration = Duration::from_secs(16);

/// What the stored readings say about a plan before it starts.
struct FirstLook {
    readings: std::collections::BTreeMap<String, crate::provider::Reading>,
    refused: Option<String>,
    waiting: bool,
    any_known: bool,
}

fn first_look(
    deps: &SwarmDeps,
    cfg: &Config,
    plan: &Plan,
    limits: SwarmLimits,
    now: Timestamp,
) -> Result<FirstLook, SwarmError> {
    let input = pace::Input {
        config: cfg,
        now,
        readings: deps.store.view(|tx| tx.latest_readings())?,
        pending: Vec::new(),
        cursors: HashMap::new(),
        prefer: Vec::new(),
        exclude: Default::default(),
    };
    let state = pace::assess(&input);
    let budget = budget::Budget {
        input: &input,
        state: &state,
        limits,
        usage: &budget::Usage::new(),
        spent: &Default::default(),
        others: &Default::default(),
    };
    let mut waiting = false;
    let mut refused = None;
    for step in plan.steps() {
        match budget.options(step) {
            budget::Options::Never(why) => {
                refused = Some(format!("step {:?} cannot run: {why}", step.id));
                break;
            }
            budget::Options::Wait(_) => waiting = true,
            budget::Options::Start(_) => {}
        }
    }
    let refused = refused.or_else(|| budget.too_much(plan.steps()));
    let any_known = (state.providers.keys()).any(|p| state.usage_known(p));
    Ok(FirstLook {
        refused,
        waiting,
        any_known,
        readings: input.readings,
    })
}

/// Checks the plan and, unless it is a dry run, starts it.
pub fn start(deps: &SwarmDeps, request: StartRequest, by: Starter) -> Result<Started, SwarmError> {
    start_grouped(deps, request, by, None)
}

/// The group is not part of the request: a stored plan has to stay readable for the
/// versions that open sessions still run.
fn start_grouped(
    deps: &SwarmDeps,
    request: StartRequest,
    by: Starter,
    group: Option<&crate::live::AgentGroup>,
) -> Result<Started, SwarmError> {
    let cfg = (deps.config)()?;
    let limits = SwarmLimits::new(&cfg.swarm, request.max_workers);
    let plan = Plan::check(request, &cfg, limits.max_total_workers).map_err(SwarmError::Invalid)?;
    let request = &plan.request;
    let now = (deps.now)();
    let mut started = Started {
        swarm_id: None,
        coordinator_token: String::new(),
        workers_planned: plan.fixed_workers(),
        limits,
        warnings: Vec::new(),
    };
    let plan_json =
        serde_json::to_string(request).map_err(|e| SwarmError::Invalid(e.to_string()))?;
    let running =
        |tx: &crate::store::Tx<'_>| store::running_with(tx, &request.workspace, &plan_json);
    // Recover a dead engine before deciding whether there is still an agent
    // to join. Its checkout may differ from the user's current one.
    // The agent stays in the group it was started for: another session may ask the same.
    if request.one_shot
        && let Some(id) = deps.store.view(running)?
        && revive_one(deps, id, now)?
    {
        started.swarm_id = Some(id);
        return Ok(started);
    }
    // Nobody asks a local server before there is work for it, so ask now. Otherwise
    // the check below would refuse a model that is ready.
    if plan.steps().iter().any(|step| step.may_use_local(&cfg)) {
        crate::provider::local::refresh(&deps.store, &cfg, now)?;
    }
    let mut first = first_look(deps, &cfg, &plan, limits, now)?;
    if first.refused.is_some() {
        // A backup's old failure may be over, and nobody else reads its usage again.
        let readings = &first.readings;
        let failed = |p: &str| {
            !crate::providers::is_main(p)
                && readings
                    .get(p)
                    .is_some_and(|r| !crate::provider::grok::signed_in(r))
        };
        engine::ask_usage(deps, &cfg, usage_turn::Need::SwarmStart, failed)?;
        // Somebody else may be asking right now.
        let names: Vec<String> = readings.keys().filter(|p| failed(p)).cloned().collect();
        usage_turn::wait_for_others(&deps.store, &names, now, WAIT_FOR_USAGE)?;
        first = first_look(deps, &cfg, &plan, limits, now)?;
    }
    if let Some(why) = first.refused {
        return Err(SwarmError::Invalid(why));
    }
    if first.waiting
        && !request.one_shot
        && !first.any_known
        && !plan.steps().iter().any(|step| step.may_use_local(&cfg))
    {
        let warning = "no provider has a usable usage reading; the swarm waits until one has";
        started.warnings.push(warning.into());
    }
    let edits = plan.steps().iter().any(|s| s.edits);
    if edits {
        let missing = git::editable(&request.workspace, request.ignore_uncommitted)
            .map_err(|e| SwarmError::Invalid(e.to_string()))?
            .1;
        started.warnings.extend(missing);
    } else if !request.include_untracked {
        let new = git::new_files(&request.workspace);
        let new = new.map_err(|e| SwarmError::Invalid(e.to_string()))?;
        started.warnings.extend(new);
    }
    if request.dry_run {
        return Ok(started);
    }

    revive(deps);
    let mut usage = budget::Usage::new();
    budget::note_first_use(&mut usage, &first.readings);
    let Some((held, token)) = deps.store.write_tx(|tx| {
        // Two callers may have checked at the same time.
        if let Some(same) = running(tx)? {
            if request.one_shot {
                started.swarm_id = Some(same);
                return Ok(None);
            }
            return Err(SwarmError::AlreadyRunning(same));
        }
        let lead = Participant::default();
        let run = hub::create_run_for_workspace_tx(tx, now, &request.workspace, &lead, &[])?;
        let new = store::NewSwarm {
            goal: &request.goal,
            project: &request.workspace.to_string_lossy(),
            plan_json: &plan_json,
            limits,
            search_path: &std::env::var("PATH").unwrap_or_default(),
            lead_cli: &by.cli,
            lead_session: &by.session,
            usage: &usage,
        };
        store::insert(tx, run.run_id, &new, now)?;
        crate::live::name_run(tx, run.run_id, &request.workspace, &request.name)?;
        if let Some(group) = group {
            crate::live::group_run(tx, run.run_id, group)?;
        }
        // Held before anybody else can see it: it has no files yet.
        let held = Held::claim(deps, run.run_id, Duration::ZERO)?
            .ok_or(SwarmError::AlreadyRunning(run.run_id))?;
        Ok(Some((held, run.coordinator_token)))
    })?
    else {
        return Ok(started);
    };
    let id = held.id;
    let dir = git::swarm_dir(&deps.state_dir, id);
    let copy = if edits {
        git::Snapshot::take_to_edit(&request.workspace, &dir, id, request.ignore_uncommitted)
    } else {
        git::Snapshot::take(&request.workspace, &dir, id, request.include_untracked)
    };
    let set_up = copy
        .map_err(|e| format!("copy the project: {e}"))
        .and_then(|snapshot| {
            (deps
                .store
                .write_tx(|tx| store::set_snapshot(tx, id, Some(&snapshot))))
            .map_err(|e: StoreError| e.to_string())?;
            (deps.launch_engine)(id).map_err(|e| format!("start the engine: {e}"))?;
            Ok(snapshot)
        });
    let snapshot = match set_up {
        Ok(snapshot) => snapshot,
        Err(why) => {
            held.finish(SwarmState::Failed, &why)?;
            return Err(SwarmError::Invalid(why));
        }
    };
    // The engine waits for this.
    drop(held);
    if snapshot.empty {
        let warning =
            "the project is not a git repository, so the workers start in an empty folder";
        started.warnings.push(warning.into());
    }
    if !snapshot.left_out.is_empty() {
        started.warnings.push(format!(
            "the workers do not get {} files, such as {}",
            snapshot.left_out.len(),
            snapshot.left_out[0]
        ));
    }
    if !request.one_shot {
        deps.tell(&format!("Swarm {id} started"), &request.name);
    }
    started.swarm_id = Some(id);
    started.coordinator_token = token;
    Ok(started)
}

/// Keeps the plan of swarm `id` under a name.
pub fn save(
    deps: &SwarmDeps,
    folder: &Path,
    id: i64,
    name: &str,
    replace: bool,
) -> Result<saved::SavedSwarm, SwarmError> {
    saved::save(folder, name, &stored(deps, id)?.plan_json, replace)
}

/// Returns when the swarm has changed since `after_change`, does not run, or
/// `at_most` is over.
pub fn wait(
    deps: &SwarmDeps,
    id: i64,
    after_change: i64,
    at_most: Duration,
) -> Result<SwarmView, SwarmError> {
    revive(deps);
    let until = Instant::now() + at_most;
    loop {
        let view = show_stored(deps, id)?;
        let left = until.saturating_duration_since(Instant::now());
        if view.change > after_change || view.state != SwarmState::Running || left.is_zero() {
            return Ok(view);
        }
        std::thread::sleep(left.min(LOOK_EVERY));
    }
}

pub fn control(deps: &SwarmDeps, id: i64, action: Action) -> Result<SwarmView, SwarmError> {
    stored(deps, id)?;
    match action {
        Action::Stop => {
            let set = "stop_requested = 1, why = 'stopping', change = change + 1";
            let open = "state IN ('running', 'paused') AND stop_requested = 0";
            deps.store
                .write_tx(|tx| store::update(tx, id, set, open, &[]))?;
            // Without an engine nobody else would end it.
            if let Some(held) = Held::claim(deps, id, Duration::from_millis(100))? {
                held.may_go_on()?;
            }
        }
        Action::Pause => pause(deps, id)?,
        Action::Resume => resume(deps, id)?,
    }
    show_stored(deps, id)
}

fn pause(deps: &SwarmDeps, id: i64) -> Result<(), SwarmError> {
    let swarm = stored(deps, id)?;
    if swarm.state.has_ended() || swarm.stop_requested {
        let state = match swarm.stop_requested {
            true if !swarm.state.has_ended() => "stopping".to_string(),
            _ => name_of(swarm.state),
        };
        return Err(SwarmError::Invalid(format!(
            "swarm {id} is {state}, so there is nothing to pause"
        )));
    }
    deps.store.write_tx(|tx| store::ask_to_pause(tx, id))?;
    // Without an engine nobody else would do it.
    if let Some(held) = Held::claim(deps, id, Duration::from_millis(100))? {
        let (swarm, _) = held.load()?;
        if !swarm.state.has_ended() {
            held.pause(PAUSED, None)?;
        }
    }
    Ok(())
}

/// Lets a paused or stopped swarm go on. Finished tasks stay finished, and what
/// it has used still counts.
fn resume(deps: &SwarmDeps, id: i64) -> Result<(), SwarmError> {
    let no = |why: &str| Err(SwarmError::Invalid(format!("swarm {id} {why}")));
    // The engine that just paused or stopped it may be on its way out.
    let held = Held::claim(deps, id, Duration::from_secs(2))?;
    let swarm = stored(deps, id)?;
    match (swarm.state, held) {
        (SwarmState::Done | SwarmState::Failed, _) => {
            let state = name_of(swarm.state);
            no(&format!(
                "has ended ({state}) and cannot go on; start a new one"
            ))
        }
        (SwarmState::Stopped, _) if swarm.snapshot.is_none() => {
            no("has no copy of the project any more; start a new one")
        }
        (SwarmState::Running, _) if !swarm.stop_requested => {
            Ok(deps.store.write_tx(|tx| store::go_on(tx, id))?)
        }
        (SwarmState::Paused | SwarmState::Stopped, Some(held)) => {
            let now = (deps.now)();
            let resumed = deps.store.write_tx(|tx| store::resume(tx, id, Some(now)))?;
            if !resumed {
                held.may_go_on()?; // The user wants it stopped.
                return no("is stopping; try again in a moment");
            }
            drop(held);
            (deps.launch_engine)(id)
                .map_err(|e| SwarmError::Invalid(format!("start the engine: {e}")))
        }
        _ => no("is stopping; try again in a moment"),
    }
}

/// The newest first.
pub fn list(deps: &SwarmDeps, limit: usize) -> Result<Vec<SwarmView>, SwarmError> {
    revive(deps);
    Ok(deps.store.view(|tx| store::views(tx, limit))?)
}

/// The newest first, without waking engines or writing to the database.
pub fn views(store: &Store, limit: usize) -> Result<Vec<SwarmView>, SwarmError> {
    Ok(store.view(|tx| store::views(tx, limit))?)
}

/// All open swarms plus recent history, so a busy project cannot hide live work.
pub fn desktop_views(store: &Store, history: usize) -> Result<Vec<SwarmView>, SwarmError> {
    Ok(store.view(|tx| store::desktop_views(tx, history, jiff::Timestamp::now()))?)
}

pub(crate) fn views_since_tx(
    tx: &crate::store::Tx<'_>,
    since: i64,
    now: jiff::Timestamp,
) -> Result<Vec<SwarmView>, crate::store::StoreError> {
    store::views_since(tx, since, now)
}

pub(crate) fn view_tx(
    tx: &crate::store::Tx<'_>,
    id: i64,
) -> Result<Option<SwarmView>, crate::store::StoreError> {
    store::view(tx, id)
}

/// One swarm as stored, without waking engines or writing to the database.
pub fn view(store: &Store, id: i64) -> Result<SwarmView, SwarmError> {
    store
        .view(|tx| store::view(tx, id))?
        .ok_or(SwarmError::NotFound(id))
}

/// The canonical on-disk `result.md` path of swarm `id` under `state_dir`.
pub fn result_file(state_dir: &Path, id: i64) -> PathBuf {
    git::swarm_dir(state_dir, id).join("result.md")
}

pub fn show(deps: &SwarmDeps, id: i64) -> Result<SwarmView, SwarmError> {
    revive(deps);
    show_stored(deps, id)
}

fn stored(deps: &SwarmDeps, id: i64) -> Result<store::Swarm, SwarmError> {
    (deps.store.view(|tx| store::swarm(tx, id))?).ok_or(SwarmError::NotFound(id))
}

fn show_stored(deps: &SwarmDeps, id: i64) -> Result<SwarmView, SwarmError> {
    (deps.store.view(|tx| store::view(tx, id))?).ok_or(SwarmError::NotFound(id))
}

/// The whole `result.md`, or None while the swarm has no end.
pub fn result_text(deps: &SwarmDeps, id: i64) -> Result<Option<String>, SwarmError> {
    let swarm = stored(deps, id)?;
    Ok(Some(swarm.result_md).filter(|text| !text.is_empty()))
}

/// The PATH of whoever started the swarm. An engine started in the background
/// would not find the workers' programs without it.
pub fn search_path(store: &Store, id: i64) -> Result<String, SwarmError> {
    let swarm = store.view(|tx| store::swarm(tx, id))?;
    Ok(swarm.ok_or(SwarmError::NotFound(id))?.search_path)
}

/// The user has seen the result.
pub fn mark_opened(deps: &SwarmDeps, id: i64) -> Result<bool, SwarmError> {
    let now = (deps.now)().as_millisecond();
    let set = "opened_at = ?1, change = change + 1";
    let ended = "finished_at IS NOT NULL AND opened_at IS NULL";
    Ok(deps
        .store
        .write_tx(|tx| store::update(tx, id, set, ended, &[&now]))?)
}

/// Swarms that ended and whose starting session was not told yet. Each comes once.
pub fn take_finished_notes(
    store: &Store,
    cli: &str,
    session: &str,
    now: Timestamp,
) -> Result<Vec<FinishedNotice>, SwarmError> {
    Ok(store.write_tx(|tx| store::take_notes(tx, cli, session, now))?)
}

/// Looks after all swarms: starts an engine where one died or a pause is over,
/// and ends or pauses a swarm that must not go on by itself.
pub fn revive(deps: &SwarmDeps) {
    let now = (deps.now)();
    let open = "state IN ('running', 'paused') ORDER BY run_id";
    for swarm in deps
        .store
        .view(|tx| store::swarms(tx, open, []))
        .unwrap_or_default()
    {
        // One that cannot be helped now is looked at again next time.
        let _ = revive_one(deps, swarm.id, now);
    }
}

/// True when an engine is already there or was started again.
fn revive_one(deps: &SwarmDeps, id: i64, now: Timestamp) -> Result<bool, SwarmError> {
    let Some(held) = Held::claim(deps, id, Duration::ZERO)? else {
        return Ok(true);
    };
    let (swarm, _) = held.load()?;
    let due = match swarm.state {
        SwarmState::Running => true,
        SwarmState::Paused => swarm.resume_at.is_some_and(|t| t <= now),
        _ => return Ok(false),
    };
    if due && !swarm.stop_requested {
        if now.duration_since(swarm.progress_at) > UNATTENDED {
            let mut why = "nothing happened for 12 hours".to_string();
            if !swarm.why.is_empty() {
                why.push_str(&format!(" ({})", swarm.why));
            }
            held.pause(&why, None)?;
            return Ok(false);
        }
        if swarm.state == SwarmState::Paused {
            deps.store.write_tx(|tx| store::resume(tx, id, None))?;
        }
    }
    if !held.may_go_on()? {
        return Ok(false);
    }
    drop(held);
    (deps.launch_engine)(id).map_err(SwarmError::Invalid)?;
    Ok(true)
}

/// Deletes what only the workers of long ended swarms needed. Results and
/// branches stay.
pub fn cleanup(deps: &SwarmDeps) {
    let now = (deps.now)();
    let old = deps.store.view(|tx| store::expired(tx, now, KEEP_FILES));
    for id in old.unwrap_or_default().into_iter().map(|s| s.id) {
        let Ok(Some(held)) = Held::claim(deps, id, Duration::ZERO) else {
            continue;
        };
        // The user may have resumed it since we looked.
        if let Ok((swarm, _)) = held.load()
            && swarm.state.has_ended()
            && let Some(snapshot) = swarm.snapshot
        {
            snapshot.forget(&git::swarm_dir(&deps.state_dir, id), id);
            let _ = (deps.store).write_tx(|tx| store::set_snapshot(tx, id, None));
        }
    }
}

#[cfg(test)]
mod tests;
