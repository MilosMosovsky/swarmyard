//! Holding a swarm. Whoever changes the state of a swarm holds its lock, loads
//! the swarm again and then decides, so no two processes can decide at once.
//! Only the user's wish to stop is written without the lock.

use crate::foreign;
use crate::stats::Outcome;
use crate::stats::record::{self, OpenRows};
use crate::swarm::git::{Merge, Snapshot};
use crate::swarm::plan::Plan;
use crate::swarm::store::{self, Swarm, SwarmState, Task, TaskState};
use crate::swarm::{SwarmDeps, SwarmError, git, report};
use jiff::{SignedDuration, Timestamp};
use std::fs::{File, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// Workers for one task, so a failed one is tried once more.
pub(super) const MAX_ATTEMPTS: u32 = 2;
const MAX_STARTS: u32 = 3;
/// Nothing starts by itself when the last progress is older.
pub(super) const UNATTENDED: SignedDuration = SignedDuration::from_hours(12);
const STOPPED: &str = "stopped by the user";
const CUT_OFF: &str = "cut off when the swarm was stopped";

/// Whether a task may be tried again after `attempts`. Changes that did not fit
/// to those of other steps are no failure of the worker, so they do not count.
pub(super) fn may_try_again(attempts: u32, conflicts: u32) -> bool {
    attempts < MAX_ATTEMPTS + conflicts
}

pub(super) struct Held<'a> {
    pub deps: &'a SwarmDeps,
    pub id: i64,
    lock: File,
}

impl Drop for Held<'_> {
    /// Closing the file is not enough while a child that just started has it too.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

impl<'a> Held<'a> {
    /// None when somebody else still holds the swarm after `patience`.
    pub fn claim(
        deps: &'a SwarmDeps,
        id: i64,
        patience: Duration,
    ) -> Result<Option<Self>, SwarmError> {
        let dir = git::swarm_dir(&deps.state_dir, id);
        git::private_dir(&dir)?;
        let lock = File::options()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(dir.join("engine.lock"))?;
        let until = Instant::now() + patience;
        loop {
            match lock.try_lock() {
                Ok(()) => {
                    return Ok(Some(Self { deps, id, lock }));
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
                Err(TryLockError::WouldBlock) if Instant::now() >= until => return Ok(None),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    pub fn load(&self) -> Result<(Swarm, Vec<Task>), SwarmError> {
        self.deps.store.view(|tx| {
            let swarm = store::swarm(tx, self.id)?.ok_or(SwarmError::NotFound(self.id))?;
            Ok((swarm, store::tasks(tx, self.id)?))
        })
    }

    /// Whether the swarm may run now. Ends it when it must not go on, and puts
    /// back what a dead engine left behind.
    pub fn may_go_on(&self) -> Result<bool, SwarmError> {
        let (swarm, _) = self.load()?;
        if swarm.state.has_ended() {
            return Ok(false);
        }
        let end = if swarm.stop_requested {
            Some((SwarmState::Stopped, STOPPED.to_string()))
        } else if swarm.state == SwarmState::Paused {
            return Ok(false);
        } else if swarm.snapshot.is_none() {
            Some((SwarmState::Failed, "interrupted while it was set up".into()))
        } else if swarm.starts >= MAX_STARTS {
            let mut why = format!("it started {MAX_STARTS} times and got no further");
            if !swarm.why.is_empty() {
                why.push_str(&format!("; the last error was: {}", swarm.why));
            }
            Some((SwarmState::Failed, why))
        } else {
            None
        };
        match end {
            Some((state, why)) => self.finish(state, &why).map(|()| false),
            None => self.put_back().map(|()| true),
        }
    }

    /// Ends the workers of a dead engine. Their tasks wait for another try.
    fn put_back(&self) -> Result<(), SwarmError> {
        let interrupted = self.end_workers()?;
        let now = (self.deps.now)();
        self.deps.store.write_tx(|tx| {
            record::end_open(
                tx,
                OpenRows::Swarm { run: self.id },
                Outcome::Interrupted,
                now,
            );
            for t in &interrupted {
                let state = match may_try_again(t.attempt, t.conflicts) {
                    true => TaskState::Waiting,
                    false => TaskState::Failed,
                };
                store::end_task(
                    tx,
                    self.id,
                    t.id,
                    state,
                    "Swarmyard was interrupted while this step ran",
                )?;
            }
            Ok(())
        })
    }

    /// Ends what runs, and merges what was finished. Returns the tasks that were
    /// interrupted.
    fn end_workers(&self) -> Result<Vec<Task>, SwarmError> {
        let (swarm, mut tasks) = self.load()?;
        tasks.retain(|t| t.state == TaskState::Running);
        for t in &tasks {
            if let Some(process) = &t.process {
                (self.deps.end_leftover)(process);
            }
            if let Some(snapshot) = &swarm.snapshot {
                git::remove(Path::new(&t.worktree));
                if t.is_to_be_merged() {
                    self.merge(snapshot, t)?;
                }
            }
        }
        tasks.retain(|t| !t.is_to_be_merged());
        Ok(tasks)
    }

    /// Merges the saved changes of a task and ends it. A kill in between is
    /// harmless: whoever holds the swarm next does it again.
    pub fn merge(&self, snapshot: &Snapshot, t: &Task) -> Result<(), SwarmError> {
        let message = store::label(&t.step, t.round, &t.item);
        let merged = match t.commit.as_str() {
            "" => Ok(Merge::Done),
            commit => snapshot.merge(self.id, commit, &message),
        };
        let conflict = matches!(merged, Ok(Merge::Conflict(_)));
        let (state, text) = match merged {
            Ok(Merge::Done) => (TaskState::Done, t.output.clone()),
            Ok(Merge::Conflict(files)) => {
                let state = match t.conflicts {
                    0 => TaskState::Waiting,
                    _ => TaskState::Conflict,
                };
                let why = "its changes do not fit to those of other steps in";
                (state, format!("{why} {}", git::few(&files)))
            }
            Err(e) => (
                TaskState::Conflict,
                foreign::reason(&format!("its changes could not be merged: {e}")),
            ),
        };
        let now = (self.deps.now)();
        self.deps.store.write_tx(|tx| {
            if conflict {
                store::count_conflict(tx, t.id)?;
            }
            store::end_task(tx, self.id, t.id, state, &text)?;
            if let Some(agent) = t.agent_id {
                let outcome = match state {
                    TaskState::Done => Outcome::Done,
                    _ => Outcome::Failed,
                };
                record::end_open(tx, OpenRows::Worker { agent }, outcome, now);
            }
            Ok(store::note_progress(tx, self.id, now)?)
        })
    }

    /// Gives the changes of the swarm, and those it could not merge, branches of
    /// their own.
    fn publish(&self, swarm: &mut Swarm, tasks: &mut [Task]) -> Option<report::Changes> {
        let snapshot = swarm.snapshot.as_ref().filter(|s| s.edits.is_some())?;
        let mut kept = Vec::new();
        for t in (tasks.iter_mut()).filter(|t| t.state == TaskState::Conflict) {
            let name = format!("{}-{}", t.step, t.id);
            let said = match snapshot.publish_kept(self.id, &name, &t.commit) {
                Ok(published) => {
                    let said = format!("; they are on the branch {}", published.branch);
                    kept.push(published);
                    said
                }
                Err(e) => format!("; {}", foreign::reason(&e.to_string())),
            };
            // The user may resume a swarm, and then it ends twice.
            if !t.error.ends_with(&said) {
                t.error.push_str(&said);
            }
        }
        let merged = snapshot.publish(self.id, &swarm.branch);
        if let Ok(Some(published)) = &merged {
            swarm.branch.clone_from(&published.branch);
        }
        let merged = merged.map_err(|e| foreign::reason(&e.to_string()));
        Some(report::Changes { merged, kept })
    }

    /// Waits until `resume_at` or, without one, for the user.
    pub fn pause(&self, why: &str, resume_at: Option<Timestamp>) -> Result<(), SwarmError> {
        self.put_back()?;
        let paused = self
            .deps
            .store
            .write_tx(|tx| store::pause(tx, self.id, why, resume_at))?;
        if !paused {
            return self.finish_stopped();
        }
        let (swarm, _) = self.load()?;
        let resumes = resume_at.is_some_and(|t| t.duration_since(swarm.progress_at) <= UNATTENDED);
        if !resumes {
            let when = resume_at.map_or(String::new(), |t| format!(" after {t}"));
            self.notify("is paused", &format!("{why}. Resume it yourself{when}."));
        }
        Ok(())
    }

    pub fn finish_stopped(&self) -> Result<(), SwarmError> {
        self.finish(SwarmState::Stopped, STOPPED)
    }

    /// Ends the swarm. A kill in between is harmless: the next engine comes to
    /// the same end.
    pub fn finish(&self, state: SwarmState, why: &str) -> Result<(), SwarmError> {
        let cut_off = self.end_workers()?;
        let (_, tasks) = self.load()?;
        let now = (self.deps.now)();
        self.deps.store.write_tx(|tx| {
            let outcome = match state {
                SwarmState::Stopped => Outcome::Stopped,
                _ => Outcome::Interrupted,
            };
            record::end_open(tx, OpenRows::Swarm { run: self.id }, outcome, now);
            // The user may resume a stopped swarm, so its open tasks wait. One
            // that was cut off did not fail, however often it was tried.
            let (open, to, why) = match state {
                SwarmState::Stopped => (&cut_off, TaskState::Waiting, CUT_OFF),
                _ => (&tasks, TaskState::Skipped, why),
            };
            for t in open.iter().filter(|t| !t.state.is_final()) {
                store::end_task(tx, self.id, t.id, to, why)?;
            }
            Ok::<_, SwarmError>(())
        })?;
        let (mut swarm, mut tasks) = self.load()?;
        let changes = self.publish(&mut swarm, &mut tasks);
        let plan = plan_of(&swarm).ok();
        let text = report::render(&swarm, plan.as_ref(), &tasks, changes, state, why);
        let text = in_project(&self.deps.state_dir, &swarm, &text);
        // The database has the result too, so a full disk is no reason to go on.
        let path = git::swarm_dir(&self.deps.state_dir, self.id).join("result.md");
        let path = match write_whole(&path, &text) {
            Ok(()) => path.to_string_lossy().into_owned(),
            Err(_) => String::new(),
        };
        let now = (self.deps.now)();
        self.deps.store.write_tx(|tx| {
            store::update(tx, self.id, "branch = ?1", "1", &[&swarm.branch])?;
            for t in tasks.iter().filter(|t| t.state == TaskState::Conflict) {
                store::end_task(tx, self.id, t.id, t.state, &t.error)?;
            }
            store::finish(tx, self.id, state, why, (&path, &text), now).map_err(SwarmError::from)
        })?;
        if plan.is_some_and(|p| p.request.one_shot) {
            return Ok(());
        }
        let ended = match state {
            SwarmState::Done => "is done",
            SwarmState::Stopped => "was stopped",
            _ => "failed",
        };
        let mut note = swarm.goal;
        if !why.is_empty() {
            note.push_str(&format!(": {why}"));
        }
        self.notify(ended, &note);
        Ok(())
    }

    fn notify(&self, what: &str, text: &str) {
        let title = format!("Swarm {} {what}", self.id);
        self.deps.tell(&title, text);
    }
}

/// Workers name files in their own copies, which are gone by now.
pub(super) fn in_project(state_dir: &Path, swarm: &Swarm, text: &str) -> String {
    let work = git::swarm_dir(state_dir, swarm.id).join("work");
    // A worker may know the folder by its real path. The longer name goes
    // first, because it can contain the other one.
    let mut names = [work.canonicalize().unwrap_or_else(|_| work.clone()), work];
    names.sort_by_key(|name| std::cmp::Reverse(name.as_os_str().len()));
    let names: Vec<String> = (names.iter())
        .map(|name| regex::escape(&name.to_string_lossy()))
        .collect();
    let copy = format!(r"(?:{})/\d+-\d+\b", names.join("|"));
    match regex::Regex::new(&copy) {
        Ok(copy) => copy
            .replace_all(text, regex::NoExpand(&swarm.project))
            .into_owned(),
        Err(_) => text.to_string(),
    }
}

pub(super) fn plan_of(swarm: &Swarm) -> Result<Plan, SwarmError> {
    let request = serde_json::from_str(&swarm.plan_json)
        .map_err(|e| SwarmError::Invalid(format!("read the stored plan: {e}")))?;
    Plan::of(request).map_err(SwarmError::Invalid)
}

/// The reader of a result never sees half of it.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&new, path)
}
