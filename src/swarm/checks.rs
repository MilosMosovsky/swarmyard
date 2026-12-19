//! Runs the checks of a plan on the merged result. That is code workers wrote,
//! so it gets a sandbox: no network, and no files but its own and the tools.

use crate::runner::reach::{Reach, environment};
use crate::runner::worker::check_command;
use crate::supervise::{GRACE, Outcome, Wake, supervise};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

const SANDBOX: &str = "/usr/bin/sandbox-exec";
/// The home folder of a check, in its temporary folder.
const HOME: &str = "home";
/// Everything is forbidden but this and the files of [`Reach`].
const PROFILE: &str = r#"(version 1)
(deny default)
(allow process-exec process-fork)
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(allow sysctl-read)
(allow ipc-posix-sem ipc-posix-shm*)
(allow file-ioctl (literal "/dev/null") (literal "/dev/tty"))
(allow file-write-data (literal "/dev/null") (literal "/dev/zero") (subpath "/dev/fd"))
(allow mach-lookup
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.system.notification_center")
  (global-name "com.apple.system.logger"))"#;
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
    /// The whole checkout.
    pub top: &'a Path,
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
    let sandbox = Sandbox::new(place);
    let works = sandbox.as_ref().is_ok_and(|s| {
        let mut probe = s.command("/usr/bin/true", &[]);
        probe.stdout(Stdio::null()).stderr(Stdio::null());
        probe.status().is_ok_and(|status| status.success())
    });
    let check = |(i, command): (usize, &String)| {
        let left = until.saturating_duration_since(Instant::now());
        if stop() {
            return Checked::NotTested("the swarm was stopped".into());
        }
        if left.is_zero() {
            return Checked::NotTested("the checks before it took too long".into());
        }
        match &sandbox {
            Ok(sandbox) if works => {
                starts(i + 1);
                sandbox.check(command, left, stop)
            }
            _ => Checked::NotTested("this system has no sandbox for it".into()),
        }
    };
    commands.iter().enumerate().map(check).collect()
}

struct Sandbox {
    profile: String,
    dir: PathBuf,
    temp: PathBuf,
    search_path: String,
}

impl Sandbox {
    fn new(place: &Place<'_>) -> std::io::Result<Self> {
        let reach = Reach::new(&[], &[place.top, place.temp], None)?;
        let temp = place.temp.canonicalize()?;
        std::fs::create_dir_all(temp.join(HOME))?;
        Ok(Self {
            profile: format!("{PROFILE}\n{}", reach.seatbelt()),
            dir: place.dir.canonicalize()?,
            temp,
            search_path: place.search_path.into(),
        })
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(SANDBOX);
        cmd.args(["-p", &self.profile, program])
            .args(args)
            .current_dir(&self.dir)
            .env_clear()
            .envs(environment(None))
            .env("PATH", &self.search_path)
            // Tools look for their settings there and write caches to it.
            .env("HOME", self.temp.join(HOME))
            .env("TMPDIR", &self.temp)
            // Zsh wants to be told, for its here-documents.
            .env("TMPPREFIX", self.temp.join("zsh"))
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
            error,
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
            // `EX_OSERR` of sandbox-exec itself.
            Some(status) if status.code() == Some(71) && said.contains("execvp() of") => {
                Checked::NotTested(format!("`{program}` cannot be started here"))
            }
            Some(status) => Checked::Failed(format!("{status}\n{}", said.trim())),
            None => Checked::NotTested(error.unwrap_or_default()),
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
        fs::write(tmp.path().join("beside"), "planted").unwrap();
        let mut commands = Vec::new();
        for (i, script) in scripts.iter().enumerate() {
            let script = script.replace("OUTSIDE", tmp.path().to_str().unwrap());
            fs::write(dir.join(format!("{i}.sh")), script).unwrap();
            commands.push(format!("/bin/sh {i}.sh"));
        }
        commands.push("no-such-program --version".into());
        let place = Place {
            top: &top,
            dir: &dir,
            temp: &temp,
            search_path: "/usr/bin:/bin",
        };
        let checked = run(&place, &commands, limit, &|_| (), stop);
        assert!(!tmp.path().join("written").exists());
        checked
    }

    #[test]
    fn a_check_can_work_in_its_folder_and_nowhere_else() {
        // The tests themselves may run in a sandbox, which cannot be nested.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connect = format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}");
        assert!(
            Command::new("/bin/sh")
                .args(["-c", &connect])
                .status()
                .unwrap()
                .success()
        );
        let checked = check(
            &[
                "echo x > made && echo y > ../up && echo z > \"$TMPDIR/t\" && cat made ../up",
                "echo boom >&2; exit 3",
                "echo x > OUTSIDE/written",
                "ln -s OUTSIDE/written out && echo x > out",
                &connect,
                "test -z \"$SWARMYARD_TOKEN$GIT_DIR\"",
            ],
            Duration::from_secs(60),
            &|| false,
        );
        let [works, fails, writes, follows, connects, env, missing] = &checked[..] else {
            panic!("{checked:?}");
        };
        assert_eq!((works, env), (&Checked::Passed, &Checked::Passed));
        let Checked::Failed(why) = fails else {
            panic!("{fails:?}");
        };
        assert!(
            why.contains("exit status: 3") && why.contains("boom"),
            "{why}"
        );
        for refused in [writes, follows, connects] {
            assert!(matches!(refused, Checked::Failed(_)), "{refused:?}");
        }
        let none = "`no-such-program` cannot be started here";
        assert_eq!(missing, &Checked::NotTested(none.into()));
    }

    /// What fails is printed into the result, which other people's models read.
    #[test]
    fn a_check_gets_toolchains_but_no_file_or_variable_of_the_user() {
        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let home = tempfile::tempdir().unwrap();
        for file in [
            ".ssh/id",
            ".cargo/credentials.toml",
            "repo/.env",
            ".cargo/bin/tool",
        ] {
            let file = home.path().join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "planted").unwrap();
        }
        guard.set_env("HOME", home.path());
        guard.remove_env("CARGO_HOME");
        guard.set_env("GITHUB_TOKEN", "planted");
        guard.set_env("AWS_SECRET_ACCESS_KEY", "planted");
        let h = home.path().display();
        let checked = check(
            &[
                &format!("cat {h}/.ssh/id"),
                &format!("cat {h}/.cargo/credentials.toml"),
                &format!("cat {h}/repo/.env"),
                &format!("ls {h}"),
                "cat OUTSIDE/beside",
                "env | grep planted",
                &format!("cat {h}/.cargo/bin/tool && test \"$CARGO_HOME\" = {h}/.cargo"),
                "echo x > ~/cache && case ~ in \"$TMPDIR\"*) ;; *) exit 1 ;; esac",
            ],
            Duration::from_secs(60),
            &|| false,
        );
        for refused in &checked[..6] {
            assert!(
                matches!(refused, Checked::Failed(said) if !said.contains("planted")),
                "{refused:?}"
            );
        }
        assert_eq!(checked[6..8], [Checked::Passed, Checked::Passed]);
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
