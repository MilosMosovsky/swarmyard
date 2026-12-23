//! Who is at work right now: swarms and planned runs with their agents, for the
//! app's live card.
//!
//! An agent of a run counts from the moment it joins. When it ends is known for
//! the ones Swarmyard started itself and from Claude Code's own events; the
//! others end with their run.

use crate::config::origin_provider;
use crate::store::{Store, StoreError, Tx};
use crate::swarm::{self, Checking, SwarmState, TaskState};
use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::path::Path;

/// How long a group that ended is still told about, so nobody misses the end.
const TELL_END_MS: i64 = 60_000;
/// A run nobody closed and nothing moved in for this long is forgotten.
const FORGET_MS: i64 = 3 * 3_600_000;
/// The same when none of its agents is at work.
const IDLE_MS: i64 = 10 * 60_000;
const LIMIT: usize = 5;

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
    pub kind: GroupKind,
    /// The path of the project, the same for everything that belongs to it.
    pub project: String,
    /// The folder name of the project; empty when it is not known.
    pub project_name: String,
    /// What the swarm or run is for; empty when its starter did not say.
    pub name: String,
    pub state: SwarmState,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// How many agents are expected so far.
    pub planned: usize,
    /// The check that runs on the result, once the agents are done.
    pub checking: Option<Checking>,
    pub agents: Vec<LiveAgent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveAgent {
    pub id: i64,
    pub title: String,
    /// `claude`, `codex` or `antigravity`; empty while nobody is chosen.
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    /// `light`, `standard` or `frontier` by the user's settings, which the app
    /// looks up; `None` when the model is in no level.
    pub level: Option<String>,
    pub state: AgentState,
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

fn name_of(tx: &Tx<'_>, run_id: i64) -> Result<Option<(String, String)>, StoreError> {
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

/// The agent goes on after its end was noted, as in a session that gets another
/// message. Called often, so it writes only when there is something to change.
pub(crate) fn resumed(store: &Store, agent_id: i64) -> Result<(), StoreError> {
    let has_ended = store.view(|tx| Ok::<_, StoreError>(work_of(tx, agent_id)?.ended.is_some()))?;
    if !has_ended {
        return Ok(());
    }
    store.write_tx(|tx| {
        tx.conn().execute(
            "UPDATE agent_work SET ended_at = NULL, ok = NULL WHERE agent_id = ?1",
            [agent_id],
        )?;
        Ok(())
    })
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
    load_since(store, home, now, started_up())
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
) -> Result<Live, StoreError> {
    store.view(|tx| {
        let mut groups = swarm_groups(tx, now)?;
        groups.extend(run_groups(tx, home, now, started_up)?);
        groups.sort_by_key(|g| std::cmp::Reverse((g.started_at, g.id)));
        let mut groups = in_place(groups);
        groups.truncate(LIMIT);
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
        let same =
            |g: &&mut Group| (g.kind, &g.project, &g.name) == (old.kind, &old.project, &old.name);
        let Some(new) = out.iter_mut().find(same) else {
            out.push(old);
            continue;
        };
        // A swarm is started again as a whole.
        if old.kind == GroupKind::Swarm {
            if old.finished_at.is_none() {
                out.push(old);
            }
            continue;
        }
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

fn recent(ended: Option<Timestamp>, now: Timestamp) -> bool {
    ended.is_none_or(|at| now.as_millisecond() - at.as_millisecond() < TELL_END_MS)
}

fn swarm_groups(tx: &Tx<'_>, now: Timestamp) -> Result<Vec<Group>, StoreError> {
    let mut out = Vec::new();
    for view in swarm::views_tx(tx, LIMIT)? {
        if !recent(view.finished_at, now) {
            continue;
        }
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
                title: match (readable(&task.step), task.item.trim()) {
                    (step, "") => step,
                    (step, item) => format!("{step}: {item}"),
                },
                provider: task.provider.clone(),
                model: task.model.clone(),
                effort: work.effort,
                level: None,
                state,
                started_at: work.began,
                finished_at: work.ended,
            });
        }
        out.push(Group {
            id: view.id,
            kind: GroupKind::Swarm,
            project_name: project_name(&view.project, None),
            project: view.project,
            name: name_of(tx, view.id)?.map(|n| n.1).unwrap_or(view.goal),
            state: view.state,
            started_at: view.started_at,
            finished_at: view.finished_at,
            planned: agents.len(),
            checking: swarm::checking(tx, view.id)?.filter(|_| view.finished_at.is_none()),
            agents,
        });
    }
    Ok(out)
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

fn run_groups(
    tx: &Tx<'_>,
    home: Option<&Path>,
    now: Timestamp,
    started_up: Option<Timestamp>,
) -> Result<Vec<Group>, StoreError> {
    let mut stmt = tx.conn().prepare(
        "SELECT r.id, r.closed_at, COALESCE(r.workspace_root, ''), MIN(w.began_at), \
                MAX(MAX(COALESCE(w.began_at, 0), COALESCE(w.ended_at, 0), COALESCE(a.last_seen, 0))) \
         FROM runs r JOIN agents a ON a.run_id = r.id JOIN agent_work w ON w.agent_id = a.id \
         WHERE a.role = 'worker' AND w.began_at NOTNULL \
           AND NOT EXISTS (SELECT 1 FROM swarms s WHERE s.run_id = r.id) \
           AND (r.closed_at IS NULL OR r.closed_at > ?1) \
         GROUP BY r.id ORDER BY r.id DESC LIMIT ?2",
    )?;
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
        let before_start = started_up.is_some_and(|at| moved < at.as_millisecond());
        if closed.is_none() && (before_start || now_ms - moved > FORGET_MS) {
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
            kind: GroupKind::Run,
            project_name: project_name(&project, home),
            project,
            name,
            state: match over {
                None => SwarmState::Running,
                Some(_) if failed => SwarmState::Failed,
                Some(_) => SwarmState::Done,
            },
            started_at: time(Some(began)).unwrap_or(now),
            finished_at: over,
            planned: agents.len(),
            checking: None,
            agents,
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
            title: if title.is_empty() {
                format!("Step {step}")
            } else {
                readable(&title)
            },
            provider: origin_provider(&origin).unwrap_or_default().to_string(),
            model: r.get(2)?,
            effort: some_text(r.get(5)?),
            level: None,
            state,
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
    use crate::hub::{self, Participant, RunCredentials};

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
        let groups = |at| load_since(&store, None, at, None).unwrap().groups;
        assert_eq!(groups(later(60))[0].agents[0].state, AgentState::Done);
        assert!(groups(later(11 * 60)).is_empty(), "the second never came");
        resumed(&store, one).unwrap();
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
            let live = load_since(&store, None, later(20), start).unwrap();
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
            kind: GroupKind::Swarm,
            project: "/code/shop".into(),
            project_name: "shop".into(),
            name: "Audit".into(),
            state: finished_at.map_or(SwarmState::Running, |_| SwarmState::Done),
            started_at: at,
            finished_at,
            planned: 0,
            checking: None,
            agents: Vec::new(),
        };
        let shown = |groups| -> Vec<i64> { in_place(groups).iter().map(|g| g.id).collect() };
        assert_eq!(shown(vec![swarm(2, None), swarm(1, None)]), [2, 1]);
        assert_eq!(shown(vec![swarm(2, None), swarm(1, Some(at))]), [2]);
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
