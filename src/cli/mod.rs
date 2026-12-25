//! CLI dispatch and shared `CliEnv` dependency container.

pub mod advisor;
pub mod audit;
pub mod collect;
pub mod exec;
pub mod guard;
pub mod hook;
pub mod install;
pub mod prompt;
pub mod redeem;
pub mod serve;
pub mod status;
pub mod swarm;
pub mod uninstall;
pub mod update;
pub mod usage;

use crate::advice::{DesktopNotifier, Notifier};
use crate::chooser;
use crate::config::{Config, ConfigError, ConfigReloader};
use crate::guard::OnlineCheck;
use crate::provider::ProviderReader;
use crate::provider::antigravity::AntigravityReader;
use crate::provider::claude::ClaudeReader;
use crate::provider::codex::{CodexApi, CodexClient};
use crate::runner::Runner;
use crate::server::{self, ToolMode};
use crate::store::{Store, StoreError};
use jiff::Timestamp;
use std::collections::{BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Message(String),
}

pub(crate) type ConfigSource = Arc<dyn Fn() -> Result<Arc<Config>, ConfigError> + Send + Sync>;

pub type MissingSource = Arc<dyn Fn() -> BTreeSet<String> + Send + Sync>;

/// Global options, streams, and external adapters (injectable in tests).
pub struct CliEnv {
    pub config_path: PathBuf,
    pub db_path: PathBuf,
    pub stdin: Box<dyn Read + Send>,
    pub stdout: Box<dyn Write + Send>,
    pub stderr: Box<dyn Write + Send>,
    pub readers: HashMap<String, Arc<dyn ProviderReader>>,
    pub codex: Arc<dyn CodexApi>,
    pub notifier: Arc<dyn Notifier>,
    pub now: Arc<dyn Fn() -> Timestamp + Send + Sync>,
    pub guard_online: Arc<dyn Fn(&str) -> OnlineCheck + Send + Sync>,
    /// The providers whose CLI is not on this Mac, looked up at every call.
    pub missing: MissingSource,
}

#[derive(Default, PartialEq, Eq)]
struct Switches {
    mode: Option<String>,
    priority: Option<String>,
}

impl Switches {
    fn read(db: &Path, now: Timestamp) -> Self {
        crate::modes::read_state(db, |tx| {
            Ok(Self {
                mode: crate::modes::current(tx, now)?,
                priority: crate::priority::current(tx)?,
            })
        })
        .unwrap_or_default()
    }

    fn apply(&self, mut cfg: Config) -> Config {
        if let Some(mode) = &self.mode {
            cfg = crate::modes::applied(&cfg, mode);
        }
        if let Some(provider) = &self.priority {
            cfg = crate::priority::applied(&cfg, provider);
        }
        cfg
    }
}

impl CliEnv {
    pub fn new_default() -> Self {
        Self::with_io(
            Box::new(io::stdin()),
            Box::new(io::stdout()),
            Box::new(io::stderr()),
        )
    }

    pub fn with_io(
        stdin: Box<dyn Read + Send>,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
    ) -> Self {
        let cx = Arc::new(CodexClient::new(Vec::new()));
        let claude = Arc::new(ClaudeReader::new(
            Vec::new(),
            ClaudeReader::default_config_dir(),
        ));
        let agy = Arc::new(AntigravityReader::new());

        let mut readers: HashMap<String, Arc<dyn ProviderReader>> = HashMap::new();
        readers.insert(claude.name().to_string(), claude);
        readers.insert(
            cx.name().to_string(),
            Arc::clone(&cx) as Arc<dyn ProviderReader>,
        );
        readers.insert(agy.name().to_string(), agy);

        Self {
            config_path: PathBuf::new(),
            db_path: PathBuf::new(),
            stdin,
            stdout,
            stderr,
            readers,
            codex: cx,
            notifier: Arc::new(DesktopNotifier),
            now: Arc::new(Timestamp::now),
            guard_online: Arc::new(crate::guard::host_online),
            missing: Arc::new(crate::installed::missing),
        }
    }

    /// The config file this command uses: `--config`, else the default path.
    pub fn config_file(&self) -> PathBuf {
        if self.config_path.as_os_str().is_empty() {
            resolve_default_config_path()
        } else {
            self.config_path.clone()
        }
    }

    pub fn load_config(&self) -> Result<Config, CliError> {
        let path = self.config_file();
        let cfg = Config::load_or_builtin(&path)?;
        let adapters: Vec<&str> = self.readers.keys().map(String::as_str).collect();
        cfg.require_adapters(&adapters)
            .map_err(|e| CliError::Message(format!("config {}: {e}", path.display())))?;
        let switches = Switches::read(&self.database(), (self.now)());
        Ok(switches.apply(cfg.with_missing((self.missing)())))
    }

    fn database(&self) -> PathBuf {
        if self.db_path.as_os_str().is_empty() {
            resolve_default_db_path()
        } else {
            self.db_path.clone()
        }
    }

    /// The settings for a process that outlives an edit of the file, or a CLI being
    /// installed or removed.
    pub(crate) fn config_source(&self) -> ConfigSource {
        let path = self.config_file();
        let names: Vec<String> = self.readers.keys().cloned().collect();
        let reloader = ConfigReloader::new(path.clone(), move || {
            let cfg = Config::load_or_builtin(&path)?;
            let adapters: Vec<&str> = names.iter().map(String::as_str).collect();
            cfg.require_adapters(&adapters)
                .map_err(|e| ConfigError::Invalid {
                    path: path.display().to_string(),
                    msg: e.to_string(),
                })?;
            Ok(cfg)
        });
        let missing = Arc::clone(&self.missing);
        let (db, now) = (self.database(), Arc::clone(&self.now));
        type Made = (Arc<Config>, Switches, Arc<Config>);
        let last: Mutex<Option<Made>> = Mutex::new(None);
        Arc::new(move || {
            let (file, missing) = (reloader.get()?, missing());
            let switches = Switches::read(&db, now());
            let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((of, with, cfg)) = last.as_ref()
                && Arc::ptr_eq(of, &file)
                && *with == switches
                && *cfg.missing() == missing
            {
                return Ok(Arc::clone(cfg));
            }
            let own = Config::clone(&file).with_missing(missing);
            let cfg = Arc::new(switches.apply(own));
            *last = Some((file, switches, Arc::clone(&cfg)));
            Ok(cfg)
        })
    }

    pub fn open(&self) -> Result<(Config, Store), CliError> {
        let cfg = self.load_config()?;
        let st = Store::open(self.database())?;
        Ok((cfg, st))
    }

    pub fn server_deps(&self, cfg: ConfigSource, store: Store) -> server::Deps {
        let mode = if std::env::var(crate::ADVISOR_ENV).as_deref() == Ok("1") {
            ToolMode::Empty
        } else if !std::env::var(crate::TOKEN_ENV)
            .unwrap_or_default()
            .is_empty()
        {
            ToolMode::Worker
        } else {
            ToolMode::Full
        };
        let db_path = self.database();
        let config_path = self.config_file();

        let state_dir = db_path.parent().map(std::path::Path::to_path_buf);

        server::Deps {
            codex_advisor_available: Some(Arc::new(|| {
                Box::pin(async {
                    tokio::task::spawn_blocking(crate::runner::codex_advisor_available)
                        .await
                        .unwrap_or(false)
                })
            })),
            config: cfg,
            store,
            now: Arc::clone(&self.now),
            chooser: Some(Arc::new(chooser::from_config)),
            start_advisor: Some(Arc::new(move |job_id: &str| {
                advisor::start_advisor_process(&db_path, &config_path, job_id)
            })),
            mode,
            state_dir,
        }
    }

    pub fn runner(&mut self) -> Result<Runner, CliError> {
        let binary = executable_path()?;
        let db_path = abs_path(&self.database())?;
        let config_path = abs_path(&self.config_file())?;

        let stdin = std::mem::replace(&mut self.stdin, Box::new(io::empty()));
        let stdout = std::mem::replace(&mut self.stdout, Box::new(io::sink()));
        let stderr = std::mem::replace(&mut self.stderr, Box::new(io::sink()));

        Ok(Runner {
            supervised: false,
            user_mcp: false,
            binary,
            db_path,
            config_path,
            hub_tools: server::hub_tool_names(),
            stdin,
            stdout,
            stderr,
            exec: Runner::default_exec(),
        })
    }

    pub fn start_advisor(&self, job_id: &str) -> Result<(), String> {
        advisor::start_advisor_process(&self.database(), &self.config_file(), job_id)
    }

    pub(crate) fn restore_outputs(
        &mut self,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
    ) {
        self.stdout = stdout;
        self.stderr = stderr;
    }

    pub(crate) fn ensure_default_paths(&mut self) {
        if self.config_path.as_os_str().is_empty() {
            self.config_path = resolve_default_config_path();
        }
        if self.db_path.as_os_str().is_empty() {
            self.db_path = resolve_default_db_path();
        }
    }
}

pub(crate) fn resolve_default_config_path() -> PathBuf {
    crate::config::default_path()
}

pub(crate) fn resolve_default_db_path() -> PathBuf {
    crate::store::default_db_path()
}

pub(crate) fn abs_path(path: &Path) -> Result<PathBuf, CliError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

/// Parses the global `--config` / `--db` flags (accepting both `-flag` and `--flag`,
/// stopping at `--` or the first positional argument, matching Go's `flag.FlagSet`).
/// A command-specific flag accepted besides `--config` and `--db`.
#[derive(Clone, Copy)]
pub(crate) enum Flag {
    /// A switch such as `--json`.
    Bool(&'static str),
    /// A flag with a value such as `--credit ID`.
    Value(&'static str),
}

pub(crate) fn parse_common_flags(
    env: &mut CliEnv,
    args: &[String],
    print_errors: bool,
) -> Result<Vec<String>, i32> {
    parse_flags(env, args, print_errors, &[]).map(|(pos, _)| pos)
}

/// The CLI's one flag parser. Like Go's flag package it accepts `-name` and
/// `--name`, `name=value` and `name value`, and stops at the first positional
/// argument or `--`. Returns the positional arguments and the extra flags set.
pub(crate) fn parse_flags(
    env: &mut CliEnv,
    args: &[String],
    print_errors: bool,
    extra: &[Flag],
) -> Result<(Vec<String>, HashMap<&'static str, String>), i32> {
    env.ensure_default_paths();
    let mut set = HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            i += 1;
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let trimmed = arg.strip_prefix("--").unwrap_or_else(|| &arg[1..]);
        let (name, inline) = match trimmed.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (trimmed, None),
        };
        let kind = match name {
            "config" | "db" => Some(Flag::Value("")),
            _ => extra.iter().copied().find(|f| match f {
                Flag::Bool(n) | Flag::Value(n) => *n == name,
            }),
        };
        match kind {
            Some(Flag::Value(extra_name)) => {
                let value = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        if i >= args.len() {
                            if print_errors {
                                let _ = writeln!(env.stderr, "flag needs an argument: -{name}");
                            }
                            return Err(2);
                        }
                        args[i].clone()
                    }
                };
                match name {
                    "config" => env.config_path = PathBuf::from(value),
                    "db" => env.db_path = PathBuf::from(value),
                    _ => {
                        set.insert(extra_name, value);
                    }
                }
            }
            Some(Flag::Bool(flag)) => {
                let on = match inline {
                    None | Some("true") | Some("1") => true,
                    Some("false") | Some("0") => false,
                    Some(v) => {
                        if print_errors {
                            let _ = writeln!(env.stderr, "invalid boolean value {v:?} for -{name}");
                        }
                        return Err(2);
                    }
                };
                if on {
                    set.insert(flag, String::new());
                } else {
                    set.remove(flag);
                }
            }
            None if name == "h" || name == "help" => {
                if print_errors {
                    let _ = writeln!(
                        env.stderr,
                        "  --config string  routing config (env {})\n  --db string      SQLite database (env {})",
                        crate::CONFIG_ENV,
                        crate::DB_ENV
                    );
                    for f in extra {
                        match f {
                            Flag::Bool(n) => {
                                let _ = writeln!(env.stderr, "  --{n}");
                            }
                            Flag::Value(n) => {
                                let _ = writeln!(env.stderr, "  --{n} string");
                            }
                        }
                    }
                }
                return Err(2);
            }
            None => {
                if print_errors {
                    let _ = writeln!(env.stderr, "flag provided but not defined: -{name}");
                }
                return Err(2);
            }
        }
        i += 1;
    }
    Ok((args[i..].to_vec(), set))
}

pub fn executable_path() -> Result<PathBuf, CliError> {
    let binary =
        std::env::current_exe().map_err(|e| CliError::Message(format!("find executable: {e}")))?;
    abs_path(&binary)
}

struct CommandDef {
    name: &'static str,
    /// Empty for a command that only Swarmyard itself uses.
    summary: &'static str,
    run: fn(&mut CliEnv, &[String]) -> i32,
}

const COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "runs",
        summary: "list hub runs",
        run: audit::run_runs,
    },
    CommandDef {
        name: "show",
        summary: "inspect a hub run",
        run: audit::run_show,
    },
    CommandDef {
        name: "serve",
        summary: "run the MCP server over stdio",
        run: serve::run,
    },
    CommandDef {
        name: "advise-worker",
        summary: "execute a supervised advisor job",
        run: advisor::run_advise_worker,
    },
    CommandDef {
        name: "advise-run",
        summary: "supervise a queued advisor job",
        run: advisor::run_advise_run,
    },
    CommandDef {
        name: "swarm",
        summary: "start, inspect, wait for, stop or resume a swarm",
        run: swarm::run,
    },
    CommandDef {
        name: "swarm-run",
        summary: "",
        run: swarm::run_swarm_run,
    },
    CommandDef {
        name: "hook",
        summary: "deliver unread messages at a tool boundary",
        run: hook::run,
    },
    CommandDef {
        name: "guard",
        summary: "PreToolUse hook: no subagent starts before plan",
        run: guard::run,
    },
    CommandDef {
        name: "exec",
        summary: "run a Claude, Codex or agy worker with mailbox access",
        run: exec::run,
    },
    CommandDef {
        name: "prompt",
        summary: "prompt hook: a note when the user asks for a swarm",
        run: prompt::run,
    },
    CommandDef {
        name: "install",
        summary: "install hub dispatch, skills and push hooks",
        run: install::run,
    },
    CommandDef {
        name: "sync",
        summary: "check or bring every CLI's Swarmyard setup up to date",
        run: install::run_sync,
    },
    CommandDef {
        name: "uninstall",
        summary: "take Swarmyard out of the CLIs' files",
        run: uninstall::run,
    },
    CommandDef {
        name: "install-codex-trust",
        summary: "cache the Codex push hook trust hash",
        run: exec::run_install_codex_trust,
    },
    CommandDef {
        name: "collect",
        summary: "take one usage snapshot per provider",
        run: update::collect_then_update,
    },
    CommandDef {
        name: "update",
        summary: "install the latest release: update [--check]",
        run: update::run,
    },
    CommandDef {
        name: "status",
        summary: "print pools, pace lines and reset advice",
        run: status::run,
    },
    CommandDef {
        name: "usage",
        summary: "show, clear or export the local log: usage [--days N] [--json] [--clear] | usage export [--out FILE]",
        run: usage::run,
    },
    CommandDef {
        name: "redeem",
        summary: "redeem a free quota reset: redeem codex [--credit ID]",
        run: redeem::run,
    },
    CommandDef {
        name: "config",
        summary: "print the built-in default config.yaml",
        run: run_config,
    },
    CommandDef {
        name: "version",
        summary: "print version (also --version)",
        run: run_version,
    },
];

fn run_config(env: &mut CliEnv, _args: &[String]) -> i32 {
    let _ = env.stdout.write_all(crate::config::DEFAULT_YAML.as_bytes());
    0
}

fn run_version(env: &mut CliEnv, _args: &[String]) -> i32 {
    let _ = writeln!(env.stdout, "{} {}", crate::APP_NAME, crate::VERSION);
    0
}

fn write_usage(w: &mut dyn Write) {
    let _ = writeln!(w, "usage: {} <command> [flags]", crate::APP_NAME);
    for cmd in COMMANDS {
        if !cmd.summary.is_empty() {
            let _ = writeln!(w, "  {:<8} {}", cmd.name, cmd.summary);
        }
    }
}

pub fn run_cli() -> i32 {
    // SAFETY: the first thing this process does; no other thread exists yet.
    unsafe { crate::installed::complete_path() };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut env = CliEnv::new_default();
    run_args(&args, &mut env)
}

pub fn run_args(args: &[String], env: &mut CliEnv) -> i32 {
    let Some(first) = args.first() else {
        write_usage(&mut *env.stderr);
        return 2;
    };
    if first == "--version" || first == "-V" {
        return run_version(env, &args[1..]);
    }
    if let Some(cmd) = COMMANDS.iter().find(|c| c.name == first.as_str()) {
        return (cmd.run)(env, &args[1..]);
    }
    if first != "-h" && first != "--help" && first != "help" {
        let _ = writeln!(env.stderr, "unknown command {first:?}");
    }
    write_usage(&mut *env.stderr);
    2
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::BoxFuture;
    use crate::advice::AdviceError;
    use crate::provider::Reading;
    use crate::provider::codex::CodexError;
    use crate::runner::test_support::SharedBuf;
    use std::io::Cursor;

    struct DummyCodex;
    impl CodexApi for DummyCodex {
        fn read(&self) -> BoxFuture<'_, Reading> {
            Box::pin(async { unreachable!("dummy codex read") })
        }
        fn redeem<'a>(&'a self, _credit_id: &'a str) -> BoxFuture<'a, Result<String, CodexError>> {
            Box::pin(async { unreachable!("dummy codex redeem") })
        }
    }

    struct DummyNotifier;
    impl Notifier for DummyNotifier {
        fn notify(&self, _title: &str, _message: &str) -> Result<(), AdviceError> {
            Ok(())
        }
    }

    pub(crate) fn test_cli_env(stdin: impl Into<Vec<u8>>) -> (CliEnv, SharedBuf, SharedBuf) {
        let out = SharedBuf::new();
        let err = SharedBuf::new();
        let env = CliEnv {
            config_path: PathBuf::new(),
            db_path: PathBuf::new(),
            stdin: Box::new(Cursor::new(stdin.into())),
            stdout: Box::new(out.clone()),
            stderr: Box::new(err.clone()),
            readers: HashMap::new(),
            codex: Arc::new(DummyCodex),
            notifier: Arc::new(DummyNotifier),
            now: Arc::new(Timestamp::now),
            guard_online: Arc::new(|_| Arc::new(|| Ok(true))),
            missing: Arc::new(BTreeSet::new),
        };
        (env, out, err)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::test_cli_env;
    use super::*;

    #[test]
    fn test_run_args_usage_and_unknown_command() {
        let (mut env, _out, err) = test_cli_env("");
        assert_eq!(run_args(&[], &mut env), 2);
        assert!(err.to_string_lossy().contains("usage: swarmyard"));

        let (mut env, _out, err) = test_cli_env("");
        assert_eq!(run_args(&["--help".into()], &mut env), 2);
        let msg = err.to_string_lossy();
        assert!(!msg.contains("unknown command") && msg.contains("usage: swarmyard"));

        let (mut env, _out, err) = test_cli_env("");
        assert_eq!(run_args(&["bogus".into()], &mut env), 2);
        let msg = err.to_string_lossy();
        assert!(msg.contains("unknown command \"bogus\"") && msg.contains("usage: swarmyard"));
    }

    #[test]
    fn test_run_args_version() {
        let expected = format!("swarmyard {}\n", crate::VERSION);

        for arg in ["--version", "version"] {
            let (mut env, out, err) = test_cli_env("");
            assert_eq!(run_args(&[arg.into()], &mut env), 0);
            assert_eq!(out.to_string_lossy(), expected);
            assert!(err.to_string_lossy().is_empty());
        }

        let (mut env, _out, err) = test_cli_env("");
        assert_eq!(run_args(&["--help".into()], &mut env), 2);
        let usage = err.to_string_lossy();
        assert!(usage.contains("version") && usage.contains("--version"));
        assert!(usage.contains("swarm"));
        assert!(!usage.contains("swarm-run"));
    }

    #[test]
    fn test_parse_flags_accepts_go_style_extras() {
        let (mut env, _out, _err) = test_support::test_cli_env(String::new());
        let (pos, set) = parse_flags(
            &mut env,
            &[
                "-json".into(),
                "-db".into(),
                "/tmp/x.db".into(),
                "--credit=c1".into(),
            ],
            false,
            &[Flag::Bool("json"), Flag::Value("credit")],
        )
        .unwrap();
        assert!(pos.is_empty());
        assert!(set.contains_key("json"));
        assert_eq!(set.get("credit").map(String::as_str), Some("c1"));
        assert_eq!(env.db_path, PathBuf::from("/tmp/x.db"));
        assert_eq!(
            parse_flags(
                &mut env,
                &["-json=maybe".into()],
                false,
                &[Flag::Bool("json")]
            )
            .unwrap_err(),
            2
        );
        assert_eq!(
            parse_flags(
                &mut env,
                &["-credit".into()],
                false,
                &[Flag::Value("credit")]
            )
            .unwrap_err(),
            2
        );
    }

    #[test]
    fn test_parse_common_flags() {
        let (mut env, _out, _err) = test_cli_env("");
        let pos = parse_common_flags(
            &mut env,
            &[
                "--db".into(),
                "/tmp/a.db".into(),
                "-config=/tmp/c.yaml".into(),
                "pos1".into(),
                "--db".into(),
                "ignored".into(),
            ],
            true,
        )
        .expect("parse flags");
        assert_eq!(env.db_path, PathBuf::from("/tmp/a.db"));
        assert_eq!(env.config_path, PathBuf::from("/tmp/c.yaml"));
        assert_eq!(pos, vec!["pos1", "--db", "ignored"]);

        let (mut env, _out, _err) = test_cli_env("");
        assert_eq!(
            parse_common_flags(&mut env, &["--unknown".into()], false),
            Err(2)
        );
    }

    #[test]
    fn settings_follow_the_clis_without_a_change_to_the_file() {
        let (mut env, _out, _err) = test_cli_env("");
        env.readers = CliEnv::new_default().readers;
        let dir = tempfile::tempdir().unwrap();
        env.config_path = dir.path().join("config.yaml");
        let yaml = crate::config::DEFAULT_YAML;
        std::fs::write(&env.config_path, yaml).unwrap();
        let gone: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let now = Arc::clone(&gone);
        env.missing = Arc::new(move || now.lock().unwrap().clone());

        let source = env.config_source();
        let before = source().unwrap();
        assert!(before.enabled("codex"));
        assert!(Arc::ptr_eq(&before, &source().unwrap()));

        gone.lock().unwrap().insert("codex".to_string());
        let without = source().unwrap();
        assert!(!without.enabled("codex") && without.enabled("claude"));
        assert!(!env.load_config().unwrap().enabled("codex"));
        assert_eq!(without.levels, before.levels, "the lists stay as they are");
        assert!(
            crate::chooser::from_config(&{
                let mut cfg = Config::clone(&without);
                cfg.chooser.provider = "codex".to_string();
                cfg
            })
            .is_none()
        );

        gone.lock().unwrap().clear();
        assert!(source().unwrap().enabled("codex"));
        assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), yaml);
    }

    #[test]
    fn a_mode_reaches_an_open_session_at_once_and_ends_by_the_clock() {
        use crate::modes::{self, Active, By};
        let (mut env, _out, _err) = test_cli_env("");
        env.readers = CliEnv::new_default().readers;
        let dir = tempfile::tempdir().unwrap();
        env.config_path = dir.path().join("config.yaml");
        env.db_path = dir.path().join("swarmyard.db");
        let yaml = crate::config::DEFAULT_YAML;
        std::fs::write(&env.config_path, yaml).unwrap();
        let since: Timestamp = "2026-12-19T10:00:00Z".parse().unwrap();
        let time = Arc::new(Mutex::new(since));
        let shown = Arc::clone(&time);
        env.now = Arc::new(move || *shown.lock().unwrap());

        let source = env.config_source();
        let own = source().unwrap();
        let store = Store::open(&env.db_path).unwrap();
        let until = since + jiff::SignedDuration::from_hours(1);
        let burn = Active {
            mode: modes::BURN.into(),
            since,
            until: Some(until),
            by: By::User,
        };
        store.write_tx(|tx| modes::store(tx, Some(&burn))).unwrap();
        let burning = source().unwrap();
        assert_eq!(burning.swarm.limits.agents, 32);
        assert_eq!(env.load_config().unwrap().swarm.limits.agents, 32);
        assert!(Arc::ptr_eq(&burning, &source().unwrap()));

        let priority = crate::priority::Active {
            provider: "codex".into(),
            since,
        };
        store
            .write_tx(|tx| crate::priority::store(tx, Some(&priority)))
            .unwrap();
        let active = source().unwrap();
        assert_eq!(active.prioritized(), Some("codex"));
        assert_eq!(active.swarm.limits.agents, 32);
        assert_eq!(env.load_config().unwrap(), *active);
        assert_eq!(
            serde_json::to_value(active.as_ref()).unwrap(),
            serde_json::to_value(burning.as_ref()).unwrap()
        );

        *time.lock().unwrap() = until;
        assert_eq!(source().unwrap().prioritized(), Some("codex"));
        store
            .write_tx(|tx| crate::priority::store(tx, None))
            .unwrap();
        assert_eq!(source().unwrap(), own);
        assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), yaml);
        let injected = format!("{yaml}\nprioritized: codex\n");
        assert_eq!(
            Config::from_yaml(&injected, "test").unwrap().prioritized(),
            None
        );
    }
}
