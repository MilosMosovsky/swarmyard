//! Who is at work right now: swarms and planned runs with their agents, for the
//! app's live card.
//!
//! An agent of a run counts from the moment it joins. When it ends is known for
//! the ones Swarmyard started itself and from Claude Code's own events; the
//! others end with their run.

use crate::advisor::jobs::still_working;
use crate::config::origin_provider;
use crate::stats::Source;
use crate::stats::so_far::{self, SoFar};
use crate::store::{Store, StoreError, Tx};
use crate::swarm::{self, Checking, SwarmState, SwarmView, TaskState};
use crate::usage::or_empty;
use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::path::Path;

/// How long a group that ended is still told about, so nobody misses the end.
const TELL_END_MS: i64 = 60_000;
/// A run nobody closed and nothing moved in for this long is forgotten.
const FORGET_MS: i64 = 3 * 3_600_000;
/// The same when none of its agents is at work.
const IDLE_MS: i64 = 10 * 60_000;
const LIMIT: usize = 5;
/// An agent that starts later than this after the others of its group ended is the
/// start of another job of the same name.
const NEW_JOB_MS: i64 = 10 * 60_000;
/// How long before the last start of a name its earlier runs can have begun to count
/// with it. The card reads every second, and a name can be years old.
const LOOK_BACK_MS: i64 = 24 * 3_600_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Live {
    pub now: Timestamp,
    /// Newest first.
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupKind {
    Swarm,
    Run,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Group {
    pub id: i64,
    /// Every run whose tokens it adds up, also those whose agents it does not show.
    #[serde(skip)]
    pub runs: Vec<i64>,
    pub kind: GroupKind,
    /// The path of the project, the same for everything that belongs to it.
    pub project: String,
    /// The folder name of the project; empty when it is not known.
    pub project_name: String,
    /// In how many folders its agents work. `project` is the first of them.
    pub folders: usize,
    /// What the swarm or run is for; empty when its starter did not say.
    pub name: String,
    /// Agents that a session started one by one, and no swarm.
    pub solo: bool,
    /// The starter said which job they belong to, so more of them can join.
    pub grouped: bool,
    pub state: SwarmState,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// How many agents are expected so far.
    pub planned: usize,
    pub queued: Option<usize>,
    /// The check that runs on the result, once the agents are done.
    pub checking: Option<Checking>,
    pub agents: Vec<LiveAgent>,
    /// What all its tries used; `None` when nobody knows and nobody will tell.
    pub tokens: Option<SoFar>,
    /// What its workers said to everybody and answered each other; `None` when
    /// none of those shown started to talk.
    pub chat: Option<Chat>,
    /// The questions of its workers that the advisor is answering now.
    pub advising: Vec<Advice>,
}

/// The first message of a worker to everybody and the replies of workers to it.
/// Who and when only: what was said is never read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Chat {
    /// The message that started it.
    pub id: i64,
    pub run_id: i64,
    /// The agent that started it.
    pub from: i64,
    /// The agent of the first other worker who replied.
    pub replier: Option<i64>,
    pub messages: u32,
    pub started_at: Timestamp,
    pub last_at: Timestamp,
}

/// A question to the advisor. Who and when only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Advice {
    pub id: i64,
    /// The agent that asked.
    pub agent_id: i64,
    /// The advisor's provider and model.
    pub provider: String,
    pub model: String,
    pub started_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveAgent {
    pub id: i64,
    /// The swarm or run it belongs to. A group can hold several.
    pub run_id: i64,
    pub title: String,
    /// Provider name. Empty while nobody is chosen.
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    /// `light`, `standard` or `frontier` by the user's settings, which the app
    /// looks up; `None` when the model is in no level.
    pub level: Option<String>,
    pub state: AgentState,
    /// It is done and was seen to succeed, not only taken to be over.
    pub confirmed: bool,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentState {
    Waiting,
    Running,
    Done,
    Failed,
}

const CARD_LOCK: &str = "card.lock";

/// Says that the app shows its card, for as long as the file is kept. The system
/// lets go of it when the app ends in any way.
pub fn card_on(state_dir: &Path) -> Option<File> {
    let file = File::options()
        .create(true)
        .append(true)
        .open(state_dir.join(CARD_LOCK))
        .ok()?;
    file.try_lock().ok().map(|()| file)
}

/// Whether the app shows its card, so nothing else has to tell about swarms.
pub(crate) fn card_is_on(state_dir: &Path) -> bool {
    File::open(state_dir.join(CARD_LOCK))
        .is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

/// The longest name of a swarm, run or step, in characters.
const MAX_NAME: usize = 60;

/// A name as it is shown: one line, not empty and not long.
pub(crate) fn checked_name(what: &str, name: &str) -> Result<String, String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(format!(
            "{what} must say in 1 to {MAX_NAME} characters what it is for, such as \"Fix the login redirect\""
        ));
    }
    Ok(name)
}

/// Notes what a run or swarm is for.
pub(crate) fn name_run(
    tx: &Tx<'_>,
    run_id: i64,
    project: &Path,
    name: &str,
) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT INTO run_task(run_id, project, name) VALUES (?1, ?2, ?3)",
        params![run_id, project.to_string_lossy(), name],
    )?;
    Ok(())
}

/// The job that an agent belongs to, together with others of the same session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGroup {
    /// Told apart by the tools server, which every session has for itself. Which
    /// session it is can only be guessed, and two of them must never be mixed.
    pub starter: String,
    pub name: String,
}

pub(crate) fn group_run(tx: &Tx<'_>, run_id: i64, group: &AgentGroup) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT INTO agent_groups(run_id, starter, name) VALUES (?1, ?2, ?3)",
        params![run_id, group.starter, group.name],
    )?;
    Ok(())
}

fn group_of(tx: &Tx<'_>, run_id: i64) -> Result<Option<AgentGroup>, StoreError> {
    if !has_table(tx, "agent_groups")? {
        return Ok(None);
    }
    let sql = "SELECT starter, name FROM agent_groups WHERE run_id = ?1";
    let read = |r: &rusqlite::Row<'_>| {
        Ok(AgentGroup {
            starter: r.get(0)?,
            name: r.get(1)?,
        })
    };
    Ok(tx.conn().query_row(sql, [run_id], read).optional()?)
}

/// A reader changes nothing, so it can see a database from before a table.
fn has_table(tx: &Tx<'_>, name: &str) -> Result<bool, StoreError> {
    let sql = "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)";
    Ok(tx.conn().query_row(sql, [name], |r| r.get(0))?)
}

fn name_of(tx: &Tx<'_>, run_id: i64) -> Result<Option<(String, String)>, StoreError> {
    if !has_table(tx, "run_task")? {
        return Ok(None);
    }
    let sql = "SELECT project, name FROM run_task WHERE run_id = ?1";
    Ok((tx.conn())
        .query_row(sql, [run_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// Notes what a planned step is about.
pub(crate) fn describe_step(
    tx: &Tx<'_>,
    run_id: i64,
    step: &str,
    title: &str,
    effort: &str,
) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT INTO agent_work(agent_id, title, effort) \
         SELECT id, ?3, ?4 FROM agents WHERE run_id = ?1 AND step = ?2 \
         ON CONFLICT(agent_id) DO UPDATE SET title = excluded.title, effort = excluded.effort",
        params![run_id, step, title, effort],
    )?;
    Ok(())
}

/// The agent joined. Joining again changes nothing.
pub(crate) fn joined(tx: &Tx<'_>, agent_id: i64) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT INTO agent_work(agent_id, began_at) \
         SELECT id, ?2 FROM agents WHERE id = ?1 AND role = 'worker' \
         ON CONFLICT(agent_id) DO UPDATE SET began_at = COALESCE(began_at, excluded.began_at)",
        params![agent_id, now_ms()],
    )?;
    Ok(())
}

/// A worker starts, possibly again in the place of one that ended.
pub(crate) fn began(tx: &Tx<'_>, agent_id: i64, effort: &str) -> Result<(), StoreError> {
    tx.conn().execute(
        "INSERT INTO agent_work(agent_id, effort, began_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(agent_id) DO UPDATE SET \
           effort = excluded.effort, began_at = excluded.began_at, ended_at = NULL, ok = NULL",
        params![agent_id, effort, now_ms()],
    )?;
    Ok(())
}

pub(crate) fn ended(tx: &Tx<'_>, agent_id: i64, ok: bool) -> Result<(), StoreError> {
    tx.conn().execute(
        "UPDATE agent_work SET ended_at = ?2, ok = ?3 WHERE agent_id = ?1 AND began_at NOTNULL",
        params![agent_id, now_ms(), ok],
    )?;
    Ok(())
}

pub(crate) fn has_ended(tx: &Tx<'_>, agent_id: i64) -> Result<bool, StoreError> {
    Ok(work_of(tx, agent_id)?.ended.is_some())
}

/// The agent goes on after its end was noted.
pub(crate) fn resumed(tx: &Tx<'_>, agent_id: i64) -> Result<(), StoreError> {
    tx.conn().execute(
        "UPDATE agent_work SET ended_at = NULL, ok = NULL WHERE agent_id = ?1",
        [agent_id],
    )?;
    Ok(())
}

/// The step of each worker of a run, by agent.
pub(crate) fn steps(store: &Store, run_id: i64) -> Result<HashMap<i64, String>, StoreError> {
    store.view(|tx| {
        let mut stmt = (tx.conn()).prepare("SELECT id, step FROM agents WHERE run_id = ?1")?;
        let rows = stmt.query_map([run_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

/// Only shown, never compared with a stored plan, so it needs no injected clock.
fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Everything at work now, and what ended within the last minute. `home` is not
/// a project: a run started there has no title.
pub fn load(store: &Store, home: Option<&Path>, now: Timestamp) -> Result<Live, StoreError> {
    load_since(store, home, now, started_up(), true)
}

/// The same with every run on its own, for those who write to one or stop one.
pub(crate) fn load_runs(store: &Store, now: Timestamp) -> Result<Live, StoreError> {
    load_since(store, None, now, started_up(), false)
}

/// When this computer started. No agent from before that can still be at work.
fn started_up() -> Option<Timestamp> {
    #[cfg(target_os = "macos")]
    {
        let mut at = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        // SAFETY: the name ends with a zero, and `at` has room for the `size` bytes.
        let got = unsafe {
            libc::sysctlbyname(
                c"kern.boottime".as_ptr(),
                (&raw mut at).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (got == 0)
            .then(|| Timestamp::from_second(at.tv_sec).ok())
            .flatten()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let at = stat.lines().find_map(|l| l.strip_prefix("btime "))?;
        Timestamp::from_second(at.trim().parse().ok()?).ok()
    }
}

fn load_since(
    store: &Store,
    home: Option<&Path>,
    now: Timestamp,
    started_up: Option<Timestamp>,
    join_jobs: bool,
) -> Result<Live, StoreError> {
    store.view(|tx| {
        let mut groups = swarm_groups(tx, now, join_jobs)?;
        groups.extend(run_groups(tx, home, now, started_up)?);
        groups.sort_by_key(|g| std::cmp::Reverse((g.started_at, g.id)));
        let mut groups = in_place(groups);
        groups.sort_by_key(|group| group.finished_at.is_some());
        let active = groups.partition_point(|group| group.finished_at.is_none());
        groups.truncate(active.max(LIMIT));
        add_activity(tx, &mut groups, now)?;
        add_tokens(tx, &mut groups, now, started_up)?;
        Ok(Live { now, groups })
    })
}

/// One group for each task of a project. An agent takes the place of an earlier
/// one that did the same step, as a step that is planned again is the same work.
/// Swarms of the same name can also work side by side. Takes and gives the newest
/// first.
fn in_place(groups: Vec<Group>) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    for mut old in groups {
        // Its runs are already together, and others of that name are other jobs.
        if old.grouped {
            out.push(old);
            continue;
        }
        let same = |g: &&mut Group| {
            !g.grouped && (g.kind, &g.project, &g.name) == (old.kind, &old.project, &old.name)
        };
        let Some(new) = out.iter_mut().find(same) else {
            out.push(old);
            continue;
        };
        // A swarm is started again as a whole.
        if old.kind == GroupKind::Swarm {
            if old.finished_at.is_none() {
                out.push(old);
            } else {
                new.runs.append(&mut old.runs);
            }
            continue;
        }
        new.runs.append(&mut old.runs);
        old.agents
            .retain(|a| !new.agents.iter().any(|n| n.title == a.title));
        if old.agents.is_empty() {
            continue;
        }
        let failed = [new.state, old.state].contains(&SwarmState::Failed);
        new.finished_at = new.finished_at.zip(old.finished_at).map(|(a, b)| a.max(b));
        new.state = match new.finished_at {
            None => SwarmState::Running,
            Some(_) if failed => SwarmState::Failed,
            Some(_) => SwarmState::Done,
        };
        new.planned += old.agents.len();
        new.agents.append(&mut old.agents);
    }
    out
}

/// Gives each group what its runs used, with one reading for all of them.
fn add_tokens(
    tx: &Tx<'_>,
    groups: &mut [Group],
    now: Timestamp,
    started_up: Option<Timestamp>,
) -> Result<(), StoreError> {
    or_empty(add_earlier_runs(tx, groups, now, started_up))?;
    let runs: Vec<i64> = groups.iter().flat_map(|g| g.runs.iter().copied()).collect();
    let used = so_far::by_run(tx, &runs)?;
    for group in groups {
        group.tokens = so_far::of_group(&used, &group.runs, group.finished_at.is_none());
    }
    Ok(())
}

/// Adds the runs that were started again under the same name and are no longer
/// told about. Without them the number would fall a minute after a new start.
fn add_earlier_runs(
    tx: &Tx<'_>,
    groups: &mut [Group],
    now: Timestamp,
    started_up: Option<Timestamp>,
) -> Result<(), StoreError> {
    let mut taken: HashSet<i64> = groups.iter().flat_map(|g| g.runs.iter().copied()).collect();
    let mut named: Vec<&mut Group> = (groups.iter_mut())
        .filter(|g| !g.grouped && !g.name.is_empty())
        .collect();
    // With several of one name side by side, the newest has the earlier ones, also
    // when it ends first.
    named.sort_by_key(|g| std::cmp::Reverse((g.started_at, g.id)));
    for group in named {
        let earlier = same_name(tx, group, now, started_up)?;
        let earlier = since_the_pause(earlier).into_iter();
        group.runs.extend(earlier.filter(|&id| taken.insert(id)));
    }
    Ok(())
}

/// The run of a group and those of its name before it, newest first.
const SAME_NAME: &str = "SELECT t.run_id, COALESCE(s.started_at, MIN(w.began_at)), \
            s.run_id IS NOT NULL, s.finished_at, r.closed_at, {MOVED}, \
            MAX(w.began_at NOTNULL AND w.ended_at IS NULL) \
     FROM run_task t JOIN runs r ON r.id = t.run_id \
     LEFT JOIN swarms s ON s.run_id = t.run_id \
     LEFT JOIN agents a ON a.run_id = t.run_id AND a.role = 'worker' \
     LEFT JOIN agent_work w ON w.agent_id = a.id \
     WHERE t.project = ?1 AND t.name = ?2 AND t.run_id <= ?3 \
       AND NOT EXISTS (SELECT 1 FROM agent_groups g WHERE g.run_id = t.run_id) \
     GROUP BY t.run_id ORDER BY t.run_id DESC";

/// The runs that a group of this kind and name can go on from, oldest first.
fn same_name(
    tx: &Tx<'_>,
    group: &Group,
    now: Timestamp,
    started_up: Option<Timestamp>,
) -> Result<Vec<Span>, StoreError> {
    let sql = SAME_NAME.replace("{MOVED}", MOVED);
    let mut stmt = tx.conn().prepare_cached(&sql)?;
    let mut rows = stmt.query(params![group.project, group.name, group.id])?;
    let oldest = group.started_at.as_millisecond() - LOOK_BACK_MS;
    let mut out = Vec::new();
    // The index gives them one by one, so what is older is never read.
    while let Some(r) = rows.next()? {
        // Nobody joined it.
        let Some(began) = r.get::<_, Option<i64>>(1)? else {
            continue;
        };
        if began < oldest {
            break;
        }
        let is_swarm: bool = r.get(2)?;
        if is_swarm != (group.kind == GroupKind::Swarm) {
            continue;
        }
        let ended = if is_swarm {
            r.get(3)?
        } else {
            // Nobody closes some planned runs. Those end when they last moved.
            let (closed, moved): (Option<i64>, i64) = (r.get(4)?, r.get(5)?);
            let working = r.get(6)? && !forgotten(moved, now, started_up);
            closed.or((!working).then_some(moved))
        };
        out.push(Span {
            id: r.get(0)?,
            began,
            ended,
        });
    }
    out.reverse();
    Ok(out)
}

/// Gives each group what its agents do with each other and with the advisor.
fn add_activity(tx: &Tx<'_>, groups: &mut [Group], now: Timestamp) -> Result<(), StoreError> {
    let asked = advising(tx, now)?;
    let talks = has_table(tx, "messages")?;
    for group in groups {
        let shown: HashSet<i64> = group.agents.iter().map(|a| a.id).collect();
        group.advising = (asked.iter())
            .filter(|a| shown.contains(&a.agent_id))
            .cloned()
            .collect();
        if !talks {
            continue;
        }
        // A group can hold agents of several runs; it shows the latest talk.
        let mut runs = BTreeSet::new();
        for &id in &shown {
            let sql = "SELECT run_id FROM agents WHERE id = ?1";
            let run = (tx.conn()).query_row(sql, [id], |r| r.get::<_, i64>(0));
            runs.extend(run.optional()?);
        }
        let mut chats = Vec::new();
        for run in runs {
            chats.extend(chat_of(tx, run, &shown)?);
        }
        group.chat = chats.into_iter().max_by_key(|c| (c.last_at, c.id));
    }
    Ok(())
}

/// The chat of a run, if the worker who started it is one of those `shown`.
fn chat_of(tx: &Tx<'_>, run_id: i64, shown: &HashSet<i64>) -> Result<Option<Chat>, StoreError> {
    // Neither the body nor the topic is selected: they are nobody's to show here.
    let mut stmt = tx.conn().prepare(
        "SELECT m.id, m.from_agent, m.reply_to, m.created_at \
         FROM messages m JOIN agents a ON a.id = m.from_agent \
         WHERE m.run_id = ?1 AND m.to_agent IS NULL AND a.role = 'worker' ORDER BY m.id",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut chat: Option<Chat> = None;
    let mut linked = HashSet::new();
    for row in rows {
        let (id, from, reply_to, at) = row?;
        let Some(at) = time(Some(at)) else { continue };
        match &mut chat {
            None => {
                linked.insert(id);
                chat = Some(Chat {
                    id,
                    run_id,
                    from,
                    replier: None,
                    messages: 1,
                    started_at: at,
                    last_at: at,
                });
            }
            // A reply is always newer than what it replies to, so one pass finds all.
            Some(chat) if reply_to.is_some_and(|to| linked.contains(&to)) => {
                linked.insert(id);
                chat.messages += 1;
                chat.last_at = chat.last_at.max(at);
                if chat.replier.is_none() && from != chat.from && shown.contains(&from) {
                    chat.replier = Some(from);
                }
            }
            Some(_) => {}
        }
    }
    Ok(chat.filter(|c| shown.contains(&c.from)))
}

/// The questions of workers that the advisor is answering now.
fn advising(tx: &Tx<'_>, now: Timestamp) -> Result<Vec<Advice>, StoreError> {
    if !has_table(tx, "advise_jobs")? {
        return Ok(Vec::new());
    }
    // What was asked and answered is not selected, nor is the key of the job.
    let mut stmt = tx.conn().prepare(
        "SELECT j.id, j.requester, j.provider, j.model, \
                COALESCE(j.started_at, j.created_at), j.worker_pid \
         FROM advise_jobs j JOIN agents a ON a.id = j.requester \
         WHERE j.state = 'running' AND a.role = 'worker' ORDER BY 5, j.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<i64>>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, agent_id, provider, model, since, pid) = row?;
        if let Some(started_at) = time(Some(since))
            && still_working(since, pid, now)
        {
            out.push(Advice {
                id,
                agent_id,
                provider,
                model,
                started_at,
            });
        }
    }
    Ok(out)
}

fn recent(ended: Option<Timestamp>, now: Timestamp) -> bool {
    ended.is_none_or(|at| now.as_millisecond() - at.as_millisecond() < TELL_END_MS)
}

fn swarm_groups(tx: &Tx<'_>, now: Timestamp, join_jobs: bool) -> Result<Vec<Group>, StoreError> {
    let mut out = Vec::new();
    let mut jobs: Vec<AgentGroup> = Vec::new();
    let views = swarm::views_since_tx(tx, now.as_millisecond() - TELL_END_MS, now)?;
    for view in &views {
        if !recent(view.finished_at, now) {
            continue;
        }
        let job = if join_jobs {
            group_of(tx, view.id)?
        } else {
            None
        };
        match job {
            Some(job) if jobs.contains(&job) => {}
            Some(job) => {
                out.extend(job_group(tx, &job, &views)?);
                jobs.push(job);
            }
            None => out.push(swarm_group(tx, view)?),
        }
    }
    Ok(out)
}

/// A run and when it was at work, in unix ms.
#[derive(Clone, Copy)]
struct Span {
    id: i64,
    began: i64,
    /// `None` while it goes on.
    ended: Option<i64>,
}

/// Those of `runs`, oldest first, that began after the last long pause.
fn since_the_pause(runs: impl IntoIterator<Item = Span>) -> Vec<i64> {
    let mut out = Vec::new();
    let mut busy_until = i64::MIN;
    for run in runs {
        if run.began > busy_until.saturating_add(NEW_JOB_MS) {
            out.clear();
        }
        busy_until = busy_until.max(run.ended.unwrap_or(i64::MAX));
        out.push(run.id);
    }
    out
}

/// The runs of a job, oldest first: those since the last long pause.
fn runs_of(tx: &Tx<'_>, job: &AgentGroup) -> Result<Vec<i64>, StoreError> {
    let sql = "SELECT s.run_id, s.started_at, s.finished_at \
               FROM agent_groups g JOIN swarms s ON s.run_id = g.run_id \
               WHERE g.starter = ?1 AND g.name = ?2 ORDER BY s.started_at, s.run_id";
    let mut stmt = tx.conn().prepare(sql)?;
    let rows = stmt.query_map([&job.starter, &job.name], |r| {
        Ok(Span {
            id: r.get(0)?,
            began: r.get(1)?,
            ended: r.get(2)?,
        })
    })?;
    Ok(since_the_pause(rows.collect::<Result<Vec<_>, _>>()?))
}

/// All agents of a job as one group. Those that ended stay until the job is over.
fn job_group(
    tx: &Tx<'_>,
    job: &AgentGroup,
    loaded: &[SwarmView],
) -> Result<Option<Group>, StoreError> {
    let mut runs: Vec<Attempt> = Vec::new();
    for id in runs_of(tx, job)? {
        // Only the loaded ones know how many steps wait for a slot.
        let run = match loaded.iter().find(|v| v.id == id) {
            Some(view) => agent_group(tx, view)?,
            None => match swarm::view_tx(tx, id)? {
                Some(view) => agent_group(tx, &view)?,
                None => continue,
            },
        };
        runs.push(Attempt {
            run,
            prompt: prompt_of(tx, id)?,
        });
    }
    Ok(together(job, runs))
}

/// One agent of a job and what it was told to do.
struct Attempt {
    run: Group,
    prompt: Option<String>,
}

impl Attempt {
    /// Whether this does again what `old` did not finish. Two agents can share a name,
    /// and a failure may only go when the same work was really tried again.
    fn repeats(&self, old: &Self) -> bool {
        let (new, before) = (&self.run, &old.run);
        matches!(before.state, SwarmState::Failed | SwarmState::Stopped)
            && new.state != SwarmState::Stopped
            && self.prompt.is_some()
            && self.prompt == old.prompt
            && (&before.project, &before.name) == (&new.project, &new.name)
            && (before.finished_at).is_some_and(|ended| ended <= new.started_at)
    }
}

/// What the only step of an `agent_run` says. Compared, never shown.
fn prompt_of(tx: &Tx<'_>, id: i64) -> Result<Option<String>, StoreError> {
    let sql = "SELECT json_extract(plan_json, '$.steps[0].prompt') FROM swarms WHERE run_id = ?1";
    Ok(tx.conn().query_row(sql, [id], |r| r.get(0))?)
}

/// One agent of a job, under its own name.
fn agent_group(tx: &Tx<'_>, view: &SwarmView) -> Result<Group, StoreError> {
    let mut group = swarm_group(tx, view)?;
    if group.state == SwarmState::Stopped {
        // Its task waits in case the user resumes it, but nobody will do it now.
        group.agents.retain(|a| a.state != AgentState::Waiting);
        group.planned = group.agents.len();
    }
    if group.agents.is_empty() {
        let state = match group.state {
            SwarmState::Running | SwarmState::Paused => Some(AgentState::Waiting),
            SwarmState::Failed => Some(AgentState::Failed),
            SwarmState::Done | SwarmState::Stopped => None,
        };
        group.agents.extend(state.map(|state| LiveAgent {
            id: 0,
            run_id: view.id,
            title: String::new(),
            provider: String::new(),
            model: String::new(),
            effort: None,
            level: None,
            state,
            confirmed: false,
            started_at: None,
            finished_at: None,
        }));
        group.planned = group.agents.len();
    }
    for agent in &mut group.agents {
        agent.title.clone_from(&group.name);
        // Without an agent there is only the place in its own run, and all have that.
        if agent.id <= 0 {
            agent.id = -view.id;
        }
    }
    Ok(group)
}

/// `runs` are the agents of one job, oldest first. The first one gives the group its
/// number, so that it stays the same when another agent joins or one is started again.
fn together(job: &AgentGroup, runs: Vec<Attempt>) -> Option<Group> {
    use SwarmState::{Done, Failed, Paused, Running, Stopped};
    let id = runs.first()?.run.id;
    let all: Vec<i64> = (runs.iter())
        .flat_map(|r| r.run.runs.iter().copied())
        .collect();
    let shown: Vec<bool> = (runs.iter().enumerate())
        .map(|(i, old)| !runs[i + 1..].iter().any(|new| new.repeats(old)))
        .collect();
    let runs = runs
        .into_iter()
        .zip(shown)
        .filter(|(_, s)| *s)
        .map(|(a, _)| a.run);
    let runs: Vec<Group> = runs.collect();
    let states: Vec<SwarmState> = runs.iter().map(|r| r.state).collect();
    let folders: HashSet<String> = (runs.iter())
        .filter(|r| !r.agents.is_empty())
        .map(|r| r.project.clone())
        .collect();
    // One that was stopped has nobody to show.
    let first = runs.iter().position(|r| !r.agents.is_empty()).unwrap_or(0);
    let place = (
        runs[first].project.clone(),
        runs[first].project_name.clone(),
    );
    let mut runs = runs.into_iter();
    let mut group = runs.next()?;
    (group.project, group.project_name) = place;
    for run in runs {
        group.finished_at = (group.finished_at.zip(run.finished_at)).map(|(a, b)| a.max(b));
        group.planned += run.planned;
        group.queued = match (group.queued, run.queued) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
        };
        group.checking = group.checking.or(run.checking);
        group.agents.extend(run.agents);
    }
    group.state = [Running, Paused, Failed, Stopped]
        .into_iter()
        .find(|state| states.contains(state))
        .unwrap_or(Done);
    group.id = id;
    group.runs = all;
    group.name.clone_from(&job.name);
    group.folders = folders.len().max(1);
    group.grouped = true;
    Some(group)
}

/// Whether `agent_run` started it.
fn is_one_shot(tx: &Tx<'_>, id: i64) -> Result<bool, StoreError> {
    let sql = "SELECT COALESCE(json_extract(plan_json, '$.one_shot'), 0) \
               FROM swarms WHERE run_id = ?1";
    Ok(tx.conn().query_row(sql, [id], |r| r.get(0))?)
}

fn swarm_group(tx: &Tx<'_>, view: &SwarmView) -> Result<Group, StoreError> {
    let mut agents = Vec::new();
    for (index, task) in view.tasks.iter().enumerate() {
        let work = match task.agent_id {
            Some(id) => work_of(tx, id)?,
            None => Work::default(),
        };
        let state = match task.state {
            TaskState::Waiting => AgentState::Waiting,
            TaskState::Running => AgentState::Running,
            TaskState::Done => AgentState::Done,
            TaskState::Failed | TaskState::Conflict => AgentState::Failed,
            // It never ran, so it is no agent.
            TaskState::Skipped => continue,
        };
        agents.push(LiveAgent {
            // Waiting tasks have no agent yet; their place in the list is as stable.
            id: task.agent_id.unwrap_or(-(index as i64) - 1),
            run_id: view.id,
            title: task_title(&task.step, &task.item),
            provider: task.provider.clone(),
            model: task.model.clone(),
            effort: work.effort,
            level: None,
            state,
            confirmed: task.state == TaskState::Done,
            started_at: work.began,
            finished_at: work.ended,
        });
    }
    Ok(Group {
        id: view.id,
        runs: vec![view.id],
        kind: GroupKind::Swarm,
        project_name: project_name(&view.project, None),
        project: view.project.clone(),
        folders: 1,
        name: (name_of(tx, view.id)?).map_or_else(|| view.goal.clone(), |n| n.1),
        solo: is_one_shot(tx, view.id)?,
        grouped: false,
        state: view.state,
        started_at: view.started_at,
        finished_at: view.finished_at,
        planned: agents.len(),
        queued: view.queued,
        checking: match view.finished_at {
            None if has_table(tx, "swarm_checks")? => swarm::checking(tx, view.id)?,
            _ => None,
        },
        agents,
        tokens: None,
        chat: None,
        advising: Vec::new(),
    })
}

#[derive(Default)]
struct Work {
    effort: Option<String>,
    began: Option<Timestamp>,
    ended: Option<Timestamp>,
}

pub(crate) fn effort_of(tx: &Tx<'_>, agent_id: i64) -> Result<Option<String>, StoreError> {
    Ok(work_of(tx, agent_id)?.effort)
}

fn work_of(tx: &Tx<'_>, agent_id: i64) -> Result<Work, StoreError> {
    if !has_table(tx, "agent_work")? {
        return Ok(Work::default());
    }
    let sql = "SELECT effort, began_at, ended_at FROM agent_work WHERE agent_id = ?1";
    let found = (tx.conn())
        .query_row(sql, [agent_id], |r| {
            Ok(Work {
                effort: some_text(r.get(0)?),
                began: time(r.get(1)?),
                ended: time(r.get(2)?),
            })
        })
        .optional()?;
    Ok(found.unwrap_or_default())
}

fn some_text(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn time(ms: Option<i64>) -> Option<Timestamp> {
    ms.and_then(|ms| Timestamp::from_millisecond(ms).ok())
}

/// The last time that anything moved in a run, in SQL over its agents `a` and
/// their work `w`.
const MOVED: &str =
    "MAX(MAX(COALESCE(w.began_at, 0), COALESCE(w.ended_at, 0), COALESCE(a.last_seen, 0)))";

/// Whether nobody in an open run can still be at work.
fn forgotten(moved: i64, now: Timestamp, started_up: Option<Timestamp>) -> bool {
    started_up.is_some_and(|at| moved < at.as_millisecond())
        || now.as_millisecond() - moved > FORGET_MS
}

/// Open runs that are forgotten while Stats still has a native agent at work in
/// them, and when they last moved.
pub(crate) fn forgotten_native_runs(
    tx: &Tx<'_>,
    now: Timestamp,
) -> Result<Vec<(i64, Timestamp)>, StoreError> {
    let sql = format!(
        "SELECT r.id, {MOVED} \
         FROM runs r JOIN agents a ON a.run_id = r.id JOIN agent_work w ON w.agent_id = a.id \
         WHERE r.closed_at IS NULL AND r.id IN \
           (SELECT run_id FROM attempts WHERE source = ?1 AND outcome IS NULL) \
         GROUP BY r.id"
    );
    let mut stmt = tx.conn().prepare(&sql)?;
    let rows = stmt.query_map([Source::Native.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let started_up = started_up();
    let mut out = Vec::new();
    for row in rows {
        let (run, moved): (i64, i64) = row?;
        if let Some(at) = time(Some(moved)).filter(|_| forgotten(moved, now, started_up)) {
            out.push((run, at));
        }
    }
    Ok(out)
}

/// The newest runs without a swarm that are open or were closed after a time. The
/// cross join and the two lists of runs keep SQLite from reading all there ever were.
const RECENT_RUNS: &str = "SELECT r.id, r.closed_at, COALESCE(r.workspace_root, ''), \
            MIN(w.began_at), {MOVED} \
     FROM runs r CROSS JOIN agents a ON a.run_id = r.id JOIN agent_work w ON w.agent_id = a.id \
     WHERE a.role = 'worker' AND w.began_at NOTNULL \
       AND NOT EXISTS (SELECT 1 FROM swarms s WHERE s.run_id = r.id) \
       AND r.id IN (SELECT id FROM runs WHERE closed_at IS NULL \
                    UNION ALL SELECT id FROM runs WHERE closed_at > ?1) \
     GROUP BY r.id ORDER BY r.id DESC LIMIT ?2";

fn run_groups(
    tx: &Tx<'_>,
    home: Option<&Path>,
    now: Timestamp,
    started_up: Option<Timestamp>,
) -> Result<Vec<Group>, StoreError> {
    if !has_table(tx, "agent_work")? {
        return Ok(Vec::new());
    }
    let mut stmt = tx
        .conn()
        .prepare_cached(&RECENT_RUNS.replace("{MOVED}", MOVED))?;
    let now_ms = now.as_millisecond();
    let rows = stmt.query_map(params![now_ms - TELL_END_MS, LIMIT as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, closed, root, began, moved) = row?;
        let closed = time(closed);
        if closed.is_none() && forgotten(moved, now, started_up) {
            continue;
        }
        let agents = run_agents(tx, id, closed)?;
        let working = agents.iter().any(|a| a.state == AgentState::Running);
        if closed.is_none() && !working && now_ms - moved > IDLE_MS {
            continue;
        }
        // A run is over when it is closed, or when every step had its agent and all ended.
        let over = closed.or_else(|| {
            agents
                .iter()
                .all(|a| matches!(a.state, AgentState::Done | AgentState::Failed))
                .then(|| agents.iter().filter_map(|a| a.finished_at).max())
                .flatten()
        });
        if !recent(over, now) {
            continue;
        }
        let failed = agents.iter().any(|a| a.state == AgentState::Failed);
        let (project, name) = name_of(tx, id)?.unwrap_or((root, String::new()));
        out.push(Group {
            id,
            runs: vec![id],
            kind: GroupKind::Run,
            project_name: project_name(&project, home),
            project,
            folders: 1,
            name,
            solo: false,
            grouped: false,
            state: match over {
                None => SwarmState::Running,
                Some(_) if failed => SwarmState::Failed,
                Some(_) => SwarmState::Done,
            },
            started_at: time(Some(began)).unwrap_or(now),
            finished_at: over,
            planned: agents.len(),
            queued: None,
            checking: None,
            agents,
            tokens: None,
            chat: None,
            advising: Vec::new(),
        });
    }
    Ok(out)
}

fn project_name(root: &str, home: Option<&Path>) -> String {
    let root = Path::new(root);
    if home == Some(root) {
        return String::new();
    }
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn run_agents(
    tx: &Tx<'_>,
    run_id: i64,
    closed: Option<Timestamp>,
) -> Result<Vec<LiveAgent>, StoreError> {
    let mut stmt = tx.conn().prepare(
        "SELECT a.id, a.step, a.model, a.origin, COALESCE(w.title, ''), COALESCE(w.effort, ''), \
                w.began_at, w.ended_at, w.ok \
         FROM agents a LEFT JOIN agent_work w ON w.agent_id = a.id \
         WHERE a.run_id = ?1 AND a.role = 'worker' ORDER BY a.id",
    )?;
    let rows = stmt.query_map([run_id], |r| {
        let (step, title): (String, String) = (r.get(1)?, r.get(4)?);
        let origin: String = r.get(3)?;
        let began = time(r.get(6)?);
        let ended = time(r.get(7)?);
        let ok: Option<bool> = r.get(8)?;
        let state = match (began, ended) {
            (None, _) => AgentState::Waiting,
            (Some(_), Some(_)) if ok == Some(false) => AgentState::Failed,
            (Some(_), Some(_)) => AgentState::Done,
            (Some(_), None) if closed.is_some() => AgentState::Done,
            (Some(_), None) => AgentState::Running,
        };
        Ok(LiveAgent {
            id: r.get(0)?,
            run_id,
            title: step_title(&step, &title),
            provider: origin_provider(&origin).unwrap_or_default().to_string(),
            model: r.get(2)?,
            effort: some_text(r.get(5)?),
            level: None,
            state,
            confirmed: state == AgentState::Done && ok == Some(true),
            started_at: began,
            finished_at: began.and(ended.or(closed)),
        })
    })?;
    let mut agents: Vec<LiveAgent> = rows.collect::<Result<_, _>>()?;
    if closed.is_some() {
        // A step that nobody took is not an agent.
        agents.retain(|a| a.state != AgentState::Waiting);
    }
    Ok(agents)
}

/// What people call a task of a swarm.
pub(crate) fn task_title(step: &str, item: &str) -> String {
    match (readable(step), item.trim()) {
        (step, "") => step,
        (step, item) => format!("{step}: {item}"),
    }
}

/// What people call a step of a planned run, by what it is about if that was noted.
pub(crate) fn step_title(step: &str, title: &str) -> String {
    if title.is_empty() {
        format!("Step {step}")
    } else {
        readable(title)
    }
}

/// Earlier versions noted only the kind of a step: `code_review` is "Code review".
fn readable(title: &str) -> String {
    if title.contains(' ') {
        return title.to_string();
    }
    let text = title.replace(['_', '-'], " ");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::{self, Participant, RunCredentials, test_support::add_attempt};
    use crate::runner::tokens::{Counts, Tokens};
    use crate::stats::Outcome;
    use crate::stats::record::{self, AttemptId, Owner, Starter};
    use std::collections::BTreeMap;

    fn run(store: &Store, at: Timestamp, project: &Path, steps: usize) -> RunCredentials {
        let who = Participant {
            model: "opus".into(),
            origin: crate::config::provider_origin("claude").unwrap().into(),
            ..Participant::default()
        };
        let steps = vec![who; steps];
        store
            .write_tx(|tx| {
                let run = hub::create_run_for_workspace_tx(
                    tx,
                    at,
                    project,
                    &Participant::default(),
                    &steps,
                )?;
                describe_step(tx, run.run_id, "1", "code_review", "high")?;
                Ok::<_, hub::HubError>(run)
            })
            .unwrap()
    }

    fn agent(store: &Store, run: i64, step: &str) -> i64 {
        store
            .view(|tx| {
                Ok::<i64, StoreError>(tx.conn().query_row(
                    "SELECT id FROM agents WHERE run_id = ?1 AND step = ?2",
                    params![run, step],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    }

    fn write(store: &Store, f: impl FnOnce(&Tx<'_>) -> Result<(), StoreError>) {
        store.write_tx(f).unwrap();
    }

    fn later(secs: i64) -> Timestamp {
        Timestamp::from_second(Timestamp::now().as_second() + secs).unwrap()
    }

    #[test]
    fn an_agent_that_goes_on_is_at_work_again_and_an_idle_run_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let run = run(&store, Timestamp::now(), dir.path(), 2);
        let one = agent(&store, run.run_id, "1");
        write(&store, |tx| joined(tx, one));
        write(&store, |tx| ended(tx, one, true));
        let groups = |at| load_since(&store, None, at, None, true).unwrap().groups;
        assert_eq!(groups(later(60))[0].agents[0].state, AgentState::Done);
        assert!(groups(later(11 * 60)).is_empty(), "the second never came");
        write(&store, |tx| resumed(tx, one));
        let again = groups(later(11 * 60));
        assert_eq!(again[0].agents[0].state, AgentState::Running);
    }

    #[test]
    fn nobody_from_before_a_restart_is_still_at_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let run = run(&store, Timestamp::now(), dir.path(), 1);
        let one = agent(&store, run.run_id, "1");
        write(&store, |tx| joined(tx, one));
        let shown = |start| {
            let live = load_since(&store, None, later(20), start, true).unwrap();
            live.groups.len()
        };
        assert_eq!(shown(Some(later(10))), 0);
        assert_eq!(shown(Some(later(-10))), 1);
        assert_eq!(shown(None), 1);
        let start = started_up().expect("this system says when it started");
        assert!(start < Timestamp::now());
    }

    #[test]
    fn a_run_shows_from_the_first_agent_that_joins_until_all_ended() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("shop");
        std::fs::create_dir(&project).unwrap();
        let store = Store::open_memory().unwrap();
        let run = run(&store, Timestamp::now(), &project, 2);
        let (one, two) = (
            agent(&store, run.run_id, "1"),
            agent(&store, run.run_id, "2"),
        );
        let groups = |at| load(&store, None, at).unwrap().groups;
        assert!(
            groups(later(0)).is_empty(),
            "a plan alone is nobody at work"
        );

        write(&store, |tx| joined(tx, one));
        let g = &groups(later(1))[0];
        assert_eq!(
            (g.kind, g.state, g.planned),
            (GroupKind::Run, SwarmState::Running, 2)
        );
        assert_eq!((g.project_name.as_str(), g.name.as_str()), ("shop", ""));
        let a = &g.agents[0];
        assert_eq!(
            (a.title.as_str(), a.provider.as_str()),
            ("Code review", "claude")
        );
        assert_eq!(
            (a.state, a.effort.as_deref()),
            (AgentState::Running, Some("high"))
        );
        assert_eq!(g.agents[1].title, "Step 2");
        assert_eq!(g.agents[1].state, AgentState::Waiting);

        // One ended and one never came: still going on.
        write(&store, |tx| ended(tx, one, true));
        assert_eq!(groups(later(1))[0].state, SwarmState::Running);

        write(&store, |tx| {
            began(tx, two, "").and_then(|()| ended(tx, two, false))
        });
        let g = &groups(later(1))[0];
        assert_eq!(g.state, SwarmState::Failed);
        assert!(g.finished_at.is_some());
        assert_eq!(g.agents[1].state, AgentState::Failed);
        assert!(
            groups(later(120)).is_empty(),
            "the end is told for a minute"
        );
    }

    #[test]
    fn swarms_of_the_same_name_that_work_side_by_side_both_show() {
        let at = Timestamp::now();
        let swarm = |id, finished_at: Option<Timestamp>| Group {
            id,
            runs: vec![id],
            kind: GroupKind::Swarm,
            project: "/code/shop".into(),
            project_name: "shop".into(),
            folders: 1,
            name: "Audit".into(),
            solo: false,
            grouped: false,
            state: finished_at.map_or(SwarmState::Running, |_| SwarmState::Done),
            started_at: at,
            finished_at,
            planned: 0,
            queued: None,
            checking: None,
            agents: Vec::new(),
            tokens: None,
            chat: None,
            advising: Vec::new(),
        };
        let shown = |groups| -> Vec<i64> { in_place(groups).iter().map(|g| g.id).collect() };
        assert_eq!(shown(vec![swarm(2, None), swarm(1, None)]), [2, 1]);
        assert_eq!(shown(vec![swarm(2, None), swarm(1, Some(at))]), [2]);
    }

    /// An agent of `agent_run`, started and maybe ended so many seconds from now.
    fn solo(
        store: &Store,
        (starter, group): (&str, &str),
        (folder, name): (&str, &str),
        state: SwarmState,
        (from, to): (i64, Option<i64>),
    ) -> i64 {
        let dir = tempfile::tempdir().unwrap();
        let (run, ids) = at_work(store, dir.path(), 1);
        let (state, task) = match state {
            SwarmState::Running => ("running", "running"),
            SwarmState::Paused => ("paused", "waiting"),
            SwarmState::Done => ("done", "done"),
            SwarmState::Failed => ("failed", "failed"),
            SwarmState::Stopped => ("stopped", "waiting"),
        };
        let at = |secs| later(secs).as_millisecond();
        // "Name: work" is an agent of that name with another assignment.
        let plan = serde_json::json!({"one_shot": true, "steps": [{"prompt": name}]}).to_string();
        let name = name.split(": ").next().unwrap();
        write(store, |tx| {
            name_run(tx, run.run_id, Path::new(folder), name)?;
            if !group.is_empty() {
                let (starter, name) = (starter.into(), group.into());
                group_run(tx, run.run_id, &AgentGroup { starter, name })?;
            }
            tx.conn().execute(
                "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state, \
                     progress_at, started_at, finished_at) \
                 VALUES (?1, ?2, ?3, ?7, 1.0, ?4, ?5, ?5, ?6)",
                params![run.run_id, name, folder, state, at(from), to.map(at), plan],
            )?;
            tx.conn().execute(
                "INSERT INTO swarm_tasks(run_id, step, round, agent_id, state) \
                 VALUES (?1, 'agent', 1, ?2, ?3)",
                params![run.run_id, ids[0], task],
            )?;
            Ok(())
        });
        run.run_id
    }

    fn names(group: &Group) -> Vec<&str> {
        group.agents.iter().map(|a| a.title.as_str()).collect()
    }

    #[test]
    fn agents_of_one_job_are_one_group_in_any_folder_and_of_one_session_only() {
        use SwarmState::{Done, Running};
        let store = Store::open_memory().unwrap();
        let job = ("one", "Checkout research");
        let first = solo(
            &store,
            job,
            ("/tmp/a", "Providers"),
            Done,
            (-3000, Some(-2000)),
        );
        solo(&store, job, ("/tmp/b", "Reasons"), Running, (-2900, None));
        let last = solo(&store, job, ("/tmp/b", "Examples"), Running, (-10, None));
        // The same name from another session, another job, and an agent without one.
        let theirs = ("two", "Checkout research");
        solo(&store, theirs, ("/tmp/a", "Prices"), Running, (-9, None));
        let next = ("one", "Login review");
        solo(&store, next, ("/tmp/a", "Sessions"), Running, (-8, None));
        solo(
            &store,
            ("one", ""),
            ("/tmp/a", "Alone"),
            Running,
            (-7, None),
        );

        let groups = load(&store, None, later(0)).unwrap().groups;
        assert_eq!(groups.len(), 4);
        assert!(groups.iter().all(|g| g.solo));
        let job = groups.iter().find(|g| g.id == first).unwrap();
        // The one that ended long ago stays while others work.
        assert_eq!(names(job), ["Providers", "Reasons", "Examples"]);
        assert_eq!(
            (job.name.as_str(), job.grouped),
            ("Checkout research", true)
        );
        assert_eq!((job.project.as_str(), job.folders), ("/tmp/a", 2));
        assert_eq!(
            (job.state, job.planned, job.finished_at),
            (Running, 3, None)
        );
        assert_eq!(job.agents[2].run_id, last);
        let rest = groups.iter().filter(|g| g.id != first);
        let mut rest: Vec<_> = rest
            .map(|g| (g.name.as_str(), names(g), g.grouped))
            .collect();
        rest.sort();
        assert_eq!(
            rest,
            [
                ("Alone", vec!["Agent"], false),
                ("Checkout research", vec!["Prices"], true),
                ("Login review", vec!["Sessions"], true),
            ]
        );
    }

    #[test]
    fn a_group_ends_with_its_last_agent_and_a_long_pause_starts_a_new_one() {
        use SwarmState::{Done, Failed, Running, Stopped};
        let store = Store::open_memory().unwrap();
        let job = ("one", "Research");
        let folder = "/tmp/a";
        solo(
            &store,
            job,
            (folder, "Yesterday"),
            Done,
            (-9000, Some(-8000)),
        );
        solo(&store, job, (folder, "Again"), Failed, (-500, Some(-450)));
        solo(&store, job, (folder, "Broken"), Failed, (-400, Some(-300)));
        solo(&store, job, (folder, "Again"), Done, (-200, Some(-20)));
        let g = only_group(&store);
        // What was started again counts once; what stayed failed is told.
        assert_eq!(names(&g), ["Broken", "Again"]);
        assert_eq!((g.state, g.finished_at.is_some()), (Failed, true));
        assert!(load(&store, None, later(120)).unwrap().groups.is_empty());

        assert_eq!(g.id, 2, "the first one, also when it was started again");

        solo(&store, job, (folder, "Quit"), Stopped, (-100, Some(-90)));
        solo(&store, job, (folder, "More"), Running, (-5, None));
        let g = only_group(&store);
        assert_eq!(names(&g), ["Broken", "Again", "More"]);
        assert_eq!((g.state, g.planned), (Running, 3));

        let store2 = Store::open_memory().unwrap();
        solo(&store2, job, ("/tmp/b", "Quit"), Stopped, (-100, Some(-50)));
        solo(&store2, job, (folder, "Fine"), Done, (-90, Some(-60)));
        let g = only_group(&store2);
        assert_eq!((names(&g), g.state, g.folders), (vec!["Fine"], Stopped, 1));
        assert_eq!(g.project, folder);
        write(&store, |tx| {
            Ok(tx.conn().execute_batch("DROP TABLE agent_groups")?)
        });
        let old = load(&store, None, later(0)).unwrap().groups;
        assert!(!old.is_empty() && old.iter().all(|g| !g.grouped));
    }

    #[test]
    fn nobody_gets_lost_while_another_agent_of_the_job_still_works() {
        use SwarmState::{Done, Failed, Running};
        let store = Store::open_memory().unwrap();
        let job = ("one", "Research");
        // The first works all the time, so the pause between the others is none.
        solo(&store, job, ("/tmp/a", "Long"), Running, (-5000, None));
        solo(&store, job, ("/tmp/a", "Early"), Done, (-4900, Some(-4800)));
        solo(&store, job, ("/tmp/a", "Late"), Done, (-100, Some(-90)));
        // One name for two agents that have nothing to do with each other.
        solo(&store, job, ("/tmp/a", "Review"), Failed, (-80, Some(-10)));
        solo(&store, job, ("/tmp/b", "Review"), Done, (-70, Some(-5)));
        assert_eq!(
            names(&only_group(&store)),
            ["Long", "Early", "Late", "Review", "Review"]
        );
    }

    #[test]
    fn a_failure_goes_only_when_the_same_work_was_tried_again() {
        use SwarmState::{Done, Failed, Running, Stopped};
        let shown = |second: &str, state| {
            let store = Store::open_memory().unwrap();
            let job = ("one", "Research");
            let ended = (state != Running).then_some(-10);
            solo(
                &store,
                job,
                ("/tmp/a", "Review: login"),
                Failed,
                (-90, Some(-80)),
            );
            solo(&store, job, ("/tmp/a", second), state, (-70, ended));
            let g = only_group(&store);
            let states: Vec<_> = g.agents.iter().map(|a| a.state).collect();
            (g.state, states)
        };
        use AgentState as A;
        // The same name for other work.
        assert_eq!(
            shown("Review: billing", Done),
            (Failed, vec![A::Failed, A::Done])
        );
        assert_eq!(shown("Review: login", Done), (Done, vec![A::Done]));
        assert_eq!(shown("Review: login", Running), (Running, vec![A::Running]));
        // Nobody did the work, so the failure is still the last word.
        assert_eq!(shown("Review: login", Stopped), (Failed, vec![A::Failed]));
    }

    #[test]
    fn a_large_group_hides_no_other_work_that_just_ended() {
        let store = Store::open_memory().unwrap();
        let ended = (-60, Some(-5));
        solo(
            &store,
            ("one", "Other"),
            ("/tmp/b", "Old"),
            SwarmState::Done,
            ended,
        );
        for i in 0..8 {
            let name = format!("Part {i}");
            solo(
                &store,
                ("one", "Job"),
                ("/tmp/a", &name),
                SwarmState::Done,
                ended,
            );
        }
        let groups = load(&store, None, later(0)).unwrap().groups;
        let mut sizes: Vec<_> = groups
            .iter()
            .map(|g| (g.name.as_str(), g.planned))
            .collect();
        sizes.sort();
        assert_eq!(sizes, [("Job", 8), ("Other", 1)]);
    }

    #[test]
    fn agents_that_did_not_start_yet_can_be_told_apart() {
        let store = Store::open_memory().unwrap();
        let job = ("one", "Research");
        for name in ["First", "Second"] {
            solo(
                &store,
                job,
                ("/tmp/a", name),
                SwarmState::Running,
                (-5, None),
            );
        }
        write(&store, |tx| {
            Ok(tx.conn().execute_batch("DELETE FROM swarm_tasks")?)
        });
        let g = only_group(&store);
        assert_eq!((names(&g), g.planned), (vec!["First", "Second"], 2));
        assert!(g.agents.iter().all(|a| a.state == AgentState::Waiting));
        assert_ne!(g.agents[0].id, g.agents[1].id);
    }

    #[test]
    fn closing_a_run_ends_those_nobody_heard_from() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let run = run(&store, Timestamp::now(), &root, 2);
        let one = agent(&store, run.run_id, "1");
        write(&store, |tx| joined(tx, one));
        write(&store, |tx| joined(tx, one));
        // Nobody closes it: forgotten in the end.
        let live = |at| load(&store, Some(&root), at).unwrap().groups;
        assert_eq!(live(later(3600)).len(), 1);
        assert!(live(later(4 * 3600)).is_empty());

        store
            .write_tx(|tx| hub::close_run_tx(tx, run.run_id, Timestamp::now()))
            .unwrap();
        let g = &live(later(1))[0];
        assert_eq!((g.state, g.agents.len()), (SwarmState::Done, 1));
        assert_eq!(g.agents[0].state, AgentState::Done);
        assert_eq!(g.project_name, "", "the home folder is not a project");
    }

    #[test]
    fn the_same_step_of_the_same_task_stays_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let start = |name: &str, steps: usize| {
            let run = run(&store, Timestamp::now(), dir.path(), steps);
            write(&store, |tx| {
                name_run(tx, run.run_id, Path::new("/code/shop"), name)
            });
            for step in 1..=steps {
                let id = agent(&store, run.run_id, &step.to_string());
                write(&store, |tx| joined(tx, id));
            }
            run.run_id
        };
        let titles =
            |g: &Group| -> Vec<String> { g.agents.iter().map(|a| a.title.clone()).collect() };
        // The first run is never closed.
        start("Fix the titles", 2);
        let second = start("Fix the titles", 1);
        let groups = load(&store, None, later(1)).unwrap().groups;
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!((g.id, g.planned), (second, 2));
        assert_eq!(titles(g), ["Code review", "Step 2"]);
        assert_eq!(g.agents[0].id, agent(&store, second, "1"), "the newer one");
        assert_eq!(
            (g.project_name.as_str(), g.name.as_str()),
            ("shop", "Fix the titles")
        );

        start("Write the docs", 1);
        assert_eq!(load(&store, None, later(1)).unwrap().groups.len(), 2);
    }

    /// A run whose workers have all joined, and their agent IDs.
    fn at_work(store: &Store, project: &Path, steps: usize) -> (RunCredentials, Vec<i64>) {
        let run = run(store, Timestamp::now(), project, steps);
        let ids: Vec<i64> = (1..=steps)
            .map(|step| agent(store, run.run_id, &step.to_string()))
            .collect();
        for &id in &ids {
            write(store, |tx| joined(tx, id));
        }
        (run, ids)
    }

    /// Writes a message the way it is stored and gives its ID.
    fn say(store: &Store, from: i64, to: Option<i64>, reply_to: Option<i64>, at: i64) -> i64 {
        store
            .write_tx(|tx| {
                Ok::<i64, StoreError>(tx.conn().query_row(
                    "INSERT INTO messages(run_id, from_agent, to_agent, topic, body, reply_to, created_at) \
                     SELECT run_id, id, ?2, 'SENTINEL-topic', 'SENTINEL-body', ?3, ?4 \
                     FROM agents WHERE id = ?1 RETURNING id",
                    params![from, to, reply_to, at],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    }

    /// Queues or runs a question to the advisor, with a sentinel in every text of it.
    fn ask(store: &Store, requester: Option<i64>, state: &str, pid: i64, at: i64) -> i64 {
        store
            .write_tx(|tx| {
                Ok::<i64, StoreError>(tx.conn().query_row(
                    "INSERT INTO advise_jobs(job_key, run_id, requester, model, provider, state, \
                         question, rationale, evidence, answer, error, created_at, started_at, worker_pid) \
                     VALUES ('SENTINEL-key-' || hex(randomblob(8)), \
                         (SELECT run_id FROM agents WHERE id = ?1), ?1, 'sol', 'codex', ?2, \
                         'SENTINEL-question', 'SENTINEL-rationale', 'SENTINEL-evidence', \
                         'SENTINEL-answer', 'SENTINEL-error', ?4, ?4, ?3) RETURNING id",
                    params![requester, state, pid, at],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    }

    /// An agent of a run that is not one of its steps.
    fn other(store: &Store, run_id: i64, step: &str, role: &str) -> i64 {
        store
            .write_tx(|tx| {
                hub::add_agent(tx, run_id, step, role, &Participant::default())?;
                Ok::<_, StoreError>(())
            })
            .unwrap();
        agent(store, run_id, step)
    }

    fn only_group(store: &Store) -> Group {
        // Whenever this computer started: the runs of the tests began before now.
        let mut groups = load_since(store, None, later(1), None, true)
            .unwrap()
            .groups;
        assert_eq!(groups.len(), 1);
        groups.remove(0)
    }

    fn own_pid() -> i64 {
        std::process::id().into()
    }

    #[test]
    fn nothing_that_was_said_or_asked_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let (_, ids) = at_work(&store, dir.path(), 2);
        let root = say(&store, ids[0], None, None, now_ms());
        say(&store, ids[1], None, Some(root), now_ms());
        ask(&store, Some(ids[0]), "running", own_pid(), now_ms());
        let live = load(&store, None, later(1)).unwrap();
        // Both are told of, so the texts had their chance to slip out.
        assert!(live.groups[0].chat.is_some());
        assert_eq!(live.groups[0].advising.len(), 1);
        let told = serde_json::to_string(&live).unwrap();
        assert!(!told.contains("SENTINEL"), "{told}");
    }

    #[test]
    fn a_chat_is_the_first_broadcast_of_a_worker_and_the_replies_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let (run, ids) = at_work(&store, dir.path(), 3);
        let (one, two, three) = (ids[0], ids[1], ids[2]);
        let coord = agent(&store, run.run_id, hub::COORDINATOR);
        let advisor = other(&store, run.run_id, "advisor-1", hub::ADVISOR_ROLE);
        let session = other(&store, run.run_id, "another session", hub::COORDINATOR);
        let at = now_ms() - 10_000;
        let chat = || only_group(&store).chat;

        // None of these starts a chat.
        for from in [coord, advisor, session] {
            say(&store, from, None, None, at);
        }
        let direct = say(&store, one, Some(two), None, at);
        assert_eq!(chat(), None);

        let root = say(&store, one, None, None, at + 1000);
        let first = chat().unwrap();
        assert_eq!(
            (first.id, first.run_id, first.from, first.replier),
            (root, run.run_id, one, None)
        );
        assert_eq!((first.messages, first.started_at), (1, first.last_at));

        // A reply to oneself counts, but nobody else replied.
        let own = say(&store, one, None, Some(root), at + 2000);
        assert_eq!(
            (chat().unwrap().messages, chat().unwrap().replier),
            (2, None)
        );

        // Direct replies, unlinked broadcasts and those of others are no replies.
        say(&store, two, Some(one), Some(root), at + 3000);
        say(&store, two, None, None, at + 3000);
        say(&store, two, None, Some(direct), at + 3000);
        say(&store, coord, None, Some(root), at + 3000);
        say(&store, session, None, Some(own), at + 3000);
        assert_eq!(
            (chat().unwrap().messages, chat().unwrap().replier),
            (2, None)
        );

        // Linked through the chain, and the first other worker stays the replier.
        let linked = say(&store, two, None, Some(own), at + 4000);
        say(&store, three, None, Some(linked), at + 5000);
        let talk = chat().unwrap();
        assert_eq!((talk.id, talk.replier, talk.messages), (root, Some(two), 4));
        assert_eq!(talk.started_at.as_millisecond(), at + 1000);
        assert_eq!(talk.last_at.as_millisecond(), at + 5000);
    }

    #[test]
    fn a_group_of_several_runs_shows_the_latest_talk_of_those_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let named = |steps| {
            let (run, ids) = at_work(&store, dir.path(), steps);
            write(&store, |tx| {
                name_run(tx, run.run_id, Path::new("/code/shop"), "Fix")
            });
            ids
        };
        let old = named(2);
        let new = named(1);
        let at = now_ms() - 10_000;
        // The first step was planned again: its old agent is shown no more.
        say(&store, old[0], None, None, at + 3000);
        say(&store, new[0], None, None, at);
        assert_eq!(only_group(&store).chat.unwrap().from, new[0]);
        ask(&store, Some(old[0]), "running", own_pid(), now_ms());
        assert!(only_group(&store).advising.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let named = |steps| {
            let (run, ids) = at_work(&store, dir.path(), steps);
            write(&store, |tx| {
                name_run(tx, run.run_id, Path::new("/code/shop"), "Fix")
            });
            ids
        };
        let old = named(2);
        let new = named(1);
        say(&store, new[0], None, None, at);
        say(&store, old[1], None, None, at + 3000);
        assert_eq!(only_group(&store).chat.unwrap().from, old[1]);
    }

    #[test]
    fn only_a_question_that_is_being_answered_is_advising() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let (run, ids) = at_work(&store, dir.path(), 2);
        let coord = agent(&store, run.run_id, hub::COORDINATOR);
        let at = now_ms();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = i64::from(child.id());
        child.wait().unwrap();

        ask(&store, Some(ids[0]), "queued", own_pid(), at);
        ask(&store, Some(ids[0]), "done", own_pid(), at);
        ask(&store, Some(ids[0]), "failed", own_pid(), at);
        ask(&store, None, "running", own_pid(), at);
        ask(&store, Some(coord), "running", own_pid(), at);
        ask(&store, Some(ids[0]), "running", gone, at);
        ask(&store, Some(ids[0]), "running", own_pid(), at - 12 * 60_000);
        assert!(only_group(&store).advising.is_empty());

        let job = ask(&store, Some(ids[1]), "running", own_pid(), at);
        let advising = only_group(&store).advising;
        assert_eq!(
            advising,
            [Advice {
                id: job,
                agent_id: ids[1],
                provider: "codex".into(),
                model: "sol".into(),
                started_at: Timestamp::from_millisecond(at).unwrap(),
            }]
        );
        // Looking changes nothing, also for the jobs that are abandoned.
        let running: i64 = store
            .view(|tx| {
                let sql = "SELECT count(*) FROM advise_jobs WHERE state = 'running'";
                Ok::<_, StoreError>(tx.conn().query_row(sql, [], |r| r.get(0))?)
            })
            .unwrap();
        assert_eq!(running, 5);
    }

    #[test]
    fn only_a_success_that_was_seen_is_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let (run, ids) = at_work(&store, dir.path(), 3);
        write(&store, |tx| ended(tx, ids[0], true));
        write(&store, |tx| ended(tx, ids[1], false));
        let seen = || -> Vec<(AgentState, bool)> {
            (only_group(&store).agents.iter())
                .map(|a| (a.state, a.confirmed))
                .collect()
        };
        use AgentState::{Done, Failed, Running};
        assert_eq!(seen(), [(Done, true), (Failed, false), (Running, false)]);
        store
            .write_tx(|tx| hub::close_run_tx(tx, run.run_id, Timestamp::now()))
            .unwrap();
        assert_eq!(seen(), [(Done, true), (Failed, false), (Done, false)]);
    }

    #[test]
    fn queued_swarms_never_hide_older_workers_and_stale_requests_expire() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let now = Timestamp::now();
        for index in 0..12 {
            let busy = index < 6;
            let run = run(&store, now, dir.path(), 1);
            write(&store, |tx| {
                tx.conn().execute(
                    "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state,
                     progress_at, started_at) VALUES (?1, 'Check', '/sample', '{}', 1.0, 'running', ?2, ?2)",
                    params![run.run_id, now.as_millisecond()],
                )?;
                for step in 0..if busy { 1 } else { 4 } {
                    tx.conn().execute(
                        "INSERT INTO swarm_tasks(run_id, step, round, state) VALUES (?1, ?2, 1, ?3)",
                        params![run.run_id, format!("step{step}"), if busy { "running" } else { "waiting" }],
                    )?;
                }
                if !busy {
                    // The fourth task still depends on another step.
                    tx.conn().execute(
                        "INSERT INTO swarm_queue(run_id, wants, since, seen) VALUES (?1, 3, ?2, ?2)",
                        params![run.run_id, now.as_millisecond()],
                    )?;
                }
                Ok(())
            });
        }
        let groups = load(&store, None, now).unwrap().groups;
        assert_eq!(groups.len(), 12);
        assert_eq!(
            groups
                .iter()
                .flat_map(|g| &g.agents)
                .filter(|a| a.state == AgentState::Running)
                .count(),
            6
        );
        assert_eq!(groups.iter().filter_map(|g| g.queued).sum::<usize>(), 18);
        let mut sampler = crate::swarm::pressure::Sampler::default();
        let log = crate::config::UsageConfig::default();
        sampler.observe(&store, now, &log, 6);
        sampler.observe(&store, now + jiff::SignedDuration::from_secs(60), &log, 6);
        let counts = store
            .view::<_, _, StoreError>(|tx| {
                let mut query = tx
                    .conn()
                    .prepare("SELECT running,pending,queued FROM swarm_pressure ORDER BY minute")?;
                Ok(query
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(counts, [(6, 24, 18), (6, 24, 0)]);
        assert!(
            load(&store, None, later(17))
                .unwrap()
                .groups
                .iter()
                .all(|g| g.queued == Some(0))
        );
    }

    #[test]
    fn a_swarm_has_the_same_and_confirms_its_done_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        let (run, ids) = at_work(&store, dir.path(), 2);
        write(&store, |tx| {
            tx.conn().execute(
                "INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state, \
                     progress_at, started_at) \
                 VALUES (?1, 'Fix', '/code/shop', '{}', 1.0, 'running', ?2, ?2)",
                params![run.run_id, now_ms()],
            )?;
            for (step, (&id, state)) in ids.iter().zip(["done", "running"]).enumerate() {
                tx.conn().execute(
                    "INSERT INTO swarm_tasks(run_id, step, round, agent_id, state) \
                     VALUES (?1, ?2, 1, ?3, ?4)",
                    params![run.run_id, format!("step{step}"), id, state],
                )?;
            }
            Ok(())
        });
        say(&store, ids[1], None, None, now_ms());
        ask(&store, Some(ids[1]), "running", own_pid(), now_ms());
        let g = only_group(&store);
        assert_eq!(g.kind, GroupKind::Swarm);
        assert_eq!(
            g.agents.iter().map(|a| a.confirmed).collect::<Vec<_>>(),
            [true, false]
        );
        assert_eq!(g.chat.unwrap().from, ids[1]);
        assert_eq!(g.advising[0].agent_id, ids[1]);

        write(&store, |tx| {
            Ok(tx.conn().execute_batch("DROP TABLE swarm_checks")?)
        });
        assert_eq!(only_group(&store).checking, None);
    }

    #[test]
    fn a_database_from_before_a_table_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_memory().unwrap();
        at_work(&store, dir.path(), 1);
        write(&store, |tx| {
            Ok(tx.conn().execute_batch(
                "DROP TABLE deliveries; DROP TABLE messages; \
                 DROP TABLE advise_jobs; DROP TABLE run_task; \
                 DROP TABLE attempt_tokens; DROP TABLE attempts;",
            )?)
        });
        let g = only_group(&store);
        assert_eq!((g.chat, g.advising, g.tokens), (None, Vec::new(), None));
        write(&store, |tx| {
            Ok(tx.conn().execute_batch("DROP TABLE agent_work")?)
        });
        assert!(load(&store, None, later(1)).unwrap().groups.is_empty());
    }

    fn in_swarm(store: &Store, run: i64) -> Owner {
        let agent = agent(store, run, "1");
        Owner::Swarm { run, agent }
    }

    /// The engine counts a try of the only task of a swarm.
    fn count_try(tx: &Tx<'_>, owner: Owner) -> Result<(), StoreError> {
        if let Owner::Swarm { run, .. } = owner {
            let sql = "UPDATE swarm_tasks SET attempt = attempt + 1 WHERE run_id = ?1";
            tx.conn().execute(sql, [run])?;
        }
        Ok(())
    }

    /// A try that started and is at work.
    fn tries(store: &Store, owner: Owner, provider: &str) -> AttemptId {
        let mut id = None;
        write(store, |tx| {
            count_try(tx, owner)?;
            let new = add_attempt(tx, owner);
            let last =
                "UPDATE attempts SET provider = ?1 WHERE id = (SELECT MAX(id) FROM attempts)";
            tx.conn().execute(last, [provider])?;
            record::start(tx, new, Timestamp::now());
            id = Some(new);
            Ok(())
        });
        id.unwrap()
    }

    /// `sent` tokens to each of two models, spread over all five counts.
    fn used(sent: u64) -> BTreeMap<String, Counts> {
        let counts = Counts {
            input: sent - 40,
            cache_read: 10,
            cache_write: 10,
            cache_write_long: 10,
            output: 10,
        };
        BTreeMap::from([("one".into(), counts), ("two".into(), counts)])
    }

    fn save(store: &Store, id: AttemptId, tokens: &Tokens) {
        write(store, |tx| {
            record::save_tokens(tx, id, tokens, Timestamp::now());
            Ok(())
        });
    }

    fn ends(store: &Store, id: AttemptId, outcome: Outcome) {
        write(store, |tx| {
            record::end(tx, id, outcome, Timestamp::now());
            Ok(())
        });
    }

    /// A whole try with twice `sent` tokens, all counted.
    fn counted(store: &Store, run: i64, sent: u64) {
        let id = tries(store, in_swarm(store, run), "claude");
        save(store, id, &Tokens::complete(used(sent)));
        ends(store, id, Outcome::Done);
    }

    fn exactly(tokens: u64) -> Option<SoFar> {
        Some(SoFar::Exactly { tokens })
    }

    fn at_least(tokens: u64) -> Option<SoFar> {
        Some(SoFar::AtLeast { tokens })
    }

    const ALONE: (&str, &str) = ("one", "");
    const JOB: (&str, &str) = ("one", "Research");
    const LOGIN: (&str, &str) = ("/tmp/a", "Review: login");

    #[test]
    fn a_second_try_adds_to_the_tokens_of_the_first() {
        let store = Store::open_memory().unwrap();
        let run = solo(&store, ALONE, LOGIN, SwarmState::Done, (-90, Some(-5)));
        let first = tries(&store, in_swarm(&store, run), "claude");
        save(&store, first, &Tokens::partial(used(20_000)));
        ends(&store, first, Outcome::TimedOut);
        counted(&store, run, 50_000);
        assert_eq!(only_group(&store).tokens, at_least(140_000));
    }

    #[test]
    fn a_hidden_failed_run_still_adds_its_tokens() {
        let store = Store::open_memory().unwrap();
        let failed = solo(&store, JOB, LOGIN, SwarmState::Failed, (-90, Some(-80)));
        let again = solo(&store, JOB, LOGIN, SwarmState::Done, (-70, Some(-5)));
        counted(&store, failed, 20_000);
        counted(&store, again, 50_000);
        let g = only_group(&store);
        assert_eq!((g.agents.len(), g.tokens), (1, exactly(140_000)));
    }

    #[test]
    fn a_worker_that_counts_at_its_end_is_told_so_until_then() {
        let store = Store::open_memory().unwrap();
        let run = solo(&store, ALONE, LOGIN, SwarmState::Running, (-90, None));
        let id = tries(&store, in_swarm(&store, run), "codex");
        assert_eq!(only_group(&store).tokens, Some(SoFar::AtEnd));
        save(&store, id, &Tokens::complete(used(50)));
        ends(&store, id, Outcome::Done);
        assert_eq!(only_group(&store).tokens, at_least(100), "it goes on");
        let end = |state: &str| {
            write(&store, |tx| {
                let sql = "UPDATE swarms SET state = ?1, finished_at = ?2";
                tx.conn().execute(sql, params![state, now_ms()])?;
                Ok(())
            });
        };
        end("done");
        assert_eq!(only_group(&store).tokens, exactly(100));
        // Its engine died with an open row: nobody will count that one.
        tries(&store, in_swarm(&store, run), "codex");
        assert_eq!(only_group(&store).tokens, at_least(100));
    }

    #[test]
    fn three_jobs_add_up_and_so_does_a_planned_run_that_was_started_again() {
        let store = Store::open_memory().unwrap();
        for (name, sent) in [("One", 100), ("Two", 200), ("Three", 300)] {
            let at = ("/tmp/a", name);
            let run = solo(&store, JOB, at, SwarmState::Running, (-9, None));
            counted(&store, run, sent);
        }
        assert_eq!(only_group(&store).tokens, at_least(1_200));

        let store = Store::open_memory().unwrap();
        let start = |sent| {
            let dir = tempfile::tempdir().unwrap();
            let (run, ids) = at_work(&store, dir.path(), 1);
            let (run, agent) = (run.run_id, ids[0]);
            write(&store, |tx| name_run(tx, run, Path::new("/tmp/a"), "Audit"));
            let id = tries(&store, Owner::Plan { run, agent }, "claude");
            write(&store, |tx| {
                record::start_planned(tx, agent, Starter::Exec, Timestamp::now());
                Ok(())
            });
            save(&store, id, &Tokens::complete(used(sent)));
            ends(&store, id, Outcome::Done);
            write(&store, |tx| ended(tx, agent, true));
            run
        };
        let first = start(100);
        // The only step of the first run is done again, so none of its agents shows.
        // Nobody counts the tries of a planned step, so the number is never exact.
        start(200);
        let g = only_group(&store);
        assert_eq!((g.agents.len(), g.tokens), (1, at_least(600)));
        write(&store, |tx| {
            let sql = "UPDATE runs SET closed_at = ?1 WHERE id = ?2";
            tx.conn()
                .execute(sql, params![now_ms() - 2 * TELL_END_MS, first])?;
            Ok(())
        });
        assert_eq!(only_group(&store).tokens, at_least(600), "still added");
    }

    #[test]
    fn without_a_count_there_is_no_number_and_no_promise() {
        let store = Store::open_memory().unwrap();
        let run = solo(&store, ALONE, LOGIN, SwarmState::Running, (-90, None));
        assert_eq!(only_group(&store).tokens, None, "recording is off");
        let id = tries(&store, in_swarm(&store, run), "codex");
        ends(&store, id, Outcome::Stopped);
        assert_eq!(only_group(&store).tokens, None);
        counted(&store, run, 50);
        write(&store, |tx| {
            let sql = "UPDATE swarms SET state = 'done', finished_at = ?1";
            tx.conn().execute(sql, [now_ms()])?;
            Ok(())
        });
        assert_eq!(only_group(&store).tokens, at_least(100));

        // One that never started used nothing, so the number is whole.
        let store = Store::open_memory().unwrap();
        let run = solo(&store, ALONE, LOGIN, SwarmState::Done, (-90, Some(-5)));
        let owner = in_swarm(&store, run);
        write(&store, |tx| {
            count_try(tx, owner)?;
            let id = add_attempt(tx, owner);
            record::end(tx, id, Outcome::Failed, Timestamp::now());
            Ok(())
        });
        assert_eq!(only_group(&store).tokens, None);
        counted(&store, run, 50);
        assert_eq!(only_group(&store).tokens, exactly(100));
    }

    #[test]
    fn a_planned_step_promises_a_count_only_when_its_cli_gives_one() {
        let shown = |by, provider| {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open_memory().unwrap();
            let (run, ids) = at_work(&store, dir.path(), 1);
            let (run, agent) = (run.run_id, ids[0]);
            let id = tries(&store, Owner::Plan { run, agent }, provider);
            write(&store, |tx| {
                record::start_planned(tx, agent, by, Timestamp::now()).unwrap();
                Ok(())
            });
            let before = only_group(&store).tokens;
            save(&store, id, &Tokens::complete(used(50)));
            assert_eq!(only_group(&store).tokens, at_least(100));
            before
        };
        assert_eq!(shown(Starter::Exec, "claude"), Some(SoFar::AtEnd));
        assert_eq!(shown(Starter::Exec, "codex"), None);
        assert_eq!(shown(Starter::Native, "claude"), None);
    }

    #[test]
    fn the_advice_that_a_worker_asked_for_counts_for_its_swarm() {
        let store = Store::open_memory().unwrap();
        let run = solo(&store, ALONE, LOGIN, SwarmState::Done, (-90, Some(-5)));
        counted(&store, run, 50);
        let asker = agent(&store, run, "1");
        let job = ask(&store, Some(asker), "running", own_pid(), now_ms());
        let owner = Owner::Advice {
            job,
            run: Some(run),
            asker: Some(asker),
        };
        let id = tries(&store, owner, "codex");
        assert_eq!(only_group(&store).tokens, at_least(100));
        save(&store, id, &Tokens::complete(used(500)));
        ends(&store, id, Outcome::Done);
        assert_eq!(only_group(&store).tokens, exactly(1_100));

        let asker = other(&store, run, "lead", hub::COORDINATOR);
        let job = ask(&store, Some(asker), "running", own_pid(), now_ms());
        let owner = Owner::Advice {
            job,
            run: Some(run),
            asker: Some(asker),
        };
        tries(&store, owner, "codex");
        assert_eq!(only_group(&store).tokens, exactly(1_100));

        // Cleared or never recorded: the job is still there.
        forget(&store, "source = 'advice'");
        assert_eq!(only_group(&store).tokens, at_least(100));
    }

    /// Takes records away, as a clear does, or a lock that they waited for in vain.
    fn forget(store: &Store, which: &str) {
        write(store, |tx| {
            let sql = format!("DELETE FROM attempts WHERE {which}");
            assert!(tx.conn().execute(&sql, [])? > 0);
            Ok(())
        });
    }

    #[test]
    fn a_number_is_never_exact_when_a_try_was_not_recorded() {
        use SwarmState::{Done, Failed};
        // One of two tries of the same swarm.
        let store = Store::open_memory().unwrap();
        let run = solo(&store, ALONE, LOGIN, Done, (-90, Some(-5)));
        counted(&store, run, 50);
        counted(&store, run, 70);
        assert_eq!(only_group(&store).tokens, exactly(240));
        forget(&store, "id = 1");
        assert_eq!(only_group(&store).tokens, at_least(140));
        forget(&store, "id = 2");
        assert_eq!(only_group(&store).tokens, None);

        // A whole run of the group: one of a job, and one started again.
        for starter in [JOB, ALONE] {
            let store = Store::open_memory().unwrap();
            let first = solo(&store, starter, LOGIN, Failed, (-300, Some(-200)));
            let last = solo(&store, starter, LOGIN, Done, (-90, Some(-5)));
            counted(&store, first, 50);
            counted(&store, last, 70);
            assert_eq!(only_group(&store).tokens, exactly(240), "{starter:?}");
            forget(&store, "id = 1");
            assert_eq!(only_group(&store).tokens, at_least(140), "{starter:?}");
        }
    }

    #[test]
    fn a_planned_run_that_is_at_work_makes_no_pause() {
        let store = Store::open_memory().unwrap();
        let start = |from: i64, to: Option<i64>, sent| {
            let dir = tempfile::tempdir().unwrap();
            let (run, ids) = at_work(&store, dir.path(), 1);
            let (run, agent) = (run.run_id, ids[0]);
            let id = tries(&store, Owner::Plan { run, agent }, "claude");
            write(&store, |tx| {
                name_run(tx, run, Path::new("/tmp/a"), "Audit")?;
                record::start_planned(tx, agent, Starter::Exec, Timestamp::now());
                let at = |secs| later(secs).as_millisecond();
                let sql = "UPDATE agent_work SET began_at = ?2, ended_at = ?3 WHERE agent_id = ?1";
                tx.conn()
                    .execute(sql, params![agent, at(from), to.map(at)])?;
                tx.conn().execute(
                    "UPDATE runs SET closed_at = ?2 WHERE id = ?1",
                    params![run, to.map(at)],
                )?;
                Ok(())
            });
            save(&store, id, &Tokens::complete(used(sent)));
            run
        };
        start(-900, Some(-720), 100);
        let long = start(-660, None, 200);
        start(0, None, 300);
        assert_eq!(only_group(&store).tokens, at_least(1_200));

        // Had it ended right away, that was more than ten minutes before the last start.
        write(&store, |tx| {
            let sql = "UPDATE agent_work SET ended_at = began_at WHERE agent_id IN \
                       (SELECT id FROM agents WHERE run_id = ?1)";
            tx.conn().execute(sql, [long])?;
            Ok(())
        });
        assert_eq!(only_group(&store).tokens, at_least(600));
    }

    #[test]
    fn earlier_runs_stay_with_the_newest_of_a_name_when_it_ends_first() {
        use SwarmState::{Failed, Running};
        let store = Store::open_memory().unwrap();
        let add = |state, at, sent| {
            let run = solo(&store, ALONE, LOGIN, state, at);
            counted(&store, run, sent);
            run
        };
        add(Failed, (-900, Some(-500)), 100);
        let older = add(Running, (-20, None), 200);
        let newest = add(Running, (-10, None), 300);
        let shown = || -> HashMap<i64, _> {
            let groups = load(&store, None, later(1)).unwrap().groups;
            groups.iter().map(|g| (g.id, g.tokens)).collect()
        };
        assert_eq!(shown()[&newest], at_least(800));
        write(&store, |tx| {
            let sql = "UPDATE swarms SET state = 'done', finished_at = ?1 WHERE run_id = ?2";
            tx.conn().execute(sql, params![now_ms(), newest])?;
            Ok(())
        });
        assert_eq!(shown()[&newest], exactly(800));
        assert_eq!(shown()[&older], at_least(400));
    }

    #[test]
    fn the_earlier_runs_are_found_without_reading_the_history() {
        let store = long_history(true);
        // One a minute for two weeks, and a day of them counts.
        assert_eq!(only_group(&store).tokens, at_least(10 * (24 * 60 + 1)));

        let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Vec<String> {
            let read = |tx: &Tx<'_>| {
                let sql = format!("EXPLAIN QUERY PLAN {}", sql.replace("{MOVED}", MOVED));
                let mut stmt = tx.conn().prepare(&sql)?;
                let rows = stmt.query_map(params, |r| r.get(3))?;
                Ok::<_, StoreError>(rows.collect::<Result<_, _>>()?)
            };
            store.view(read).unwrap()
        };
        let named = plan(SAME_NAME, params!["", "", 1]);
        assert!(named[0].contains("run_task_name (project=? AND name=? AND rowid<?)"));
        // It reads one by one, so nothing may be sorted first.
        assert!(
            !named.iter().any(|s| s.contains("TEMP B-TREE")),
            "{named:#?}"
        );
        for plan in [named, plan(RECENT_RUNS, params![1, 5])] {
            assert!(!plan.iter().any(|s| s.starts_with("SCAN")), "{plan:#?}");
        }
    }

    #[test]
    fn a_new_start_keeps_the_tokens_of_the_earlier_ones_until_a_long_pause() {
        use SwarmState::{Failed, Running};
        let store = Store::open_memory().unwrap();
        let add = |state, at, sent| {
            let run = solo(&store, ALONE, LOGIN, state, at);
            counted(&store, run, sent);
            run
        };
        add(Failed, (-9000, Some(-8000)), 1_000);
        add(Failed, (-900, Some(-500)), 100);
        // This one is still told about, the one before is not.
        add(Failed, (-400, Some(-30)), 200);
        let newest = add(Running, (-20, None), 300);
        assert_eq!(only_group(&store).tokens, at_least(1_200));

        // One of the same name beside it has only its own.
        let beside = add(Running, (-10, None), 400);
        let other = ("/tmp/b", "Review: login");
        let elsewhere = solo(&store, ALONE, other, Running, (-5, None));
        counted(&store, elsewhere, 500);
        let groups = load(&store, None, later(1)).unwrap().groups;
        let shown: HashMap<i64, _> = groups.iter().map(|g| (g.id, g.tokens)).collect();
        assert_eq!(shown[&beside], at_least(2 * (100 + 200 + 400)));
        assert_eq!(shown[&newest], at_least(600));
        assert_eq!(shown[&elsewhere], at_least(1_000));
    }

    /// 20,000 swarms that ended, one a minute, and one at work. `same` gives all the
    /// name of the last one.
    fn long_history(same: bool) -> Store {
        let store = Store::open_memory().unwrap();
        write(&store, |tx| {
            let other = if same { "'Audit'" } else { "'Job ' || i" };
            tx.conn().execute_batch(&format!(
                "CREATE TEMP TABLE n AS WITH RECURSIVE c(i) AS \
                   (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 20001) \
                   SELECT i, {now} - (20001 - i) * 60000 AS at, i = 20001 AS last FROM c; \
                 INSERT INTO runs(id, created_at, closed_at, workspace_root) \
                   SELECT i, at, iif(last, NULL, at + 30000), '/code/shop' FROM n; \
                 INSERT INTO agents(id, run_id, step, model, origin, token_hash, role) \
                   SELECT i, i, '1', 'opus', '', i, 'worker' FROM n; \
                 INSERT INTO agent_work(agent_id, began_at, ended_at) \
                   SELECT i, at, iif(last, NULL, at + 30000) FROM n; \
                 INSERT INTO run_task(run_id, project, name) \
                   SELECT i, '/code/shop', iif(last, 'Audit', {other}) FROM n; \
                 INSERT INTO swarms(run_id, goal, project, plan_json, weekly_share, state, \
                     progress_at, started_at, finished_at) \
                   SELECT i, '', '/code/shop', '{{}}', 1, iif(last, 'running', 'done'), at, at, \
                     iif(last, NULL, at + 30000) FROM n; \
                 INSERT INTO swarm_tasks(run_id, step, round, agent_id, state, attempt) \
                   SELECT i, 'a', 1, i, iif(last, 'running', 'done'), 1 FROM n; \
                 INSERT INTO attempts(source, run_id, agent_id, number, kind, difficulty, \
                     provider, model, cli_model_id, effort, why_json, chosen_at, started_at, \
                     ended_at, outcome, tokens) \
                   SELECT 'swarm', i, i, 1, '', '', 'claude', '', '', '', '{{}}', at, at, \
                     iif(last, NULL, at + 30000), iif(last, NULL, 'done'), 'complete' FROM n; \
                 INSERT INTO attempt_tokens SELECT id, 'm', 10, 0, 0, 0, 0, NULL FROM attempts; \
                 DROP TABLE n;",
                now = now_ms(),
            ))?;
            Ok(())
        });
        store
    }

    /// Prints what docs cannot promise: how long the card's reading takes here.
    #[test]
    #[ignore = "a measurement"]
    fn time_a_long_history() {
        for same in [false, true] {
            let store = long_history(same);
            let begun = std::time::Instant::now();
            for _ in 0..20 {
                load(&store, None, later(1)).unwrap();
            }
            println!("same name: {same}, one load: {:?}", begun.elapsed() / 20);
        }
    }

    #[test]
    fn a_name_is_one_short_line() {
        assert_eq!(
            checked_name("name", " Fix\n the  login ").unwrap(),
            "Fix the login"
        );
        assert!(checked_name("name", " \n").is_err());
        assert!(checked_name("name", &"x".repeat(61)).is_err());
    }
}
