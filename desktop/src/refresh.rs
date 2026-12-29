//! "Refresh now": one collection in a child process of this same binary.
//!
//! A child, not a thread, so that a hang can be ended, a crash cannot reach the
//! app.

use jiff::Timestamp;
use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use swarmyard::cli::{CliEnv, collect};
use swarmyard::config::{self, Config};
use swarmyard::providers::{Rank, rank};
use swarmyard::store::{Store, default_db_path};
use swarmyard::usage_turn;

/// First argument that makes this binary collect once and exit.
#[derive(Clone, Copy)]
pub enum Trigger {
    Refresh,
    Timer,
    Setup,
}

impl Trigger {
    fn arg(self) -> &'static str {
        match self {
            Self::Refresh => "--collect-once",
            Self::Timer => "--collect-due",
            Self::Setup => "--collect-plans",
        }
    }

    fn need(arg: &std::ffi::OsStr) -> Option<usage_turn::Need> {
        if arg == Self::Refresh.arg() {
            Some(usage_turn::Need::AppRefresh)
        } else if arg == Self::Timer.arg() {
            Some(usage_turn::Need::Schedule)
        } else if arg == Self::Setup.arg() {
            Some(usage_turn::Need::Setup)
        } else {
            None
        }
    }
}
/// Longer than the 120 s each provider reader allows itself.
const DEADLINE: Duration = Duration::from_secs(150);

/// Runs the collection and returns its exit code when started as the child.
pub fn run_if_child() -> Option<i32> {
    let need = Trigger::need(&std::env::args_os().nth(1)?)?;
    let mut env = CliEnv::with_io(
        Box::new(io::empty()),
        Box::new(io::sink()),
        Box::new(io::stderr()),
    );
    Some(collect::run_once(&mut env, need))
}

/// Whether the reading that all swarms share is due. The app keeps it fresh once
/// setup or the scheduled job has read something. A local server does not count.
pub fn is_due() -> bool {
    let Ok(cfg) = Config::load_or_builtin(&config::default_path()) else {
        return false;
    };
    Store::open_read_only_or_empty(default_db_path()).is_ok_and(|store| due(&store, &cfg))
}

fn due(store: &Store, cfg: &Config) -> bool {
    store
        .view(|tx| tx.latest_readings())
        .is_ok_and(|readings| readings.keys().any(|name| rank(name) != Rank::Local))
        && matches!(
            usage_turn::due(store, &collect::names(cfg), Timestamp::now()),
            Ok(true)
        )
}

/// Collects once. Blocks for at most `DEADLINE`; call it off the main thread.
pub fn collect_once(trigger: Trigger) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("find the app binary: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(trigger.arg());
    run_with_deadline(cmd, DEADLINE)
}

fn run_with_deadline(mut cmd: Command, limit: Duration) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start the collection: {e}"))?;
    let (tx, rx) = mpsc::channel();
    if let Some(mut pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = pipe.read_to_end(&mut text);
            let _ = tx.send(String::from_utf8_lossy(&text).into_owned());
        });
    }

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < limit => {
                std::thread::sleep(Duration::from_millis(100));
            }
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match other {
                    Err(e) => format!("wait for the collection: {e}"),
                    _ => format!("no result within {}s", limit.as_secs()),
                });
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    // A provider CLI left running can hold the pipe open: do not wait for it.
    let text = rx.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
    Err(match text.trim() {
        "" => format!("collection ended with {status}"),
        text => text.to_string(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn timer_and_button_reach_the_child_as_distinct_requests() {
        assert!(matches!(
            Trigger::need(Trigger::Timer.arg().as_ref()),
            Some(usage_turn::Need::Schedule)
        ));
        assert!(matches!(
            Trigger::need(Trigger::Refresh.arg().as_ref()),
            Some(usage_turn::Need::AppRefresh)
        ));
        assert!(matches!(
            Trigger::need(Trigger::Setup.arg().as_ref()),
            Some(usage_turn::Need::Setup)
        ));
        assert!(Trigger::need("--help".as_ref()).is_none());
    }

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn reports_success_errors_and_silent_failures() {
        let limit = Duration::from_secs(10);
        assert_eq!(run_with_deadline(sh("exit 0"), limit), Ok(()));
        assert_eq!(
            run_with_deadline(sh("echo disk full >&2; exit 1"), limit),
            Err("disk full".to_string())
        );
        let silent = run_with_deadline(sh("exit 3"), limit).unwrap_err();
        assert!(silent.contains('3'), "{silent}");
    }

    #[test]
    fn a_hung_collection_is_ended() {
        let started = Instant::now();
        let err = run_with_deadline(sh("exec sleep 30"), Duration::from_millis(300)).unwrap_err();
        assert!(err.contains("no result"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
