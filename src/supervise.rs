//! Keeps the programs Swarmyard starts on a leash: each ends on time, ends
//! together with everything it started, and never outlives the Swarmyard process
//! that started it. The advisor and the swarm share this code.
//!
//! A foreign program such as `claude` cannot notice that we died. So every
//! group is led by a small watcher that holds the read end of a pipe from us.
//! The kernel closes our end on any death, and the watcher then ends the group.
//! Leading the group also keeps its number from being reused while we hold it.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{self, PipeWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// How long a program may take to end by itself before it is killed.
pub const GRACE: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(50);
/// How long to wait for killed processes to disappear, and for their last output.
const SETTLE: Duration = Duration::from_secs(2);

/// Tells a program which group it was started in.
const GROUP_ENV: &str = "SWARMYARD_GROUP";

const WATCHER: &str = r#"trap '' TERM INT HUP
read -r _
if [ "$1" != 0 ]; then kill -TERM 0; sleep "$1"; fi
kill -KILL 0"#;

/// macOS cannot create a pipe and mark it close-on-exec in one step. A program
/// started in between would inherit our end and hide our death from a watcher.
static SPAWN: Mutex<()> = Mutex::new(());

fn one_spawn_at_a_time() -> MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts a program outside any group, with the same care for open pipes.
pub(crate) fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let _one = one_spawn_at_a_time();
    cmd.spawn()
}

/// A process group that can be recognized later, also by another Swarmyard
/// process: the start time tells it from a newer one with the same number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessId {
    pub group: i32,
    /// Start time of the group's leader, in the unit of the operating system.
    pub started: i64,
}

#[derive(Debug, Clone, Copy)]
struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    started: i64,
}

/// The living process `pid`; one that ended but was not collected counts as gone.
#[cfg(target_os = "macos")]
fn process(pid: i32) -> Option<Process> {
    // SAFETY: `proc_bsdinfo` is plain data, and the kernel writes at most `size` bytes.
    let (info, written, size) = unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written =
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size);
        (info, written, size)
    };
    (written == size && info.pbi_status != libc::SZOMB).then(|| Process {
        pid,
        parent: info.pbi_ppid as i32,
        group: info.pbi_pgid as i32,
        started: info.pbi_start_tvsec as i64 * 1_000_000 + info.pbi_start_tvusec as i64,
    })
}

#[cfg(target_os = "macos")]
fn all_pids() -> Vec<i32> {
    // SAFETY: the kernel writes at most the given number of bytes into the buffer.
    unsafe {
        let count = libc::proc_listallpids(std::ptr::null_mut(), 0).max(0) as usize;
        // Room for processes that start between the two calls.
        let mut pids = vec![0i32; count + 256];
        let bytes = (pids.len() * size_of::<i32>()) as libc::c_int;
        let count = libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes).max(0) as usize;
        pids.truncate(count);
        pids
    }
}

#[cfg(not(target_os = "macos"))]
fn process(pid: i32) -> Option<Process> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The program name in brackets may itself contain spaces and brackets.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    if matches!(*fields.first()?, "Z" | "X") {
        return None;
    }
    Some(Process {
        pid,
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.parse().ok()?,
    })
}

#[cfg(not(target_os = "macos"))]
fn all_pids() -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect()
}

/// The members of a group, and the descendants that left it.
struct Members {
    id: ProcessId,
    /// Codex and Claude run commands in groups of their own. Once their parent
    /// is gone nothing ties those to us, so they are remembered while it lives.
    strays: BTreeSet<(i32, i64)>,
}

impl Members {
    fn new(id: ProcessId) -> Self {
        Self {
            id,
            strays: BTreeSet::new(),
        }
    }

    /// Finds new strays and returns the living members and strays.
    fn look(&mut self) -> Vec<Process> {
        let mut rest: BTreeMap<i32, Process> = all_pids()
            .into_iter()
            .filter_map(process)
            .map(|p| (p.pid, p))
            .collect();
        let mut ours: Vec<Process> = Vec::new();
        let known = |p: &Process, ours: &[Process], strays: &BTreeSet<(i32, i64)>| {
            p.group == self.id.group
                || strays.contains(&(p.pid, p.started))
                || ours.iter().any(|o| o.pid == p.parent)
        };
        loop {
            let found: Vec<i32> = rest
                .values()
                .filter(|p| known(p, &ours, &self.strays))
                .map(|p| p.pid)
                .collect();
            if found.is_empty() {
                break;
            }
            ours.extend(found.iter().filter_map(|pid| rest.remove(pid)));
        }
        self.strays = ours
            .iter()
            .filter(|p| p.group != self.id.group)
            .map(|p| (p.pid, p.started))
            .collect();
        ours
    }

    fn signal(&mut self, signal: libc::c_int) {
        let strays: Vec<i32> = self
            .look()
            .iter()
            .filter(|p| p.group != self.id.group)
            .map(|p| p.pid)
            .collect();
        // SAFETY: plain signals. The group still has a member, or its leader is
        // not collected yet, so its number was not given to anyone else.
        unsafe {
            libc::kill(-self.id.group, signal);
            for pid in strays {
                libc::kill(pid, signal);
            }
        }
    }

    /// Waits until `done` accepts what is left, or the time is over.
    fn wait_until(&mut self, at_most: Duration, mut done: impl FnMut(&[Process]) -> bool) {
        let until = Instant::now() + at_most;
        while !done(&self.look()) && Instant::now() < until {
            thread::sleep(TICK);
        }
    }
}

/// A process group that ends with this value, and with this process.
pub struct Group {
    watcher: Child,
    /// Only held: the kernel closes it when this process dies.
    alive: Option<PipeWriter>,
    members: Members,
    grace: Duration,
}

impl Group {
    /// `grace` is the time between the polite and the hard signal; zero skips
    /// the polite one.
    pub fn new(grace: Duration) -> io::Result<Self> {
        let _one = one_spawn_at_a_time();
        let (read, alive) = io::pipe()?;
        let mut watcher = Command::new("/bin/sh")
            .args(["-c", WATCHER, "swarmyard-watcher"])
            .arg(grace.as_secs_f64().ceil().to_string())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(read)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let group = watcher.id() as i32;
        let Some(leader) = process(group) else {
            let _ = watcher.kill();
            let _ = watcher.wait();
            return Err(io::Error::other("cannot read the watcher's start time"));
        };
        Ok(Self {
            watcher,
            alive: Some(alive),
            members: Members::new(ProcessId {
                group,
                started: leader.started,
            }),
            grace,
        })
    }

    pub fn id(&self) -> ProcessId {
        self.members.id
    }

    /// Starts `cmd` inside the group.
    pub fn spawn(&self, cmd: &mut Command) -> io::Result<Child> {
        let _one = one_spawn_at_a_time();
        let group = self.members.id.group;
        cmd.env(GROUP_ENV, group.to_string())
            .process_group(group)
            .spawn()
    }

    /// Call this now and then while the child runs, so that a process which
    /// leaves the group is still found when the child is gone.
    pub fn follow(&mut self) {
        self.members.look();
    }

    /// Ends the group: first politely while `child` still runs, then for good.
    pub fn end(&mut self, child: Option<&mut Child>) -> Option<io::Result<ExitStatus>> {
        self.alive.as_ref()?;
        let status = match child {
            None => {
                self.members.signal(libc::SIGKILL);
                None
            }
            Some(child) => {
                if !self.grace.is_zero() && matches!(child.try_wait(), Ok(None)) {
                    self.members.signal(libc::SIGTERM);
                    self.members
                        .wait_until(self.grace, |_| !matches!(child.try_wait(), Ok(None)));
                }
                self.members.signal(libc::SIGKILL);
                Some(child.wait())
            }
        };
        let _ = self.watcher.wait();
        self.alive = None;
        self.members.wait_until(SETTLE, <[Process]>::is_empty);
        status
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.end(None);
    }
}

/// Ends a group whose Swarmyard process is gone. Does nothing when its leader is
/// gone too, or is a newer process with the same number: what runs under that
/// number may then belong to someone else.
pub fn end_leftover(id: &ProcessId) {
    let ours = |p: Process| p.group == id.group && p.started == id.started;
    if id.group <= 1 || !process(id.group).is_some_and(ours) {
        return;
    }
    let mut members = Members::new(*id);
    members.signal(libc::SIGTERM);
    members.wait_until(GRACE, |left| left.iter().all(|p| p.pid == id.group));
    members.signal(libc::SIGKILL);
    members.wait_until(SETTLE, <[Process]>::is_empty);
}

/// Whether this process was started by a [`Group`] whose owner watches it: the
/// group's number is in its environment, and the leader has the same parent. A
/// shell pipeline also makes such siblings, but without the variable.
pub(crate) fn is_supervised() -> bool {
    let Some(me) = process(std::process::id() as i32) else {
        return false;
    };
    let named = std::env::var(GROUP_ENV).is_ok_and(|group| group == me.group.to_string());
    named && process(me.group).is_some_and(|leader| leader.parent == me.parent)
}

#[derive(Debug)]
pub(crate) enum Wake {
    Signalled,
}

/// Forwards the first SIGTERM or SIGINT to `tx`, so that a supervisor can end
/// its group and record why.
pub(crate) fn forward_stop_signals(tx: mpsc::Sender<Wake>) {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let signals = {
        let _ctx = rt.enter();
        (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        )
    };
    let (Ok(mut term), Ok(mut int)) = signals else {
        return;
    };
    thread::spawn(move || {
        rt.block_on(async {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        });
        let _ = tx.send(Wake::Signalled);
    });
}

/// Output of a child, read on threads of its own so that a full pipe never
/// blocks the child and a silent one never blocks us.
pub(crate) enum Chunk {
    Out(Vec<u8>),
    Err(Vec<u8>),
}

pub(crate) fn read_output(child: &mut Child) -> mpsc::Receiver<Chunk> {
    fn pump(
        mut from: impl Read + Send + 'static,
        tx: mpsc::Sender<Chunk>,
        wrap: fn(Vec<u8>) -> Chunk,
    ) {
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                if tx.send(wrap(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
    }
    let (tx, rx) = mpsc::channel();
    if let Some(out) = child.stdout.take() {
        pump(out, tx.clone(), Chunk::Out);
    }
    if let Some(err) = child.stderr.take() {
        pump(err, tx, Chunk::Err);
    }
    rx
}

/// The rest of a child's output after its group ended. The wait is limited: a
/// process that slipped away may still hold the pipe.
pub(crate) fn drain(rx: &mpsc::Receiver<Chunk>, mut each: impl FnMut(Chunk)) {
    let until = Instant::now() + SETTLE;
    while let Ok(chunk) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        each(chunk);
    }
}

#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub pid: Option<i32>,
    pub status: Option<ExitStatus>,
    pub timed_out: bool,
    pub signalled: bool,
    /// Set when the child could not be started or waited for.
    pub error: Option<String>,
}

/// Runs `cmd` in a group of its own until it ends, `timeout` is over or
/// `stop_source` reports a signal. Nothing of the group is left afterwards.
pub(crate) fn supervise(
    cmd: &mut Command,
    timeout: Duration,
    grace: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop_source: impl FnOnce(mpsc::Sender<Wake>),
) -> Outcome {
    let failed = |e: io::Error| Outcome {
        error: Some(format!("start worker: {e}")),
        ..Outcome::default()
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut group = match Group::new(grace) {
        Ok(group) => group,
        Err(e) => return failed(e),
    };
    let mut child = match group.spawn(cmd) {
        Ok(child) => child,
        Err(e) => return failed(e),
    };
    let mut outcome = Outcome {
        pid: Some(child.id() as i32),
        ..Outcome::default()
    };

    let output = read_output(&mut child);
    let mut write = |chunk| {
        let _ = match chunk {
            Chunk::Out(bytes) => stdout.write_all(&bytes),
            Chunk::Err(bytes) => stderr.write_all(&bytes),
        };
    };
    let (stop_tx, stop) = mpsc::channel();
    stop_source(stop_tx);

    let until = Instant::now() + timeout;
    while matches!(child.try_wait(), Ok(None)) {
        if matches!(stop.try_recv(), Ok(Wake::Signalled)) {
            outcome.signalled = true;
            break;
        }
        if Instant::now() >= until {
            outcome.timed_out = true;
            break;
        }
        match output.recv_timeout(TICK) {
            Ok(chunk) => write(chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // It closed its output but still runs.
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(TICK),
        }
    }

    match group.end(Some(&mut child)) {
        Some(Ok(status)) => outcome.status = Some(status),
        Some(Err(e)) => outcome.error = Some(format!("wait for worker: {e}")),
        None => {}
    }
    drain(&output, write);
    outcome
}

/// Starts a Swarmyard command that outlives this process, in a session of its
/// own. `input` is all it gets on stdin, so it can carry what must not appear
/// among the arguments. Returns its process ID.
pub fn start_detached(
    binary: &Path,
    args: &[&str],
    input: &[u8],
    env: &[(&str, &OsStr)],
    log: &Path,
) -> Result<u32, String> {
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log)
        .map_err(|e| format!("open {}: {e}", log.display()))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("open {}: {e}", log.display()))?;

    let _one = one_spawn_at_a_time();
    // Written before the start: this process may exit right after it. Longer
    // input than a pipe holds would block here forever.
    if input.len() > 4096 {
        return Err("too much input for a detached start".into());
    }
    let (read, mut write) = io::pipe().map_err(|e| format!("create input pipe: {e}"))?;
    write
        .write_all(input)
        .map_err(|e| format!("write input: {e}"))?;
    drop(write);

    let mut cmd = Command::new(binary);
    cmd.args(args)
        .envs(env.iter().copied())
        .stdin(read)
        .stdout(log_file)
        .stderr(log_err);
    // SAFETY: `setsid` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    // Collect it if this process is still there when it ends.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    pub(crate) fn lives(pid: i32) -> bool {
        process(pid).is_some()
    }

    pub(crate) fn read_pid(path: &Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = fs::read_to_string(path)
                && let Some(line) = text.strip_suffix('\n')
            {
                return line.parse().expect("a process ID");
            }
            assert!(Instant::now() < until, "{} never came", path.display());
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub(crate) fn assert_gone(pid: i32, at_most: Duration) {
        let until = Instant::now() + at_most;
        while lives(pid) {
            assert!(Instant::now() < until, "process {pid} is still there");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A program that ignores the polite signal, with one child in its group
    /// and one that moved to a session of its own.
    fn stubborn(dir: &Path) -> (Command, [PathBuf; 3]) {
        let files = ["self", "child", "stray"].map(|n| dir.join(n));
        let script = format!(
            "trap '' TERM\n\
             /bin/sleep 60 & echo $! > '{child}'\n\
             /usr/bin/perl -e 'use POSIX; fork and exit; setsid; open F, \">\", shift; print F \"$$\\n\"; close F; sleep 60' '{stray}' &\n\
             echo $$ > '{me}'\n\
             while :; do /bin/sleep 1; done",
            me = files[0].display(),
            child = files[1].display(),
            stray = files[2].display(),
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        (cmd, files)
    }

    /// Like `stubborn`, but the stray stays a child of the program.
    fn with_stray(dir: &Path) -> (Command, [PathBuf; 2]) {
        let files = ["self", "stray"].map(|n| dir.join(n));
        let script = format!(
            "/usr/bin/perl -e 'use POSIX; setsid; $SIG{{TERM}} = \"IGNORE\"; open F, \">\", shift; print F \"$$\\n\"; close F; sleep 60' '{stray}' &\n\
             echo $$ > '{me}'\nwait",
            me = files[0].display(),
            stray = files[1].display(),
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        (cmd, files)
    }

    #[test]
    fn a_child_that_moved_to_its_own_session_ends_too() {
        let tmp = tempfile::tempdir().unwrap();
        let mut group = Group::new(Duration::from_secs(1)).unwrap();
        let (mut cmd, files) = with_stray(tmp.path());
        let mut child = group.spawn(&mut cmd).unwrap();
        let [me, stray] = files.map(|f| read_pid(&f));
        assert_ne!(process(stray).unwrap().group, group.id().group);
        group.end(Some(&mut child));
        assert!(!lives(me) && !lives(stray), "{me} or {stray} survived");
    }

    #[test]
    fn a_stray_is_found_after_its_parent_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut group = Group::new(Duration::from_secs(1)).unwrap();
        let (mut cmd, files) = with_stray(tmp.path());
        let mut child = group.spawn(&mut cmd).unwrap();
        let [_, stray] = files.map(|f| read_pid(&f));
        group.follow();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(lives(stray));
        group.end(Some(&mut child));
        assert!(!lives(stray));
    }

    #[test]
    fn the_polite_signal_comes_first_and_the_hard_one_after_the_grace() {
        use std::os::unix::process::ExitStatusExt;
        let tmp = tempfile::tempdir().unwrap();
        let polite = tmp.path().join("polite");
        let ready = tmp.path().join("ready");
        let mut group = Group::new(Duration::from_secs(5)).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            &format!(
                "trap 'echo bye > \"{}\"; exit 3' TERM\necho $$ > '{}'\nwhile :; do /bin/sleep 0.1; done",
                polite.display(),
                ready.display()
            ),
        ]);
        let mut child = group.spawn(&mut cmd).unwrap();
        read_pid(&ready);
        let started = Instant::now();
        let status = group.end(Some(&mut child)).unwrap().unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(fs::read_to_string(&polite).unwrap(), "bye\n");
        assert!(started.elapsed() < Duration::from_secs(4));

        let (mut cmd, files) = stubborn(tmp.path());
        let mut group = Group::new(Duration::from_secs(1)).unwrap();
        let mut child = group.spawn(&mut cmd).unwrap();
        let pids = [&files[0], &files[1]].map(|f| read_pid(f));
        let started = Instant::now();
        let status = group.end(Some(&mut child)).unwrap().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(pids.iter().all(|&p| !lives(p)));
        // This one cut every tie to us at once: the leak we know about.
        let stray = read_pid(&files[2]);
        // SAFETY: a plain signal to a process this test started.
        unsafe { libc::kill(stray, libc::SIGKILL) };
    }

    const ENGINE_DIR: &str = "SWARMYARD_TEST_ENGINE_DIR";

    /// Not a test of its own: the next one runs it as a separate process.
    #[test]
    #[ignore = "started by the_group_ends_when_its_swarmyard_process_is_killed"]
    fn engine_to_be_killed() {
        let dir = PathBuf::from(std::env::var_os(ENGINE_DIR).expect("started by its test"));
        let group = Group::new(Duration::from_secs(1)).unwrap();
        let (mut cmd, _) = stubborn(&dir);
        let mut child = group.spawn(&mut cmd).unwrap();
        fs::write(dir.join("group"), format!("{}\n", group.id().group)).unwrap();
        let _ = child.wait();
    }

    #[test]
    fn the_group_ends_when_its_swarmyard_process_is_killed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut engine = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--ignored",
                "supervise::tests::engine_to_be_killed",
            ])
            .env(ENGINE_DIR, tmp.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let [me, child, watcher, stray] =
            ["self", "child", "group", "stray"].map(|n| read_pid(&tmp.path().join(n)));
        assert!(lives(me) && lives(child) && lives(watcher));
        engine.kill().unwrap();
        engine.wait().unwrap();
        for pid in [me, child, watcher] {
            assert_gone(pid, Duration::from_secs(5));
        }
        // SAFETY: a plain signal to a process this test started.
        unsafe { libc::kill(stray, libc::SIGKILL) };
    }

    #[test]
    fn a_leftover_is_ended_only_when_its_start_time_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let mut group = Group::new(Duration::ZERO).unwrap();
        let (mut cmd, files) = with_stray(tmp.path());
        let mut child = group.spawn(&mut cmd).unwrap();
        let [me, stray] = files.map(|f| read_pid(&f));

        let id = group.id();
        for other in [
            ProcessId {
                started: id.started + 1,
                ..id
            },
            // Members whose leader is someone else's, or nobody's.
            ProcessId { group: me, ..id },
            ProcessId { group: 0, ..id },
            ProcessId { group: 1, ..id },
        ] {
            end_leftover(&other);
            assert!(lives(me) && lives(stray), "{other:?} ended our group");
        }

        end_leftover(&id);
        assert!(!lives(me) && !lives(stray));
        group.end(Some(&mut child));
    }

    #[test]
    fn a_detached_command_reads_its_input_and_leads_its_own_session() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let log = tmp.path().join("log");
        let script = "read -r id; echo \"$id $SOME\" > \"$OUT.tmp\"; mv \"$OUT.tmp\" \"$OUT\"; echo logged >&2; sleep 1";
        let pid = start_detached(
            Path::new("/bin/sh"),
            &["-c", script],
            b"job-7\n",
            &[("SOME", OsStr::new("value")), ("OUT", out.as_os_str())],
            &log,
        )
        .unwrap() as i32;
        let until = Instant::now() + Duration::from_secs(5);
        while !out.exists() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(&out).unwrap(), "job-7 value\n");
        assert_eq!(process(pid).expect("still runs").group, pid);
        assert_gone(pid, Duration::from_secs(5));
        assert_eq!(fs::read_to_string(&log).unwrap(), "logged\n");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// Not a test of its own: the next one runs it inside and outside a group.
    #[test]
    #[ignore = "started by a_process_knows_whether_it_is_supervised"]
    fn must_be_supervised() {
        assert!(is_supervised());
    }

    #[test]
    fn a_process_knows_whether_it_is_supervised() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "--ignored",
            "supervise::tests::must_be_supervised",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        // Alone, as the leader of its own group, as from an interactive shell.
        assert!(!cmd.process_group(0).status().unwrap().success());
        // Second in a shell pipeline: the leader is a sibling there, too.
        let mut first = Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let status = cmd.process_group(first.id() as i32).status().unwrap();
        first.kill().unwrap();
        first.wait().unwrap();
        assert!(!status.success());

        let group = Group::new(Duration::ZERO).unwrap();
        assert!(group.spawn(&mut cmd).unwrap().wait().unwrap().success());
    }
}
