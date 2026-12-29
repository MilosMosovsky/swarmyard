//! The tables `swarms` and `swarm_tasks`, and what others see of them.

use crate::config::SwarmConfig;
use crate::hub::{self, HubError, Participant};
use crate::pace::Assignment;
use crate::runner::worker::ProcessId;
use crate::store::{StoreError, Tx};
use crate::swarm::budget::{SwarmLimits, Usage};
use crate::swarm::flow::NewTask;
use crate::swarm::git::Snapshot;
use jiff::{SignedDuration, Timestamp};
use rusqlite::{OptionalExtension, Params, Row, params, types::Type};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmState {
    Running,
    Paused,
    Done,
    Failed,
    Stopped,
}

impl SwarmState {
    /// Nothing happens any more unless the user resumes a stopped one.
    pub fn has_ended(self) -> bool {
        !matches!(self, Self::Running | Self::Paused)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    #[default]
    Waiting,
    Running,
    Done,
    Failed,
    Skipped,
    /// Its changes could not be merged; they are kept on a branch of their own.
    Conflict,
}

impl Task {
    /// Its worker is done, and its changes wait for the merge.
    pub fn is_to_be_merged(&self) -> bool {
        self.state == TaskState::Running && !self.output.is_empty()
    }
}

impl TaskState {
    pub fn is_final(self) -> bool {
        !matches!(self, Self::Waiting | Self::Running)
    }
}

/// The name of a state as serde writes it: in JSON, in the database and for people.
pub fn name_of(state: impl Serialize) -> String {
    match serde_json::to_value(state) {
        Ok(serde_json::Value::String(name)) => name,
        other => unreachable!("not a plain enum: {other:?}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskView {
    #[serde(skip)]
    pub agent_id: Option<i64>,
    pub step: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub item: String,
    pub round: u32,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

impl TaskView {
    /// How people read it: `check, round 2 [src/login.rs: missing check]`.
    pub fn label(&self) -> String {
        label(&self.step, self.round, &self.item)
    }
}

pub(crate) fn label(step: &str, round: u32, item: &str) -> String {
    let mut label = step.to_string();
    if round > 1 {
        label.push_str(&format!(", round {round}"));
    }
    if !item.is_empty() {
        label.push_str(&format!(" [{item}]"));
    }
    label
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmView {
    pub id: i64,
    pub goal: String,
    pub project: String,
    pub state: SwarmState,
    /// Why it is paused, failed or incomplete.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at: Option<Timestamp>,
    /// Ready steps currently requesting a shared slot, for desktop snapshots only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<usize>,
    pub done: usize,
    /// Tasks known so far: lists and further rounds add more.
    pub total: usize,
    pub tasks: Vec<TaskView>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result_path: String,
    pub started_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<Timestamp>,
    pub change: i64,
    pub opened: bool,
}

/// A swarm that ended, for the session that started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedNotice {
    pub swarm_id: i64,
    pub one_shot: bool,
    pub goal: String,
    pub project: String,
    pub state: SwarmState,
    pub why: String,
    pub result_path: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Swarm {
    pub id: i64,
    pub goal: String,
    pub project: String,
    pub plan_json: String,
    pub weekly_share: f64,
    limits: Option<SwarmLimits>,
    pub search_path: String,
    pub snapshot: Option<Snapshot>,
    pub branch: String,
    /// What the checks said about the branch, as Markdown.
    pub tested: String,
    pub state: SwarmState,
    pub stop_requested: bool,
    pub why: String,
    pub resume_at: Option<Timestamp>,
    pub awake_ms: i64,
    pub starts: u32,
    pub progress_at: Timestamp,
    pub usage: Usage,
    pub spent: BTreeMap<String, f64>,
    pub change: i64,
    pub result_path: String,
    pub result_md: String,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    pub opened: bool,
}

impl Swarm {
    /// Older swarms used fixed defaults, with only their share and plan saved.
    pub fn limits(&self, max_workers: Option<usize>) -> SwarmLimits {
        self.limits.unwrap_or_else(|| {
            let config = SwarmConfig {
                weekly_share: self.weekly_share,
                ..SwarmConfig::default()
            };
            SwarmLimits::new(&config, max_workers)
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Task {
    pub id: i64,
    pub step: String,
    pub round: u32,
    pub item: String,
    pub item_json: String,
    pub agent_id: Option<i64>,
    /// Of the last attempt.
    pub model: String,
    pub provider: String,
    pub state: TaskState,
    /// How many workers were started for it.
    pub attempt: u32,
    pub worktree: String,
    /// What it changed, when that was committed.
    pub commit: String,
    pub conflicts: u32,
    /// Files it wrote that are not in the commit.
    pub left_out: Vec<String>,
    pub process: Option<ProcessId>,
    pub output: String,
    pub error: String,
}

pub(crate) struct NewSwarm<'a> {
    pub goal: &'a str,
    pub project: &'a str,
    pub plan_json: &'a str,
    pub limits: SwarmLimits,
    pub search_path: &'a str,
    pub lead_cli: &'a str,
    pub lead_session: &'a str,
    pub usage: &'a Usage,
}

fn bad_column(
    column: &str,
    e: impl Into<Box<dyn std::error::Error + Send + Sync>>,
) -> rusqlite::Error {
    let e = format!("swarm column {column}: {}", e.into());
    rusqlite::Error::FromSqlConversionFailure(0, Type::Text, e.into())
}

fn state<T: DeserializeOwned>(row: &Row<'_>) -> rusqlite::Result<T> {
    let name = serde_json::Value::String(row.get("state")?);
    serde_json::from_value(name).map_err(|e| bad_column("state", e))
}

fn json<T: DeserializeOwned>(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<T>> {
    let text: Option<String> = row.get(column)?;
    let parse = |t: String| serde_json::from_str(&t).map_err(|e| bad_column(column, e));
    text.map(parse).transpose()
}

fn time(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<Timestamp>> {
    let ms: Option<i64> = row.get(column)?;
    let parse = |ms| Timestamp::from_millisecond(ms).map_err(|e| bad_column(column, e));
    ms.map(parse).transpose()
}

fn to_json(value: impl Serialize) -> Result<String, StoreError> {
    serde_json::to_string(&value).map_err(|e| StoreError::Invalid(e.to_string()))
}

/// A database opened read-only may come from before swarms.
fn has_tables(tx: &Tx<'_>) -> Result<bool, StoreError> {
    let sql = "SELECT COUNT(*) = 2 FROM sqlite_schema WHERE name IN ('swarms', 'swarm_tasks')";
    Ok(tx.conn().query_row(sql, [], |r| r.get(0))?)
}

/// Swarms by a condition of ours, never by one from outside.
pub(crate) fn swarms(
    tx: &Tx<'_>,
    condition: &'static str,
    params: impl Params,
) -> Result<Vec<Swarm>, StoreError> {
    if !has_tables(tx)? {
        return Ok(Vec::new());
    }
    // A read-only connection can still see a database from before this table.
    let has_limits: bool = tx.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'swarm_limits')",
        [],
        |row| row.get(0),
    )?;
    let limits = if has_limits {
        "(SELECT limits_json FROM swarm_limits WHERE run_id = swarms.run_id)"
    } else {
        "NULL"
    };
    let mut stmt = tx.conn().prepare(&format!(
        "SELECT *, {limits} AS limits_json FROM swarms WHERE {condition}"
    ))?;
    let rows = stmt.query_map(params, |row| {
        let started_at = time(row, "started_at")?.unwrap_or_default();
        Ok(Swarm {
            id: row.get("run_id")?,
            goal: row.get("goal")?,
            project: row.get("project")?,
            plan_json: row.get("plan_json")?,
            weekly_share: row.get("weekly_share")?,
            limits: json(row, "limits_json")?,
            search_path: row.get("search_path")?,
            snapshot: json(row, "snapshot_json")?,
            branch: row.get("branch")?,
            tested: row.get("tested")?,
            state: state(row)?,
            stop_requested: row.get("stop_requested")?,
            why: row.get("why")?,
            resume_at: time(row, "resume_at")?,
            awake_ms: row.get("awake_ms")?,
            starts: row.get("starts")?,
            progress_at: time(row, "progress_at")?.unwrap_or(started_at),
            usage: json(row, "usage_json")?.unwrap_or_default(),
            spent: json(row, "spent_json")?.unwrap_or_default(),
            change: row.get("change")?,
            result_path: row.get("result_path")?,
            result_md: row.get("result_md")?,
            started_at,
            finished_at: time(row, "finished_at")?,
            opened: time(row, "opened_at")?.is_some(),
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn swarm(tx: &Tx<'_>, id: i64) -> Result<Option<Swarm>, StoreError> {
    Ok(swarms(tx, "run_id = ?1", [id])?.pop())
}

pub(crate) fn tasks(tx: &Tx<'_>, id: i64) -> Result<Vec<Task>, StoreError> {
    let mut stmt = tx.conn().prepare(
        "SELECT t.*, COALESCE(a.model, '') AS model, COALESCE(a.origin, '') AS origin \
         FROM swarm_tasks t LEFT JOIN agents a ON a.id = t.agent_id \
         WHERE t.run_id = ?1 ORDER BY t.id",
    )?;
    let rows = stmt.query_map([id], |row| {
        let origin: String = row.get("origin")?;
        Ok(Task {
            id: row.get("id")?,
            step: row.get("step")?,
            round: row.get("round")?,
            item: row.get("item")?,
            item_json: row.get("item_json")?,
            agent_id: row.get("agent_id")?,
            model: row.get("model")?,
            provider: crate::config::origin_provider(&origin)
                .unwrap_or_default()
                .into(),
            state: state(row)?,
            attempt: row.get("attempt")?,
            worktree: row.get("worktree")?,
            commit: row.get("commit_id")?,
            conflicts: row.get("conflicts")?,
            left_out: json(row, "left_out")?.unwrap_or_default(),
            process: json(row, "process_json")?,
            output: row.get("output")?,
            error: row.get("error")?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn view_of(tx: &Tx<'_>, s: Swarm) -> Result<SwarmView, StoreError> {
    let tasks: Vec<TaskView> = (tasks(tx, s.id)?.into_iter())
        .map(|t| TaskView {
            agent_id: t.agent_id,
            step: t.step,
            item: t.item,
            round: t.round,
            state: t.state,
            model: t.model,
            provider: t.provider,
            why: t.error,
        })
        .collect();
    Ok(SwarmView {
        id: s.id,
        goal: s.goal,
        project: s.project,
        state: s.state,
        why: s.why,
        resume_at: s.resume_at,
        queued: None,
        done: tasks.iter().filter(|t| t.state == TaskState::Done).count(),
        total: tasks.len(),
        tasks,
        branch: s.branch,
        result_path: s.result_path,
        started_at: s.started_at,
        finished_at: s.finished_at,
        change: s.change,
        opened: s.opened,
    })
}

pub(crate) fn view(tx: &Tx<'_>, id: i64) -> Result<Option<SwarmView>, StoreError> {
    swarm(tx, id)?.map(|s| view_of(tx, s)).transpose()
}

/// Recent history must not push open swarms out of the desktop counters.
pub(crate) fn desktop_views(
    tx: &Tx<'_>,
    history: usize,
    now: Timestamp,
) -> Result<Vec<SwarmView>, StoreError> {
    let condition = "state IN ('running','paused') OR run_id IN (
        SELECT run_id FROM swarms WHERE state NOT IN ('running','paused')
        ORDER BY run_id DESC LIMIT ?1) ORDER BY run_id DESC";
    let found = swarms(tx, condition, [i64::try_from(history).unwrap_or(i64::MAX)])?;
    with_queues(tx, found, now)
}

/// Every open swarm and all that ended after `since`.
pub(crate) fn views_since(
    tx: &Tx<'_>,
    since: i64,
    now: Timestamp,
) -> Result<Vec<SwarmView>, StoreError> {
    let condition = "state IN ('running','paused') OR finished_at > ?1 ORDER BY run_id DESC";
    with_queues(tx, swarms(tx, condition, [since])?, now)
}

fn with_queues(
    tx: &Tx<'_>,
    found: Vec<Swarm>,
    now: Timestamp,
) -> Result<Vec<SwarmView>, StoreError> {
    let mut views = found
        .into_iter()
        .map(|s| view_of(tx, s))
        .collect::<Result<Vec<_>, _>>()?;
    if !views.is_empty()
        && tx.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='swarm_queue')",
            [],
            |row| row.get::<_, bool>(0),
        )?
    {
        let counts = slot_counts(tx, now)?;
        for view in views.iter_mut().filter(|v| v.state == SwarmState::Running) {
            view.queued = Some(counts.get(&view.id).map_or(0, |c| c.queued as usize));
        }
    }
    Ok(views)
}

#[derive(Default)]
pub(super) struct Counts {
    pub running: i64,
    pub pending: i64,
    pub queued: i64,
}

/// The dock and the history must count the same requests. A pending step can
/// still be waiting on a dependency, and a dead engine stops renewing its request.
pub(super) fn slot_counts(
    tx: &Tx<'_>,
    now: Timestamp,
) -> Result<BTreeMap<i64, Counts>, StoreError> {
    let mut stmt = tx.conn().prepare_cached(
        "SELECT s.run_id, COUNT(*) FILTER (WHERE t.state='running'),
                COUNT(*) FILTER (WHERE t.state='waiting'), COALESCE(q.wants, 0)
         FROM swarms s LEFT JOIN swarm_tasks t ON t.run_id=s.run_id
         LEFT JOIN swarm_queue q ON q.run_id=s.run_id AND q.seen > ?1 AND q.wants > 0
             AND s.stop_requested=0 AND NOT EXISTS (SELECT 1 FROM swarm_pauses p WHERE p.run_id=s.run_id)
         WHERE s.state='running' GROUP BY s.run_id"
    )?;
    let rows = stmt.query_map([now.as_millisecond() - STILL_WAITS_MS], |r| {
        let pending = r.get::<_, i64>(2)?;
        Ok((
            r.get(0)?,
            Counts {
                running: r.get(1)?,
                pending,
                queued: pending.min(r.get(3)?),
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The newest first.
pub(crate) fn views(tx: &Tx<'_>, limit: usize) -> Result<Vec<SwarmView>, StoreError> {
    let newest = "1 ORDER BY run_id DESC LIMIT ?1";
    let found = swarms(tx, newest, [i64::try_from(limit).unwrap_or(i64::MAX)])?;
    found.into_iter().map(|s| view_of(tx, s)).collect()
}

pub(crate) fn insert(
    tx: &Tx<'_>,
    id: i64,
    new: &NewSwarm<'_>,
    now: Timestamp,
) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, search_path, \
                            lead_cli, lead_session, usage_json, state, progress_at, started_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'running', ?10, ?10)",
        params![
            id,
            new.goal,
            new.project,
            new.plan_json,
            new.limits.weekly_share,
            new.search_path,
            new.lead_cli,
            new.lead_session,
            to_json(new.usage)?,
            now.as_millisecond(),
        ],
    )?;
    tx.conn().execute(
        "INSERT INTO swarm_limits(run_id, limits_json) VALUES (?1, ?2)",
        params![id, to_json(new.limits)?],
    )?;
    Ok(())
}

pub(crate) fn any_running(tx: &Tx<'_>) -> Result<bool, StoreError> {
    let sql = "SELECT EXISTS (SELECT 1 FROM swarms WHERE state = 'running')";
    Ok(tx.conn().query_row(sql, [], |r| r.get(0))?)
}

pub(crate) fn running_with(
    tx: &Tx<'_>,
    project: &Path,
    plan_json: &str,
) -> Result<Option<i64>, StoreError> {
    let same = "state = 'running' AND stop_requested = 0 AND project = ?1 AND plan_json = ?2";
    let found = swarms(tx, same, [&*project.to_string_lossy(), plan_json])?;
    Ok(found.first().map(|s| s.id))
}

/// Who waits for an agent says so again within this time, or no longer counts.
const STILL_WAITS_MS: i64 = 15_000;

/// How many of the `wants` agents swarm `id` may start now. All swarms of this
/// Mac share the `at_once` agents: the next one goes to the swarm with the
/// fewest at work, and among those to the one that has waited longest.
pub(crate) fn places(
    tx: &Tx<'_>,
    id: i64,
    at_once: usize,
    wants: usize,
    now: Timestamp,
) -> Result<usize, StoreError> {
    struct Waits {
        id: i64,
        at_work: usize,
        since: i64,
        wants: usize,
    }
    let now = now.as_millisecond();
    let sql = "SELECT s.run_id, \
                 (SELECT COUNT(*) FROM swarm_tasks t \
                  WHERE t.run_id = s.run_id AND t.state = 'running'), \
                 q.since, COALESCE(q.wants, 0) \
               FROM swarms s LEFT JOIN swarm_queue q \
                 ON q.run_id = s.run_id AND q.seen > ?1 \
               WHERE s.state = 'running'";
    let mut stmt = tx.conn().prepare_cached(sql)?;
    let rows = stmt.query_map([now - STILL_WAITS_MS], |r| {
        Ok(Waits {
            id: r.get(0)?,
            at_work: r.get::<_, i64>(1)? as usize,
            since: r.get::<_, Option<i64>>(2)?.unwrap_or(now),
            wants: r.get::<_, i64>(3)? as usize,
        })
    })?;
    let mut all = rows.collect::<Result<Vec<_>, _>>()?;
    for s in all.iter_mut().filter(|s| s.id == id) {
        s.wants = wants;
    }
    let at_work: usize = all.iter().map(|s| s.at_work).sum();
    let mut mine = 0;
    for _ in at_work..at_once {
        let waiting = all.iter_mut().filter(|s| s.wants > 0);
        let Some(next) = waiting.min_by_key(|s| (s.at_work, s.since, s.id)) else {
            break;
        };
        next.wants -= 1;
        next.at_work += 1;
        mine += usize::from(next.id == id);
    }
    Ok(mine)
}

/// Says that swarm `id` could start `wants` more agents than it may. With
/// `got_some` it waits from now on, behind the others.
pub(crate) fn queue(
    tx: &Tx<'_>,
    id: i64,
    wants: usize,
    got_some: bool,
    now: Timestamp,
) -> Result<(), StoreError> {
    let now = now.as_millisecond();
    if wants == 0 {
        (tx.conn()).execute("DELETE FROM swarm_queue WHERE run_id = ?1", [id])?;
        return Ok(());
    }
    tx.conn().execute(
        "INSERT INTO swarm_queue(run_id, wants, since, seen) VALUES (?1, ?2, ?3, ?3) \
         ON CONFLICT(run_id) DO UPDATE SET wants = ?2, seen = ?3, \
           since = CASE WHEN ?4 OR seen <= ?5 THEN ?3 ELSE since END",
        params![id, wants as i64, now, got_some, now - STILL_WAITS_MS],
    )?;
    Ok(())
}

/// What other swarms are expected to have used of each provider while `swarm`
/// ran. One that began earlier counts in full, as nobody knows how much of it
/// was before.
pub(crate) fn spent_by_others(
    tx: &Tx<'_>,
    swarm: &Swarm,
) -> Result<BTreeMap<String, f64>, StoreError> {
    let meanwhile = "run_id != ?1 AND (state = 'running' OR started_at >= ?2 OR finished_at >= ?2)";
    let mut spent = BTreeMap::new();
    for other in swarms(tx, meanwhile, [swarm.id, swarm.started_at.as_millisecond()])? {
        for (provider, share) in other.spent {
            *spent.entry(provider).or_default() += share;
        }
    }
    Ok(spent)
}

/// One update of a swarm, on `condition`. Says whether it happened.
pub(crate) fn update(
    tx: &Tx<'_>,
    id: i64,
    set: &'static str,
    condition: &'static str,
    values: &[&dyn rusqlite::ToSql],
) -> Result<bool, StoreError> {
    let sql = format!("UPDATE swarms SET {set} WHERE run_id = {id} AND ({condition})");
    Ok(tx.conn().execute(&sql, values)? == 1)
}

pub(crate) fn set_snapshot(
    tx: &Tx<'_>,
    id: i64,
    snapshot: Option<&Snapshot>,
) -> Result<bool, StoreError> {
    let json = snapshot.map(to_json).transpose()?;
    update(tx, id, "snapshot_json = ?1", "1", &[&json])
}

pub(crate) fn set_usage(tx: &Tx<'_>, id: i64, usage: &Usage) -> Result<bool, StoreError> {
    update(tx, id, "usage_json = ?1", "1", &[&to_json(usage)?])
}

/// Asks a swarm to pause when its running workers are done.
pub(crate) fn ask_to_pause(tx: &Tx<'_>, id: i64) -> Result<(), StoreError> {
    let set = "why = 'pausing', change = change + 1";
    if update(tx, id, set, "state = 'running' AND stop_requested = 0", &[])? {
        (tx.conn()).execute(
            "INSERT INTO swarm_pauses(run_id) VALUES (?1) ON CONFLICT DO NOTHING",
            [id],
        )?;
    }
    Ok(())
}

pub(crate) fn is_to_pause(tx: &Tx<'_>, id: i64) -> Result<bool, StoreError> {
    let sql = "SELECT EXISTS (SELECT 1 FROM swarm_pauses WHERE run_id = ?1)";
    Ok(tx.conn().query_row(sql, [id], |r| r.get(0))?)
}

/// Returns whether the swarm was asked to pause.
fn forget_pause(tx: &Tx<'_>, id: i64) -> Result<bool, StoreError> {
    let sql = "DELETE FROM swarm_pauses WHERE run_id = ?1";
    Ok(tx.conn().execute(sql, [id])? == 1)
}

/// A swarm that was asked to pause and still runs goes on as before.
pub(crate) fn go_on(tx: &Tx<'_>, id: i64) -> Result<(), StoreError> {
    if forget_pause(tx, id)? {
        update(
            tx,
            id,
            "why = '', change = change + 1",
            "state = 'running'",
            &[],
        )?;
    }
    Ok(())
}

/// Lets a swarm go on. What it has used so far still counts.
pub(crate) fn resume(tx: &Tx<'_>, id: i64, by_user: Option<Timestamp>) -> Result<bool, HubError> {
    let rests = "state = 'stopped' OR state = 'paused' AND stop_requested = 0";
    // The user starts the count of failed starts and of hours anew.
    let set = "state = 'running', why = '', resume_at = NULL, change = change + 1, \
               starts = CASE WHEN ?1 IS NULL THEN starts ELSE 0 END, tested = '', \
               progress_at = COALESCE(?1, progress_at), \
               stop_requested = 0, result_path = '', result_md = '', \
               finished_at = NULL, delivered_at = NULL, opened_at = NULL";
    let resumed = update(tx, id, set, rests, &[&by_user.map(|t| t.as_millisecond())])?;
    if resumed {
        forget_pause(tx, id)?;
        hub::reopen_run_tx(tx, id)?;
    }
    Ok(resumed)
}

/// Not when the user wants it stopped. One that was asked to pause does not go
/// on by itself, whatever else it waits for. A clean pause is no failed start.
pub(crate) fn pause(
    tx: &Tx<'_>,
    id: i64,
    why: &str,
    resume_at: Option<Timestamp>,
) -> Result<bool, StoreError> {
    let set = "state = 'paused', why = ?1, resume_at = ?2, starts = MAX(starts - 1, 0), \
               change = change + 1";
    let open = "state IN ('running', 'paused') AND stop_requested = 0";
    let asked = forget_pause(tx, id)?;
    let resume_at = resume_at.filter(|_| !asked);
    update(
        tx,
        id,
        set,
        open,
        &[&why, &resume_at.map(|t| t.as_millisecond())],
    )
}

pub(crate) fn finish(
    tx: &Tx<'_>,
    id: i64,
    state: SwarmState,
    why: &str,
    result: (&str, &str),
    now: Timestamp,
) -> Result<(), HubError> {
    let set = "state = ?1, why = ?2, result_path = ?3, result_md = ?4, finished_at = ?5, \
               resume_at = NULL, change = change + 1";
    let (path, text) = result;
    let values: [&dyn rusqlite::ToSql; 5] =
        [&name_of(state), &why, &path, &text, &now.as_millisecond()];
    update(tx, id, set, "state IN ('running', 'paused')", &values)?;
    hub::close_run_tx(tx, id, now)
}

pub(crate) fn add_tasks(tx: &Tx<'_>, id: i64, new: &[NewTask]) -> Result<(), StoreError> {
    for t in new {
        let state = t.skipped.map_or(TaskState::Waiting, |_| TaskState::Skipped);
        tx.conn().execute(
            "INSERT INTO swarm_tasks(run_id, step, round, item, item_json, state, error) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                t.step,
                t.round,
                t.item,
                t.item_json,
                name_of(state),
                t.skipped.unwrap_or("")
            ],
        )?;
    }
    update(tx, id, "change = change + 1", "1", &[])?;
    Ok(())
}

/// Who works on an attempt.
pub(crate) struct Worker {
    pub agent: i64,
    pub token: String,
}

/// Saves an attempt before its worker starts, with what it will cost.
pub(crate) fn begin_attempt(
    tx: &Tx<'_>,
    id: i64,
    task: &Task,
    name: &str,
    chosen: &Assignment,
    worktree: &str,
    spent: &BTreeMap<String, f64>,
) -> Result<Worker, HubError> {
    let worker = Participant {
        cli_model_id: chosen.cli_model_id.clone(),
        model: chosen.model.clone(),
        origin: crate::config::provider_origin(&chosen.provider)
            .unwrap_or_default()
            .into(),
    };
    let (agent, token) = match task.agent_id {
        Some(agent_id) => (agent_id, hub::retoken_agent_tx(tx, agent_id, &worker)?),
        None => hub::add_worker_tx(tx, id, name, &worker)?,
    };
    tx.conn()
        .execute(
            "UPDATE swarm_tasks SET state = 'running', agent_id = ?1, attempt = attempt + 1, \
                                    worktree = ?2, process_json = NULL, error = '' \
             WHERE id = ?3",
            params![agent, worktree, task.id],
        )
        .map_err(StoreError::from)?;
    crate::live::began(tx, agent, &chosen.effort)?;
    update(
        tx,
        id,
        "spent_json = ?1, change = change + 1",
        "1",
        &[&to_json(spent)?],
    )?;
    Ok(Worker { agent, token })
}

/// Takes back an attempt whose worker never started: the task waits as before,
/// with its tries, and `spent` is without the worker's share.
pub(crate) fn drop_attempt(
    tx: &Tx<'_>,
    id: i64,
    task: &Task,
    spent: &BTreeMap<String, f64>,
) -> Result<(), StoreError> {
    end_task(tx, id, task.id, TaskState::Waiting, &task.error)?;
    let sql = "UPDATE swarm_tasks SET attempt = ?1 WHERE id = ?2";
    tx.conn().execute(sql, params![task.attempt, task.id])?;
    // The next try avoids the provider of the last worker that did run.
    if let Some(agent) = task.agent_id {
        let origin = crate::config::provider_origin(&task.provider).unwrap_or_default();
        let sql = "UPDATE agents SET model = ?1, origin = ?2 WHERE id = ?3";
        tx.conn().execute(sql, params![task.model, origin, agent])?;
    }
    update(tx, id, "spent_json = ?1", "1", &[&to_json(spent)?])?;
    Ok(())
}

/// The try of `task` that runs now ran out of time.
pub(crate) fn note_timeout(tx: &Tx<'_>, task: i64) -> Result<(), StoreError> {
    let sql = "INSERT OR IGNORE INTO swarm_timeouts(task_id, attempt) \
               SELECT id, attempt FROM swarm_tasks WHERE id = ?1";
    tx.conn().execute(sql, [task])?;
    Ok(())
}

/// The tasks of a swarm whose last try ran out of time.
pub(crate) fn timed_out(tx: &Tx<'_>, id: i64) -> Result<BTreeSet<i64>, StoreError> {
    let mut stmt = tx.conn().prepare_cached(
        "SELECT t.id FROM swarm_tasks t \
         JOIN swarm_timeouts o ON o.task_id = t.id AND o.attempt = t.attempt \
         WHERE t.run_id = ?1",
    )?;
    let ids = stmt.query_map([id], |row| row.get(0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

pub(crate) fn set_process(tx: &Tx<'_>, task: i64, process: &ProcessId) -> Result<(), StoreError> {
    let sql = "UPDATE swarm_tasks SET process_json = ?1 WHERE id = ?2";
    tx.conn().execute(sql, params![to_json(process)?, task])?;
    Ok(())
}

/// Which of the plan's checks runs now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Checking {
    /// From 1.
    pub number: usize,
    pub total: usize,
}

pub(crate) fn set_checking(
    tx: &Tx<'_>,
    id: i64,
    checking: Option<Checking>,
) -> Result<(), StoreError> {
    match checking {
        Some(c) => tx.conn().execute(
            "INSERT OR REPLACE INTO swarm_checks(run_id, number, total) VALUES (?1, ?2, ?3)",
            params![id, c.number as i64, c.total as i64],
        )?,
        None => (tx.conn()).execute("DELETE FROM swarm_checks WHERE run_id = ?1", [id])?,
    };
    Ok(())
}

pub(crate) fn checking(tx: &Tx<'_>, id: i64) -> Result<Option<Checking>, StoreError> {
    let sql = "SELECT number, total FROM swarm_checks WHERE run_id = ?1";
    let row = |r: &rusqlite::Row<'_>| {
        Ok(Checking {
            number: r.get::<_, i64>(0)? as usize,
            total: r.get::<_, i64>(1)? as usize,
        })
    };
    Ok(tx.conn().query_row(sql, [id], row).optional()?)
}

/// Saves what a worker answered and changed, before that is merged.
pub(crate) fn set_change(
    tx: &Tx<'_>,
    task: i64,
    commit: &str,
    left_out: &[String],
    output: &str,
) -> Result<(), StoreError> {
    let sql = "UPDATE swarm_tasks SET commit_id = ?1, left_out = ?2, output = ?3 WHERE id = ?4";
    (tx.conn()).execute(sql, params![commit, to_json(left_out)?, output, task])?;
    Ok(())
}

pub(crate) fn count_conflict(tx: &Tx<'_>, task: i64) -> Result<(), StoreError> {
    let sql = "UPDATE swarm_tasks SET conflicts = conflicts + 1 WHERE id = ?1";
    tx.conn().execute(sql, [task])?;
    Ok(())
}

/// Ends an attempt, or a task that will not run. `text` is the answer of a task
/// that is done and the reason otherwise. A task that fails after its changes
/// could not be merged still has those.
pub(crate) fn end_task(
    tx: &Tx<'_>,
    id: i64,
    task: i64,
    state: TaskState,
    text: &str,
) -> Result<(), StoreError> {
    let (output, error) = if state == TaskState::Done {
        (text, "")
    } else {
        ("", text)
    };
    tx.conn().execute(
        "UPDATE swarm_tasks \
         SET state = CASE WHEN ?1 IN ('failed', 'skipped') AND commit_id != '' \
                     THEN 'conflict' ELSE ?1 END, \
             output = ?2, error = ?3, process_json = NULL, worktree = '' \
         WHERE id = ?4",
        params![name_of(state), output, error, task],
    )?;
    let agent: Option<i64> = (tx.conn()).query_row(
        "SELECT agent_id FROM swarm_tasks WHERE id = ?1",
        [task],
        |r| r.get(0),
    )?;
    if let Some(agent) = agent {
        crate::live::ended(tx, agent, state == TaskState::Done)?;
    }
    update(tx, id, "change = change + 1", "1", &[])?;
    Ok(())
}

pub(crate) fn note_progress(tx: &Tx<'_>, id: i64, now: Timestamp) -> Result<(), StoreError> {
    let now = now.as_millisecond();
    update(tx, id, "starts = 0, progress_at = ?1", "1", &[&now])?;
    Ok(())
}

/// Only the session that started it takes its note.
pub(super) fn take_note(
    tx: &Tx<'_>,
    id: i64,
    cli: &str,
    session: &str,
    now: Timestamp,
) -> Result<(), StoreError> {
    let due = "finished_at IS NOT NULL AND delivered_at IS NULL \
               AND lead_cli = ?2 AND lead_session = ?3";
    let values: [&dyn rusqlite::ToSql; 3] = [&now.as_millisecond(), &cli, &session];
    update(tx, id, "delivered_at = ?1", due, &values)?;
    Ok(())
}

pub(crate) fn take_notes(
    tx: &Tx<'_>,
    cli: &str,
    session: &str,
    now: Timestamp,
) -> Result<Vec<FinishedNotice>, StoreError> {
    if session.is_empty() {
        return Ok(Vec::new());
    }
    let due = "lead_cli = ?1 AND lead_session = ?2 AND finished_at IS NOT NULL \
               AND delivered_at IS NULL ORDER BY finished_at";
    let found = swarms(tx, due, [cli, session])?;
    for s in &found {
        take_note(tx, s.id, cli, session, now)?;
    }
    let note = |s: Swarm| FinishedNotice {
        swarm_id: s.id,
        one_shot: super::hold::plan_of(&s).is_ok_and(|p| p.request.one_shot),
        goal: s.goal,
        project: s.project,
        state: s.state,
        why: s.why,
        result_path: s.result_path,
    };
    Ok(found.into_iter().map(note).collect())
}

/// Ended swarms whose files were kept long enough.
pub(crate) fn expired(
    tx: &Tx<'_>,
    now: Timestamp,
    keep: SignedDuration,
) -> Result<Vec<Swarm>, StoreError> {
    let before = now.as_millisecond() - keep.as_millis() as i64;
    swarms(
        tx,
        "finished_at <= ?1 AND snapshot_json IS NOT NULL",
        [before],
    )
}
