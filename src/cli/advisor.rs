//! `swarmyard advise-run` and `swarmyard advise-worker` detached advisor supervisor & worker.

use crate::advisor::{JOB_TIMEOUT, Jobs};
use crate::cli::{CliEnv, abs_path, executable_path, parse_common_flags};
use crate::runner::{OnStart, Runner, block_on_async};
use crate::stats::Outcome;
use crate::store::Store;
use crate::supervise::{self, Wake};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Starts a detached `swarmyard advise-run` supervisor session with the job ID
/// preloaded into its stdin pipe.
pub(crate) fn start_advisor_process(
    db_path: &Path,
    _config_path: &Path,
    job_id: &str,
) -> Result<(), String> {
    let binary = executable_path().map_err(|e| e.to_string())?;
    let abs_db = abs_path(db_path).map_err(|e| e.to_string())?;
    let log_dir = abs_db.parent().unwrap_or_else(|| Path::new("."));
    supervise::start_detached(
        &binary,
        &["advise-run"],
        job_id.as_bytes(),
        &[(crate::DB_ENV, abs_db.as_os_str())],
        &log_dir.join("advisor.log"),
    )
    .map(|_pid| ())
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

        let (read_pipe, mut write_pipe) = match std::io::pipe() {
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
            if let Err(reconcile_err) = jobs.worker_exited(&id, pid, outcome.attempt, &cause) {
                let _ = writeln!(env.stderr, "{cause}; {reconcile_err}");
            } else {
                let _ = writeln!(env.stderr, "{cause}");
            }
            return 1;
        }
        0
    } else {
        // Only `advise-run` enforces the deadline and cleans up after a crash.
        if !supervise::is_supervised() {
            env.restore_outputs(runner.stdout, runner.stderr);
            let _ = writeln!(env.stderr, "advisor worker needs its supervisor");
            return 1;
        }
        runner.supervised = true;
        runner.on_start = {
            let (jobs, id) = (jobs.clone(), id.clone());
            OnStart::new(move || jobs.note_started(&id))
        };
        let holder: Arc<Mutex<Option<Runner>>> = Arc::new(Mutex::new(Some(runner)));
        let holder_for_exec = Arc::clone(&holder);
        let id_clone = id.clone();
        let stats = jobs.clone();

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
                        let answer = r.advise(&assignment, &prompt);
                        stats.save_tokens(&id, &r.tokens);
                        answer.map_err(|e| e.to_string())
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
struct SuperviseOutcome {
    pub pid: Option<i32>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub status: Option<ExitStatus>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub timed_out: bool,
    /// What Stats says of a worker that could not say it itself.
    pub attempt: Outcome,
    pub result: Result<(), String>,
}

fn supervise_advisor(
    cmd: &mut Command,
    timeout: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> SuperviseOutcome {
    supervise_advisor_with(
        cmd,
        timeout,
        stdout,
        stderr,
        supervise::forward_stop_signals,
    )
}

/// Runs the worker and everything it starts in one group, and says in words
/// why it failed. There is no grace period: an advisor has no tools, so it has
/// nothing to put in order.
fn supervise_advisor_with(
    cmd: &mut Command,
    timeout: Duration,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    stop_source: impl FnOnce(mpsc::Sender<Wake>),
) -> SuperviseOutcome {
    let outcome = supervise::supervise(cmd, timeout, Duration::ZERO, stdout, stderr, stop_source);
    let mut errs = Vec::new();
    if outcome.timed_out {
        errs.push("context deadline exceeded".to_string());
    }
    if outcome.signalled {
        errs.push("advisor supervisor stopped by signal".to_string());
    }
    if let Some(status) = outcome.status.filter(|s| !s.success()) {
        errs.push(format!("worker exited with status {status}"));
    }
    errs.extend(outcome.error);
    SuperviseOutcome {
        pid: outcome.pid,
        status: outcome.status,
        timed_out: outcome.timed_out,
        attempt: if outcome.timed_out {
            Outcome::TimedOut
        } else if outcome.signalled {
            Outcome::Stopped
        } else {
            Outcome::Interrupted
        },
        result: if errs.is_empty() {
            Ok(())
        } else {
            Err(errs.join("; "))
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;
    use std::io;
    use std::thread;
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
        assert_eq!(outcome.attempt, Outcome::TimedOut);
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
        assert_eq!(outcome.attempt, Outcome::Stopped);
        let err = outcome.result.expect_err("a signal must fail the job");
        assert!(err.contains("stopped by signal"), "{err}");
        assert_eq!(outcome.status.and_then(|s| s.signal()), Some(libc::SIGKILL));
    }

    #[cfg(unix)]
    #[test]
    fn test_supervisor_stops_provider_after_worker_crash() {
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
        crate::runner::test_support::make_runnable(&script);

        let mut cmd = Command::new(&script);
        let outcome = supervise_advisor_with(
            &mut cmd,
            Duration::from_secs(5),
            &mut io::sink(),
            &mut io::sink(),
            |_| {},
        );
        assert!(!outcome.timed_out);
        assert_eq!(outcome.attempt, Outcome::Interrupted);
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
