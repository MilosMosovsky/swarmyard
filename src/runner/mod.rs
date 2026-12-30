//! Launches worker CLIs and confined toolless advisors.

mod acp;
pub mod advisor;
pub mod agy;
pub mod agystream;
pub mod args;
pub mod codex;
pub(crate) mod instructions;
pub(crate) mod lockdown;
mod metered;
pub mod opencode;
pub mod tokens;
mod user_mcp;
pub mod worker;

pub use advisor::codex_advisor_available;
pub use codex::{CODEX_SESSION_CONFIG, codex_hook_hash};

use crate::config::{Config, ConfigError};
use crate::hub::Agent;
use crate::pace::Assignment;
use crate::provider::codex::CodexError;
use metered::Metered;
use regex::Regex;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;
use thiserror::Error;
use tokens::{Meter, Tokens};
use uuid::Uuid;

pub const ADVISOR_ENV: &str = crate::ADVISOR_ENV;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("codex error: {0}")]
    Codex(#[from] CodexError),
    #[error("run {cli} exited with status {status:?}: {message}")]
    Exit {
        cli: String,
        status: ExitStatus,
        message: String,
    },
    #[error(transparent)]
    Git(#[from] crate::git::GitError),
    #[error("{0} timed out")]
    TimedOut(&'static str),
    #[error("{0} stopped")]
    Stopped(&'static str),
    #[error("{0}")]
    Invalid(String),
}

/// Called once the process of a worker or an advisor runs, and never when it
/// could not be started.
#[derive(Clone, Default)]
pub struct OnStart(Option<Arc<dyn Fn() + Send + Sync>>);

impl OnStart {
    pub fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(f)))
    }

    fn call(&self) {
        if let Some(f) = &self.0 {
            f();
        }
    }
}

impl fmt::Debug for OnStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OnStart({})", self.0.is_some())
    }
}

/// Variables that make a provider CLI bill an API account instead of the subscription.
pub(crate) const PAID_API_ENV: [&str; 10] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "XAI_API_KEY",
    "GROK_CODE_XAI_API_KEY",
];

pub(crate) fn paid_api_env() -> Vec<String> {
    PAID_API_ENV.map(String::from).to_vec()
}

/// Process specification passed to `Runner::exec` so tests can inspect argv, cwd, env, and pgid.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub dir: Option<PathBuf>,
    pub env_overrides: Vec<(String, String)>,
    pub env_removals: Vec<String>,
    pub set_pgid: bool,
    pub wait_delay: Option<Duration>,
    pub on_start: OnStart,
}

pub type CommandExec = Arc<
    dyn Fn(
            CommandSpec,
            &mut dyn Read,
            &mut dyn Write,
            &mut dyn Write,
        ) -> Result<ExitStatus, RunnerError>
        + Send
        + Sync,
>;

pub struct Runner {
    pub supervised: bool,
    /// Whether a worker gets the user's own MCP servers.
    pub user_mcp: bool,
    pub binary: PathBuf,
    pub db_path: PathBuf,
    pub config_path: PathBuf,
    pub hub_tools: Vec<String>,
    pub stdin: Box<dyn Read + Send>,
    pub stdout: Box<dyn Write + Send>,
    pub stderr: Box<dyn Write + Send>,
    pub exec: CommandExec,
    pub on_start: OnStart,
    /// What the last worker or advisor used, however it ended.
    pub tokens: Tokens,
}

enum PipeChunk {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exited(std::io::Result<std::process::ExitStatus>),
}

impl Runner {
    pub fn default_exec() -> CommandExec {
        Arc::new(|spec, stdin, stdout, stderr| {
            let mut input_buf = Vec::new();
            stdin.read_to_end(&mut input_buf)?;

            let mut cmd = Command::new(&spec.program);
            cmd.args(&spec.args);
            if let Some(dir) = &spec.dir {
                cmd.current_dir(dir);
            }
            for k in &spec.env_removals {
                cmd.env_remove(k);
            }
            for (k, v) in &spec.env_overrides {
                cmd.env(k, v);
            }
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            #[cfg(unix)]
            if spec.set_pgid {
                use std::os::unix::process::CommandExt;
                // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the child in its own
                // process group before exec.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setpgid(0, 0) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }

            let mut child = cmd.spawn()?;
            let child_stdin = child.stdin.take();
            let child_stdout = child.stdout.take();
            let child_stderr = child.stderr.take();

            let writer_thread = child_stdin.map(|mut w| {
                thread::spawn(move || {
                    let _ = w.write_all(&input_buf);
                })
            });

            let (tx, rx) = mpsc::channel();
            let out_thread = child_stdout.map(|mut r| {
                let tx = tx.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    loop {
                        match r.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if tx.send(PipeChunk::Stdout(buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                })
            });
            let err_thread = child_stderr.map(|mut r| {
                let tx = tx.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    loop {
                        match r.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if tx.send(PipeChunk::Stderr(buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                })
            });
            // Wait for the child on its own thread so its exit arrives in order
            // with the output. With `wait_delay`, output is read for at most that
            // long after exit: a leftover grandchild holding the pipes must not
            // hang the run (Go's cmd.WaitDelay).
            let waiter = thread::spawn(move || {
                let _ = tx.send(PipeChunk::Exited(child.wait()));
            });
            spec.on_start.call();

            let mut status = None;
            let mut deadline: Option<std::time::Instant> = None;
            loop {
                let chunk = match deadline {
                    Some(d) => match rx
                        .recv_timeout(d.saturating_duration_since(std::time::Instant::now()))
                    {
                        Ok(c) => c,
                        Err(_) => break,
                    },
                    None => match rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    },
                };
                match chunk {
                    PipeChunk::Stdout(bytes) => {
                        let _ = stdout.write_all(&bytes);
                    }
                    PipeChunk::Stderr(bytes) => {
                        let _ = stderr.write_all(&bytes);
                    }
                    PipeChunk::Exited(res) => {
                        status = Some(res);
                        if let Some(delay) = spec.wait_delay {
                            deadline = Some(std::time::Instant::now() + delay);
                        }
                    }
                }
            }
            let _ = waiter.join();

            // After a cut-off the pipe threads may still be blocked on a
            // grandchild's pipe; they are left to finish on their own.
            if deadline.is_none() {
                for t in [writer_thread, out_thread, err_thread]
                    .into_iter()
                    .flatten()
                {
                    let _ = t.join();
                }
            }

            let status = status
                .unwrap_or_else(|| Err(std::io::Error::other("child exit status was lost")))?;
            Ok(status)
        })
    }

    pub fn state_dir(&self) -> PathBuf {
        self.db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn trust_path(&self) -> PathBuf {
        self.state_dir().join(codex::TRUST_FILE)
    }

    fn child(
        &mut self,
        token: &str,
        dir: Option<PathBuf>,
        cli: &str,
        args: &[String],
        meter: Option<Meter>,
    ) -> Result<(), RunnerError> {
        let spec = CommandSpec {
            program: cli.to_string(),
            args: args.to_vec(),
            dir,
            env_overrides: vec![
                (crate::TOKEN_ENV.into(), token.into()),
                (crate::DB_ENV.into(), self.db_path.to_string_lossy().into()),
                (
                    crate::CONFIG_ENV.into(),
                    self.config_path.to_string_lossy().into(),
                ),
            ],
            env_removals: lockdown::exec_env_removals(),
            set_pgid: false,
            wait_delay: None,
            on_start: self.on_start.clone(),
        };
        let mut out = Metered::new(&mut *self.stdout, meter);
        let status = (self.exec)(spec, &mut *self.stdin, &mut out, &mut *self.stderr);
        self.tokens = out.tokens();
        let status = status?;
        if !status.success() {
            return Err(RunnerError::Exit {
                cli: cli.to_string(),
                status,
                message: format!("exit status {status}"),
            });
        }
        Ok(())
    }

    /// Adds the instruction file of `dir` to the prompt on stdin.
    fn add_instructions(&mut self, dir: &Path) -> Result<(), RunnerError> {
        let mut prompt = Vec::new();
        self.stdin.read_to_end(&mut prompt)?;
        if let Some(found) = instructions::Instructions::in_folder(dir) {
            found.add_to(&mut prompt);
        }
        self.stdin = Box::new(std::io::Cursor::new(prompt));
        Ok(())
    }

    /// The arguments the worker's CLI gets, or why it may not start like this.
    /// `missing` are the providers whose CLI is not on this Mac. Starts and
    /// changes nothing.
    pub fn check(
        &self,
        agent: &Agent,
        cli: &str,
        args: &[String],
        missing: &BTreeSet<String>,
    ) -> Result<Vec<String>, RunnerError> {
        let provider = if cli == "agy" { "antigravity" } else { cli };
        let expected_origin = lookup_provider_origin(provider);
        if agent.role() != "worker"
            || agent.origin().is_empty()
            || expected_origin != Some(agent.origin())
        {
            return Err(RunnerError::Invalid(
                "worker CLI does not match the planned provider".into(),
            ));
        }

        let cfg = Config::load_or_builtin(&self.config_path)?.with_missing(missing.clone());
        if let Some(why) = cfg.provider_problem(provider) {
            return Err(RunnerError::Invalid(why));
        }
        let model = if !agent.cli_model_id().is_empty() {
            agent.cli_model_id().to_string()
        } else {
            // Assignments created before the CLI ID was recorded.
            let Some(m) = cfg.models.get(agent.model()) else {
                return Err(RunnerError::Invalid(
                    "worker has no matching model assignment".into(),
                ));
            };
            if m.provider != provider {
                return Err(RunnerError::Invalid(
                    "worker has no matching model assignment".into(),
                ));
            }
            m.cli_model_id.clone()
        };

        args::worker_args(cli, &model, args)
    }

    pub fn run(
        &mut self,
        token: &str,
        agent: &Agent,
        cli: &str,
        args: &[String],
    ) -> Result<(), RunnerError> {
        // A CLI that is not here fails at its start.
        let mut worker = self.check(agent, cli, args, &BTreeSet::new())?;
        self.tokens = Tokens::default();
        let model = args::last_value(&worker, &["-m", "--model"]).unwrap_or_default();
        match cli {
            "claude" => {
                let meter = Meter::new(worker::Cli::Claude, model);
                worker.push("--allowedTools".into());
                worker.push("mcp__swarmyard".into());
                for tool in lockdown::CLAUDE_AGENT_TOOLS {
                    worker.extend(["--disallowedTools".into(), (*tool).into()]);
                }
                worker.extend(lockdown::claude_lock(&self.binary));
                if !self.user_mcp {
                    worker.push(lockdown::CLAUDE_ONLY_OURS.into());
                }
                self.add_instructions(Path::new("."))?;
                self.child(token, None, cli, &worker, Some(meter))
            }
            "codex" => {
                // Without this option the output is the answer, whatever it looks like.
                let meter = (worker.iter().any(|a| a == "--json"))
                    .then(|| Meter::new(worker::Cli::Codex, model));
                // The user's own hooks stay, as in a session they start themselves.
                let overrides = self.codex_overrides(&[])?;
                let dir = args::last_value(&worker, &["-C", "--cd"]).unwrap_or(".");
                self.add_instructions(&PathBuf::from(dir))?;
                if !self.user_mcp {
                    worker.push(lockdown::CODEX_NO_CONFIG.into());
                }
                worker.extend(overrides);
                worker.push("-".into());
                self.child(token, None, cli, &worker, meter)
            }
            "agy" => self.agy(token, agent, &worker),
            "grok" => self.run_acp(worker::Cli::Grok, token, agent, &worker),
            "opencode" => self.run_acp(worker::Cli::OpenCode, token, agent, &worker),
            _ => Err(RunnerError::Invalid(format!("unknown worker {cli:?}"))),
        }
    }

    fn run_acp(
        &mut self,
        cli: worker::Cli,
        token: &str,
        agent: &Agent,
        args: &[String],
    ) -> Result<(), RunnerError> {
        use worker::{Access, Cli, CliWorkers, WORKER_DEADLINE, WorkerEnd, WorkerSpec, Workers};
        let model = args::last_value(args, &["--model"]).unwrap_or_default();
        let server = if cli == Cli::OpenCode {
            let cfg = Config::load_or_builtin(&self.config_path)?;
            if !cfg
                .models
                .get(agent.model())
                .is_some_and(|m| m.provider == cli.name() && m.cli_model_id == model)
            {
                return Err(RunnerError::Invalid(
                    "the planned local model is no longer in the settings".into(),
                ));
            }
            Some(crate::provider::local::server_for(&cfg, model).map_err(RunnerError::Invalid)?)
        } else {
            None
        };
        let effort = match args::last_value(args, &["--effort"]) {
            _ if cli == Cli::OpenCode => String::new(),
            Some(value) => value.to_string(),
            None => crate::store::Store::open_existing(&self.db_path)
                .and_then(|store| store.view(|tx| crate::live::effort_of(tx, agent.id())))
                .map_err(|e| RunnerError::Invalid(format!("read planned effort: {e}")))?
                .unwrap_or_else(|| crate::config::difficulty_effort("medium").into()),
        };
        let dir = std::env::current_dir()?;
        let mut prompt = String::new();
        self.stdin.read_to_string(&mut prompt)?;
        let workers = CliWorkers {
            binary: self.binary.clone(),
            db_path: self.db_path.clone(),
            config_path: self.config_path.clone(),
            search_path: None,
        };
        let mut worker = workers
            .start(WorkerSpec {
                cli,
                cli_model_id: model.into(),
                effort,
                server,
                access: if args.iter().any(|a| a == "--edits") {
                    Access::Edit
                } else {
                    Access::Read
                },
                top: dir.clone(),
                instructions: instructions::Instructions::in_folder(&dir),
                dir,
                checks: Vec::new(),
                prompt,
                token: token.into(),
                schema: None,
                deadline: WORKER_DEADLINE,
            })
            .map_err(RunnerError::Invalid)?;
        self.on_start.call();
        let end = worker.wait(WORKER_DEADLINE);
        self.tokens = worker.tokens();
        match end {
            Some(WorkerEnd::Done { text, .. }) => Ok(writeln!(self.stdout, "{text}")?),
            Some(WorkerEnd::Failed { reason }) => Err(RunnerError::Invalid(reason)),
            Some(WorkerEnd::Stopped) => Err(RunnerError::Stopped(cli.product())),
            Some(WorkerEnd::TimedOut) | None => Err(RunnerError::TimedOut(cli.product())),
        }
    }

    pub fn advise(&mut self, assignment: &Assignment, prompt: &str) -> Result<String, RunnerError> {
        self.advise_impl(assignment, prompt)
    }

    pub fn codex_trust(&self) -> Result<Vec<u8>, RunnerError> {
        self.codex_trust_impl()
    }

    pub fn install_codex_trust(&self) -> Result<(), RunnerError> {
        self.install_codex_trust_impl()
    }
}

fn lookup_provider_origin(provider: &str) -> Option<&'static str> {
    crate::config::provider_origin(provider)
}

fn plain_shell_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9/._-]+$").expect("valid plain shell path regex"))
}

pub fn hook_command(binary: &str, cli: &str) -> String {
    shell_command(binary, &format!("hook {cli}"))
}

pub fn shell_command(binary: &str, args: &str) -> String {
    if !plain_shell_path().is_match(binary) {
        let quoted = format!("'{}'", binary.replace('\'', r#"'"'"'"#));
        format!("{quoted} {args}")
    } else {
        format!("{binary} {args}")
    }
}

/// Disposable 0700 directory removed automatically when dropped.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new_in(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        // Short, because Claude takes only a short path. An existing folder is
        // an error, so a guessed name gains nothing.
        let mut name = Uuid::new_v4().simple().to_string();
        name.truncate(12);
        let path = parent.join(format!("{prefix}{name}"));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Runs an async future to completion from synchronous code, even if called
/// from inside an existing Tokio runtime.
pub(crate) fn block_on_async<F, T>(fut: F) -> Result<T, RunnerError>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        thread::spawn(move || -> Result<T, RunnerError> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            Ok(rt.block_on(fut))
        })
        .join()
        .map_err(|_| RunnerError::Invalid("async helper thread panicked".into()))?
    } else {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(rt.block_on(fut))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::ffi::OsString;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, MutexGuard};

    /// Makes a script that a test wrote runnable. Linux starts no file that somebody
    /// has open for writing, and a program that another test starts at that moment
    /// inherits our open files. So another process writes the file that runs.
    pub(crate) fn make_runnable(script: &Path) {
        let mut copy = script.as_os_str().to_owned();
        copy.push(".new");
        let done = std::process::Command::new("/usr/bin/install")
            .args(["-m", "755"])
            .args([script.as_os_str(), &copy])
            .status();
        assert!(done.expect("start install").success());
        std::fs::rename(copy, script).expect("put the script in place");
    }

    /// Serializes tests that mutate process-global environment variables or cwd.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) struct ProcessGuard {
        _lock: MutexGuard<'static, ()>,
        saved_env: Vec<(String, Option<OsString>)>,
        saved_cwd: Option<PathBuf>,
    }

    impl ProcessGuard {
        pub(crate) fn acquire() -> Self {
            Self {
                _lock: ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
                saved_env: Vec::new(),
                saved_cwd: None,
            }
        }

        pub(crate) fn set_env(&mut self, key: &str, val: impl AsRef<std::ffi::OsStr>) {
            self.remember_env(key);
            // SAFETY: serialized under `ENV_LOCK` for the lifetime of this guard.
            unsafe { std::env::set_var(key, val) };
        }

        /// Puts `dir` first on PATH, keeping the rest, so tests running in
        /// parallel still find the system tools they start.
        pub(crate) fn prepend_path(&mut self, dir: &Path) {
            let mut paths = vec![dir.to_path_buf()];
            if let Some(old) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&old));
            }
            let joined = std::env::join_paths(paths).expect("join PATH");
            self.set_env("PATH", joined);
        }

        /// All three CLIs are installed, whatever this computer has. They do
        /// nothing. Keep the folder as long as the guard.
        pub(crate) fn install_clis(&mut self) -> tempfile::TempDir {
            let dir = tempfile::tempdir().expect("folder for the CLIs");
            for name in ["claude", "codex", "agy"] {
                let file = dir.path().join(name);
                std::fs::write(&file, "#!/bin/sh\nexit 1\n").expect("write a CLI");
                make_runnable(&file);
            }
            self.prepend_path(dir.path());
            dir
        }

        pub(crate) fn remove_env(&mut self, key: &str) {
            self.remember_env(key);
            // SAFETY: serialized under `ENV_LOCK` for the lifetime of this guard.
            unsafe { std::env::remove_var(key) };
        }

        pub(crate) fn clear_git_env(&mut self) {
            let keys: Vec<String> = std::env::vars_os()
                .filter_map(|(k, _)| {
                    let s = k.to_string_lossy();
                    if s.starts_with("GIT_") {
                        Some(s.into_owned())
                    } else {
                        None
                    }
                })
                .collect();
            for k in keys {
                self.remove_env(&k);
            }
        }

        pub(crate) fn chdir(&mut self, dir: &Path) {
            if self.saved_cwd.is_none() {
                self.saved_cwd = std::env::current_dir().ok();
            }
            std::env::set_current_dir(dir).expect("chdir");
        }

        fn remember_env(&mut self, key: &str) {
            if !self.saved_env.iter().any(|(k, _)| k == key) {
                self.saved_env
                    .push((key.to_string(), std::env::var_os(key)));
            }
        }
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            if let Some(cwd) = self.saved_cwd.take() {
                let _ = std::env::set_current_dir(cwd);
            }
            for (k, v) in self.saved_env.drain(..).rev() {
                // SAFETY: serialized under `ENV_LOCK` until guard drop completes.
                unsafe {
                    match v {
                        Some(val) => std::env::set_var(&k, val),
                        None => std::env::remove_var(&k),
                    }
                }
            }
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        pub(crate) fn to_string_lossy(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }

        pub(crate) fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn ok_status() -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(0)
        }
        #[cfg(not(unix))]
        {
            std::process::Command::new("cmd")
                .args(["/C", "exit 0"])
                .status()
                .unwrap()
        }
    }

    pub(crate) fn exit_code_status(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(not(unix))]
        {
            std::process::Command::new("cmd")
                .args(["/C", &format!("exit {code}")])
                .status()
                .unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::agy::{AGY_PLUGIN, skill_content};
    use super::codex::TRUST_FILE;
    use super::test_support::{ProcessGuard, SharedBuf, exit_code_status, ok_status};
    use super::*;

    #[cfg(unix)]
    #[test]
    fn default_exec_stops_reading_after_wait_delay() {
        let exec = Runner::default_exec();
        let spec = CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo answer; /bin/sleep 30 & exit 0".into()],
            dir: None,
            env_overrides: Vec::new(),
            env_removals: Vec::new(),
            set_pgid: false,
            wait_delay: Some(Duration::from_millis(300)),
            on_start: OnStart::default(),
        };
        let mut out = Vec::new();
        let started = std::time::Instant::now();
        let status = exec(spec, &mut std::io::empty(), &mut out, &mut std::io::sink()).unwrap();
        assert!(status.success());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(String::from_utf8_lossy(&out).trim(), "answer");
    }
    use crate::hub::{Agent, Participant};
    use serde_json::Value;
    use std::io::{self, Cursor};
    use std::sync::Mutex;

    fn fixture_path(rel: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/runner")
            .join(rel)
    }

    fn golden(spec: &CommandSpec, name: &str) {
        let want =
            fs::read_to_string(fixture_path(&format!("{name}.argv"))).expect("read golden fixture");
        let mut argv = vec![spec.program.clone()];
        argv.extend(spec.args.clone());
        let got = format!("{}\n", argv.join("\n"));
        assert_eq!(got, want, "argv mismatch for {name}");
    }

    fn test_runner() -> (Runner, tempfile::TempDir, SharedBuf, SharedBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let out = SharedBuf::new();
        let diag = SharedBuf::new();
        // A path that is not the default one has to exist.
        fs::write(tmp.path().join("routing.yaml"), crate::config::DEFAULT_YAML).expect("settings");
        let r = Runner {
            supervised: false,
            user_mcp: false,
            binary: PathBuf::from("/opt/bin/swarmyard"),
            db_path: tmp.path().join("swarmyard.db"),
            config_path: tmp.path().join("routing.yaml"),
            hub_tools: vec![
                "join".into(),
                "post".into(),
                "inbox".into(),
                "run_close".into(),
            ],
            stdin: Box::new(Cursor::new(b"input".to_vec())),
            stdout: Box::new(out.clone()),
            stderr: Box::new(diag.clone()),
            exec: Arc::new(|_, _, _, _| Ok(ok_status())),
            on_start: OnStart::default(),
            tokens: Tokens::default(),
        };
        (r, tmp, out, diag)
    }

    fn worker_agent(
        run_id: i64,
        step: &str,
        origin: &str,
        model: &str,
        cli_model_id: &str,
    ) -> Agent {
        Agent {
            id: 1,
            run_id,
            step: step.into(),
            role: "worker".into(),
            participant: Participant {
                cli_model_id: cli_model_id.into(),
                model: model.into(),
                origin: origin.into(),
            },
            workspace: String::new(),
            workspace_identity: String::new(),
        }
    }

    fn git(args: &[&str]) -> String {
        let out = Command::new("git").args(args).output().expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Seeds a private temporary git repository without reading user git config,
    /// and an empty home, so that no test sees the user's own agy setup.
    fn test_repo(guard: &mut ProcessGuard) -> tempfile::TempDir {
        guard.clear_git_env();
        guard.set_env("GIT_CONFIG_NOSYSTEM", "1");
        guard.set_env("GIT_CONFIG_GLOBAL", "/dev/null");
        let dir = tempfile::tempdir().expect("temp repo");
        guard.chdir(dir.path());
        git(&["init", "-q", "--template=", "-b", "main"]);
        let home = dir.path().join(".git/test-home");
        fs::create_dir(&home).unwrap();
        guard.set_env("HOME", &home);
        let git_dir = PathBuf::from(git(&["rev-parse", "--absolute-git-dir"]).trim());
        assert_eq!(
            fs::canonicalize(&git_dir).unwrap(),
            fs::canonicalize(dir.path().join(".git")).unwrap(),
            "fixture Git directory is outside its temporary repository"
        );
        let mut cmd = Command::new("git");
        cmd.args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn git fast-import");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(
                b"commit refs/heads/main\ncommitter Fixture <fixture@example.org> 100 +0000\ndata 4\nseed\nM 100644 inline README.md\ndata 4\nold\n\n",
            )
            .expect("write fast-import");
        let output = child.wait_with_output().expect("wait fast-import");
        assert!(
            output.status.success(),
            "seed test repo failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        dir
    }

    #[test]
    fn test_codex_argv_and_missing_trust() {
        let _cwd = ProcessGuard::acquire();
        for trusted in [false, true] {
            let (mut r, _tmp, out, diag) = test_runner();
            if trusted {
                fs::write(
                    r.state_dir().join(TRUST_FILE),
                    r#"{"/<session-flags>/config.toml:post_tool_use:0:0":"sha256:example"}"#,
                )
                .unwrap();
            }
            let db_path = r.db_path.to_string_lossy().into_owned();
            let config_path = r.config_path.to_string_lossy().into_owned();
            r.exec = Arc::new(move |spec, stdin, stdout, _stderr| {
                if trusted {
                    golden(&spec, "codex");
                } else {
                    let flags = spec.args.join("\n");
                    assert!(
                        !flags.contains("hooks.") && flags.contains("mcp_servers.swarmyard.args="),
                        "missing trust flags = {flags}"
                    );
                }
                for want_env in [
                    (crate::TOKEN_ENV.to_string(), "worker-token".to_string()),
                    (crate::DB_ENV.to_string(), db_path.clone()),
                    (crate::CONFIG_ENV.to_string(), config_path.clone()),
                ] {
                    assert!(
                        spec.env_overrides.contains(&want_env),
                        "missing child env {want_env:?} in {:?}",
                        spec.env_overrides
                    );
                }
                io::copy(stdin, stdout)?;
                Ok(ok_status())
            });

            let agent = worker_agent(1, "1", "openai", "sol", "gpt-6.2-sol");
            let args = vec!["exec".into(), "-m".into(), "gpt-6.2-sol".into()];
            r.run("worker-token", &agent, "codex", &args)
                .expect("codex run");
            assert_eq!(out.to_string_lossy(), "input");
            let warn = diag.to_string_lossy();
            if trusted {
                assert!(warn.is_empty(), "unexpected warning: {warn:?}");
            } else {
                assert!(
                    warn.contains("install-codex-trust") && warn.matches('\n').count() == 1,
                    "warning = {warn:?}"
                );
            }
        }
    }

    #[test]
    fn a_worker_gets_the_users_servers_unless_told_otherwise() {
        let mut guard = ProcessGuard::acquire();
        guard.remove_env("CLAUDE_CONFIG_DIR");
        let repo = test_repo(&mut guard);
        let home = repo.path().join(".git/test-home");
        fs::create_dir(home.join(".claude")).unwrap();
        fs::write(home.join(".claude.json"), r#"{"mcpServers":{"docs":{}}}"#).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            r#"{"permissions":{"defaultMode":"auto","allow":["mcp__docs"]}}"#,
        )
        .unwrap();

        guard.remove_env("CODEX_HOME");
        fs::create_dir(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/config.toml"),
            "[hooks.state.\"a.json:stop:0:0\"]\ntrusted_hash = \"sha256:a\"\n",
        )
        .unwrap();

        for user_mcp in [true, false] {
            let launch = |origin: &str, cli: &str, args: &[String]| {
                let (mut r, _tmp, _out, _diag) = test_runner();
                r.user_mcp = user_mcp;
                let seen = Arc::new(Mutex::new(Vec::new()));
                let keep = Arc::clone(&seen);
                r.exec = Arc::new(move |spec, _, _, _| {
                    *keep.lock().unwrap() = spec.args;
                    Ok(ok_status())
                });
                let agent = worker_agent(1, "1", origin, "m", "m-1");
                r.run("token", &agent, cli, args).unwrap();
                let left = (fs::read_dir(r.state_dir()).unwrap())
                    .filter(|e| e.as_ref().unwrap().path() != r.config_path)
                    .count();
                assert_eq!(left, 0, "left a file behind");
                seen.lock().unwrap().clone()
            };

            // The user's servers, settings and mode, unless the caller names one.
            let args = launch("anthropic", "claude", &[]);
            let has = |args: &[String], want: &str| args.iter().any(|a| a == want);
            assert_eq!(has(&args, "--strict-mcp-config"), !user_mcp);
            assert!(!has(&args, "--restricted") && !has(&args, "--tools"));
            assert!(args::last_value(&args, &["--permission-mode"]).is_none());
            let args = launch("anthropic", "claude", &["--permission-mode=plan".into()]);
            assert_eq!(
                args::last_value(&args, &["--permission-mode"]),
                Some("plan")
            );

            let args = launch("openai", "codex", &["exec".into()]);
            assert_eq!(has(&args, "--ignore-user-config"), !user_mcp);
            for mine in ["--ignore-rules", "-s", r#"approval_policy="never""#] {
                assert!(!has(&args, mine), "{mine}");
            }
            // The user's own hooks stay trusted.
            assert!(
                !args.iter().any(|a| a.starts_with("hooks.state")),
                "{args:?}"
            );
        }
    }

    #[test]
    fn test_agy_refuses_non_gemini_before_setup() {
        let (mut r, _tmp, _out, _diag) = test_runner();
        r.exec = Arc::new(|_, _, _, _| panic!("started agy"));
        let empty_agent = Agent {
            id: 0,
            run_id: 0,
            step: String::new(),
            role: String::new(),
            participant: Participant::default(),
            workspace: String::new(),
            workspace_identity: String::new(),
        };
        let cases: Vec<Vec<String>> = vec![
            vec![],
            vec!["--model".into()],
            vec!["--model".into(), "gpt-6".into()],
            vec!["--model=opus".into()],
            vec![
                "--model".into(),
                "gemini-neon".into(),
                "--model=sonnet".into(),
            ],
            vec!["-mclaude".into()],
            vec!["--".into(), "--model".into(), "gemini-neon".into()],
        ];
        for args in cases {
            assert!(
                r.run("worker", &empty_agent, "agy", &args).is_err(),
                "allowed agy {args:?}"
            );
        }
        assert!(
            !r.state_dir().join("worktrees").exists(),
            "created worktree parent on rejected model"
        );
    }

    #[test]
    fn an_agy_worker_succeeds_where_git_ignores_the_agents_folder() {
        let mut guard = ProcessGuard::acquire();
        for edits in [false, true] {
            let (mut r, _tmp, out, diag) = test_runner();
            let _repo = test_repo(&mut guard);
            fs::write(".gitignore", ".agents/\n").unwrap();
            fs::create_dir(".agents").unwrap();
            fs::write(".agents/tracked.md", "before\n").unwrap();
            git(&["add", ".gitignore"]);
            git(&["add", "-f", ".agents/tracked.md"]);
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "ignore the agents folder",
            ]);
            let agent = worker_agent(7, "1", "google", "neon-high", "gemini-4-neon-high");
            let checkout_holder = Arc::new(Mutex::new(PathBuf::new()));
            let checkout_ref = Arc::clone(&checkout_holder);
            r.exec = Arc::new(move |spec, _, stdout, _| {
                let checkout = spec.dir.clone().expect("agy dir");
                if edits {
                    fs::write(checkout.join("README.md"), "worker edit\n")?;
                    fs::write(checkout.join(".agents/tracked.md"), "after\n")?;
                    fs::write(checkout.join(".agents/ignored.md"), "scratch\n")?;
                }
                *checkout_ref.lock().unwrap() = checkout;
                writeln!(
                    stdout,
                    r#"{{"event":"result","result":{{"status":"SUCCESS","response":"done"}}}}"#
                )?;
                Ok(ok_status())
            });

            let res = r.run("step-token", &agent, "agy", &[]);
            assert!(res.is_ok(), "{res:?} {}", diag.to_string_lossy());
            let output = out.to_string_lossy();
            let answer = "{\"status\":\"SUCCESS\",\"response\":\"done\"}\n";
            let patch = output.strip_prefix(answer).expect("the answer first");
            if edits {
                assert_eq!(patch.matches("diff --git").count(), 2, "{patch}");
                assert!(patch.contains("+worker edit") && patch.contains("+after"));
            } else {
                assert_eq!(patch, "");
            }
            assert!(!checkout_holder.lock().unwrap().exists());
        }
    }

    #[test]
    fn a_failed_diff_is_told_apart_from_a_failed_agy_worker() {
        let mut guard = ProcessGuard::acquire();
        let (mut r, _tmp, out, diag) = test_runner();
        let _repo = test_repo(&mut guard);
        let agent = worker_agent(7, "1", "google", "neon-high", "gemini-4-neon-high");
        r.exec = Arc::new(move |spec, _, stdout, _| {
            // Git can no longer read the checkout.
            fs::remove_file(spec.dir.expect("agy dir").join(".git"))?;
            writeln!(
                stdout,
                r#"{{"event":"result","result":{{"status":"SUCCESS","response":"done"}}}}"#
            )?;
            Ok(ok_status())
        });
        let err = r.run("step-token", &agent, "agy", &[]).unwrap_err();
        assert!(
            err.to_string().starts_with("the agy worker finished"),
            "{err}"
        );
        assert!(out.to_string_lossy().contains("\"response\":\"done\""));
        assert!(diag.to_string_lossy().contains("agy worktree kept at "));
    }

    #[test]
    fn test_agy_argv_worktree_and_diff() {
        let mut guard = ProcessGuard::acquire();
        for success in [true, false] {
            let (mut r, _tmp, out, diag) = test_runner();
            let _repo = test_repo(&mut guard);
            let agent = worker_agent(7, "1", "google", "neon-high", "gemini-4-neon-high");
            let token = "step-token-1";
            let state_dir = r.state_dir();
            let checkout_holder = Arc::new(Mutex::new(PathBuf::new()));
            let checkout_ref = Arc::clone(&checkout_holder);

            r.exec = Arc::new(move |spec, stdin, stdout, stderr| {
                let checkout = spec.dir.clone().expect("agy dir");
                *checkout_ref.lock().unwrap() = checkout.clone();
                golden(&spec, "agy");
                let prefix = state_dir.join("worktrees").join("7-1-");
                assert!(
                    checkout
                        .to_string_lossy()
                        .starts_with(prefix.to_string_lossy().as_ref()),
                    "unexpected checkout {checkout:?}"
                );
                assert!(
                    spec.env_overrides
                        .contains(&(crate::TOKEN_ENV.into(), token.into())),
                    "missing child token"
                );

                for (file, want) in [
                    (
                        ".agents/hooks.json",
                        r#"{"swarmyard":{"PostToolUse":[{"hooks":[{"command":"/opt/bin/swarmyard hook agy","type":"command"}],"matcher":"*"}]},
                            "swarmyard-no-agents":{"PreToolUse":[{"hooks":[{"command":"/opt/bin/swarmyard hook deny","type":"command"}],
                            "matcher":"^(invoke_subagent|define_subagent|manage_subagents|browser_subagent|run_workflow|schedule|swarm)$"}]}}"#,
                    ),
                    (
                        ".agents/plugins/swarmyard/mcp_config.json",
                        r#"{"mcpServers":{"swarmyard":{"args":["serve"],"command":"/opt/bin/swarmyard"}}}"#,
                    ),
                ] {
                    let raw = fs::read_to_string(checkout.join(file)).expect("read generated");
                    let got: Value = serde_json::from_str(&raw).unwrap();
                    let want_val: Value = serde_json::from_str(want).unwrap();
                    assert_eq!(got, want_val, "mismatch in {file}");
                }

                let manifest: Value = serde_json::from_str(
                    &fs::read_to_string(checkout.join(".agents/plugins/swarmyard/plugin.json"))
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(manifest["name"], "swarmyard");

                let skill =
                    fs::read_to_string(checkout.join(AGY_PLUGIN).join(crate::skills::SKILL_PATH))
                        .unwrap();
                assert_eq!(skill, skill_content());

                let mut stdin_bytes = Vec::new();
                stdin.read_to_end(&mut stdin_bytes)?;
                let ev: Value = serde_json::from_slice(&stdin_bytes).unwrap();
                assert_eq!(ev["event"], "user");
                assert_eq!(ev["message"]["content"], "input");

                writeln!(stdout, r#"{{"event":"init","init":{{}}}}"#)?;
                writeln!(
                    stdout,
                    r#"{{"event":"result","result":{{"status":"SUCCESS","response":"worker output"}}}}"#
                )?;
                writeln!(stderr, "worker diagnostics")?;

                for name in ["README.md", "new file.go"] {
                    fs::write(checkout.join(name), b"worker edit\n")?;
                }
                if success {
                    Ok(ok_status())
                } else {
                    Ok(exit_code_status(19))
                }
            });

            let res = r.run(
                token,
                &agent,
                "agy",
                &["--model".into(), "gemini-4-neon-high".into()],
            );
            if success {
                assert!(res.is_ok(), "unexpected error: {res:?}");
            } else {
                assert!(
                    matches!(res, Err(RunnerError::Exit { status, .. }) if status.code() == Some(19)),
                    "expected exit 19, got {res:?}"
                );
            }

            let output = out.to_string_lossy();
            assert!(
                output.starts_with(
                    "{\"status\":\"SUCCESS\",\"response\":\"worker output\"}\ndiff --git"
                ) && output.contains("-old\n+worker edit")
                    && output.contains("new file.go")
                    && !output.contains(".agents/"),
                "output = {output}"
            );
            let err_str = diag.to_string_lossy();
            assert!(
                err_str.starts_with("worker diagnostics\n"),
                "stderr = {err_str}"
            );

            let checkout = checkout_holder.lock().unwrap().clone();
            if success {
                assert!(!checkout.exists(), "worktree should be removed");
            } else {
                assert!(
                    checkout.exists() && err_str.contains(&checkout.to_string_lossy().into_owned()),
                    "worktree should be kept and logged: {err_str}"
                );
            }

            let list = git(&["worktree", "list", "--porcelain"]);
            let base = checkout.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(list.contains(&base), !success, "worktree list = {list}");
        }
    }

    #[test]
    fn an_agy_worker_is_counted_and_its_output_stays_the_result_alone() {
        use tokens::{Coverage, samples};
        let mut guard = ProcessGuard::acquire();
        let _repo = test_repo(&mut guard);
        for (sample, works) in [(samples::AGY_FINISHED, true), (samples::AGY_STOPPED, false)] {
            let (mut r, _tmp, out, _diag) = test_runner();
            r.exec = Arc::new(move |_, _, stdout, _| {
                stdout.write_all(sample.as_bytes())?;
                Ok(ok_status())
            });
            let agent = worker_agent(1, "1", "google", "x", "gemini-x");
            assert_eq!(r.run("worker-token", &agent, "agy", &[]).is_ok(), works);
            let last = sample.lines().last().unwrap();
            let result = last
                .strip_prefix(r#"{"event": "result", "result": "#)
                .unwrap();
            let result = result.strip_suffix('}').unwrap();
            assert_eq!(out.to_string_lossy(), format!("{result}\n"));
            assert_eq!(r.tokens.coverage(), Coverage::Complete);
        }
    }

    #[test]
    fn an_empty_agy_answer_after_a_refusal_is_a_failure() {
        let mut guard = ProcessGuard::acquire();
        let (mut r, _tmp, out, _diag) = test_runner();
        let _repo = test_repo(&mut guard);
        r.exec = Arc::new(|_, _, stdout, _| {
            writeln!(
                stdout,
                r#"{{"event":"result","result":{{"status":"SUCCESS","response":"","denied_actions":[{{"action":"mcp"}}]}}}}"#
            )?;
            Ok(ok_status())
        });
        let agent = worker_agent(8, "1", "google", "neon-high", "gemini-4-neon-high");
        let err = r.run("token", &agent, "agy", &[]).unwrap_err().to_string();
        assert!(err.contains("after it was refused: mcp"), "{err}");
        assert!(out.to_string_lossy().contains("denied_actions"));
    }

    #[test]
    fn agy_gets_every_added_folder_as_an_absolute_path() {
        let mut guard = ProcessGuard::acquire();
        let (mut r, _tmp, _out, _diag) = test_runner();
        let repo = test_repo(&mut guard);
        let rel_dir = repo.path().join("extra-docs");
        fs::create_dir(&rel_dir).unwrap();
        let agent = worker_agent(9, "2", "google", "neon-high", "gemini-4-neon-high");

        let captured_args = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_ref = Arc::clone(&captured_args);

        r.exec = Arc::new(move |spec, _stdin, stdout, _stderr| {
            *captured_ref.lock().unwrap() = spec.args.clone();
            writeln!(
                stdout,
                r#"{{"event":"result","result":{{"status":"SUCCESS","response":"ok"}}}}"#
            )?;
            Ok(ok_status())
        });

        r.run(
            "tok",
            &agent,
            "agy",
            &[
                "--model".into(),
                "gemini-4-neon-high".into(),
                "--add-dir".into(),
                "/tmp/ref-a".into(),
                "--add-dir=/tmp/ref-b/".into(),
                "--add-dir".into(),
                "extra-docs".into(),
            ],
        )
        .expect("agy run with --add-dir");

        let args = captured_args.lock().unwrap();
        let settings_idx = args
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings flag");
        let settings: Value = serde_json::from_str(&args[settings_idx + 1]).unwrap();
        let allow: Vec<String> = settings["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();

        assert!(allow.contains(&"mcp(swarmyard_swarmyard/join)".to_string()));
        assert!(allow.contains(&"mcp(swarmyard/join)".to_string()));
        assert!(allow.contains(&"read_file(*)".to_string()));
        let dirs: Vec<&str> = (args.windows(2))
            .filter(|pair| pair[0] == "--add-dir")
            .map(|pair| pair[1].as_str())
            .collect();
        let relative = std::env::current_dir().unwrap().join("extra-docs");
        assert_eq!(
            dirs,
            ["/tmp/ref-a", "/tmp/ref-b", relative.to_str().unwrap()]
        );
    }

    #[test]
    fn test_claude_argv_and_env() {
        let _cwd = ProcessGuard::acquire();
        let (mut r, _tmp, out, diag) = test_runner();
        let db_path = r.db_path.to_string_lossy().into_owned();
        let config_path = r.config_path.to_string_lossy().into_owned();
        r.exec = Arc::new(move |spec, stdin, stdout, _stderr| {
            golden(&spec, "claude");
            assert!(
                spec.dir.is_none(),
                "expected caller cwd, got {:?}",
                spec.dir
            );
            for want_env in [
                (crate::TOKEN_ENV.to_string(), "worker-token".to_string()),
                (crate::DB_ENV.to_string(), db_path.clone()),
                (crate::CONFIG_ENV.to_string(), config_path.clone()),
            ] {
                assert!(spec.env_overrides.contains(&want_env));
                for key in PAID_API_ENV {
                    assert!(spec.env_removals.iter().any(|k| k == key), "{key}");
                }
            }
            io::copy(stdin, stdout)?;
            Ok(ok_status())
        });

        let claude_agent = worker_agent(1, "1", "anthropic", "sonnet", "sonnet");
        let codex_agent = worker_agent(1, "2", "openai", "sol", "gpt-6.2-sol");

        assert!(r.run("worker-token", &codex_agent, "claude", &[]).is_err());
        assert!(
            r.run("worker-token", &claude_agent, "codex", &["exec".into()])
                .is_err()
        );

        r.run(
            "worker-token",
            &claude_agent,
            "claude",
            &[
                "--model".into(),
                "sonnet".into(),
                "--effort".into(),
                "high".into(),
                "--permission-mode=acceptEdits".into(),
                "--allowedTools".into(),
                "Read,Edit".into(),
            ],
        )
        .expect("claude run");
        assert_eq!(out.to_string_lossy(), "input");
        assert!(diag.to_string_lossy().is_empty());
    }

    /// Runs a worker against a recorder and returns its arguments and its input.
    fn record(cli: &str, origin: &str, args: &[&str]) -> (Vec<String>, String) {
        let (mut r, _tmp, _out, _diag) = test_runner();
        let seen = Arc::new(Mutex::new((Vec::new(), String::new())));
        let recorder = Arc::clone(&seen);
        r.exec = Arc::new(move |spec, stdin, stdout, _stderr| {
            let mut input = String::new();
            stdin.read_to_string(&mut input)?;
            *recorder.lock().unwrap() = (spec.args, input);
            writeln!(
                stdout,
                r#"{{"event":"result","result":{{"status":"SUCCESS"}}}}"#
            )?;
            Ok(ok_status())
        });
        let model = if cli == "agy" { "gemini-x" } else { "x" };
        let agent = worker_agent(1, "1", origin, "x", model);
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        r.run("worker-token", &agent, cli, &args)
            .unwrap_or_else(|e| panic!("{cli}: {e}"));
        drop(r);
        Arc::try_unwrap(seen).unwrap().into_inner().unwrap()
    }

    #[test]
    fn every_worker_gets_the_instructions_of_the_project_it_works_in() {
        let mut guard = ProcessGuard::acquire();
        let repo = test_repo(&mut guard);
        fs::write(repo.path().join("AGENTS.md"), "committed rules\n").unwrap();
        git(&["add", "AGENTS.md"]);
        git(&[
            "-c",
            "user.name=x",
            "-c",
            "user.email=x@localhost",
            "commit",
            "-qm",
            "x",
        ]);
        let (_, input) = record("claude", "anthropic", &[]);
        assert!(input.starts_with("input\n") && input.contains("\ncommitted rules\n"));
        // It reads what agy will see: the checkout, not the folder next to it.
        fs::write(repo.path().join("AGENTS.md"), "edited rules\n").unwrap();
        let (_, input) = record("agy", "google", &[]);
        let event: Value = serde_json::from_str(&input).unwrap();
        let prompt = event["message"]["content"].as_str().unwrap();
        assert!(prompt.starts_with("input\n") && prompt.contains("\ncommitted rules\n"));

        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("CLAUDE.md"), "other rules\n").unwrap();
        let dir = other.path().to_str().unwrap();
        for flag in ["-C", "--cd"] {
            let (_, input) = record("codex", "openai", &["exec", flag, dir]);
            assert!(input.starts_with("input\n") && input.contains("\nother rules\n"));
        }
    }

    #[test]
    fn an_agy_worker_loses_the_users_other_servers() {
        let mut guard = ProcessGuard::acquire();
        let repo = test_repo(&mut guard);
        let config = repo.path().join(".git/test-home/.gemini/config");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("mcp_config.json"),
            r#"{"mcpServers":{"swarmyard":{},"mail":{}}}"#,
        )
        .unwrap();
        let user = repo
            .path()
            .join(".git/test-home")
            .join(crate::install::AGY_SETTINGS);
        fs::create_dir_all(user.parent().unwrap()).unwrap();
        fs::write(
            user,
            r#"{"permissions":{"allow":["command(ls)","write_file(/notes)","mcp(mail/*)"]}}"#,
        )
        .unwrap();
        let (args, _) = record("agy", "google", &[]);
        let settings = args::last_value(&args, &["--settings"]).unwrap();
        let settings: Value = serde_json::from_str(settings).unwrap();
        assert_eq!(
            settings["permissions"]["deny"],
            serde_json::json!(["mcp(mail/*)"])
        );
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        let has = |rule: &str| allow.contains(&serde_json::json!(rule));
        assert!(has("command(ls)") && has("write_file(/notes)"));
        assert!(!has("mcp(mail/*)"));
    }

    #[cfg(unix)]
    #[test]
    fn an_agy_worktree_does_not_run_the_projects_hooks() {
        let mut guard = ProcessGuard::acquire();
        let repo = test_repo(&mut guard);
        let marker = repo.path().join(".git/marker");
        let hook = repo.path().join("hooks/post-checkout");
        fs::create_dir(repo.path().join("hooks")).unwrap();
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        test_support::make_runnable(&hook);
        git(&[
            "config",
            "core.hooksPath",
            hook.parent().unwrap().to_str().unwrap(),
        ]);

        record("agy", "google", &[]);
        assert!(!marker.exists());
        let control = repo.path().join(".git/control");
        git(&[
            "worktree",
            "add",
            "-q",
            "--detach",
            control.to_str().unwrap(),
        ]);
        assert!(marker.exists(), "the trap does not work");
    }

    #[test]
    fn a_worker_does_not_inherit_the_session_that_started_it() {
        let mut guard = ProcessGuard::acquire();
        guard.set_env("CLAUDE_CODE_MESSAGING_TOKEN", "secret");
        guard.set_env("GIT_DIR", "/elsewhere");
        guard.set_env("CLAUDE_CONFIG_DIR", "/kept");
        let removed = lockdown::exec_env_removals();
        for key in [
            "CLAUDECODE",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "GIT_DIR",
            "OPENAI_API_KEY",
        ] {
            assert!(removed.iter().any(|k| k == key), "{key}");
        }
        // Without it, Claude would not find the subscription.
        assert!(!removed.iter().any(|k| k == "CLAUDE_CONFIG_DIR"));
    }

    #[test]
    fn test_fixture_ignores_git_environment() {
        let mut guard = ProcessGuard::acquire();
        let external = tempfile::tempdir().unwrap();
        guard.set_env("GIT_DIR", external.path());
        guard.set_env("GIT_WORK_TREE", external.path());
        guard.set_env("GIT_INDEX_FILE", external.path().join("index"));
        let _repo = test_repo(&mut guard);
        let entries: Vec<_> = fs::read_dir(external.path()).unwrap().collect();
        assert!(
            entries.is_empty(),
            "fixture touched the external directory: {entries:?}"
        );
    }
}
