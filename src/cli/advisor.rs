//! `paceyard advise-run` and `paceyard advise-worker` detached advisor supervisor & worker.

use crate::advisor::{JOB_TIMEOUT, Jobs};
use crate::cli::{CliEnv, abs_path, executable_path, parse_common_flags};
use crate::runner::{Runner, block_on_async};
use crate::store::Store;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

/// Starts a detached `paceyard advise-run` supervisor session with the job ID
/// preloaded into its stdin pipe.
pub(crate) fn start_advisor_process(
    db_path: &Path,
    _config_path: &Path,
    job_id: &str,
) -> Result<(), String> {
    let binary = executable_path().map_err(|e| e.to_string())?;
    let abs_db = abs_path(db_path).map_err(|e| e.to_string())?;
    let log_dir = abs_db.parent().unwrap_or_else(|| Path::new("."));
    let log_path = log_dir.join("advisor.log");

    let mut log_opts = OpenOptions::new();
    log_opts.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_opts.mode(0o600);
    }
    let log_file = log_opts
        .open(&log_path)
        .map_err(|e| format!("open advisor log: {e}"))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("clone advisor log: {e}"))?;

    // Preload this short receipt before detaching. The MCP server may exit
    // immediately after spawn, before a background stdin copier would run.
    let (read_pipe, mut write_pipe) =
        create_pipe().map_err(|e| format!("create advisor input pipe: {e}"))?;
    let write_res = write_pipe.write_all(job_id.as_bytes());
    drop(write_pipe);
    if let Err(e) = write_res {
        return Err(format!("send advisor receipt: {e}"));
    }

    let mut cmd = Command::new(&binary);
    cmd.arg("advise-run")
        .stdin(Stdio::from(read_pipe))
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .env(crate::DB_ENV, &abs_db);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` is async-signal-safe and detaches the supervisor into a new session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // Reap if the MCP server still lives when the supervisor exits.
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn run_advise_run(env: &mut CliEnv, args: &[String]) -> i32 {
    advisor_process(env, args, true)
}

pub fn run_advise_worker(env: &mut CliEnv, args: &[String]) -> i32 {
    advisor_process(env, args, false)
}

fn advisor_process(env: &mut CliEnv, args: &[String], supervise: bool) -> i32 {
    let parsed_ok = matches!(parse_common_flags(env, args, false), Ok(pos) if pos.is_empty());
    if !parsed_ok {
        let _ = writeln!(env.stderr, "advisor job ID must be supplied on stdin");
        return 2;
    }

    let mut data = Vec::new();
    let read_res = (&mut *env.stdin).take(256).read_to_end(&mut data);
    let id = String::from_utf8_lossy(&data).trim().to_string();
    if read_res.is_err() || id.is_empty() || data.len() == 256 {
        let _ = writeln!(env.stderr, "invalid advisor job ID on stdin");
        return 2;
    }

    let mut runner = match env.runner() {
        Ok(r) => r,
        Err(err) => {
            let _ = writeln!(env.stderr, "configure advisor: {err}");
            return 1;
        }
    };

    let st = match Store::open_existing(&runner.db_path) {
        Ok(s) => s,
        Err(err) => {
            env.restore_outputs(runner.stdout, runner.stderr);
            let _ = writeln!(env.stderr, "open advisor database: {err}");
            return 1;
        }
    };

    let jobs = Jobs::new(st, Arc::clone(&env.now));

    if supervise {
        let mut cmd = Command::new(&runner.binary);
        cmd.arg("advise-worker").env(crate::DB_ENV, &runner.db_path);

        let (read_pipe, mut write_pipe) = match create_pipe() {
            Ok(p) => p,
            Err(e) => {
                env.restore_outputs(runner.stdout, runner.stderr);
                let _ = writeln!(env.stderr, "create worker stdin pipe: {e}");
                return 1;
            }
        };
        if let Err(e) = write_pipe.write_all(id.as_bytes()) {
            env.restore_outputs(runner.stdout, runner.stderr);
            let _ = writeln!(env.stderr, "write worker job ID: {e}");
            return 1;
        }
        drop(write_pipe);
        cmd.stdin(Stdio::from(read_pipe));

        let outcome = supervise_advisor(
            &mut cmd,
            JOB_TIMEOUT,
            &mut *runner.stdout,
            &mut *runner.stderr,
        );
        env.restore_outputs(runner.stdout, runner.stderr);

        if let Err(sup_err) = outcome.result {
            let cause = sup_err.to_string();
            let pid = outcome.pid.unwrap_or(0);
            if let Err(reconcile_err) = jobs.worker_exited(&id, pid, &cause) {
                let _ = writeln!(env.stderr, "{cause}; {reconcile_err}");
            } else {
                let _ = writeln!(env.stderr, "{cause}");
            }
            return 1;
        }
        0
    } else {
        let _guard = match watch_supervisor() {
            Ok(g) => g,
            Err(err) => {
                env.restore_outputs(runner.stdout, runner.stderr);
                let _ = writeln!(env.stderr, "{err}");
                return 1;
            }
        };
        runner.supervised = true;
        let holder: Arc<Mutex<Option<Runner>>> = Arc::new(Mutex::new(Some(runner)));
        let holder_for_exec = Arc::clone(&holder);
        let id_clone = id.clone();

        let run_res = block_on_async(async move {
            jobs.run(&id_clone, move |assignment, prompt| {
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        let mut guard = holder_for_exec
                            .lock()
                            .map_err(|_| "advisor runner lock poisoned".to_string())?;
                        let r = guard
                            .as_mut()
                            .ok_or_else(|| "missing advisor runner".to_string())?;
                        r.advise(&assignment, &prompt).map_err(|e| e.to_string())
                    })
                    .await
                    .map_err(|e| format!("advisor worker join error: {e}"))?
                })
            })
            .await
        });

        if let Ok(mut guard) = holder.lock()
            && let Some(r) = guard.take()
        {
            env.restore_outputs(r.stdout, r.stderr);
        }

        match run_res {
            Ok(Ok(())) => 0,
            Ok(Err(err)) => {
                let _ = writeln!(env.stderr, "{err}");
                1
            }
            Err(err) => {
                let _ = writeln!(env.stderr, "{err}");
                1
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct SuperviseOutcome {
    pub pid: Option<i32>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub status: Option<ExitStatus>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub timed_out: bool,
    pub result: Result<(), String>,
}

enum PipeMsg {
    Out(Vec<u8>),
    Err(Vec<u8>),
}

/// Owns the worker and all provider descendants independently of the worker.
/// Always cleans the entire process group, including when a worker dies between
/// spawn and wait, and enforces `timeout` regardless of child responsiveness.
/// What ends the supervisor's wait before the deadline.
#[cfg(unix)]
pub(crate) enum Wake {
    Exited,
    Signalled,
}

/// Forwards the first SIGTERM or SIGINT to `tx`, so the supervisor can stop the
/// worker group and record the job as failed, as Go's signal.NotifyContext did.
#[cfg(unix)]
fn forward_stop_signals(tx: mpsc::Sender<Wake>) {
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

#[cfg(unix)]
pub(crate) fn supervise_advisor(
    cmd: &mut Command,
    timeout: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> SuperviseOutcome {
    supervise_advisor_with(cmd, timeout, stdout, stderr, forward_stop_signals)
}

#[cfg(unix)]
pub(crate) fn supervise_advisor_with(
    cmd: &mut Command,
    timeout: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop_source: impl FnOnce(mpsc::Sender<Wake>),
) -> SuperviseOutcome {
    use std::os::unix::process::CommandExt;

    let (guard_r, alive_w) = match create_pipe_cloexec() {
        Ok(p) => p,
        Err(e) => {
            return SuperviseOutcome {
                pid: None,
                status: None,
                timed_out: false,
                result: Err(format!("create advisor supervision pipe: {e}")),
            };
        }
    };
    let (mut exited_r, lifetime_w) = match create_pipe_cloexec() {
        Ok(p) => p,
        Err(e) => {
            return SuperviseOutcome {
                pid: None,
                status: None,
                timed_out: false,
                result: Err(format!("create advisor exit pipe: {e}")),
            };
        }
    };

    let guard_raw = guard_r.as_raw_fd();
    let lifetime_raw = lifetime_w.as_raw_fd();

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    // SAFETY: only async-signal-safe syscalls (`setpgid`, `fcntl`, `dup2`) are called.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut g_fd = guard_raw;
            let mut l_fd = lifetime_raw;
            // Avoid clobbering either target fd (3 or 4) while duping.
            if g_fd == 4 {
                g_fd = libc::fcntl(g_fd, libc::F_DUPFD_CLOEXEC, 5);
                if g_fd < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if l_fd == 3 {
                l_fd = libc::fcntl(l_fd, libc::F_DUPFD_CLOEXEC, 5);
                if l_fd < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if g_fd != 3 && libc::dup2(g_fd, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            if l_fd != 4 && libc::dup2(l_fd, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(4, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return SuperviseOutcome {
                pid: None,
                status: None,
                timed_out: false,
                result: Err(format!("start advisor worker: {e}")),
            };
        }
    };

    // Close child ends in the parent so `exited_r` hits EOF only when the worker dies.
    drop(guard_r);
    drop(lifetime_w);

    let pid = child.id() as i32;

    let (pipe_tx, pipe_rx) = mpsc::channel();
    let out_thread = child.stdout.take().map(|mut r| {
        let tx = pipe_tx.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(PipeMsg::Out(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        })
    });
    let err_thread = child.stderr.take().map(|mut r| {
        let tx = pipe_tx.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(PipeMsg::Err(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                }
            }
        })
    });
    drop(pipe_tx);

    // Wait for the worker's exit pipe before reaping it. The unreaped group
    // leader reserves its PID until we have sent the final group signal.
    let (done_tx, done_rx) = mpsc::channel();
    stop_source(done_tx.clone());
    let exit_watcher = thread::spawn(move || {
        let mut b = [0u8; 1];
        let _ = exited_r.read(&mut b);
        let _ = done_tx.send(Wake::Exited);
    });

    let wake = done_rx.recv_timeout(timeout);
    let timed_out = matches!(wake, Err(mpsc::RecvTimeoutError::Timeout));
    let signalled = matches!(wake, Ok(Wake::Signalled));

    let kill_err = unsafe {
        if libc::kill(-pid, libc::SIGKILL) != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                None
            } else {
                Some(format!("kill worker group: {err}"))
            }
        } else {
            None
        }
    };

    let wait_res = child.wait();
    drop(alive_w);
    let _ = exit_watcher.join();

    for msg in pipe_rx {
        match msg {
            PipeMsg::Out(bytes) => {
                let _ = stdout.write_all(&bytes);
            }
            PipeMsg::Err(bytes) => {
                let _ = stderr.write_all(&bytes);
            }
        }
    }
    if let Some(t) = out_thread {
        let _ = t.join();
    }
    if let Some(t) = err_thread {
        let _ = t.join();
    }

    let mut errs = Vec::new();
    if timed_out {
        errs.push("context deadline exceeded".to_string());
    }
    if signalled {
        errs.push("advisor supervisor stopped by signal".to_string());
    }
    if let Some(ke) = kill_err {
        errs.push(ke);
    }
    let status = match wait_res {
        Ok(st) => {
            if !st.success() {
                errs.push(format!("worker exited with status {st}"));
            }
            Some(st)
        }
        Err(e) => {
            errs.push(format!("wait advisor worker: {e}"));
            None
        }
    };

    let result = if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    };

    SuperviseOutcome {
        pid: Some(pid),
        status,
        timed_out,
        result,
    }
}

#[cfg(not(unix))]
pub(crate) fn supervise_advisor(
    cmd: &mut Command,
    _timeout: Duration,
    _stdout: &mut dyn Write,
    _stderr: &mut dyn Write,
) -> SuperviseOutcome {
    match cmd.status() {
        Ok(st) if st.success() => SuperviseOutcome {
            pid: None,
            status: Some(st),
            timed_out: false,
            result: Ok(()),
        },
        Ok(st) => SuperviseOutcome {
            pid: None,
            status: Some(st),
            timed_out: false,
            result: Err(format!("worker exited with status {st}")),
        },
        Err(e) => SuperviseOutcome {
            pid: None,
            status: None,
            timed_out: false,
            result: Err(format!("start advisor worker: {e}")),
        },
    }
}

pub(crate) struct SupervisorGuard {
    #[cfg(unix)]
    stop_w: Option<File>,
    #[cfg(unix)]
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for SupervisorGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            drop(self.stop_w.take());
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

/// The supervisor owns the sole write end of descriptor 3. If it dies first,
/// the worker stops its group as well.
#[cfg(unix)]
pub(crate) fn watch_supervisor() -> Result<SupervisorGuard, String> {
    let pgrp = unsafe { libc::getpgrp() };
    let pid = unsafe { libc::getpid() };
    if pgrp != pid {
        return Err("advisor worker needs its supervised process group".into());
    }

    // FD 4 stays open for this worker's lifetime, but never reaches a child CLI.
    unsafe {
        libc::fcntl(4, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC);
    }

    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(3, &mut stat) } != 0 || (stat.st_mode & libc::S_IFMT) != libc::S_IFIFO {
        return Err("missing advisor supervisor pipe".into());
    }

    let (stop_r, stop_w) =
        create_pipe_cloexec().map_err(|e| format!("supervisor watch pipe: {e}"))?;
    let stop_r_fd = stop_r.into_raw_fd();

    let handle = thread::spawn(move || {
        let mut fds = [
            libc::pollfd {
                fd: 3,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop_r_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if fds[1].revents != 0 {
                // Normal shutdown triggered by SupervisorGuard drop.
                break;
            }
            if fds[0].revents != 0 {
                let mut buf = [0u8; 1];
                let n = unsafe { libc::read(3, buf.as_mut_ptr().cast(), 1) };
                if n <= 0 {
                    // Supervisor exited: terminate this worker's entire process group.
                    unsafe {
                        libc::kill(-libc::getpid(), libc::SIGKILL);
                    }
                    break;
                }
            }
        }
        unsafe {
            libc::close(stop_r_fd);
            libc::close(3);
        }
    });

    Ok(SupervisorGuard {
        stop_w: Some(stop_w),
        handle: Some(handle),
    })
}

#[cfg(not(unix))]
pub(crate) fn watch_supervisor() -> Result<SupervisorGuard, String> {
    Ok(SupervisorGuard {})
}

#[cfg(unix)]
fn create_pipe() -> io::Result<(File, File)> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe` succeeded and returned two newly opened file descriptors.
    let r = unsafe { File::from(OwnedFd::from_raw_fd(fds[0])) };
    let w = unsafe { File::from(OwnedFd::from_raw_fd(fds[1])) };
    Ok((r, w))
}

#[cfg(unix)]
fn create_pipe_cloexec() -> io::Result<(File, File)> {
    let (r, w) = create_pipe()?;
    unsafe {
        libc::fcntl(r.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(w.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok((r, w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;
    use std::io;
    use std::time::Instant;

    #[test]
    fn test_advisor_process_validates_args_and_stdin() {
        let (mut env, _out, err) = test_cli_env("job-1");
        assert_eq!(run_advise_run(&mut env, &["positional".into()]), 2);
        assert!(err.to_string_lossy().contains("supplied on stdin"));

        let (mut env, _out, err) = test_cli_env("   ");
        assert_eq!(run_advise_worker(&mut env, &[]), 2);
        assert!(err.to_string_lossy().contains("invalid advisor job ID"));

        let (mut env, _out, err) = test_cli_env(vec![b'a'; 256]);
        assert_eq!(run_advise_run(&mut env, &[]), 2);
        assert!(err.to_string_lossy().contains("invalid advisor job ID"));
    }

    #[cfg(unix)]
    #[test]
    fn test_supervisor_enforces_deadline_independently() {
        use std::os::unix::process::ExitStatusExt;

        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("15");
        let outcome = supervise_advisor_with(
            &mut cmd,
            Duration::from_millis(200),
            &mut io::sink(),
            &mut io::sink(),
            |_| {},
        );
        assert!(outcome.timed_out, "expected timeout: {outcome:?}");
        assert!(outcome.result.is_err());
        let status = outcome.status.expect("reaped child status");
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "worker was not killed by its supervisor: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_supervisor_stops_worker_group_on_signal() {
        use std::os::unix::process::ExitStatusExt;

        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("15");
        let started = std::time::Instant::now();
        let outcome = supervise_advisor_with(
            &mut cmd,
            Duration::from_secs(30),
            &mut io::sink(),
            &mut io::sink(),
            |tx| {
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(200));
                    let _ = tx.send(Wake::Signalled);
                });
            },
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(!outcome.timed_out);
        let err = outcome.result.expect_err("a signal must fail the job");
        assert!(err.contains("stopped by signal"), "{err}");
        assert_eq!(outcome.status.and_then(|s| s.signal()), Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn test_supervisor_stops_provider_after_worker_crash() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let ready = tmp.path().join("ready");
        let child_pid_file = tmp.path().join("provider.pid");
        let script = tmp.path().join("crash-worker.sh");

        // Simulated worker spawns a long-lived provider in its own process group
        // without passing supervision FDs 3/4 (matching `watch_supervisor`'s FD_CLOEXEC),
        // records the provider PID, then crashes immediately with SIGKILL.
        // The supervisor must detect FD 4 EOF and SIGKILL the entire worker group.
        let body = format!(
            "#!/bin/sh\n\
            /bin/sleep 15 3>&- 4>&- &\n\
            pid=$!\n\
            printf '%s\\n' \"$pid\" > '{}'\n\
            : > '{}'\n\
            kill -9 $$\n",
            child_pid_file.display(),
            ready.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut cmd = Command::new(&script);
        let outcome = supervise_advisor_with(
            &mut cmd,
            Duration::from_secs(5),
            &mut io::sink(),
            &mut io::sink(),
            |_| {},
        );
        assert!(!outcome.timed_out);
        assert!(outcome.result.is_err(), "crashed worker should fail");

        let pid_str = std::fs::read_to_string(&child_pid_file).expect("provider pid recorded");
        let provider_pid: i32 = pid_str.trim().parse().expect("valid pid");

        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let alive = unsafe { libc::kill(provider_pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                Instant::now() < until,
                "provider pid {provider_pid} survived worker crash"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
