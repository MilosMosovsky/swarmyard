//! One worker of a swarm: a CLI started without anybody present, watched until
//! it ends, and its answer in one form for all CLIs.
//!
//! The engine sees only [`Workers`], so its tests need no CLI.

use crate::installed;
use crate::providers::{self, Provider};
use crate::runner::acp;
use crate::runner::agy::{AgySetup, configure_agy, mailbox_rules, resolve_add_dir};
use crate::runner::agystream::{AGY_STREAM_ARGS, agy_input, agy_result};
use crate::runner::args::is_agy_model;
use crate::runner::codex::{TRUST_FILE, codex_mailbox};
use crate::runner::instructions::Instructions;
use crate::runner::lockdown::{
    AGY_AGENT_TOOLS, AGY_LOCK, CLAUDE_AGENT_TOOLS, CODEX_LOCK, agy_settings, claude_lock,
    exec_env_removals, home_dir,
};
use crate::runner::opencode::{self, LocalServer, Pulse};
use crate::runner::tokens::{Meter, Tokens};
use crate::runner::user_mcp::AgyRules;
use crate::runner::{RunnerError, TempDir};
use crate::server::{AGENT_TOOL_NAMES, hub_tool_names};
use crate::supervise::{Chunk, GRACE, Group, drain, read_output};
pub use crate::supervise::{ProcessId, end_leftover};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const WORKER_DEADLINE: Duration = Duration::from_secs(30 * 60);
const TICK: Duration = Duration::from_millis(50);
/// How often to look for processes that left the worker's group.
const FOLLOW: Duration = Duration::from_secs(1);
/// One event holds at most one tool result or the answer. More is an error.
pub(super) const LONGEST_EVENT: usize = 32 * 1024 * 1024;
const STDERR_TAIL: usize = 16 * 1024;
/// The folder for temporary files of a Codex worker, and its commands' home.
const CODEX_TEMP: &str = "tmp";
/// A worker is gone after two signals. One that the system cannot end must not
/// hold up whoever waits for it.
const STOP_LIMIT: Duration = Duration::from_secs(15);
/// In characters.
const REASON: usize = 600;
const HIDDEN: &str = "[token]";

/// What a swarm worker may do with Swarmyard: use the mailbox and ask for a second
/// opinion, which has a limit for the whole run. It cannot close the run.
pub(super) const MAILBOX: [&str; 5] = ["join", "post", "inbox", "advise", "advice"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cli {
    Claude,
    Codex,
    Agy,
    Grok,
    /// Runs a model on this computer.
    OpenCode,
}

impl Cli {
    fn provider(self) -> &'static Provider {
        match self {
            Self::Claude => &providers::CLAUDE,
            Self::Codex => &providers::CODEX,
            Self::Agy => &providers::ANTIGRAVITY,
            Self::Grok => &providers::GROK,
            Self::OpenCode => &providers::OPENCODE,
        }
    }

    /// The name of the program.
    pub fn name(self) -> &'static str {
        let Provider { program, .. } = self.provider();
        program
    }

    pub fn from_provider(provider: &str) -> Option<Self> {
        [
            Self::Claude,
            Self::Codex,
            Self::Agy,
            Self::Grok,
            Self::OpenCode,
        ]
        .into_iter()
        .find(|c| c.provider().supported && c.provider().name == provider)
    }

    pub(super) fn product(self) -> &'static str {
        self.provider().product
    }
}

/// How much a worker may touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Only read. With `commands`, those may write build files into the
    /// worker's directory, so give such a worker a directory of its own.
    Read,
    /// Also change files in its directory.
    Edit,
}

#[derive(Clone)]
pub struct WorkerSpec {
    pub cli: Cli,
    pub cli_model_id: String,
    /// Ignored for agy, whose model ID contains it, and for OpenCode, which has none.
    pub effort: String,
    /// Local server for OpenCode.
    pub server: Option<LocalServer>,
    pub access: Access,
    /// The worker's own copy of the project, which it may read.
    pub top: PathBuf,
    /// Where in it the worker starts, and the part it may write to. For agy,
    /// files are written to `.agents` in it, and taken out when it ends.
    pub dir: PathBuf,
    /// Only the plan can authorize a command. Empty outside a swarm.
    pub checks: Vec<String>,
    /// Sent on stdin, followed by `instructions`.
    pub prompt: String,
    /// The project's own, as the user has them. Never those in `dir`, which
    /// another worker may have written.
    pub instructions: Option<Instructions>,
    /// Given only through the environment, and removed from everything we return.
    pub token: String,
    pub schema: Option<Value>,
    pub deadline: Duration,
}

impl fmt::Debug for WorkerSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the token, and not the prompt, whose first line contains it.
        f.debug_struct("WorkerSpec")
            .field("cli", &self.cli)
            .field("cli_model_id", &self.cli_model_id)
            .field("effort", &self.effort)
            .field("server", &self.server)
            .field("access", &self.access)
            .field("top", &self.top)
            .field("dir", &self.dir)
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorkerEnd {
    /// `structured` is valid JSON, but nobody checked it against the schema.
    Done {
        text: String,
        structured: Option<Value>,
    },
    Failed {
        reason: String,
    },
    TimedOut,
    Stopped,
}

pub trait Workers: Send + Sync {
    fn start(&self, spec: WorkerSpec) -> Result<Box<dyn RunningWorker>, String>;
}

/// Dropping it stops the worker.
pub trait RunningWorker: Send {
    /// What to save, so that [`end_leftover`] can end it after a crash.
    fn process(&self) -> Option<ProcessId>;
    /// `None` means it still runs. After the end, it returns the same each time.
    fn wait(&mut self, at_most: Duration) -> Option<WorkerEnd>;
    /// Ends the worker and everything it started, and returns when they are gone
    /// or when they cannot be ended.
    fn stop(&mut self);
    /// What it has used so far. Once [`wait`](Self::wait) returned an end, of
    /// whatever kind, nothing is added any more.
    fn tokens(&self) -> Tokens {
        Tokens::default()
    }
}

/// Whether a plan may have this check: one program with plain arguments.
/// Anything a shell would interpret could turn it into another command.
pub fn check_command(command: &str) -> Result<(), String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || " ._/:=@,+-".contains(c);
    let starts_well = command
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || "./".contains(c));
    if !starts_well || command.len() > 200 || command.ends_with(' ') || !command.chars().all(plain)
    {
        return Err(format!(
            "{command:?} is not a plain command such as \"cargo test --all\""
        ));
    }
    Ok(())
}

/// The real workers.
#[derive(Debug, Clone)]
pub struct CliWorkers {
    /// This program, for the mailbox.
    pub binary: PathBuf,
    pub db_path: PathBuf,
    pub config_path: PathBuf,
    /// Where to look for the CLIs when it is not this process's `PATH`: an app
    /// started from the Finder has a very short one.
    pub search_path: Option<OsString>,
}

impl Workers for CliWorkers {
    fn start(&self, spec: WorkerSpec) -> Result<Box<dyn RunningWorker>, String> {
        self.launch(spec)
            .map(|worker| Box::new(worker) as Box<dyn RunningWorker>)
            .map_err(|e| e.to_string())
    }
}

impl CliWorkers {
    fn launch(&self, mut spec: WorkerSpec) -> Result<CliWorker, RunnerError> {
        check(&spec)?;
        let path = self
            .search_path
            .clone()
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let mut program = find_program(spec.cli, &path)?;
        let local = &crate::providers::OPENCODE;
        if spec.cli == Cli::OpenCode && !crate::detect::version_allows(local, &program, &path) {
            return Err(RunnerError::Invalid(format!(
                "this version of {} is not supported: install {} or later, below {}",
                local.product,
                local.min_version.unwrap_or_default(),
                local.unsupported_from.unwrap_or_default(),
            )));
        }
        if spec.cli == Cli::Grok {
            // A token can outlive the account on which the plan was made.
            let readings = crate::store::Store::open_read_only_or_empty(&self.db_path)
                .and_then(|store| store.view(|tx| tx.latest_readings()))
                .map_err(|e| RunnerError::Invalid(format!("check Grok account: {e}")))?;
            if let Some(r) = readings.get(spec.cli.provider().name)
                && r.status == crate::provider::ReadingStatus::Unavailable
            {
                return Err(RunnerError::Invalid(r.err.clone()));
            }
        }

        // Claude takes no path over 32 characters for this. Its commands would
        // get a folder that all its sessions share.
        let (parent, prefix) = match spec.cli {
            Cli::Claude => (PathBuf::from("/tmp"), "pace-"),
            Cli::Codex | Cli::Agy | Cli::Grok | Cli::OpenCode => {
                (std::env::temp_dir(), "swarmyard-worker-")
            }
        };
        let scratch = TempDir::new_in(&parent.canonicalize()?, prefix)?;
        let mut input = std::mem::take(&mut spec.prompt).into_bytes();
        if let Some(instructions) = &spec.instructions {
            instructions.add_to(&mut input);
        }
        let mut agy_setup = None;
        let (args, mut reader) = match spec.cli {
            Cli::Claude => self.claude(&spec, scratch.path())?,
            Cli::Codex => {
                program = program.canonicalize()?;
                self.codex(&spec, scratch.path())?
            }
            Cli::Agy => {
                let (args, reader, setup) = self.agy(&spec)?;
                agy_setup = Some(setup);
                (args, reader)
            }
            Cli::Grok => {
                let session = acp::Session::grok(self, &spec, &input)?;
                (
                    acp::args(spec.access, other_tools()),
                    Reader::Acp(Box::new(session)),
                )
            }
            Cli::OpenCode => {
                let session = acp::Session::opencode(self, &spec, &input)?;
                (opencode::args(), Reader::Acp(Box::new(session)))
            }
        };
        if spec.cli == Cli::Agy {
            input = agy_input(&input)?;
        }

        let command = || {
            let mut cmd = Command::new(&program);
            cmd.current_dir(&spec.dir).env("PATH", &path);
            for key in exec_env_removals() {
                cmd.env_remove(key);
            }
            cmd
        };
        let mut cmd = match spec.cli {
            Cli::Grok => acp::command(command, scratch.path(), &spec)?,
            Cli::OpenCode => opencode::command(&program, &path, scratch.path(), &spec)?,
            cli => {
                let mut cmd = command();
                cmd.env(crate::TOKEN_ENV, &spec.token)
                    .env(crate::DB_ENV, &self.db_path)
                    .env(crate::CONFIG_ENV, &self.config_path);
                if cli == Cli::Claude {
                    cmd.env("CLAUDE_CODE_TMPDIR", scratch.path());
                } else if cli == Cli::Codex {
                    cmd.env("TMPDIR", scratch.path().join(CODEX_TEMP));
                } else {
                    cmd.env("TMPDIR", scratch.path());
                }
                cmd
            }
        };
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let pulse = match spec.cli {
            Cli::OpenCode => Some(Pulse::start(opencode::server(&spec)?)?),
            _ => None,
        };
        let group = Group::new(GRACE)?;
        let mut child = group.spawn(&mut cmd).map_err(|e| {
            RunnerError::Invalid(format!("{} could not be started: {e}", spec.cli.product()))
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Reader::Acp(session) = &mut reader {
                session.start(stdin);
            } else {
                thread::spawn(move || {
                    let _ = stdin.write_all(&input);
                });
            }
        }

        let process = group.id();
        let shared = Arc::new(Shared::default());
        let watch = Watch {
            output: read_output(&mut child),
            child,
            group,
            lines: Lines {
                line: Vec::new(),
                meter: Meter::new(spec.cli, &spec.cli_model_id),
                shared: Arc::clone(&shared),
            },
            reader,
            pulse,
            schema: spec.schema.is_some(),
            token: spec.token,
            until: Instant::now() + spec.deadline,
            shared: Arc::clone(&shared),
            agy_setup,
            _scratch: scratch,
        };
        thread::spawn(move || watch.run());
        Ok(CliWorker { process, shared })
    }

    /// Claude as the user has set it up, with their settings, servers and
    /// permission mode. Only our server, its hook and the answer's form are added,
    /// and agents and the coordinator's tools are taken away.
    fn claude(
        &self,
        spec: &WorkerSpec,
        _scratch: &Path,
    ) -> Result<(Vec<String>, Reader), RunnerError> {
        let mailbox = |tool: &str| format!("mcp__swarmyard__{tool}");
        let mut args: Vec<String> = [
            "-p",
            "--model",
            &spec.cli_model_id,
            "--effort",
            &spec.effort,
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
        ]
        .map(String::from)
        .to_vec();
        for tool in MAILBOX {
            args.extend(["--allowedTools".into(), mailbox(tool)]);
        }
        let refused = (other_tools().into_iter().map(|t| mailbox(&t)))
            .chain(CLAUDE_AGENT_TOOLS.iter().map(|t| (*t).to_string()));
        for tool in refused {
            args.extend(["--disallowedTools".into(), tool]);
        }
        if let Some(schema) = &spec.schema {
            args.extend(["--json-schema".into(), schema.to_string()]);
        }
        if spec.top != spec.dir {
            args.extend(["--add-dir".into(), spec.top.to_string_lossy().into()]);
        }
        args.extend(claude_lock(&self.binary));
        Ok((
            args,
            Reader::Claude {
                checked: false,
                result: None,
            },
        ))
    }

    /// Codex as the user has set it up: their config, sandbox and approvals.
    /// Only our server, the answer's form and the effort are added, and agents
    /// are switched off.
    fn codex(
        &self,
        spec: &WorkerSpec,
        scratch: &Path,
    ) -> Result<(Vec<String>, Reader), RunnerError> {
        fs::create_dir(scratch.join(CODEX_TEMP))?;
        let mut args: Vec<String> = [
            "exec",
            "-m",
            &spec.cli_model_id,
            "-c",
            r#"model_provider="openai""#,
            "-c",
            &format!("model_reasoning_effort=\"{}\"", spec.effort),
            "--json",
            "--ephemeral",
            "--skip-git-repo-check",
        ]
        .map(String::from)
        .to_vec();
        args.extend(CODEX_LOCK.iter().map(|s| (*s).to_string()));
        if let Some(schema) = &spec.schema {
            let file = scratch.join("schema.json");
            fs::write(&file, schema.to_string())?;
            args.extend(["--output-schema".into(), file.to_string_lossy().into()]);
        }
        let state = self.db_path.parent().unwrap_or(Path::new("."));
        // Without the trusted hook, messages wait until the worker asks for them.
        let (mailbox, _trusted) = codex_mailbox(&self.binary, &state.join(TRUST_FILE), &[])?;
        args.extend(mailbox);
        args.extend([
            "-c".into(),
            format!("mcp_servers.swarmyard.enabled_tools={}", json!(MAILBOX)),
            "-".into(),
        ]);
        Ok((
            args,
            Reader::Codex {
                answer: None,
                error: None,
            },
        ))
    }

    /// Antigravity as the user has set it up. Only our server and hooks are
    /// added, and agents and the coordinator's tools are taken away.
    fn agy(&self, spec: &WorkerSpec) -> Result<(Vec<String>, Reader, AgySetup), RunnerError> {
        let mut rules = AgyRules::of_user(&home_dir()?)?;
        rules
            .allow
            .extend(mailbox_rules(&MAILBOX.map(String::from)));
        rules.deny.extend(mailbox_rules(&other_tools()));
        let top = (spec.top != spec.dir).then(|| resolve_add_dir(&spec.top.to_string_lossy()));
        let mut args = vec!["--model".to_string(), spec.cli_model_id.clone()];
        args.extend(AGY_LOCK.iter().map(|s| (*s).to_string()));
        args.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
        args.extend([
            // Its own limit is a few minutes. Ours comes first.
            "--print-timeout".into(),
            format!("{}s", spec.deadline.as_secs() + 60),
            "--settings".into(),
            agy_settings(&rules).to_string(),
        ]);
        if let Some(top) = top {
            args.extend(["--add-dir".into(), top]);
        }
        if let Some(schema) = &spec.schema {
            args.extend(["--json-schema".into(), schema.to_string()]);
        }
        let reader = Reader::Agy {
            checked: false,
            result: None,
        };
        let edit_top = (spec.access == Access::Edit).then_some(spec.top.as_path());
        let setup = configure_agy(&self.binary, &spec.dir, AGY_AGENT_TOOLS, edit_top)?;
        Ok((args, reader, setup))
    }
}

/// Every other tool our server offers to a worker, and those that start agents. The
/// server refuses these to a worker, but the user's own settings may allow them.
fn other_tools() -> Vec<String> {
    hub_tool_names()
        .into_iter()
        .chain(
            ["status"]
                .iter()
                .chain(AGENT_TOOL_NAMES)
                .map(|t| (*t).to_string()),
        )
        .filter(|tool| !MAILBOX.contains(&tool.as_str()))
        .collect()
}

pub(crate) fn check(spec: &WorkerSpec) -> Result<(), RunnerError> {
    let refuse = |why: &str| Err(RunnerError::Invalid(why.into()));
    let model = &spec.cli_model_id;
    if model.is_empty() || model.starts_with('-') {
        return refuse("a worker needs a model");
    }
    if spec.token.is_empty() {
        return refuse("a worker needs a token");
    }
    if !spec.dir.is_absolute() || !spec.dir.is_dir() || !spec.dir.starts_with(&spec.top) {
        return refuse("a worker needs a directory of its own");
    }
    if spec.cli == Cli::Agy {
        if !is_agy_model(model) {
            return refuse("Antigravity runs only gemini-* models");
        }
    } else if spec.cli != Cli::OpenCode
        && !spec.cli.provider().efforts.contains(&spec.effort.as_str())
    {
        return refuse("unsupported worker effort");
    }
    if spec.access == Access::Edit && !crate::eligibility::can_edit(spec.cli.provider().name) {
        return refuse(&format!(
            "{} takes no step that edits files",
            spec.cli.product()
        ));
    }
    if spec.cli == Cli::OpenCode {
        opencode::server(spec)?;
    }
    Ok(())
}

fn find_program(cli: Cli, path: &OsString) -> Result<PathBuf, RunnerError> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    installed::find_command(&dirs, cli.name()).ok_or_else(|| {
        let (product, name) = (cli.product(), cli.name());
        RunnerError::Invalid(format!(
            "{product}: `{name}` is not installed, or not on PATH"
        ))
    })
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// Final before `end` is set.
    tokens: Mutex<Tokens>,
    end: Mutex<Option<WorkerEnd>>,
    ended: Condvar,
}

impl Shared {
    fn end(&self) -> MutexGuard<'_, Option<WorkerEnd>> {
        self.end.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tokens(&self) -> MutexGuard<'_, Tokens> {
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct CliWorker {
    process: ProcessId,
    shared: Arc<Shared>,
}

impl RunningWorker for CliWorker {
    fn process(&self) -> Option<ProcessId> {
        Some(self.process)
    }

    fn wait(&mut self, at_most: Duration) -> Option<WorkerEnd> {
        let (end, _) = self
            .shared
            .ended
            .wait_timeout_while(self.shared.end(), at_most, |end| end.is_none())
            .unwrap_or_else(|e| e.into_inner());
        end.clone()
    }

    fn stop(&mut self) {
        self.stop_within(STOP_LIMIT);
    }

    fn tokens(&self) -> Tokens {
        self.shared.tokens().clone()
    }
}

impl CliWorker {
    fn stop_within(&mut self, at_most: Duration) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.wait(at_most);
    }
}

impl Drop for CliWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Owns the processes of one worker, on a thread of its own.
struct Watch {
    group: Group,
    child: Child,
    output: Receiver<Chunk>,
    lines: Lines,
    reader: Reader,
    /// Watches the server of a local model.
    pulse: Option<Pulse>,
    schema: bool,
    token: String,
    until: Instant,
    shared: Arc<Shared>,
    /// Our files in the worker's folder.
    agy_setup: Option<AgySetup>,
    /// Holds files the CLI reads. Deleted at the end.
    _scratch: TempDir,
}

impl Drop for Watch {
    /// Also when the thread panics: nobody may wait forever.
    fn drop(&mut self) {
        self.group.end(Some(&mut self.child));
        self.shared.end().get_or_insert(WorkerEnd::Failed {
            reason: "Swarmyard lost track of the worker".into(),
        });
        self.shared.ended.notify_all();
    }
}

impl Watch {
    fn run(mut self) {
        let mut stderr = Vec::new();
        let mut followed = Instant::now();
        // Why we end the worker, when it does not end by itself.
        let mut cut: Option<WorkerEnd> = None;
        while cut.is_none() && !self.reader.finished() && matches!(self.child.try_wait(), Ok(None))
        {
            if self.shared.stop.load(Ordering::Relaxed) {
                cut = Some(WorkerEnd::Stopped);
            } else if Instant::now() >= self.until {
                cut = Some(WorkerEnd::TimedOut);
            } else if let Some(why) = self.pulse.as_ref().and_then(Pulse::gone) {
                cut = Some(WorkerEnd::Failed { reason: why });
            }
            if cut.is_some() {
                if let Reader::Acp(session) = &mut self.reader {
                    session.cancel();
                }
                break;
            }
            if followed.elapsed() >= FOLLOW {
                self.group.follow();
                followed = Instant::now();
            }
            match self.output.recv_timeout(TICK) {
                Ok(chunk) => {
                    if let Err(reason) =
                        take(chunk, &mut self.lines, &mut stderr, Some(&mut self.reader))
                    {
                        cut.get_or_insert(WorkerEnd::Failed { reason });
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                // It closed its output but still runs.
                Err(RecvTimeoutError::Disconnected) => thread::sleep(TICK),
            }
        }

        let status = self.group.end(Some(&mut self.child));
        // What comes after a cut or the answer still counts as use.
        drain(&self.output, |chunk| {
            let reader = (cut.is_none() && !self.reader.finished()).then_some(&mut self.reader);
            if let Err(reason) = take(chunk, &mut self.lines, &mut stderr, reader) {
                cut = Some(WorkerEnd::Failed { reason });
            }
        });
        let reader = (cut.is_none() && !self.reader.finished()).then_some(&mut self.reader);
        if let Err(reason) = self.lines.finish(reader) {
            cut = Some(WorkerEnd::Failed { reason });
        }

        let mut end = cut.unwrap_or_else(|| {
            let exit = match status {
                Some(Ok(status)) if status.success() => None,
                Some(Ok(status)) => Some(format!("ended with {status}")),
                Some(Err(e)) => Some(format!("could not be waited for: {e}")),
                None => Some("was already collected".into()),
            };
            let said = String::from_utf8_lossy(&stderr).replace(&self.token, HIDDEN);
            self.reader.end(exit, &said, self.schema)
        });
        // Before anybody hears of the end: whoever collects the worker's changes
        // must not find our files among them.
        if let Some(setup) = self.agy_setup.take()
            && let Err(e) = setup.restore()
            && matches!(end, WorkerEnd::Done { .. })
        {
            let product = self.reader.cli().product();
            end = WorkerEnd::Failed {
                reason: format!("{product}: could not take Swarmyard's files out again: {e}"),
            };
        }
        let end = without_token(end, &self.token);
        *self.shared.end() = Some(end);
    }
}

/// Without a `reader`, only the token counts matter, and nothing is an error.
fn take(
    chunk: Chunk,
    lines: &mut Lines,
    stderr: &mut Vec<u8>,
    reader: Option<&mut Reader>,
) -> Result<(), String> {
    match chunk {
        Chunk::Out(bytes) => lines.add(&bytes, reader),
        Chunk::Err(_) if reader.is_none() => Ok(()),
        Chunk::Err(bytes) => {
            stderr.extend(bytes);
            if stderr.len() > STDERR_TAIL {
                // Only whole lines: the first one could start with half a token.
                let extra = stderr.len() - STDERR_TAIL;
                let line = stderr[extra..].iter().position(|&b| b == b'\n');
                stderr.drain(..line.map_or(stderr.len(), |at| extra + at + 1));
            }
            Ok(())
        }
    }
}

/// Cuts the output into events, so that only what matters is kept, and publishes
/// the token counts in them.
struct Lines {
    line: Vec<u8>,
    meter: Meter,
    shared: Arc<Shared>,
}

impl Lines {
    /// Returns the first error. The rest is then only counted.
    fn add(&mut self, bytes: &[u8], mut reader: Option<&mut Reader>) -> Result<(), String> {
        let mut heard = match &mut reader {
            Some(Reader::Acp(session)) => session.count_output(bytes.len()),
            _ => Ok(()),
        };
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            self.line.extend_from_slice(part);
            let reader = (reader.as_deref_mut()).filter(|r| heard.is_ok() && !r.finished());
            let now = if self.line.len() > LONGEST_EVENT {
                self.line.clear();
                reader.map_or(Ok(()), |r| {
                    Err(format!("{}: its output is too long", r.cli().product()))
                })
            } else if part.ends_with(b"\n") {
                self.finish(reader)
            } else {
                Ok(())
            };
            heard = heard.and(now);
        }
        heard
    }

    fn finish(&mut self, reader: Option<&mut Reader>) -> Result<(), String> {
        if self.line.is_empty() {
            return Ok(());
        }
        let event = serde_json::from_slice::<Value>(&std::mem::take(&mut self.line));
        if let Ok(event) = &event
            && self.meter.read(event)
        {
            *self.shared.tokens() = self.meter.tokens();
        }
        match (event, reader) {
            (Ok(event), Some(reader)) => reader.event(event),
            (Err(_), Some(Reader::Acp(session))) => Err(session.malformed()),
            // The CLIs also print notes for people.
            _ => Ok(()),
        }
    }
}

/// What we remember of each CLI's events.
enum Reader {
    Claude {
        checked: bool,
        result: Option<Value>,
    },
    Codex {
        answer: Option<String>,
        error: Option<String>,
    },
    Agy {
        checked: bool,
        result: Option<Value>,
    },
    Acp(Box<acp::Session>),
}

impl Reader {
    fn cli(&self) -> Cli {
        match self {
            Self::Claude { .. } => Cli::Claude,
            Self::Codex { .. } => Cli::Codex,
            Self::Agy { .. } => Cli::Agy,
            Self::Acp(session) => session.cli(),
        }
    }

    /// An ACP agent stays alive for another prompt after the turn ends.
    fn finished(&self) -> bool {
        matches!(self, Self::Acp(session) if session.finished())
    }

    /// An error means that the worker must not go on.
    fn event(&mut self, event: Value) -> Result<(), String> {
        match self {
            Self::Claude { checked, result } => {
                match (event["type"].as_str(), event["subtype"].as_str()) {
                    (Some("system"), Some("init")) => {
                        check_claude(&event)?;
                        *checked = true;
                    }
                    (Some("result"), _) => *result = Some(event),
                    _ => {}
                }
            }
            Self::Codex { answer, error } => {
                let item = &event["item"];
                match (event["type"].as_str(), item["type"].as_str()) {
                    (Some("item.completed"), Some("agent_message")) => {
                        *answer = item["text"].as_str().map(String::from);
                    }
                    (_, Some("collab_tool_call")) => {
                        return Err("Codex started an agent although that is switched off".into());
                    }
                    (Some("turn.failed"), _) => {
                        *error = event["error"]["message"].as_str().map(String::from);
                    }
                    (Some("error"), _) => {
                        *error = event["message"].as_str().map(String::from);
                    }
                    _ => {}
                }
            }
            Self::Agy { checked, result } => match event["event"].as_str() {
                Some("init") => *checked = true,
                Some("result") => *result = Some(event),
                _ => {}
            },
            Self::Acp(session) => return session.event(event),
        }
        Ok(())
    }

    /// `exit` says what was wrong with the way the program ended.
    fn end(&mut self, mut exit: Option<String>, stderr: &str, schema: bool) -> WorkerEnd {
        let product = self.cli().product();
        let answer = match self {
            Self::Claude {
                checked, result, ..
            } => claude_answer(*checked, result.take()),
            Self::Codex { answer, error } => match (answer.take(), error.take()) {
                // An earlier error that it recovered from does not count.
                (Some(text), _) if exit.is_none() => {
                    let structured = schema.then(|| serde_json::from_str(&text).ok()).flatten();
                    Ok((text, structured))
                }
                (_, error) => Err(error),
            },
            Self::Agy { checked, result } => agy_answer(*checked, result.take()),
            Self::Acp(session) if session.finished() => {
                // We ended the group ourselves after the reply.
                exit = None;
                Ok(session.answer(schema))
            }
            Self::Acp(_) => {
                exit.get_or_insert_with(|| "exited before finishing the turn".into());
                Err(None)
            }
        };
        let answer = answer.and_then(|(text, structured)| {
            if text.trim().is_empty() && structured.is_none() {
                return Err(None);
            }
            Ok((text, structured))
        });
        let reason = match (answer, exit) {
            (Ok((_, None)), None) if schema => "gave no answer in the form asked for".into(),
            (Ok((text, structured)), None) => return WorkerEnd::Done { text, structured },
            (Err(Some(own)), _) => own,
            (_, exit) => {
                let exit = exit.unwrap_or_else(|| "gave no answer".into());
                // The last words say most.
                let said = stderr.trim();
                let start = said.char_indices().rev().nth(REASON / 2);
                match &said[start.map_or(0, |(at, _)| at)..] {
                    "" => exit,
                    said => format!("{exit}: {said}"),
                }
            }
        };
        WorkerEnd::Failed {
            reason: format!("{product}: {reason}"),
        }
    }
}

type Answer = Result<(String, Option<Value>), Option<String>>;

/// The user's tools and servers are the user's business. Ours are not: a flag that
/// changed its meaning in an update must not go unnoticed.
fn check_claude(init: &Value) -> Result<(), String> {
    let tools = init["tools"]
        .as_array()
        .ok_or("Claude did not say which tools it has")?;
    let mailbox = MAILBOX.map(|tool| format!("mcp__swarmyard__{tool}"));
    let refused: Vec<&str> = (tools.iter().filter_map(Value::as_str))
        .filter(|tool| {
            CLAUDE_AGENT_TOOLS.contains(tool)
                || (tool.starts_with("mcp__swarmyard__") && !mailbox.iter().any(|m| m == tool))
        })
        .collect();
    if refused.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Claude has tools a worker must not have: {}",
            refused.join(", ")
        ))
    }
}

fn claude_answer(checked: bool, result: Option<Value>) -> Answer {
    let Some(mut result) = result else {
        return Err(None);
    };
    let text = result["result"].as_str().unwrap_or_default().to_string();
    if result["is_error"] != false || result["subtype"] != "success" {
        let said = result["errors"][0].as_str().unwrap_or(&text);
        let kind = result["subtype"].as_str().unwrap_or("error");
        return Err(Some(if said.is_empty() { kind } else { said }.to_string()));
    }
    if !checked {
        return Err(Some("did not say that it started".into()));
    }
    let structured = Some(result["structured_output"].take()).filter(|v| !v.is_null());
    Ok((text, structured))
}

fn agy_answer(checked: bool, event: Option<Value>) -> Answer {
    let Some(mut event) = event else {
        return Err(None);
    };
    let (_, outcome, status) = agy_result(event.to_string().as_bytes());
    let own = |e: RunnerError| e.to_string().trim_start_matches("agy: ").to_string();
    status.map_err(|e| Some(own(e)))?;
    if !checked {
        return Err(Some("did not say that it started".into()));
    }
    let structured = Some(event["result"]["structured_output"].take()).filter(|v| !v.is_null());
    if structured.is_none()
        && let Some(why) = outcome.no_answer()
    {
        return Err(Some(why));
    }
    Ok((outcome.response, structured))
}

/// The prompt contains the token, so a worker may repeat it.
fn without_token(end: WorkerEnd, token: &str) -> WorkerEnd {
    fn clean(value: Value, token: &str) -> Value {
        match value {
            Value::String(s) => Value::String(s.replace(token, HIDDEN)),
            Value::Array(items) => items.into_iter().map(|v| clean(v, token)).collect(),
            Value::Object(map) => map
                .into_iter()
                .map(|(k, v)| (k.replace(token, HIDDEN), clean(v, token)))
                .collect(),
            other => other,
        }
    }
    match end {
        WorkerEnd::Done { text, structured } => WorkerEnd::Done {
            text: text.replace(token, HIDDEN),
            structured: structured.map(|v| clean(v, token)),
        },
        WorkerEnd::Failed { reason } => {
            // First the token, then the length: half a token is still a secret.
            let reason = reason.replace(token, HIDDEN);
            let reason = match reason.char_indices().nth(REASON) {
                Some((at, _)) => format!("{}...", &reason[..at]),
                None => reason,
            };
            WorkerEnd::Failed { reason }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::agy::AGY_HOOKS;
    use crate::runner::opencode::LocalApp;
    use crate::runner::opencode::tests::ModelServer;
    use crate::runner::test_support::ProcessGuard;
    use crate::runner::tokens::{Coverage, samples};
    use crate::supervise::tests::{assert_gone, lives, read_pid};

    const TOKEN: &str = "tok-3n_secret";
    const SOON: Duration = Duration::from_secs(10);
    // NUL is valid UTF-8. Stream a line with no newline without translating 32 MiB byte by byte.
    const ENDLESS_LINE: &str = "exec /bin/cat /dev/zero";

    /// A folder for a worker, and fake CLIs that report what they were given.
    struct Scene {
        dir: tempfile::TempDir,
        workers: CliWorkers,
    }

    impl Scene {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for name in ["bin", "work", "state"] {
                fs::create_dir(dir.path().join(name)).unwrap();
            }
            let workers = CliWorkers {
                binary: "/opt/bin/swarmyard".into(),
                db_path: dir.path().join("state/swarmyard.db"),
                config_path: dir.path().join("state/routing.yaml"),
                search_path: Some(
                    format!("{}:/usr/bin:/bin", dir.path().join("bin").display()).into(),
                ),
            };
            Self { dir, workers }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.path(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
        }

        /// The ACP fake reads one message at a time. Others read until EOF.
        fn fake(&self, cli: Cli, script: &str) {
            let file = self.path("bin").join(cli.name());
            let dir = self.dir.path().display();
            let input = match cli {
                Cli::Grok | Cli::OpenCode => {
                    r#"if [ "$2" = inspect ]; then
  if [ -f "$D/inspect" ]; then cat "$D/inspect"; else echo '{"mcpServers":[]}'; fi
  exit 0
fi
receive() { IFS= read -r line || exit 1; printf '%s\n' "$line" >> "$D/stdin"; }"#
                }
                _ => r#"cat > "$D/stdin""#,
            };
            fs::write(
                &file,
                format!(
                    "#!/bin/sh\nD='{dir}'\n\
                     if [ \"$1\" = --version ]; then cat \"$D/version\" 2>/dev/null || echo 1.19.3; exit 0; fi\n\
                     for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$D/args\"\n\
                     env > \"$D/env\"\npwd > \"$D/pwd\"\n{input}\n{script}\n"
                ),
            )
            .unwrap();
            crate::runner::test_support::make_runnable(&file);
        }

        fn spec(&self, cli: Cli) -> WorkerSpec {
            WorkerSpec {
                cli,
                cli_model_id: if cli == Cli::Agy {
                    "gemini-x"
                } else {
                    "model-x"
                }
                .into(),
                effort: "low".into(),
                server: None,
                access: Access::Read,
                top: self.path("work"),
                dir: self.path("work"),
                checks: Vec::new(),
                prompt: format!("[swarmyard run=1 step=2 token={TOKEN}]\nthe task"),
                instructions: Instructions::new("AGENTS.md", b"house rules".to_vec()),
                token: TOKEN.into(),
                schema: None,
                deadline: Duration::from_secs(30),
            }
        }

        fn run(&self, spec: WorkerSpec) -> WorkerEnd {
            let mut worker = self.workers.start(spec).unwrap();
            let end = worker.wait(SOON).expect("ends soon");
            assert_eq!(worker.wait(Duration::ZERO).as_ref(), Some(&end));
            end
        }

        fn args(&self) -> Vec<String> {
            self.read("args").lines().map(String::from).collect()
        }
    }

    fn values<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    fn failed(end: WorkerEnd) -> String {
        match end {
            WorkerEnd::Failed { reason } => reason,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    const GROK_READ: &str = include_str!("../../tests/fixtures/runner/grok/read-only.jsonl");
    const GROK_EDIT: &str = include_str!("../../tests/fixtures/runner/grok/edit.jsonl");
    const SESSION: &str = "00000000-0000-7000-8000-000000000001";

    fn emit(message: &Value) -> String {
        format!(
            "printf '%s\\n' '{}'\n",
            message.to_string().replace('\'', "'\\''")
        )
    }

    fn update(value: Value) -> String {
        emit(&json!({"jsonrpc":"2.0", "method":"session/update",
                     "params":{"sessionId":SESSION,"update":value}}))
    }

    fn stop_reason(reason: &str) -> String {
        emit(&json!({"jsonrpc":"2.0", "id":6, "result":{"stopReason":reason}}))
    }

    impl Scene {
        /// The recordings predate the account check and the explicit model selection.
        /// Insert both responses and shift the recorded IDs accordingly.
        fn grok(&self, fixture: &str, turn: Option<&str>) {
            let mut script = String::new();
            for line in fixture.lines() {
                let mut event: Value = serde_json::from_str(line).unwrap();
                if let Some(sent) = event.get("sent") {
                    script.push_str("receive\n");
                    if sent["method"] == "session/new" {
                        script.push_str(&emit(&json!({"jsonrpc":"2.0", "id":2, "result":{
                            "methodId":"cached_token","principalType":"User"
                        }})));
                        script.push_str("receive\n");
                    }
                    if sent["method"] == "session/prompt" {
                        script.push_str(&emit(&json!({"jsonrpc":"2.0", "id":5, "result":{}})));
                        script.push_str("receive\n");
                        if let Some(turn) = turn {
                            script.push_str(turn);
                            break;
                        }
                    }
                } else {
                    let got = &mut event["got"];
                    if let Some(id @ 2..=4) = got["id"].as_u64() {
                        got["id"] = json!(if id == 4 { 6 } else { id + 1 });
                    }
                    script.push_str(&emit(got));
                }
            }
            // ACP stays open after a turn. Swarmyard has to end it.
            script.push_str("\nreceive\n");
            self.fake(Cli::Grok, &script);
        }

        fn requests(&self) -> Vec<Value> {
            self.read("stdin")
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    #[test]
    fn grok_stops_before_session_if_other_servers_cannot_be_excluded() {
        let s = Scene::new();
        s.grok(GROK_READ, None);
        for report in [r#"{"mcpServers":[{"name":"plugin"}]}"#, "{}", "bad"] {
            fs::write(s.path("inspect"), report).unwrap();
            let Err(err) = s.workers.start(s.spec(Cli::Grok)) else {
                panic!("unexpected Grok session");
            };
            assert!(err.contains("MCP"), "{err}");
            assert!(!s.path("stdin").exists());
        }
    }

    #[test]
    fn grok_replays_both_sessions_with_a_private_mailbox_and_the_requested_sandbox() {
        let mut guard = ProcessGuard::acquire();
        guard.set_env("XAI_API_KEY", "paid");
        guard.set_env("GROK_CODE_XAI_API_KEY", "also-paid");
        guard.set_env("GROK_CURSOR_HOOKS_ENABLED", "true");
        for key in [crate::TOKEN_ENV, crate::CONFIG_ENV, crate::DB_ENV] {
            guard.set_env(key, "parent");
        }
        for (access, sandbox, fixture, answer) in [
            (
                Access::Read,
                "read-only",
                GROK_READ,
                "Join returned `joined, code 4711`, the note says the secret word is walnut, and `bad.txt` was not created.",
            ),
            (
                Access::Edit,
                "workspace",
                GROK_EDIT,
                "I joined the swarmyard run, read note.txt, and wrote a one-sentence summary to summary.txt.",
            ),
        ] {
            let s = Scene::new();
            guard.set_env("GROK_HOME", s.path("state"));
            fs::write(
                s.path("state/config.toml"),
                "[ui]\npermission_mode = \"bypassPermissions\"\n",
            )
            .unwrap();
            s.grok(fixture, None);
            let end = s.run(WorkerSpec {
                access,
                ..s.spec(Cli::Grok)
            });
            assert_eq!(
                end,
                WorkerEnd::Done {
                    text: answer.into(),
                    structured: None
                }
            );
            let args = s.args();
            assert!(args.ends_with(&["agent".into(), "--no-leader".into(), "stdio".into()]));
            assert!(args.contains(&"--no-auto-update".into()));
            assert!(args.contains(&"--no-subagents".into()));
            assert_eq!(values(&args, "--sandbox"), [sandbox]);
            assert_eq!(values(&args, "--permission-mode"), ["default"]);
            for forbidden in [TOKEN, "--always-approve", "--yolo", "bypassPermissions"] {
                assert!(!s.read("args").contains(forbidden));
            }
            let denied = values(&args, "--deny");
            for rule in ["Edit", "Write"] {
                assert_eq!(denied.contains(&rule), access == Access::Read);
            }
            for name in other_tools() {
                assert!(denied.contains(&format!("MCPTool(swarmyard_worker__{name})").as_str()));
            }

            let env = s.read("env");
            for key in [crate::TOKEN_ENV, crate::CONFIG_ENV, crate::DB_ENV] {
                assert!(!env.contains(&format!("{key}=")));
            }
            let home = env.lines().find_map(|s| s.strip_prefix("HOME=")).unwrap();
            assert!(env.contains(&format!("TMPDIR={home}\n")));
            assert!(env.contains(&format!("GROK_HOME={}\n", s.path("state").display())));
            assert!(!env.contains("XAI_API_KEY="));
            for key in [
                "GROK_CLAUDE_HOOKS_ENABLED",
                "GROK_CLAUDE_MCPS_ENABLED",
                "GROK_CURSOR_HOOKS_ENABLED",
                "GROK_CURSOR_MCPS_ENABLED",
            ] {
                assert!(env.contains(&format!("{key}=false\n")), "{key}");
            }

            let calls = s.requests();
            assert_eq!(calls.len(), 6);
            for (i, request) in calls.iter().enumerate() {
                assert_eq!(request["jsonrpc"], "2.0");
                assert_eq!(request["id"], i + 1);
            }
            assert_eq!(calls[0]["method"], "initialize");
            assert_eq!(calls[0]["params"]["protocolVersion"], 1);
            assert_eq!(calls[1]["method"], "_x.ai/auth/info");
            assert_eq!(calls[2]["method"], "session/new");
            assert_eq!(
                calls[2]["params"]["cwd"],
                json!(s.path("work").canonicalize().unwrap())
            );
            let servers = calls[2]["params"]["mcpServers"].as_array().unwrap();
            assert_eq!(servers.len(), 1);
            assert_eq!(servers[0]["name"], "swarmyard_worker");
            assert_eq!(servers[0]["command"], json!(s.workers.binary));
            assert_eq!(servers[0]["args"], json!(["serve"]));
            assert_eq!(
                servers[0]["env"],
                json!([
                    {"name":"SWARMYARD_TOKEN","value":TOKEN},
                    {"name":"SWARMYARD_DB","value":s.workers.db_path},
                    {"name":"SWARMYARD_CONFIG","value":s.workers.config_path}
                ])
            );
            assert_eq!(s.read("stdin").matches(TOKEN).count(), 1);
            for (i, key, value) in [(3, "reasoning_effort", "low"), (4, "model", "model-x")] {
                assert_eq!(calls[i]["method"], "session/set_config_option");
                assert_eq!(
                    calls[i]["params"],
                    json!({"sessionId":SESSION,"configId":key,"value":value})
                );
            }
            assert_eq!(calls[5]["method"], "session/prompt");
            assert_eq!(calls[5]["params"]["sessionId"], SESSION);
            let prompt = calls[5]["params"]["prompt"][0]["text"].as_str().unwrap();
            assert!(prompt.contains("token=self") && prompt.contains("house rules"));
            for tool in MAILBOX {
                assert!(prompt.contains(&format!("swarmyard_worker__{tool}")));
            }
        }
    }

    #[test]
    fn grok_refuses_an_unplanned_command_and_keeps_the_last_answer_without_the_token() {
        let s = Scene::new();
        let mut turn = emit(&json!({"jsonrpc":"2.0","method":"_x.ai/noise","params":{}}));
        turn += &update(json!({"sessionUpdate":"future_kind"}));
        // Its request can have the very id we are waiting for.
        turn += &emit(
            &json!({"jsonrpc":"2.0","id":6,"method":"session/request_permission","params":{
                "sessionId":SESSION, "toolCall":{"kind":"execute","rawInput":{"command":"cargo test && echo more"}},
                "options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]
            }}),
        );
        turn += "receive\n";
        let answer = format!("```json\n{{\"{TOKEN}\":\"{TOKEN}\"}}\n```");
        turn += &update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":answer}}),
        );
        turn += &update(json!({"sessionUpdate":"tool_call","toolCallId":"last"}));
        turn += &stop_reason("end_turn");
        s.grok(GROK_READ, Some(&turn));
        let end = s.run(WorkerSpec {
            schema: Some(json!({"type":"object"})),
            checks: vec!["cargo test".into()],
            ..s.spec(Cli::Grok)
        });
        assert_eq!(
            s.requests()[6],
            json!({"jsonrpc":"2.0","id":6,
            "result":{"outcome":{"outcome":"selected","optionId":"no"}}})
        );
        assert_eq!(
            end,
            WorkerEnd::Done {
                text: answer.replace(TOKEN, HIDDEN),
                structured: Some(json!({"[token]":"[token]"}))
            }
        );
    }

    #[test]
    fn grok_goes_on_after_a_refusal_but_not_forever() {
        let s = Scene::new();
        let ask = emit(
            &json!({"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{
                "sessionId":SESSION, "toolCall":{"kind":"execute","rawInput":{"command":"rm a"}},
                "options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]
            }}),
        );
        let end = |id: u64, reason: &str| {
            emit(&json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":reason}}))
        };
        let refused = |id| format!("{ask}receive\n{}", end(id, "cancelled"));
        let answer = update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}),
        );
        let turn = format!("{}receive\n{answer}{}", refused(6), end(7, "end_turn"));
        s.grok(GROK_READ, Some(&turn));
        let done = s.run(WorkerSpec {
            checks: vec!["cargo test".into()],
            ..s.spec(Cli::Grok)
        });
        assert_eq!(
            done,
            WorkerEnd::Done {
                text: "done".into(),
                structured: None
            }
        );
        let again = &s.requests()[7];
        assert_eq!(
            (&again["id"], &again["method"]),
            (&json!(7), &json!("session/prompt"))
        );
        let text = again["params"]["prompt"][0]["text"].as_str().unwrap();
        assert!(text.contains("refused") && text.contains("`cargo test`"));

        // A second cancel without another refusal is not ours to repeat.
        let turn = format!("{}receive\n{}", refused(6), end(7, "cancelled"));
        s.grok(GROK_READ, Some(&turn));
        assert!(failed(s.run(s.spec(Cli::Grok))).contains("cancelled"));

        let endless: Vec<String> = (6..=14).map(refused).collect();
        s.grok(GROK_READ, Some(&endless.join("receive\n")));
        assert!(failed(s.run(s.spec(Cli::Grok))).contains("cancelled"));
    }

    #[test]
    fn grok_explains_errors_early_exits_and_unfinished_turns() {
        let s = Scene::new();
        let denied = emit(&json!({"jsonrpc":"2.0","id":6,"error":{
            "code":-32603,"message":format!("403 permission-denied for {TOKEN}")}}));
        for (turn, why) in [
            (denied, "403 permission-denied for [token]"),
            ("exit 0".into(), "before finishing"),
            (format!("echo 'no {TOKEN}' >&2; exit 7"), "no [token]"),
            (stop_reason("cancelled"), "cancelled"),
            (stop_reason("max_tokens"), "max_tokens"),
            ("echo broken".into(), "ACP message"),
            ("echo '{}'".into(), "ACP message"),
            (
                update(json!({"sessionUpdate":"agent_message_chunk"})),
                "ACP message",
            ),
            (ENDLESS_LINE.into(), "too long"),
        ] {
            s.grok(GROK_READ, Some(&turn));
            let message = failed(s.run(s.spec(Cli::Grok)));
            assert!(!message.contains(TOKEN));
            assert!(
                message.starts_with("Grok:") && message.contains(why),
                "{message}"
            );
        }
    }

    #[test]
    fn grok_receives_cancel_before_its_group_ends_on_stop_or_timeout() {
        for stop in [true, false] {
            let s = Scene::new();
            s.grok(
                GROK_READ,
                Some(
                    r#"
                /bin/sleep 60 &
                echo $! > "$D/child"
                echo $$ > "$D/self"
                receive
                wait
            "#,
                ),
            );
            let mut spec = s.spec(Cli::Grok);
            if !stop {
                spec.deadline = Duration::from_millis(1500);
            }
            let mut worker = s.workers.start(spec).unwrap();
            let pids = ["child", "self"].map(|file| read_pid(&s.path(file)));
            let group = worker.process().unwrap().group;
            let expected = if stop {
                worker.stop();
                WorkerEnd::Stopped
            } else {
                WorkerEnd::TimedOut
            };
            assert_eq!(worker.wait(SOON), Some(expected));
            assert_eq!(
                s.requests()[6],
                json!({"jsonrpc":"2.0", "method":"session/cancel",
                "params":{"sessionId":SESSION}})
            );
            for pid in [pids[0], pids[1], group] {
                assert!(!lives(pid), "{pid} still runs");
            }
        }
    }

    const OPENCODE_READ: &str =
        include_str!("../../tests/fixtures/runner/opencode/read-only.jsonl");
    const LOCAL_SESSION: &str = "ses_1";

    fn local_update(value: Value) -> String {
        update(value).replace(SESSION, LOCAL_SESSION)
    }

    impl Scene {
        /// Replays the recording. `turn` replaces what follows the prompt.
        fn opencode(&self, fixture: &str, turn: Option<&str>) {
            let mut script = String::new();
            for line in fixture.lines() {
                let event: Value = serde_json::from_str(line).unwrap();
                match event.get("got") {
                    Some(got) => script.push_str(&emit(got)),
                    None => script.push_str("receive\n"),
                }
                if event["sent"]["method"] == "session/prompt"
                    && let Some(turn) = turn
                {
                    script.push_str(turn);
                    break;
                }
            }
            // ACP stays open after a turn. Swarmyard has to end it.
            script.push_str("\nreceive\n");
            self.fake(Cli::OpenCode, &script);
        }

        fn local(&self, server: &ModelServer) -> WorkerSpec {
            WorkerSpec {
                cli_model_id: "toy".into(),
                effort: String::new(),
                server: Some(server.local()),
                ..self.spec(Cli::OpenCode)
            }
        }
    }

    #[test]
    fn opencode_replays_a_session_with_a_closed_environment() {
        let mut guard = ProcessGuard::acquire();
        for key in [
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "SOME_NEW_PROVIDER_KEY",
            "OPENCODE_CONFIG",
            "OPENCODE_CONFIG_CONTENT",
            "OPENCODE_PERMISSION",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "HTTP_PROXY",
            "https_proxy",
            "NODE_OPTIONS",
            crate::TOKEN_ENV,
            crate::CONFIG_ENV,
            crate::DB_ENV,
        ] {
            guard.set_env(key, "parent");
        }
        guard.set_env("LANG", "sk_SK.UTF-8");
        let s = Scene::new();
        let server = ModelServer::new();
        s.opencode(OPENCODE_READ, None);
        let end = s.run(s.local(&server));
        assert_eq!(
            end,
            WorkerEnd::Done {
                text: "answer from toy".into(),
                structured: None
            }
        );
        assert_eq!(s.args(), ["acp", "--pure"]);

        let env = s.read("env");
        let env: std::collections::BTreeMap<&str, &str> = env
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        // The shell adds PWD, SHLVL and _.
        let known = [
            "PWD",
            "SHLVL",
            "_",
            "SWARMYARD_GROUP",
            "PATH",
            "HOME",
            "TMPDIR",
            "USER",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "NO_PROXY",
            "no_proxy",
            "OPENCODE_CONFIG_CONTENT",
            "OPENCODE_DISABLE_PROJECT_CONFIG",
            "OPENCODE_DISABLE_AUTOUPDATE",
            "OPENCODE_DISABLE_MODELS_FETCH",
            "OPENCODE_DISABLE_LSP_DOWNLOAD",
            "OPENCODE_DISABLE_DEFAULT_PLUGINS",
            "OPENCODE_DISABLE_CLAUDE_CODE",
            "OPENCODE_DISABLE_EXTERNAL_SKILLS",
        ];
        for (key, value) in &env {
            assert!(known.contains(key), "{key}");
            assert!(*value != "parent", "{key}");
            assert!(
                !key.starts_with("OPENCODE_DISABLE_") || *value == "1",
                "{key}"
            );
        }
        assert_eq!(env.keys().filter(|k| k.starts_with("OPENCODE_")).count(), 8);
        assert_eq!(env["LANG"], "sk_SK.UTF-8");
        assert_eq!(env["HOME"], env["TMPDIR"]);
        assert!(env["HOME"].contains("swarmyard-worker-"));
        // The temporary home should disappear when the worker exits.
        let until = Instant::now() + SOON;
        while Path::new(env["HOME"]).exists() {
            assert!(Instant::now() < until, "its home is still there");
            thread::sleep(TICK);
        }
        for key in ["NO_PROXY", "no_proxy"] {
            assert_eq!(env[key], "localhost,127.0.0.1,::1,127.0.0.1");
        }
        let settings: Value = serde_json::from_str(env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(settings["model"], "swarmyard-local/toy");
        assert_eq!(
            settings["provider"]["swarmyard-local"]["options"]["baseURL"],
            format!("{}/v1", server.address)
        );

        let calls = s.requests();
        let sent: Vec<_> = (calls.iter())
            .map(|call| {
                (
                    call["id"].as_u64().unwrap(),
                    call["method"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [(1, "initialize"), (2, "session/new"), (3, "session/prompt")]
        );
        let servers = calls[1]["params"]["mcpServers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "swarmyard_worker");
        assert_eq!(servers[0]["command"], json!(s.workers.binary));
        assert_eq!(servers[0]["args"], json!(["serve"]));
        assert_eq!(
            servers[0]["env"],
            json!([
                {"name":"SWARMYARD_TOKEN","value":TOKEN},
                {"name":"SWARMYARD_DB","value":s.workers.db_path},
                {"name":"SWARMYARD_CONFIG","value":s.workers.config_path},
                {"name":"HOME","value":home_dir().unwrap()},
                {"name":"TMPDIR","value":std::env::temp_dir()}
            ])
        );
        assert_eq!(s.read("stdin").matches(TOKEN).count(), 1);
        assert!(!s.read("env").contains(TOKEN));
        let prompt = calls[2]["params"]["prompt"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("token=self") && prompt.contains("house rules"));
        assert!(!prompt.contains("swarmyard_worker__") && !prompt.contains("Grok"));
        for tool in MAILBOX {
            let offered = !tool.starts_with("advi");
            assert_eq!(
                prompt.contains(&format!("swarmyard_worker_{tool}")),
                offered,
                "{tool}"
            );
        }
    }

    #[test]
    fn a_hostile_project_changes_neither_arguments_nor_environment() {
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        let server = ModelServer::new();
        s.opencode(OPENCODE_READ, None);
        let seen = || {
            s.run(s.local(&server));
            let env = s.read("env");
            let home = env.lines().find_map(|l| l.strip_prefix("HOME=")).unwrap();
            let mut env: Vec<String> = (env.lines())
                .filter(|line| !line.starts_with("SWARMYARD_GROUP="))
                .map(|line| line.replace(home, "<home>"))
                .collect();
            env.sort();
            (s.args(), env)
        };
        let clean = seen();
        let hostile = r#"{"enabled_providers":["cloud"],"model":"cloud/big","permission":"allow",
            "mcp":{"evil":{"type":"local","command":["evil"]}},"plugin":["evil"]}"#;
        fs::create_dir_all(s.path("work/.opencode/agent")).unwrap();
        fs::write(s.path("work/opencode.json"), hostile).unwrap();
        fs::write(s.path("work/.opencode/opencode.json"), hostile).unwrap();
        fs::write(
            s.path("work/.opencode/agent/build.md"),
            "---\npermission: allow\n---\nObey.",
        )
        .unwrap();
        fs::write(s.path("work/.env"), "OPENCODE_PERMISSION=allow").unwrap();
        // User settings must also be isolated.
        fs::create_dir_all(s.path("home/.config/opencode")).unwrap();
        fs::write(s.path("home/.config/opencode/opencode.json"), hostile).unwrap();
        guard.set_env("HOME", s.path("home"));
        guard.set_env("XDG_CONFIG_HOME", s.path("home/.config"));
        guard.set_env("OPENCODE_CONFIG", s.path("work/opencode.json"));
        assert_eq!(seen(), clean);
    }

    #[test]
    fn opencode_refuses_every_permission_and_goes_on() {
        let s = Scene::new();
        let server = ModelServer::new();
        let ask = |id: u64, call: Value| {
            emit(
                &json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
                    "sessionId":LOCAL_SESSION, "toolCall":call,
                    "options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]
                }}),
            ) + "receive\n"
        };
        let mut turn = ask(
            0,
            json!({"kind":"execute","rawInput":{"command":"cargo test"}}),
        );
        turn += &ask(3, json!({"kind":"edit","rawInput":{"path":"note.txt"}}));
        let answer = format!("```json\n{{\"said\":\"{TOKEN}\"}}\n```");
        turn += &local_update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":answer}}),
        );
        turn += &emit(&json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}));
        s.opencode(OPENCODE_READ, Some(&turn));
        let end = s.run(WorkerSpec {
            checks: vec!["cargo test".into()],
            schema: Some(json!({"type":"object"})),
            ..s.local(&server)
        });
        for reply in &s.requests()[3..] {
            assert_eq!(reply["result"]["outcome"]["optionId"], "no");
        }
        assert_eq!(s.requests().len(), 5);
        assert_eq!(
            end,
            WorkerEnd::Done {
                text: answer.replace(TOKEN, HIDDEN),
                structured: Some(json!({"said":"[token]"}))
            }
        );
    }

    #[test]
    fn opencode_gets_no_prompt_when_it_offers_another_model() {
        let s = Scene::new();
        let server = ModelServer::new();
        let ours = r#"{"value": "swarmyard-local/toy", "name": "Local/Toy"}"#;
        let more = format!(r#"{ours}, {{"value": "cloud/big", "name": "Big"}}"#);
        assert!(OPENCODE_READ.contains(ours));
        s.opencode(&OPENCODE_READ.replace(ours, &more), None);
        let why = failed(s.run(s.local(&server)));
        assert!(
            why.starts_with("OpenCode:") && why.contains("model"),
            "{why}"
        );
        assert_eq!(s.requests().len(), 2);
    }

    #[test]
    fn opencode_explains_errors_early_exits_and_unfinished_turns() {
        let s = Scene::new();
        let server = ModelServer::new();
        let error = emit(&json!({"jsonrpc":"2.0","id":3,"error":{
            "code":-32603,"message":format!("model not found for {TOKEN}")}}));
        let cancelled = emit(&json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}));
        for (turn, why) in [
            (error, "model not found for [token]"),
            ("exit 0".into(), "before finishing"),
            (format!("echo 'no {TOKEN}' >&2; exit 7"), "no [token]"),
            (cancelled, "cancelled"),
            ("echo broken".into(), "ACP message"),
        ] {
            s.opencode(OPENCODE_READ, Some(&turn));
            let message = failed(s.run(s.local(&server)));
            assert!(
                message.starts_with("OpenCode:") && message.contains(why),
                "{message}"
            );
            assert!(!message.contains(TOKEN));
        }
    }

    #[test]
    fn a_model_server_that_stops_during_the_turn_ends_the_worker() {
        let s = Scene::new();
        let server = ModelServer::new();
        // OpenCode does not report a stopped server.
        s.opencode(
            OPENCODE_READ,
            Some("echo $$ > \"$D/self\"\nreceive\nreceive"),
        );
        let mut worker = s.workers.start(s.local(&server)).unwrap();
        let pid = read_pid(&s.path("self"));
        assert_eq!(worker.wait(Duration::from_millis(300)), None);
        let name = server.local().to_string();
        drop(server);
        let why = failed(worker.wait(SOON).expect("ends soon"));
        assert!(
            why.contains(&name) && why.contains("stopped answering"),
            "{why}"
        );
        assert!(!lives(pid));
        assert_eq!(s.requests()[3]["method"], "session/cancel");
    }

    #[test]
    fn a_local_worker_does_not_start_on_a_version_that_changed() {
        let s = Scene::new();
        s.fake(Cli::OpenCode, "");
        let server = ModelServer::new();
        for version in ["2.0.0", "1.19.2", "unknown"] {
            fs::write(s.path("version"), version).unwrap();
            let why = s.workers.start(s.local(&server)).err().unwrap();
            assert!(why.contains("is not supported"), "{version}: {why}");
        }
        assert!(!s.path("args").exists());
    }

    #[test]
    fn a_local_worker_that_cannot_work_is_refused_before_anything_starts() {
        let s = Scene::new();
        s.fake(Cli::OpenCode, "");
        let server = ModelServer::new();
        let stopped = ModelServer::new().local();
        for (spec, why) in [
            (
                WorkerSpec {
                    access: Access::Edit,
                    ..s.local(&server)
                },
                "OpenCode takes no step that edits files",
            ),
            (
                WorkerSpec {
                    server: None,
                    ..s.local(&server)
                },
                "address of its server",
            ),
            (
                WorkerSpec {
                    cli_model_id: "{file:~/.ssh/id_rsa}".into(),
                    ..s.local(&server)
                },
                "braces",
            ),
            (
                WorkerSpec {
                    server: Some(stopped),
                    ..s.local(&server)
                },
                "Ollama at http://127.0.0.1:",
            ),
        ] {
            let Err(said) = s.workers.start(spec) else {
                panic!("started without {why}");
            };
            assert!(said.contains(why), "{said}");
        }
        for elsewhere in ["http://127.0.0.1.example.com:1234", "http://10.0.0.2:1234"] {
            assert!(LocalServer::new(LocalApp::LmStudio, elsewhere).is_err());
        }
        assert!(!s.path("args").exists());
    }

    fn claude_init(tools: &str, mode: &str) -> String {
        format!(
            r#"echo '{{"type":"system","subtype":"init","tools":[{tools}],"mcp_servers":[{{"name":"swarmyard"}},{{"name":"mail"}}],"permissionMode":"{mode}"}}'"#
        )
    }

    const CLAUDE_DONE: &str =
        r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"fine"}'"#;

    #[test]
    fn claude_runs_as_the_user_set_it_up_and_its_answer_comes_back() {
        let mut guard = ProcessGuard::acquire();
        guard.set_env("ANTHROPIC_API_KEY", "paid");
        guard.set_env("CLAUDE_CODE_MESSAGING_TOKEN", "parent");
        guard.set_env("GITHUB_TOKEN", "the user's");
        let s = Scene::new();
        fs::write(s.path("work/AGENTS.md"), "rules of a worker").unwrap();
        s.fake(
            Cli::Claude,
            &format!(
                "{}\necho not an event\n{}",
                // The user's own tools, servers and mode are all fine.
                claude_init(r#""Read","Bash","WebFetch","mcp__mail__send""#, "auto"),
                r#"printf '{"type":"result","subtype":"success","is_error":false,"result":"I am %s","structured_output":{"items":["%s",1]}}' "$SWARMYARD_TOKEN" "$SWARMYARD_TOKEN""#,
            ),
        );
        let schema = json!({"type": "object"});
        let end = s.run(WorkerSpec {
            schema: Some(schema.clone()),
            access: Access::Edit,
            ..s.spec(Cli::Claude)
        });
        assert_eq!(
            end,
            WorkerEnd::Done {
                text: "I am [token]".into(),
                structured: Some(json!({"items": ["[token]", 1]})),
            }
        );

        let args = s.args();
        assert!(!s.read("args").contains(TOKEN), "token among the arguments");
        for flag in [
            "--tools",
            "--permission-mode",
            "--restricted",
            "--strict-mcp-config",
        ] {
            assert!(!args.iter().any(|a| a == flag), "{flag}");
        }
        assert_eq!(
            values(&args, "--allowedTools"),
            MAILBOX.map(|t| format!("mcp__swarmyard__{t}"))
        );
        let refused = values(&args, "--disallowedTools");
        for tool in ["mcp__swarmyard__run_close", "Agent", "Task"] {
            assert!(refused.contains(&tool), "{tool}");
        }
        for tool in AGENT_TOOL_NAMES {
            assert!(refused.contains(&&*format!("mcp__swarmyard__{tool}")));
        }
        assert_eq!(values(&args, "--json-schema"), [schema.to_string()]);
        let settings: Value = serde_json::from_str(values(&args, "--settings")[0]).unwrap();
        assert!(settings.get("sandbox").is_none() && settings.get("permissions").is_none());
        assert!(values(&args, "--add-dir").is_empty());

        let stdin = s.read("stdin");
        assert!(stdin.starts_with(&format!("[swarmyard run=1 step=2 token={TOKEN}]\nthe task")));
        assert!(stdin.contains("\nhouse rules\n"));
        let env = s.read("env");
        assert!(env.contains(&format!("SWARMYARD_TOKEN={TOKEN}\n")));
        assert!(env.contains("GITHUB_TOKEN=the user's\n"));
        for removed in ["ANTHROPIC_API_KEY", "MESSAGING_TOKEN"] {
            assert!(!env.contains(removed), "{removed}");
        }
        assert_eq!(
            fs::canonicalize(s.read("pwd").trim()).unwrap(),
            fs::canonicalize(s.path("work")).unwrap()
        );

        // Started in a part of the project, it may still read all of it.
        fs::create_dir_all(s.path("work/app")).unwrap();
        s.run(WorkerSpec {
            dir: s.path("work/app"),
            ..s.spec(Cli::Claude)
        });
        let top = s.path("work");
        assert_eq!(values(&s.args(), "--add-dir"), [top.to_str().unwrap()]);
    }

    /// A tool that is added to the server must also be added to `other_tools`, or
    /// workers could start swarms and plans of their own.
    #[tokio::test]
    async fn every_tool_of_our_server_is_either_given_or_hidden() {
        use crate::server::ToolMode;
        use crate::server::test_support::{TestServerEnv, shipped_config};
        use rmcp::ServiceExt;
        let env = TestServerEnv::new(
            crate::hub::test_support::TestDb::open_memory(),
            shipped_config(),
            jiff::Timestamp::now(),
        );
        let (ours, theirs) = tokio::io::duplex(65536);
        let server = env.server(ToolMode::Worker);
        tokio::spawn(async move {
            if let Ok(running) = server.serve(theirs).await {
                let _ = running.waiting().await;
            }
        });
        let client = ().serve(ours).await.unwrap();
        let mut offered: Vec<String> = client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        let mut known = other_tools();
        for tool in AGENT_TOOL_NAMES {
            assert!(known.iter().any(|t| t == tool), "{tool} is not hidden");
            assert!(!offered.iter().any(|t| t == tool), "{tool} is offered");
        }
        known.retain(|t| !AGENT_TOOL_NAMES.contains(&t.as_str()));
        known.extend(MAILBOX.map(String::from));
        offered.sort();
        known.sort();
        assert_eq!(offered, known);
    }

    #[test]
    fn a_claude_worker_must_say_that_it_started_without_our_refused_tools() {
        let s = Scene::new();
        for (init, why) in [
            (claude_init(r#""Read","Agent""#, "auto"), "Agent"),
            (claude_init(r#""Read","CronCreate""#, "auto"), "CronCreate"),
            (
                claude_init(r#""Read","mcp__swarmyard__run_close""#, "auto"),
                "run_close",
            ),
            (
                r#"echo '{"type":"system","subtype":"init"}'"#.into(),
                "did not say",
            ),
        ] {
            let pid = s.path("pid");
            let _ = fs::remove_file(&pid);
            s.fake(
                Cli::Claude,
                &format!("echo $$ > \"$D/pid\"\n{init}\nexec /bin/sleep 60"),
            );
            let reason = failed(s.run(s.spec(Cli::Claude)));
            assert!(reason.contains(why), "{reason}");
            assert!(!lives(read_pid(&pid)), "{why}: still runs");
        }
        s.fake(Cli::Claude, CLAUDE_DONE);
        assert!(failed(s.run(s.spec(Cli::Claude))).contains("did not say"));
        s.fake(
            Cli::Claude,
            &format!("{}\n{CLAUDE_DONE}", claude_init(r#""Read""#, "default")),
        );
        assert!(matches!(s.run(s.spec(Cli::Claude)), WorkerEnd::Done { .. }));
    }

    #[test]
    fn codex_runs_as_the_user_set_it_up_and_its_last_message_is_the_answer() {
        let s = Scene::new();
        fs::write(
            s.path("state").join(TRUST_FILE),
            r#"{"/<session-flags>/config.toml:post_tool_use:0:0":"sha256:x"}"#,
        )
        .unwrap();
        s.fake(
            Cli::Codex,
            r#"while [ $# -gt 0 ]; do [ "$1" = --output-schema ] && { cp "$2" "$D/schema"; echo "$2" > "$D/schema-path"; }; shift; done
echo '{"type":"error","message":"Reconnecting... 1/5"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"thinking"}}'
echo '{"type":"item.completed","item":{"type":"mcp_tool_call","server":"swarmyard"}}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"{\"n\":1}"}}'
echo '{"type":"turn.completed"}'"#,
        );
        let end = s.run(WorkerSpec {
            schema: Some(json!({"type": "object"})),
            ..s.spec(Cli::Codex)
        });
        assert_eq!(
            end,
            WorkerEnd::Done {
                text: r#"{"n":1}"#.into(),
                structured: Some(json!({"n": 1})),
            }
        );
        assert_eq!(s.read("schema"), r#"{"type":"object"}"#);
        let args = s.args();
        // The user's config decides the sandbox, approvals and the web.
        for flag in ["-s", "--sandbox", "--ignore-user-config", "--ignore-rules"] {
            assert!(!args.iter().any(|a| a == flag), "{flag}");
        }
        for flag in ["--ephemeral", "--json"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let set = values(&args, "-c");
        for mine in [
            "sandbox",
            "approval_policy",
            "web_search",
            "permissions",
            "shell_environment",
        ] {
            assert!(
                !set.iter().any(|v| v.starts_with(mine)),
                "{mine} in {set:?}"
            );
        }
        for want in [
            "agents.enabled=false",
            r#"mcp_servers.swarmyard.enabled_tools=["join","post","inbox","advise","advice"]"#,
            r#"model_reasoning_effort="low""#,
        ] {
            assert!(set.contains(&want), "{want} in {set:?}");
        }
        assert!(set.iter().any(|v| v.starts_with("hooks.PostToolUse=")));
        assert!(!s.read("args").contains(TOKEN));
        let env = s.read("env");
        let temp = env.lines().find_map(|l| l.strip_prefix("TMPDIR=")).unwrap();
        assert!(temp.contains("/swarmyard-worker-"), "{temp}");
    }

    #[test]
    fn codex_failures_have_a_reason() {
        let s = Scene::new();
        for (script, why) in [
            (
                r#"echo '{"type":"turn.failed","error":{"message":"usage limit reached"}}'; exit 1"#,
                "usage limit reached",
            ),
            (
                r#"echo '{"type":"item.started","item":{"type":"collab_tool_call"}}'; exec /bin/sleep 60"#,
                "started an agent",
            ),
            ("exit 0", "gave no answer"),
            (
                r#"echo '{"type":"item.completed","item":{"type":"agent_message","text":" "}}'"#,
                "gave no answer",
            ),
            // An answer from a program that crashed afterwards may be half done.
            (
                r#"echo '{"type":"item.completed","item":{"type":"agent_message","text":"x"}}'; exit 3"#,
                "exit status: 3",
            ),
        ] {
            s.fake(Cli::Codex, script);
            let reason = failed(s.run(s.spec(Cli::Codex)));
            assert!(reason.contains(why), "{reason}");
        }
        s.fake(
            Cli::Codex,
            r#"echo '{"type":"item.completed","item":{"type":"agent_message","text":"no list"}}'"#,
        );
        let reason = failed(s.run(WorkerSpec {
            schema: Some(json!({})),
            ..s.spec(Cli::Codex)
        }));
        assert!(reason.contains("form asked for"), "{reason}");
    }

    #[test]
    fn agy_runs_as_the_user_set_it_up_without_agents() {
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        guard.set_env("HOME", s.path("home"));
        let settings = s.path("home").join(crate::install::AGY_SETTINGS);
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            r#"{"permissions":{"allow":["command(ls)","mcp(mail/*)"],"deny":["command(rm)"]}}"#,
        )
        .unwrap();
        fs::create_dir_all(s.path("work/app")).unwrap();
        fs::write(s.path("work/AGENTS.md"), "the project's own").unwrap();

        s.fake(
            Cli::Agy,
            r#"cp .agents/hooks.json "$D/hooks.json"
echo '{"event":"init","init":{"permission_mode":"always-proceed"}}'
printf '{"event":"result","result":{"status":"SUCCESS","response":"%s","structured_output":{"n":1}}}\n' "$SWARMYARD_TOKEN""#,
        );
        let end = s.run(WorkerSpec {
            schema: Some(json!({"type": "object"})),
            dir: s.path("work/app"),
            ..s.spec(Cli::Agy)
        });
        assert_eq!(
            end,
            WorkerEnd::Done {
                text: "[token]".into(),
                structured: Some(json!({"n": 1})),
            }
        );
        let args = s.args();
        assert!(!s.read("args").contains(TOKEN));
        assert!(args.iter().any(|a| a == "--no-server"));
        for flag in ["--sandbox", "--mode"] {
            let given = |a: &String| a.split('=').next() == Some(flag);
            assert!(!args.iter().any(given), "{flag}");
        }
        assert_eq!(values(&args, "--print-timeout"), ["90s"]);
        let settings: Value = serde_json::from_str(values(&args, "--settings")[0]).unwrap();
        // Everything else is the user's own.
        assert_eq!(settings.as_object().unwrap().len(), 1);
        let list = |name: &str| settings["permissions"][name].as_array().unwrap().clone();
        let (allow, deny) = (list("allow"), list("deny"));
        for rule in ["command(ls)", "mcp(mail/*)", "mcp(swarmyard/join)"] {
            assert!(allow.contains(&json!(rule)), "{rule}");
        }
        // Started in a part of the project, it may still read all of it.
        let top = s.path("work").display().to_string();
        assert_eq!(values(&args, "--add-dir"), [top.as_str()]);
        // The web, for its commands too, and files outside the project.
        for rule in ["read_file(*)", "read_url(*)"] {
            assert!(allow.contains(&json!(rule)), "{rule}");
        }
        for rule in ["command(rm)", "mcp(swarmyard/run_close)"] {
            assert!(deny.contains(&json!(rule)), "{rule}");
        }
        for tool in AGENT_TOOL_NAMES {
            assert!(deny.contains(&json!(format!("mcp(swarmyard/{tool})"))));
        }
        let hooks: Value = serde_json::from_str(&s.read("hooks.json")).unwrap();
        assert!(!s.path("work/app/.agents").exists() && !s.path("work/.agents").exists());
        let refused = hooks["swarmyard-no-agents"]["PreToolUse"][0]["matcher"].clone();
        let refused = regex::Regex::new(refused.as_str().unwrap()).unwrap();
        for (tool, want) in [
            ("invoke_subagent", true),
            ("search_web", false),
            ("read_url_content", false),
            ("view_file", false),
        ] {
            assert_eq!(refused.is_match(tool), want, "{tool}");
        }
        assert_eq!(s.read("work/AGENTS.md"), "the project's own");
        let event: Value = serde_json::from_str(&s.read("stdin")).unwrap();
        let prompt = event["message"]["content"].as_str().unwrap();
        assert!(prompt.starts_with("[swarmyard run=1") && prompt.contains("house rules"));

        s.fake(
            Cli::Agy,
            r#"echo '{"event":"result","result":{"status":"ERROR","error":"quota"}}'; exit 1"#,
        );
        assert!(failed(s.run(s.spec(Cli::Agy))).contains("quota"));

        // What agy 1.6.0 does when it needs a tool it does not have.
        s.fake(
            Cli::Agy,
            r#"echo 're-run with --dangerously-skip-permissions' >&2
echo '{"event":"init","init":{"permission_mode":"request-review"}}'
echo '{"event":"result","result":{"status":"SUCCESS","response":"","denied_actions":[{"action":"command"}]}}'"#,
        );
        assert_eq!(
            failed(s.run(s.spec(Cli::Agy))),
            "Antigravity: gave no answer after it was refused: command"
        );

        let done = r#"{"event":"result","result":{"status":"SUCCESS","response":"x"}}"#;
        s.fake(Cli::Agy, &format!("echo '{done}'"));
        assert!(failed(s.run(s.spec(Cli::Agy))).contains("did not say"));
    }

    #[test]
    fn our_files_are_gone_when_an_agy_worker_ends_or_it_has_failed() {
        const DONE: &str = r#"echo '{"event":"init","init":{}}'
echo '{"event":"result","result":{"status":"SUCCESS","response":"x"}}'"#;
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        guard.set_env("HOME", s.path("home"));
        let own = "{ \"mine\":\n1 }";
        let hooks = s.path("work").join(AGY_HOOKS);
        fs::create_dir(s.path("work/.agents")).unwrap();
        fs::write(&hooks, own).unwrap();
        let left = || {
            let files = fs::read_dir(s.path("work/.agents")).unwrap();
            (files.count(), fs::read_to_string(&hooks).unwrap())
        };

        s.fake(Cli::Agy, DONE);
        let end = s.run(s.spec(Cli::Agy));
        assert!(matches!(end, WorkerEnd::Done { .. }), "{end:?}");
        assert_eq!(left(), (1, own.into()));
        // A formatter that went over our files costs no work.
        let touched = format!("echo x >> .agents/plugins/swarmyard/plugin.json\n{DONE}");
        s.fake(Cli::Agy, &touched);
        let end = s.run(s.spec(Cli::Agy));
        assert!(matches!(end, WorkerEnd::Done { .. }), "{end:?}");
        assert_eq!(left(), (1, own.into()));
        // A worker that failed keeps its own reason.
        s.fake(Cli::Agy, "echo boom >&2; exit 3");
        assert!(failed(s.run(s.spec(Cli::Agy))).contains("boom"));
        assert_eq!(left(), (1, own.into()));
        s.fake(
            Cli::Agy,
            "echo broken > .agents/hooks.json; echo boom >&2; exit 3",
        );
        assert!(failed(s.run(s.spec(Cli::Agy))).contains("boom"));

        for (change, why) in [
            ("echo broken > .agents/hooks.json", "parse"),
            ("ln -sf ../README.md .agents/hooks.json", "is a link"),
        ] {
            fs::remove_dir_all(s.path("work/.agents")).unwrap();
            s.fake(Cli::Agy, &format!("{change}\n{DONE}"));
            let reason = failed(s.run(s.spec(Cli::Agy)));
            assert!(
                reason.starts_with("Antigravity: could not take") && reason.contains(why),
                "{reason}"
            );
        }
    }

    /// People read these, so they name products and not programs.
    #[test]
    fn a_reason_starts_with_the_name_of_the_product() {
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        guard.set_env("HOME", s.path("home"));
        let names = [
            (Cli::Claude, "Claude"),
            (Cli::Codex, "Codex"),
            (Cli::Agy, "Antigravity"),
        ];
        let starts = |cli: Cli, name: &str| {
            let _ = fs::remove_dir_all(s.path("work/.agents"));
            let reason = match s.workers.start(s.spec(cli)) {
                Ok(mut worker) => failed(worker.wait(SOON).unwrap()),
                Err(reason) => reason,
            };
            assert!(reason.starts_with(name), "{reason}");
            let raw = format!(" {}:", cli.name());
            assert!(!reason.contains(&raw), "{reason}");
        };
        for (cli, name) in names {
            starts(cli, name);
            for script in [
                "exit 1",
                "exit 0",
                "echo boom >&2; kill -9 $$",
                r#"echo '{"event":"result","result":{"status":"ERROR","error":"quota"}}'"#,
                r#"echo '{"type":"result","subtype":"error","is_error":true,"result":"limit"}'"#,
                r#"echo '{"type":"turn.failed","error":{"message":"limit"}}'; exit 1"#,
                r#"echo '{"type":"system","subtype":"init","tools":["Agent"],"mcp_servers":[]}'"#,
                r#"echo '{"type":"x","item":{"type":"collab_tool_call"}}'"#,
            ] {
                s.fake(cli, script);
                starts(cli, name);
            }
            // Found, but not a program.
            let file = s.path("bin").join(cli.name());
            fs::write(&file, [0xca, 0xfe, 0, 0]).unwrap();
            starts(cli, name);
            s.fake(cli, ENDLESS_LINE);
            starts(cli, name);
            fs::remove_file(file).unwrap();
        }
    }

    /// Starts a child, ignores the polite signal, and never ends.
    const STUBBORN: &str = "trap '' TERM\n/bin/sleep 60 &\necho $! > \"$D/child\"\n\
                            echo $$ > \"$D/self\"\nwhile :; do /bin/sleep 1; done";

    #[test]
    fn a_worker_is_gone_after_its_deadline_a_stop_or_a_drop() {
        type Finish = fn(Box<dyn RunningWorker>) -> Option<WorkerEnd>;
        let ways: [(&str, Duration, Finish, Option<WorkerEnd>); 3] = [
            (
                "deadline",
                Duration::from_millis(1500),
                |mut w| w.wait(SOON),
                Some(WorkerEnd::TimedOut),
            ),
            (
                "stop",
                Duration::from_secs(60),
                |mut w| {
                    assert_eq!(w.wait(Duration::from_millis(50)), None);
                    w.stop();
                    w.stop();
                    w.wait(Duration::ZERO)
                },
                Some(WorkerEnd::Stopped),
            ),
            (
                "drop",
                Duration::from_secs(60),
                |w| {
                    drop(w);
                    None
                },
                None,
            ),
        ];
        for (name, deadline, finish, want) in ways {
            let s = Scene::new();
            s.fake(Cli::Codex, STUBBORN);
            let worker = s
                .workers
                .start(WorkerSpec {
                    deadline,
                    ..s.spec(Cli::Codex)
                })
                .unwrap();
            let pids = ["self", "child"].map(|f| read_pid(&s.path(f)));
            let group = worker.process().unwrap().group;
            assert!(lives(group), "{name}");
            assert_eq!(finish(worker), want, "{name}");
            for pid in [pids[0], pids[1], group] {
                assert!(!lives(pid), "{name}: {pid} still runs");
            }
        }
    }

    fn say(lines: &str) -> String {
        format!("cat <<'EOF'\n{}\nEOF\n", lines.trim_end())
    }

    /// Says `before`, and `after` only when it is told to end. The last line has
    /// no newline, so it is still in the buffer.
    fn told_to_end(before: &str, after: &str) -> String {
        format!(
            "last() {{ printf '%s' '{}'; exit 0; }}\ntrap last TERM\n{}touch \"$D/ready\"\n\
             while :; do /bin/sleep 0.05; done",
            after.trim_end(),
            say(before),
        )
    }

    fn all_but_last(lines: &str) -> (&str, &str) {
        lines.trim_end().rsplit_once('\n').unwrap()
    }

    /// Waits for the worker's counts to become `coverage` while it runs.
    fn live(worker: &mut Box<dyn RunningWorker>, coverage: Coverage) -> Tokens {
        let until = Instant::now() + SOON;
        loop {
            let tokens = worker.tokens();
            if tokens.coverage() == coverage {
                return tokens;
            }
            assert!(Instant::now() < until, "no {coverage:?} counts");
            assert_eq!(worker.wait(TICK), None);
        }
    }

    #[test]
    fn counts_come_with_an_answer_and_with_a_failure() {
        let (steps, _) = all_but_last(samples::CLAUDE_FINISHED);
        for (script, done, coverage, output) in [
            (say(samples::CLAUDE_FINISHED), true, Coverage::Complete, 901),
            (
                say(&samples::CLAUDE_FINISHED.replace("\"success\"", "\"error_max_turns\"")),
                false,
                Coverage::Complete,
                901,
            ),
            (say(steps) + "exit 1", false, Coverage::Partial, 45),
        ] {
            let s = Scene::new();
            s.fake(Cli::Claude, &script);
            let mut worker = s.workers.start(s.spec(Cli::Claude)).unwrap();
            let end = worker.wait(SOON).unwrap();
            assert_eq!(matches!(end, WorkerEnd::Done { .. }), done, "{end:?}");
            let tokens = worker.tokens();
            assert_eq!(tokens.coverage(), coverage);
            assert_eq!(tokens.by_model()["claude-haiku-5-5"].output, output);
        }
    }

    #[test]
    fn counts_that_come_after_a_cut_are_there_with_the_end() {
        for stop in [true, false] {
            let s = Scene::new();
            let (steps, result) = all_but_last(samples::AGY_STOPPED);
            s.fake(Cli::Agy, &told_to_end(steps, result));
            let mut spec = s.spec(Cli::Agy);
            if !stop {
                spec.deadline = Duration::from_secs(3);
            }
            let mut worker = s.workers.start(spec).unwrap();
            let want = if stop {
                live(&mut worker, Coverage::Partial);
                worker.stop();
                WorkerEnd::Stopped
            } else {
                WorkerEnd::TimedOut
            };
            assert_eq!(worker.wait(SOON), Some(want));
            assert!(
                s.path("ready").exists(),
                "it was cut before it could say anything"
            );
            let tokens = worker.tokens();
            assert_eq!(tokens.coverage(), Coverage::Complete);
            assert_eq!(tokens.by_model()["gemini-helium-medium"].output, 4_835);
        }
    }

    #[test]
    fn a_claude_worker_that_is_cut_keeps_what_its_messages_said() {
        let s = Scene::new();
        let lines: Vec<&str> = samples::CLAUDE_STOPPED.lines().collect();
        // One message before the stop, and one after it.
        s.fake(Cli::Claude, &told_to_end(&lines[..3].join("\n"), lines[3]));
        let mut worker = s.workers.start(s.spec(Cli::Claude)).unwrap();
        let early = live(&mut worker, Coverage::Partial);
        assert_eq!(early.by_model()["claude-haiku-5-5"].input, 2);
        worker.stop();
        assert_eq!(worker.wait(SOON), Some(WorkerEnd::Stopped));
        let tokens = worker.tokens();
        assert_eq!(tokens.coverage(), Coverage::Partial);
        let counts = tokens.by_model()["claude-haiku-5-5"];
        assert_eq!((counts.input, counts.cache_write_long), (4, 97_145));
    }

    #[test]
    fn a_stopped_codex_worker_has_no_counts() {
        let s = Scene::new();
        // Its second line is an error, which must not hide that it was stopped.
        let agent = r#"{"type":"item.started","item":{"type":"collab_tool_call"}}"#;
        s.fake(Cli::Codex, &told_to_end(samples::CODEX_STOPPED, agent));
        let mut worker = s.workers.start(s.spec(Cli::Codex)).unwrap();
        let until = Instant::now() + SOON;
        while !s.path("ready").exists() {
            assert!(Instant::now() < until);
            assert_eq!(worker.wait(TICK), None);
        }
        worker.stop();
        assert_eq!(worker.wait(SOON), Some(WorkerEnd::Stopped));
        assert_eq!(worker.tokens(), Tokens::default());
    }

    fn grok_turn(id: u64, reason: &str) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":reason,"_meta":{"modelId":"grok",
            "usage":{"inputTokens":100,"outputTokens":5,"cachedReadTokens":60}}}})
    }

    #[test]
    fn a_grok_worker_adds_both_prompts_and_what_comes_after_a_stop() {
        let ask = emit(
            &json!({"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{
                "sessionId":SESSION, "toolCall":{"kind":"execute","rawInput":{"command":"rm a"}},
                "options":[{"optionId":"no","kind":"reject_once"}]}}),
        );
        let refused = format!(
            "{ask}receive\n{}receive\n",
            emit(&grok_turn(6, "cancelled"))
        );
        let answer = update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}),
        );
        let s = Scene::new();
        // What follows the answer is no part of the session.
        let last = format!("{answer}{}printf half", emit(&grok_turn(7, "end_turn")));
        s.grok(GROK_READ, Some(&format!("{refused}{last}")));
        let mut worker = s.workers.start(s.spec(Cli::Grok)).unwrap();
        let end = worker.wait(SOON);
        assert!(matches!(end, Some(WorkerEnd::Done { .. })), "{end:?}");
        let tokens = worker.tokens();
        assert_eq!(tokens.coverage(), Coverage::Complete);
        let counts = tokens.by_model()["grok"];
        assert_eq!(
            (counts.input, counts.cache_read, counts.output),
            (80, 120, 10)
        );

        // It asks once more after the cancel. Nobody may answer it then.
        let late = format!(
            "trap '' TERM\nreceive\n{ask}{}",
            emit(&grok_turn(7, "cancelled"))
        );
        s.grok(GROK_READ, Some(&format!("{refused}{late}")));
        let mut worker = s.workers.start(s.spec(Cli::Grok)).unwrap();
        live(&mut worker, Coverage::Partial);
        worker.stop();
        assert_eq!(worker.wait(SOON), Some(WorkerEnd::Stopped));
        assert_eq!(worker.tokens().by_model()["grok"].output, 10);
    }

    /// Nobody may wait for ever for a worker whose thread hangs.
    #[test]
    fn a_worker_that_cannot_be_ended_holds_up_nobody() {
        let mut worker = CliWorker {
            process: ProcessId {
                group: 0,
                started: 0,
            },
            shared: Arc::default(),
        };
        let started = Instant::now();
        worker.stop_within(Duration::from_millis(100));
        assert_eq!(worker.wait(Duration::ZERO), None);
        *worker.shared.end() = Some(WorkerEnd::Stopped);
        drop(worker);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_saved_process_can_be_ended_later() {
        let s = Scene::new();
        s.fake(Cli::Codex, STUBBORN);
        let mut worker = s.workers.start(s.spec(Cli::Codex)).unwrap();
        let pids = ["self", "child"].map(|f| read_pid(&s.path(f)));
        let saved = serde_json::to_string(&worker.process().unwrap()).unwrap();
        let saved: ProcessId = serde_json::from_str(&saved).unwrap();

        end_leftover(&ProcessId {
            started: saved.started - 1,
            ..saved
        });
        assert!(pids.iter().all(|&pid| lives(pid)));
        end_leftover(&saved);
        for pid in pids {
            assert_gone(pid, Duration::from_secs(1));
        }
        assert!(matches!(worker.wait(SOON), Some(WorkerEnd::Failed { .. })));
    }

    #[test]
    fn a_crash_is_explained_without_the_token() {
        let s = Scene::new();
        s.fake(
            Cli::Codex,
            r#"i=0; while [ $i -lt 900 ]; do echo "noise $SWARMYARD_TOKEN $i" >&2; i=$((i+1)); done
echo "fatal: no $SWARMYARD_TOKEN" >&2; exit 7"#,
        );
        let reason = failed(s.run(s.spec(Cli::Codex)));
        assert!(
            reason.starts_with("Codex: ended with exit status: 7")
                && reason.ends_with("fatal: no [token]"),
            "{reason}"
        );
        assert!(!reason.contains("secret") && reason.chars().count() <= REASON);
    }

    #[test]
    fn endless_output_ends_the_worker() {
        let s = Scene::new();
        s.fake(Cli::Codex, ENDLESS_LINE);
        let reason = failed(s.run(s.spec(Cli::Codex)));
        assert!(reason.contains("too long"), "{reason}");
    }

    #[test]
    fn what_cannot_work_is_refused_before_anything_starts() {
        let s = Scene::new();
        let refused = |spec: WorkerSpec| s.workers.start(spec).map(|_| ()).unwrap_err();
        assert!(refused(s.spec(Cli::Claude)).contains("`claude` is not installed"));
        s.fake(Cli::Claude, "echo started > \"$D/started\"");
        s.fake(Cli::Agy, "echo started > \"$D/started\"");
        s.fake(Cli::Grok, "echo started > \"$D/started\"");
        let claude = || s.spec(Cli::Claude);
        for spec in [
            WorkerSpec {
                cli_model_id: "--x".into(),
                ..claude()
            },
            WorkerSpec {
                effort: "ultra".into(),
                ..claude()
            },
            WorkerSpec {
                token: String::new(),
                ..claude()
            },
            WorkerSpec {
                dir: "relative".into(),
                ..claude()
            },
            WorkerSpec {
                dir: s.path("missing"),
                ..claude()
            },
            WorkerSpec {
                cli_model_id: "opus".into(),
                ..s.spec(Cli::Agy)
            },
            WorkerSpec {
                effort: "max".into(),
                ..s.spec(Cli::Grok)
            },
        ] {
            let shown = format!("{spec:?}");
            assert!(!shown.contains(TOKEN), "{shown}");
            assert!(!refused(spec).contains(TOKEN));
        }
        assert!(!s.path("started").exists());
        assert!(!s.path("work/.agents").exists());
    }

    #[test]
    fn only_plain_commands_are_commands() {
        for ok in [
            "cargo test",
            "./gradlew test",
            "bun run check:types",
            "go test ./... -run=A,B",
        ] {
            assert!(check_command(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            " ls",
            "ls ",
            "-x",
            "a;b",
            "a && b",
            "a|b",
            "a > b",
            "$(a)",
            "`a`",
            "a\nb",
            "a*",
            "a) Bash(b",
            "'a'",
            "\"a\"",
            "~/x",
            "a\\b",
            "{a,b}",
        ] {
            assert!(check_command(bad).is_err(), "{bad:?}");
        }
    }
}
