//! Runs the checks of a plan on the merged result, as plain commands with the
//! user's own environment, as the user would run them in that folder.

use crate::runner::lockdown::exec_env_removals;
use crate::runner::worker::check_command;
use crate::supervise::{GRACE, Outcome, Wake, supervise};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// How much of the output of a failed check goes into the result.
const MAX_OUTPUT: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Checked {
    Passed,
    /// With the end of what it printed.
    Failed(String),
    /// With the reason.
    NotTested(String),
}

/// Where the checks run. All of it is thrown away afterwards.
pub(crate) struct Place<'a> {
    pub dir: &'a Path,
    pub temp: &'a Path,
    /// Where to look for programs.
    pub search_path: &'a str,
}

/// Runs one check after the other, telling `starts` the number of each from 1.
/// `limit` is for all of them together.
pub(crate) fn run(
    place: &Place<'_>,
    commands: &[String],
    limit: Duration,
    starts: &dyn Fn(usize),
    stop: &(dyn Fn() -> bool + Sync),
) -> Vec<Checked> {
    let until = Instant::now() + limit;
    let checker = Checker::new(place);
    let check = |(i, command): (usize, &String)| {
        let left = until.saturating_duration_since(Instant::now());
        if stop() {
            return Checked::NotTested("the swarm was stopped".into());
        }
        if left.is_zero() {
            return Checked::NotTested("the checks before it took too long".into());
        }
        match &checker {
            Ok(checker) => {
                starts(i + 1);
                checker.check(command, left, stop)
            }
            Err(e) => Checked::NotTested(format!("its folder is missing: {e}")),
        }
    };
    commands.iter().enumerate().map(check).collect()
}

struct Checker {
    dir: PathBuf,
    temp: PathBuf,
    search_path: String,
}

impl Checker {
    fn new(place: &Place<'_>) -> std::io::Result<Self> {
        Ok(Self {
            dir: place.dir.canonicalize()?,
            temp: place.temp.canonicalize()?,
            search_path: place.search_path.into(),
        })
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(program);
        cmd.args(args).current_dir(&self.dir);
        // Variables of the session that started Swarmyard, and its own.
        for key in exec_env_removals() {
            cmd.env_remove(key);
        }
        for key in [crate::TOKEN_ENV, crate::DB_ENV, crate::CONFIG_ENV] {
            cmd.env_remove(key);
        }
        cmd.env("PATH", &self.search_path)
            .env("TMPDIR", &self.temp)
            .env("CI", "1")
            .stdin(Stdio::null());
        cmd
    }

    fn check(&self, command: &str, limit: Duration, stop: &(dyn Fn() -> bool + Sync)) -> Checked {
        let mut words = command.split(' ').filter(|w| !w.is_empty());
        let program = words.next().unwrap_or_default();
        if let Err(why) = check_command(command) {
            return Checked::NotTested(why);
        }
        let mut cmd = self.command(program, &words.collect::<Vec<_>>());
        let mut output = Tail::default();
        let mut errors = Tail::default();
        let over = AtomicBool::new(false);
        let outcome = std::thread::scope(|s| {
            let outcome = supervise(&mut cmd, limit, GRACE, &mut output, &mut errors, |tx| {
                let over = &over;
                s.spawn(move || {
                    while !over.load(Relaxed) {
                        if stop() {
                            let _ = tx.send(Wake::Signalled);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                });
            });
            over.store(true, Relaxed);
            outcome
        });
        let Outcome {
            status,
            timed_out,
            signalled,
            ..
        } = outcome;
        let said = format!("{}\n{}", output.text(), errors.text());
        match status {
            _ if signalled => Checked::NotTested("the swarm was stopped".into()),
            _ if timed_out => Checked::NotTested(format!(
                "it took longer than {} minutes",
                limit.as_secs() / 60
            )),
            Some(status) if status.success() => Checked::Passed,
            Some(status) => Checked::Failed(format!("{status}\n{}", said.trim())),
            None => Checked::NotTested(format!("`{program}` cannot be started here")),
        }
    }
}

/// Keeps the end of what is written.
#[derive(Default)]
struct Tail(Vec<u8>);

impl Tail {
    fn text(&self) -> String {
        let from = self.0.len().saturating_sub(MAX_OUTPUT);
        String::from_utf8_lossy(&self.0[from..]).trim().to_string()
    }
}

impl std::io::Write for Tail {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(bytes);
        if self.0.len() > 64 * 1024 {
            self.0.drain(..self.0.len() - MAX_OUTPUT);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::fs;

    /// Runs shell scripts as checks, because a check cannot have quotes.
    fn check(scripts: &[&str], limit: Duration, stop: &(dyn Fn() -> bool + Sync)) -> Vec<Checked> {
        let tmp = tempfile::tempdir().unwrap();
        let (top, temp) = (tmp.path().join("top"), tmp.path().join("temp"));
        let dir = top.join("app");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&temp).unwrap();
        let mut commands = Vec::new();
        for (i, script) in scripts.iter().enumerate() {
            fs::write(dir.join(format!("{i}.sh")), script).unwrap();
            commands.push(format!("/bin/sh {i}.sh"));
        }
        commands.push("no-such-program --version".into());
        let place = Place {
            dir: &dir,
            temp: &temp,
            search_path: "/usr/bin:/bin",
        };
        run(&place, &commands, limit, &|_| (), stop)
    }

    #[test]
    fn a_check_runs_plainly_with_the_network_and_without_our_variables() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        guard.set_env(crate::TOKEN_ENV, "planted");
        guard.set_env("GIT_DIR", "/planted");
        guard.set_env("SOME_USER_SETTING", "kept");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let checked = check(
            &[
                "echo x > made && echo y > ../up && echo z > \"$TMPDIR/t\" && cat made ../up",
                "echo boom >&2; exit 3",
                &format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}"),
                "test -z \"$SWARMYARD_TOKEN$GIT_DIR\" && test \"$SOME_USER_SETTING\" = kept",
            ],
            Duration::from_secs(60),
            &|| false,
        );
        let [works, fails, connects, env, missing] = &checked[..] else {
            panic!("{checked:?}");
        };
        assert_eq!(
            (works, connects, env),
            (&Checked::Passed, &Checked::Passed, &Checked::Passed)
        );
        let Checked::Failed(why) = fails else {
            panic!("{fails:?}");
        };
        assert!(
            why.contains("exit status: 3") && why.contains("boom"),
            "{why}"
        );
        let none = "`no-such-program` cannot be started here";
        assert_eq!(missing, &Checked::NotTested(none.into()));
    }

    #[test]
    fn checks_end_on_time_and_when_the_user_stops_the_swarm() {
        let started = Instant::now();
        let slow = check(&["sleep 600"], Duration::from_secs(1), &|| false);
        assert!(matches!(&slow[0], Checked::NotTested(why) if why.contains("longer")));
        assert!(matches!(&slow[1], Checked::NotTested(why) if why.contains("before it")));
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let stop = || asked.fetch_add(1, Relaxed) > 2;
        let stopped = check(&["sleep 600"], Duration::from_secs(600), &stop);
        let why = Checked::NotTested("the swarm was stopped".into());
        assert_eq!(stopped, [why.clone(), why]);
        assert!(started.elapsed() < Duration::from_secs(60));
    }
}
