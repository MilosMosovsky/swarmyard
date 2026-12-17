//! Desktop notification sender (macOS `terminal-notifier` / `osascript`).

use crate::advice::AdviceError;
use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Keeps a hung notifier from stalling a collector run.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(15);

pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, message: &str) -> Result<(), AdviceError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DesktopNotifier;

impl Notifier for DesktopNotifier {
    fn notify(&self, title: &str, message: &str) -> Result<(), AdviceError> {
        let tn_args = [
            "-title",
            title,
            "-message",
            message,
            "-group",
            crate::APP_NAME,
            "-sound",
            "default",
        ];
        match run_with_timeout("terminal-notifier", &tn_args) {
            Ok(()) => return Ok(()),
            Err(RunError::NotFound) => {}
            Err(RunError::Failed(reason)) => {
                return Err(AdviceError::Notify {
                    key: "terminal-notifier".to_string(),
                    reason,
                });
            }
        }

        let script = format!(
            "display notification {} with title {}",
            applescript_quote(message),
            applescript_quote(title)
        );
        run_with_timeout("osascript", &["-e", &script]).map_err(|err| AdviceError::Notify {
            key: "osascript".to_string(),
            reason: match err {
                RunError::NotFound => "osascript not found".to_string(),
                RunError::Failed(r) => r,
            },
        })
    }
}

fn applescript_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

enum RunError {
    NotFound,
    Failed(String),
}

fn run_with_timeout(program: &str, args: &[&str]) -> Result<(), RunError> {
    let mut child = match Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(RunError::NotFound),
        Err(e) => return Err(RunError::Failed(format!("{program}: {e}"))),
    };

    let deadline = Instant::now() + NOTIFY_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunError::Failed(format!(
                        "{program}: timed out after {}s",
                        NOTIFY_TIMEOUT.as_secs()
                    )));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Failed(format!("{program}: {e}")));
            }
        }
    };

    if status.success() {
        return Ok(());
    }
    let mut combined = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut combined);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut combined);
    }
    let text = String::from_utf8_lossy(&combined);
    Err(RunError::Failed(format!(
        "{program}: {status}: {}",
        text.trim()
    )))
}
