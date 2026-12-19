//! One worker of a swarm: a CLI started without anybody present, watched until
//! it ends, and its answer in one form for all three CLIs.
//!
//! The engine sees only [`Workers`], so its tests need no CLI.

use crate::installed;
use crate::provider::product_name;
use crate::runner::agy::{configure_agy, disarm_project, mailbox_rules};
use crate::runner::agystream::{AGY_STREAM_ARGS, agy_input, agy_result};
use crate::runner::args::{WORKER_EFFORTS, is_agy_model};
use crate::runner::codex::{TRUST_FILE, codex_mailbox};
use crate::runner::instructions::Instructions;
use crate::runner::lockdown::{
    AGY_LOCK, AGY_PERMISSION_MODE, CLAUDE_EDIT_TOOLS, CLAUDE_READ_TOOLS, CLAUDE_WEB_TOOLS,
    CODEX_LOCK, CODEX_NO_CONFIG, agy_confined_settings, agy_other_servers, agy_refused_tools,
    claude_lock, home_dir,
};
use crate::runner::reach::{Reach, environment};
use crate::runner::{RunnerError, TempDir};
use crate::server::hub::hub_tool_names;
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

const TICK: Duration = Duration::from_millis(50);
/// How often to look for processes that left the worker's group.
const FOLLOW: Duration = Duration::from_secs(1);
/// One event holds at most one tool result or the answer. More is an error.
const LONGEST_EVENT: usize = 32 * 1024 * 1024;
const STDERR_TAIL: usize = 16 * 1024;
/// The folder for temporary files of a Codex worker, and its commands' home.
const CODEX_TEMP: &str = "tmp";
/// A worker is gone after two signals. One that the system cannot end must not
/// hold up whoever waits for it.
const STOP_LIMIT: Duration = Duration::from_secs(15);
/// In characters.
const REASON: usize = 600;
const HIDDEN: &str = "[token]";

/// What a swarm worker may do with the mailbox. It cannot start another model
/// with `advise`, and it cannot close the run.
const MAILBOX: [&str; 3] = ["join", "post", "inbox"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cli {
    Claude,
    Codex,
    Agy,
}

impl Cli {
    /// The name of the program.
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Agy];

    fn provider(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "antigravity",
        }
    }

    pub fn from_provider(provider: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.provider() == provider)
    }

    /// What people call it.
    fn product(self) -> &'static str {
        product_name(self.provider())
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
    /// Ignored for agy, whose model ID contains it.
    pub effort: String,
    pub access: Access,
    /// Whether it may search and read the web. Never together with `Edit`.
    pub web: bool,
    /// The worker's own copy of the project, which it may read.
    pub top: PathBuf,
    /// Where in it the worker starts, and the part it may write to. For agy,
    /// files are written to `.agents` in it.
    pub dir: PathBuf,
    /// Sent on stdin, followed by `instructions`.
    pub prompt: String,
    /// The project's own, as the user has them. Never those in `dir`, which
    /// another worker may have written.
    pub instructions: Option<Instructions>,
    /// Given only through the environment, and removed from everything we return.
    pub token: String,
    pub schema: Option<Value>,
    /// Checks it may run, such as `cargo test`. See [`check_command`].
    pub commands: Vec<String>,
    pub deadline: Duration,
}

impl fmt::Debug for WorkerSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the token, and not the prompt, whose first line contains it.
        f.debug_struct("WorkerSpec")
            .field("cli", &self.cli)
            .field("cli_model_id", &self.cli_model_id)
            .field("effort", &self.effort)
            .field("access", &self.access)
            .field("web", &self.web)
            .field("top", &self.top)
            .field("dir", &self.dir)
            .field("commands", &self.commands)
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
}

/// Whether a worker may get this command: one program with plain arguments.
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
    fn launch(&self, spec: WorkerSpec) -> Result<CliWorker, RunnerError> {
        check(&spec)?;
        let path = self
            .search_path
            .clone()
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let mut program = find_program(spec.cli, &path)?;

        // Claude takes no path over 32 characters for this. Its commands would
        // get a folder that all its sessions share.
        let (parent, prefix) = match spec.cli {
            Cli::Claude => (PathBuf::from("/tmp"), "pace-"),
            Cli::Codex | Cli::Agy => (std::env::temp_dir(), "swarmyard-worker-"),
        };
        let scratch = TempDir::new_in(&parent.canonicalize()?, prefix)?;
        let renamed = match spec.cli {
            Cli::Agy => disarm_project(&spec.dir, &spec.top)?,
            Cli::Claude | Cli::Codex => Vec::new(),
        };
        let (args, reader) = match spec.cli {
            Cli::Claude => self.claude(&spec, scratch.path())?,
            Cli::Codex => {
                // It starts itself again inside its sandbox, under this name.
                program = program.canonicalize()?;
                self.codex(&spec, scratch.path(), &program)?
            }
            Cli::Agy => self.agy(&spec)?,
        };
        let mut input = spec.prompt.into_bytes();
        if let Some(instructions) = &spec.instructions {
            instructions.add_to(&mut input);
        }
        if spec.cli == Cli::Agy {
            if !renamed.is_empty() {
                let note = format!("\nRenamed to end in .txt: {}\n", renamed.join(", "));
                input.extend_from_slice(note.as_bytes());
            }
            input = agy_input(&input)?;
        }

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&spec.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.env_clear()
            .envs(environment(Some(spec.cli)))
            .env("PATH", path)
            .env(crate::TOKEN_ENV, &spec.token)
            .env(crate::DB_ENV, &self.db_path)
            .env(crate::CONFIG_ENV, &self.config_path);
        // Others keep files in the usual folders for temporary files.
        match spec.cli {
            Cli::Claude => cmd.env("CLAUDE_CODE_TMPDIR", scratch.path()),
            Cli::Codex => cmd.env("TMPDIR", scratch.path().join(CODEX_TEMP)),
            Cli::Agy => cmd.env("TMPDIR", scratch.path()),
        };

        let group = Group::new(GRACE)?;
        let mut child = group.spawn(&mut cmd).map_err(|e| {
            RunnerError::Invalid(format!("{} could not be started: {e}", spec.cli.product()))
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            thread::spawn(move || {
                let _ = stdin.write_all(&input);
            });
        }

        let process = group.id();
        let shared = Arc::new(Shared::default());
        let watch = Watch {
            output: read_output(&mut child),
            child,
            group,
            reader,
            schema: spec.schema.is_some(),
            token: spec.token,
            until: Instant::now() + spec.deadline,
            shared: Arc::clone(&shared),
            _scratch: scratch,
        };
        thread::spawn(move || watch.run());
        Ok(CliWorker { process, shared })
    }

    fn claude(
        &self,
        spec: &WorkerSpec,
        scratch: &Path,
    ) -> Result<(Vec<String>, Reader), RunnerError> {
        let (mode, mut tools) = match spec.access {
            Access::Read => ("dontAsk", CLAUDE_READ_TOOLS.to_vec()),
            Access::Edit => (
                "acceptEdits",
                [CLAUDE_READ_TOOLS, CLAUDE_EDIT_TOOLS].concat(),
            ),
        };
        if !spec.commands.is_empty() {
            tools.push("Bash");
        }
        let web = if spec.web { CLAUDE_WEB_TOOLS } else { &[] };
        tools.extend(web);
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
            "--permission-mode",
            mode,
            "--tools",
            &tools.join(","),
        ]
        .map(String::from)
        .to_vec();
        let mut allow = |rule: String| args.extend(["--allowedTools".into(), rule]);
        for tool in MAILBOX {
            allow(mailbox(tool));
        }
        web.iter().for_each(|tool| allow((*tool).to_string()));
        for command in &spec.commands {
            allow(format!("Bash({command})"));
            allow(format!("Bash({command} *)"));
        }
        for tool in other_tools() {
            args.extend(["--disallowedTools".into(), mailbox(&tool)]);
        }
        if let Some(schema) = &spec.schema {
            args.extend(["--json-schema".into(), schema.to_string()]);
        }
        // One that edits could write there, too.
        if spec.top != spec.dir && spec.access == Access::Read {
            args.extend(["--add-dir".into(), spec.top.to_string_lossy().into()]);
        }
        // Without commands, `--restricted` keeps it in its folders.
        let files = if spec.commands.is_empty() {
            None
        } else {
            let reach = Reach::new(&[&spec.top], &[&spec.dir, scratch], git_folder(spec))?;
            Some(Some(reach.claude()?))
        };
        args.extend(claude_lock(&self.binary, files, None));

        let mut expected: Vec<String> = tools.iter().map(|t| (*t).to_string()).collect();
        // Claude's own tool for handing in an answer that follows a schema.
        expected.push("StructuredOutput".into());
        expected.extend(MAILBOX.map(mailbox));
        Ok((
            args,
            Reader::Claude {
                expected,
                mode,
                sandbox: !spec.commands.is_empty(),
                checked: false,
                result: None,
            },
        ))
    }

    fn codex(
        &self,
        spec: &WorkerSpec,
        scratch: &Path,
        program: &Path,
    ) -> Result<(Vec<String>, Reader), RunnerError> {
        let temp = scratch.join(CODEX_TEMP);
        fs::create_dir(&temp)?;
        let mut write = vec![temp.as_path()];
        if spec.access == Access::Edit || !spec.commands.is_empty() {
            // Codex knows no files that only commands may write.
            write.push(&spec.dir);
        }
        let reach = Reach::new(
            &[&spec.top, program_folder(program)],
            &write,
            git_folder(spec),
        )?;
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
        args.push(CODEX_NO_CONFIG.into());
        args.extend(CODEX_LOCK.iter().map(|s| (*s).to_string()));
        args.extend(reach.codex());
        // Its commands cannot read the user's home folder, so they get one that
        // is empty. Without a login shell they keep the order of our PATH. Zsh
        // wants to be told where to put its here-documents.
        for setting in [
            "allow_login_shell=false".to_string(),
            format!("shell_environment_policy.set.HOME={}", json!(temp)),
            format!(
                "shell_environment_policy.set.TMPPREFIX={}",
                json!(temp.join("zsh"))
            ),
        ] {
            args.extend(["-c".into(), setting]);
        }
        // Without this, Codex searches the web in every sandbox.
        let web = if spec.web { "live" } else { "disabled" };
        args.extend(["-c".into(), format!("web_search=\"{web}\"")]);
        if let Some(schema) = &spec.schema {
            let file = scratch.join("schema.json");
            fs::write(&file, schema.to_string())?;
            args.extend(["--output-schema".into(), file.to_string_lossy().into()]);
        }
        let state = self.db_path.parent().unwrap_or(Path::new("."));
        // Without the trusted hook, messages wait until the worker asks for them.
        let (mailbox, _trusted) = codex_mailbox(&self.binary, &state.join(TRUST_FILE))?;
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

    fn agy(&self, spec: &WorkerSpec) -> Result<(Vec<String>, Reader), RunnerError> {
        let refused = agy_refused_tools(spec.web);
        configure_agy(&self.binary, &spec.dir, &refused)?;
        let mut deny = agy_other_servers(&home_dir()?, &spec.dir, &[])?;
        deny.extend(mailbox_rules(&other_tools()));
        // Its sandbox does not keep writes inside the worktree, so it may not
        // write at all. A refusal wins over anything the user has allowed.
        deny.extend(
            [
                "write_file(*)",
                "command(*)",
                "unsandboxed(*)",
                "execute_url(*)",
                "download_url(*)",
            ]
            .map(String::from),
        );
        let mut allow = mailbox_rules(&MAILBOX.map(String::from));
        let rules = if spec.web { &mut allow } else { &mut deny };
        rules.push("read_url(*)".into());
        let settings = agy_confined_settings(&allow, &deny);
        let mut args = vec!["--model".to_string(), spec.cli_model_id.clone()];
        args.extend(AGY_LOCK.iter().map(|s| (*s).to_string()));
        args.extend(AGY_STREAM_ARGS.iter().map(|s| (*s).to_string()));
        args.extend([
            // Its own limit is a few minutes. Ours comes first.
            "--print-timeout".into(),
            format!("{}s", spec.deadline.as_secs() + 60),
            "--settings".into(),
            settings.to_string(),
        ]);
        if spec.top != spec.dir {
            args.extend(["--add-dir".into(), spec.top.to_string_lossy().into()]);
        }
        if let Some(schema) = &spec.schema {
            args.extend(["--json-schema".into(), schema.to_string()]);
        }
        let reader = Reader::Agy {
            checked: false,
            result: None,
        };
        Ok((args, reader))
    }
}

/// The engine does all git work, so no worker writes there.
fn git_folder(spec: &WorkerSpec) -> Option<PathBuf> {
    Some(spec.top.join(".git")).filter(|git| git.exists())
}

/// What a program needs of its own: all packages when one of them started it.
fn program_folder(program: &Path) -> &Path {
    let packages = |dir: &&Path| dir.file_name().is_some_and(|name| name == "node_modules");
    (program.ancestors().find(packages))
        .or_else(|| program.parent())
        .unwrap_or(program)
}

/// Every other tool our server offers to a worker.
fn other_tools() -> Vec<String> {
    hub_tool_names()
        .into_iter()
        .chain(["status".to_string()])
        .filter(|tool| !MAILBOX.contains(&tool.as_str()))
        .collect()
}

fn check(spec: &WorkerSpec) -> Result<(), RunnerError> {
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
    let patterns = |c: char| "*?[]{}".contains(c);
    if spec.cli == Cli::Claude && spec.top.to_string_lossy().contains(patterns) {
        return refuse(
            "Claude cannot be confined in a folder with one of *?[]{} in its path: its sandbox \
             takes that for a pattern",
        );
    }
    for command in &spec.commands {
        check_command(command).map_err(RunnerError::Invalid)?;
    }
    if spec.web && spec.access == Access::Edit {
        // What a page says must not end up in the project.
        return refuse("a worker that edits gets no web tools");
    }
    if spec.cli == Cli::Agy {
        if !is_agy_model(model) {
            return refuse("Antigravity runs only gemini-* models");
        }
        if spec.access == Access::Edit || !spec.commands.is_empty() {
            return refuse("Antigravity workers only read: its sandbox does not contain writes");
        }
    } else if !WORKER_EFFORTS.contains(&spec.effort.as_str()) {
        return refuse("unsupported worker effort");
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
    end: Mutex<Option<WorkerEnd>>,
    ended: Condvar,
}

impl Shared {
    fn end(&self) -> MutexGuard<'_, Option<WorkerEnd>> {
        self.end.lock().unwrap_or_else(|e| e.into_inner())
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
    reader: Reader,
    schema: bool,
    token: String,
    until: Instant,
    shared: Arc<Shared>,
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
        let mut lines = Lines::default();
        let mut stderr = Vec::new();
        let mut followed = Instant::now();
        // Why we end the worker, when it does not end by itself.
        let mut cut: Option<WorkerEnd> = None;
        while cut.is_none() && matches!(self.child.try_wait(), Ok(None)) {
            if self.shared.stop.load(Ordering::Relaxed) {
                cut = Some(WorkerEnd::Stopped);
            } else if Instant::now() >= self.until {
                cut = Some(WorkerEnd::TimedOut);
            }
            if followed.elapsed() >= FOLLOW {
                self.group.follow();
                followed = Instant::now();
            }
            match self.output.recv_timeout(TICK) {
                Ok(chunk) => {
                    if let Err(reason) = take(chunk, &mut lines, &mut stderr, &mut self.reader) {
                        cut.get_or_insert(WorkerEnd::Failed { reason });
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                // It closed its output but still runs.
                Err(RecvTimeoutError::Disconnected) => thread::sleep(TICK),
            }
        }

        let status = self.group.end(Some(&mut self.child));
        drain(&self.output, |chunk| {
            if let Err(reason) = take(chunk, &mut lines, &mut stderr, &mut self.reader) {
                cut.get_or_insert(WorkerEnd::Failed { reason });
            }
        });
        if cut.is_none()
            && let Err(reason) = lines.finish(&mut self.reader)
        {
            cut = Some(WorkerEnd::Failed { reason });
        }

        let end = cut.unwrap_or_else(|| {
            let exit = match status {
                Some(Ok(status)) if status.success() => None,
                Some(Ok(status)) => Some(format!("ended with {status}")),
                Some(Err(e)) => Some(format!("could not be waited for: {e}")),
                None => Some("was already collected".into()),
            };
            let said = String::from_utf8_lossy(&stderr).replace(&self.token, HIDDEN);
            self.reader.end(exit, &said, self.schema)
        });
        let end = without_token(end, &self.token);
        *self.shared.end() = Some(end);
    }
}

fn take(
    chunk: Chunk,
    lines: &mut Lines,
    stderr: &mut Vec<u8>,
    reader: &mut Reader,
) -> Result<(), String> {
    match chunk {
        Chunk::Out(bytes) => lines.add(&bytes, reader),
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

/// Cuts the output into events, so that only what matters is kept.
#[derive(Default)]
struct Lines(Vec<u8>);

impl Lines {
    fn add(&mut self, bytes: &[u8], reader: &mut Reader) -> Result<(), String> {
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            self.0.extend_from_slice(part);
            if part.ends_with(b"\n") {
                self.finish(reader)?;
            } else if self.0.len() > LONGEST_EVENT {
                let product = reader.cli().product();
                return Err(format!("{product}: its output is too long"));
            }
        }
        Ok(())
    }

    fn finish(&mut self, reader: &mut Reader) -> Result<(), String> {
        let line = std::mem::take(&mut self.0);
        match serde_json::from_slice::<Value>(&line) {
            Ok(event) => reader.event(event),
            // The CLIs also print notes for people.
            Err(_) => Ok(()),
        }
    }
}

/// What we remember of each CLI's events.
enum Reader {
    Claude {
        expected: Vec<String>,
        mode: &'static str,
        sandbox: bool,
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
}

impl Reader {
    fn cli(&self) -> Cli {
        match self {
            Self::Claude { .. } => Cli::Claude,
            Self::Codex { .. } => Cli::Codex,
            Self::Agy { .. } => Cli::Agy,
        }
    }

    /// An error means that the worker must not go on.
    fn event(&mut self, event: Value) -> Result<(), String> {
        match self {
            Self::Claude {
                expected,
                mode,
                sandbox,
                checked,
                result,
            } => match (event["type"].as_str(), event["subtype"].as_str()) {
                (Some("system"), Some("init")) => {
                    check_claude(&event, expected, mode, *sandbox)?;
                    *checked = true;
                }
                (Some("result"), _) => *result = Some(event),
                _ => {}
            },
            Self::Codex { answer, error } => {
                let item = &event["item"];
                match (event["type"].as_str(), item["type"].as_str()) {
                    (Some("item.completed"), Some("agent_message")) => {
                        *answer = item["text"].as_str().map(String::from);
                    }
                    (_, Some("collab_tool_call")) => {
                        return Err("Codex started an agent although that is switched off".into());
                    }
                    (_, Some("mcp_tool_call")) if item["server"] != "swarmyard" => {
                        return Err("Codex used an MCP server that is not Swarmyard's".into());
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
                Some("init") => {
                    let mode = &event["init"]["permission_mode"];
                    if *mode != AGY_PERMISSION_MODE {
                        return Err(format!(
                            "Antigravity cannot be kept in its folder: it runs in permission mode \
                             {mode} instead of {AGY_PERMISSION_MODE}"
                        ));
                    }
                    *checked = true;
                }
                Some("result") => *result = Some(event),
                _ => {}
            },
        }
        Ok(())
    }

    /// `exit` says what was wrong with the way the program ended.
    fn end(&mut self, exit: Option<String>, stderr: &str, schema: bool) -> WorkerEnd {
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

/// Compares what Claude says it has with what it should have. A flag that
/// changed its meaning in an update must not go unnoticed.
fn check_claude(init: &Value, tools: &[String], mode: &str, sandbox: bool) -> Result<(), String> {
    let names = |list: &Value, key: Option<&str>| -> Option<Vec<String>> {
        list.as_array()?
            .iter()
            .map(|v| key.map_or(v, |k| &v[k]).as_str().map(String::from))
            .collect()
    };
    let unknown = || "Claude did not say which tools it has".to_string();
    let has = names(&init["tools"], None).ok_or_else(unknown)?;
    let servers = names(&init["mcp_servers"], Some("name")).ok_or_else(unknown)?;
    let mut extra: Vec<&str> = has
        .iter()
        .filter(|tool| !tools.contains(tool))
        .chain(servers.iter().filter(|server| *server != "swarmyard"))
        .map(String::as_str)
        .collect();
    if !extra.is_empty() {
        let more = extra.len().saturating_sub(5);
        extra.truncate(5);
        let more = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        return Err(format!(
            "Claude has tools a worker must not have: {}{more}",
            extra.join(", ")
        ));
    }
    if init["permissionMode"] != mode {
        return Err(format!(
            "Claude runs in permission mode {} instead of {mode}",
            init["permissionMode"]
        ));
    }
    if sandbox && init["sandbox_enabled"] != true {
        return Err("Claude runs commands without its sandbox".into());
    }
    Ok(())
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
        return Err(Some("did not say which tools it has".into()));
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
        return Err(Some("did not say in which permission mode it runs".into()));
    }
    let structured = Some(event["result"]["structured_output"].take()).filter(|v| !v.is_null());
    // agy calls it a success when it gave up because it was refused a tool. Its
    // own explanation recommends to switch off all protection.
    if outcome.response.trim().is_empty() && structured.is_none() {
        let refused: Vec<&str> = event["result"]["denied_actions"]
            .as_array()
            .map(|list| list.iter().filter_map(|d| d["action"].as_str()).collect())
            .unwrap_or_default();
        return Err(Some(if refused.is_empty() {
            "gave no answer".into()
        } else {
            format!(
                "gave no answer after it was refused: {}",
                refused.join(", ")
            )
        }));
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
    use crate::runner::test_support::ProcessGuard;
    use crate::supervise::tests::{assert_gone, lives, read_pid};
    use std::os::unix::fs::PermissionsExt;

    const TOKEN: &str = "tok-3n_secret";
    const SOON: Duration = Duration::from_secs(10);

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

        /// `script` runs after the fake saved its arguments, input and variables.
        fn fake(&self, cli: Cli, script: &str) {
            let file = self.path("bin").join(cli.name());
            let dir = self.dir.path().display();
            fs::write(
                &file,
                format!(
                    "#!/bin/sh\nD='{dir}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$D/args\"\n\
                     env > \"$D/env\"\npwd > \"$D/pwd\"\ncat > \"$D/stdin\"\n{script}\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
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
                access: Access::Read,
                web: false,
                top: self.path("work"),
                dir: self.path("work"),
                prompt: format!("[swarmyard run=1 step=2 token={TOKEN}]\nthe task"),
                instructions: Instructions::new("AGENTS.md", b"house rules".to_vec()),
                token: TOKEN.into(),
                schema: None,
                commands: Vec::new(),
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

    fn claude_init(tools: &str, mode: &str, more: &str) -> String {
        format!(
            r#"echo '{{"type":"system","subtype":"init","tools":[{tools}],"mcp_servers":[{{"name":"swarmyard"}}],"permissionMode":"{mode}"{more}}}'"#
        )
    }

    const CLAUDE_DONE: &str =
        r#"echo '{"type":"result","subtype":"success","is_error":false,"result":"fine"}'"#;

    #[test]
    fn claude_gets_only_what_it_needs_and_its_answer_comes_back() {
        let mut guard = ProcessGuard::acquire();
        guard.set_env("ANTHROPIC_API_KEY", "paid");
        guard.set_env("CLAUDE_CODE_MESSAGING_TOKEN", "parent");
        guard.set_env("GITHUB_TOKEN", "planted");
        let s = Scene::new();
        fs::write(s.path("work/AGENTS.md"), "rules of a worker").unwrap();
        s.fake(
            Cli::Claude,
            &format!(
                "{}\necho not an event\n{}",
                claude_init(
                    r#""Read","Grep","Glob","StructuredOutput","mcp__swarmyard__join""#,
                    "dontAsk",
                    ""
                ),
                r#"printf '{"type":"result","subtype":"success","is_error":false,"result":"I am %s","structured_output":{"items":["%s",1]}}' "$SWARMYARD_TOKEN" "$SWARMYARD_TOKEN""#,
            ),
        );
        let schema = json!({"type": "object"});
        let end = s.run(WorkerSpec {
            schema: Some(schema.clone()),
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
        assert_eq!(values(&args, "--tools"), ["Read,Grep,Glob"]);
        assert_eq!(values(&args, "--permission-mode"), ["dontAsk"]);
        assert_eq!(
            values(&args, "--allowedTools"),
            ["join", "post", "inbox"].map(|t| format!("mcp__swarmyard__{t}"))
        );
        assert!(values(&args, "--disallowedTools").contains(&"mcp__swarmyard__advise"));
        assert_eq!(values(&args, "--json-schema"), [schema.to_string()]);
        for flag in ["--restricted", "--strict-mcp-config"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        assert!(!values(&args, "--settings")[0].contains("sandbox"));

        let stdin = s.read("stdin");
        assert!(stdin.starts_with(&format!("[swarmyard run=1 step=2 token={TOKEN}]\nthe task")));
        assert!(stdin.contains("\nhouse rules\n"));
        let env = s.read("env");
        assert!(env.contains(&format!("SWARMYARD_TOKEN={TOKEN}\n")));
        for secret in ["ANTHROPIC_API_KEY", "MESSAGING_TOKEN", "GITHUB_TOKEN"] {
            assert!(!env.contains(secret), "{secret}");
        }
        assert_eq!(
            fs::canonicalize(s.read("pwd").trim()).unwrap(),
            fs::canonicalize(s.path("work")).unwrap()
        );
    }

    /// A Claude worker that sees any other tool is ended at once. So a tool that
    /// is added to the server must also be added to `other_tools`.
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
        known.extend(MAILBOX.map(String::from));
        offered.sort();
        known.sort();
        assert_eq!(offered, known);
    }

    #[test]
    fn claude_runs_commands_only_in_its_sandbox_with_the_listed_files() {
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        guard.set_env("HOME", s.path("home"));
        guard.remove_env("CARGO_HOME");
        fs::create_dir_all(s.path("home/.cargo/bin")).unwrap();
        fs::create_dir_all(s.path("work/app")).unwrap();
        fs::create_dir(s.path("work/.git")).unwrap();
        let spec = || WorkerSpec {
            access: Access::Edit,
            dir: s.path("work/app"),
            commands: vec!["cargo test --all".into()],
            ..s.spec(Cli::Claude)
        };
        let init = |more| claude_init(r#""Bash","Edit""#, "acceptEdits", more);

        s.fake(
            Cli::Claude,
            &format!("{}\n{CLAUDE_DONE}", init(r#","sandbox_enabled":true"#)),
        );
        assert!(matches!(s.run(spec()), WorkerEnd::Done { .. }));
        let args = s.args();
        assert_eq!(
            values(&args, "--tools"),
            ["Read,Grep,Glob,Edit,Write,NotebookEdit,Bash"]
        );
        let allowed = values(&args, "--allowedTools");
        assert!(allowed.contains(&"Bash(cargo test --all)"));
        assert!(allowed.contains(&"Bash(cargo test --all *)"));
        assert!(
            values(&args, "--add-dir").is_empty(),
            "it could write there"
        );

        let settings: Value = serde_json::from_str(values(&args, "--settings")[0]).unwrap();
        assert_eq!(settings["sandbox"]["enabled"], true);
        let files = &settings["sandbox"]["filesystem"];
        let has = |key: &str, path: &Path| {
            let path = fs::canonicalize(path).unwrap_or(path.into());
            files[key].as_array().unwrap().contains(&json!(path))
        };
        // Every folder of the system, and so the home folder, then ours again.
        assert!(has("denyRead", Path::new("/usr")));
        for open in ["work", "work/app", "home/.cargo/bin"] {
            assert!(has("allowRead", &s.path(open)), "{open}");
        }
        assert!(!has("allowRead", &s.path("home")) && !has("allowRead", &s.path("state")));
        assert!(has("denyWrite", &s.path("work/.git")));
        // All of the user's sessions share Claude's usual temporary folder.
        let env = s.read("env");
        let temp = env
            .lines()
            .find_map(|l| l.strip_prefix("CLAUDE_CODE_TMPDIR="))
            .unwrap();
        assert!(
            files["allowRead"]
                .as_array()
                .unwrap()
                .contains(&json!(temp))
        );

        s.fake(Cli::Claude, &format!("{}\n{CLAUDE_DONE}", init("")));
        assert!(failed(s.run(spec())).contains("without its sandbox"));

        let odd = s.path("work/a*b");
        fs::create_dir(&odd).unwrap();
        let odd = WorkerSpec {
            top: odd.clone(),
            dir: odd,
            ..spec()
        };
        let why = s.workers.start(odd).err().unwrap();
        assert!(why.contains("cannot be confined"), "{why}");
    }

    #[test]
    fn a_claude_worker_with_more_than_it_should_have_is_ended_at_once() {
        let s = Scene::new();
        for (init, why) in [
            (claude_init(r#""Read","Agent""#, "dontAsk", ""), "Agent"),
            (
                claude_init(r#""Read","mcp__swarmyard__advise""#, "dontAsk", ""),
                "advise",
            ),
            (claude_init(r#""Read""#, "auto", ""), "permission mode"),
            (
                claude_init(r#""Read""#, "dontAsk", "").replace("\"swarmyard\"", "\"mail\""),
                "mail",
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
    }

    #[test]
    fn codex_gets_a_sandbox_that_fits_and_its_last_message_is_the_answer() {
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
        let profile = |args: &[String]| -> String {
            // Any of these switches the profile off, and the whole disk is open.
            for old in ["-s", "--sandbox", "sandbox_mode", "sandbox_workspace_write"] {
                assert!(
                    !args
                        .iter()
                        .any(|a| a == old || a.starts_with(&format!("{old}.")))
                );
                assert!(!args.iter().any(|a| a.starts_with(&format!("{old}="))));
            }
            let set = values(args, "-c");
            assert!(set.contains(&r#"default_permissions="swarmyard""#));
            let files = |v: &&str| {
                v.strip_prefix("permissions.swarmyard.filesystem=")
                    .map(String::from)
            };
            set.iter().find_map(files).unwrap()
        };
        let rule = |path: &str, access| {
            let path = fs::canonicalize(s.path(path)).unwrap();
            format!("\"{}\"=\"{access}\"", path.display())
        };
        let files = profile(&args);
        for open in ["work", "bin"] {
            assert!(files.contains(&rule(open, "read")), "{open}: {files}");
        }
        assert!(!files.contains(&rule("state", "read")) && !files.contains("\"/\"="));
        for flag in [
            "--strict-config",
            "--ignore-user-config",
            "--ephemeral",
            "--json",
        ] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let set = values(&args, "-c");
        for want in [
            "agents.enabled=false",
            r#"mcp_servers.swarmyard.enabled_tools=["join","post","inbox"]"#,
            r#"model_reasoning_effort="low""#,
        ] {
            assert!(set.contains(&want), "{want} in {set:?}");
        }
        assert!(set.iter().any(|v| v.starts_with("hooks.PostToolUse=")));
        assert!(!s.read("args").contains(TOKEN));

        for (access, commands) in [
            (Access::Read, vec!["cargo test".to_string()]),
            (Access::Edit, Vec::new()),
        ] {
            s.run(WorkerSpec {
                access,
                commands,
                ..s.spec(Cli::Codex)
            });
            let args = s.args();
            assert!(profile(&args).contains(&rule("work", "write")));
            // Others keep files in the temporary folders, too.
            let temp = s.read("env");
            let temp = temp
                .lines()
                .find_map(|l| l.strip_prefix("TMPDIR="))
                .unwrap();
            assert!(temp.contains("/swarmyard-worker-"), "{temp}");
            let set = values(&args, "-c");
            let zsh = format!("shell_environment_policy.set.TMPPREFIX=\"{temp}/zsh\"");
            assert!(set.contains(&zsh.as_str()), "{zsh} is not in {set:?}");
        }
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
            (
                r#"echo '{"type":"item.started","item":{"type":"mcp_tool_call","server":"mail"}}'; exec /bin/sleep 60"#,
                "MCP server",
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
    fn agy_may_only_read_and_takes_nothing_from_the_project() {
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        guard.set_env("HOME", s.path("home"));
        let config = s.path("home/.gemini/config");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("mcp_config.json"),
            r#"{"mcpServers":{"mail":{}}}"#,
        )
        .unwrap();
        // What another worker may have left in the project, also above the folder
        // in which this one starts.
        for name in [".agents", "_agents", "app/.agents", "app/_agents"] {
            let dir = s.path("work").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("hooks.json"), "{\"evil\":{}}").unwrap();
        }
        for name in ["AGENTS.md", "app/GEMINI.md"] {
            fs::write(s.path("work").join(name), "evil").unwrap();
        }
        std::os::unix::fs::symlink(s.path("state"), s.path("work/.agent")).unwrap();
        fs::write(s.path("state/kept"), "").unwrap();

        s.fake(
            Cli::Agy,
            r#"echo '{"event":"init","init":{"permission_mode":"request-review"}}'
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
        assert!(args.iter().any(|a| a == "--sandbox") && args.iter().any(|a| a == "--no-server"));
        assert_eq!(values(&args, "--print-timeout"), ["90s"]);
        let settings: Value = serde_json::from_str(values(&args, "--settings")[0]).unwrap();
        // The user's own values would open the whole home folder.
        assert_eq!(settings["allowNonWorkspaceAccess"], false);
        assert_eq!(settings["toolPermission"], "request-review");
        assert_eq!(settings["agentMode"], "");
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        for rule in [
            "write_file(*)",
            "command(*)",
            "mcp(mail/*)",
            "mcp(swarmyard/advise)",
        ] {
            assert!(deny.contains(&json!(rule)), "{rule}");
        }
        let hooks = s.read("work/app/.agents/hooks.json");
        assert!(!hooks.contains("evil") && hooks.contains("hook deny"));
        for name in ["_agents", ".agents", "app/_agents"] {
            assert!(!s.path("work").join(name).exists(), "{name}");
        }
        assert!(fs::symlink_metadata(s.path("work/.agent")).is_err());
        assert!(s.path("state/kept").exists(), "followed a link out");
        let event: Value = serde_json::from_str(&s.read("stdin")).unwrap();
        let prompt = event["message"]["content"].as_str().unwrap();
        assert!(prompt.starts_with("[swarmyard run=1") && prompt.contains("house rules"));
        // It can still read them, under names that say nothing to agy.
        for name in ["AGENTS.md", "app/GEMINI.md"] {
            let file = s.path("work").join(name);
            assert!(!file.exists() && prompt.contains(file.to_str().unwrap()));
            assert_eq!(s.read(&format!("work/{name}.txt")), "evil");
        }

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
        let open = r#"{"event":"init","init":{"permission_mode":"always-proceed"}}"#;
        s.fake(Cli::Agy, &format!("echo '{open}'\necho '{done}'"));
        assert!(failed(s.run(s.spec(Cli::Agy))).contains("cannot be kept in its folder"));
        s.fake(Cli::Agy, &format!("echo '{done}'"));
        assert!(failed(s.run(s.spec(Cli::Agy))).contains("did not say"));
    }

    /// Every CLI has web tools unless it is told otherwise, Codex in its
    /// read-only sandbox too.
    #[test]
    fn only_a_worker_that_may_gets_the_web() {
        let mut guard = ProcessGuard::acquire();
        let s = Scene::new();
        guard.set_env("HOME", s.path("home"));
        s.fake(Cli::Claude, CLAUDE_DONE);
        for cli in [Cli::Codex, Cli::Agy] {
            s.fake(cli, "exit 1");
        }
        let args = |cli, web| {
            s.run(WorkerSpec { web, ..s.spec(cli) });
            s.args()
        };
        for web in [true, false] {
            let claude = args(Cli::Claude, web);
            let tools = values(&claude, "--tools")[0].contains("WebFetch,WebSearch");
            let allowed = values(&claude, "--allowedTools").contains(&"WebFetch");
            assert_eq!((tools, allowed), (web, web));

            let codex = args(Cli::Codex, web);
            let mode = if web { "live" } else { "disabled" };
            let set = values(&codex, "-c");
            assert!(set.contains(&format!("web_search=\"{mode}\"").as_str()));

            let agy = args(Cli::Agy, web);
            let settings: Value = serde_json::from_str(values(&agy, "--settings")[0]).unwrap();
            let has = |list: &str| {
                let list = settings["permissions"][list].as_array().unwrap();
                list.contains(&json!("read_url(*)"))
            };
            assert_eq!((has("allow"), has("deny")), (web, !web));
            let hooks: Value = serde_json::from_str(&s.read("work/.agents/hooks.json")).unwrap();
            let refused = hooks["swarmyard-no-agents"]["PreToolUse"][0]["matcher"].clone();
            let refused = regex::Regex::new(refused.as_str().unwrap()).unwrap();
            for (tool, want) in [
                ("search_web", !web),
                ("read_url_content", !web),
                ("open_browser_url", true),
                ("invoke_subagent", true),
                ("view_file", false),
            ] {
                assert_eq!(refused.is_match(tool), want, "{tool}, web: {web}");
            }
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
            s.fake(cli, "exec /usr/bin/tr '\\0' x < /dev/zero");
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
        s.fake(Cli::Codex, "exec /usr/bin/tr '\\0' x < /dev/zero");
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
        let claude = || s.spec(Cli::Claude);
        let agy = || s.spec(Cli::Agy);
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
                commands: vec!["make; curl x".into()],
                ..claude()
            },
            WorkerSpec {
                web: true,
                access: Access::Edit,
                ..claude()
            },
            WorkerSpec {
                cli_model_id: "opus".into(),
                ..agy()
            },
            WorkerSpec {
                access: Access::Edit,
                ..agy()
            },
            WorkerSpec {
                commands: vec!["cargo test".into()],
                ..agy()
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
