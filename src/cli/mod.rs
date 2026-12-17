//! CLI dispatch and shared `CliEnv` dependency container.

pub mod advisor;
pub mod audit;
pub mod collect;
pub mod exec;
pub mod guard;
pub mod hook;
pub mod install;
pub mod redeem;
pub mod serve;
pub mod status;

use crate::advice::{DesktopNotifier, Notifier};
use crate::chooser::{AgyChooser, Chooser};
use crate::config::{Config, ConfigError};
use crate::guard::OnlineCheck;
use crate::provider::ProviderReader;
use crate::provider::antigravity::AntigravityReader;
use crate::provider::claude::ClaudeReader;
use crate::provider::codex::{CodexApi, CodexClient};
use crate::runner::Runner;
use crate::server::{self, ToolMode};
use crate::store::{Store, StoreError};
use jiff::Timestamp;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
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
        Ok(cfg)
    }

    pub fn open(&self) -> Result<(Config, Store), CliError> {
        let cfg = self.load_config()?;
        let db = if self.db_path.as_os_str().is_empty() {
            resolve_default_db_path()
        } else {
            self.db_path.clone()
        };
        let st = Store::open(&db)?;
        Ok((cfg, st))
    }

    pub fn server_deps(
        &self,
        cfg: Arc<dyn Fn() -> Result<Arc<Config>, ConfigError> + Send + Sync>,
        store: Store,
    ) -> server::Deps {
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
        let db_path = if self.db_path.as_os_str().is_empty() {
            resolve_default_db_path()
        } else {
            self.db_path.clone()
        };
        let config_path = if self.config_path.as_os_str().is_empty() {
            resolve_default_config_path()
        } else {
            self.config_path.clone()
        };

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
            chooser: Some(Arc::new(|c: &Config| -> Option<Arc<dyn Chooser>> {
                if !c.chooser.enabled {
                    return None;
                }
                Some(Arc::new(AgyChooser::new(
                    c.chooser.cli_model_id.clone(),
                    Duration::from_secs(c.chooser.timeout_seconds),
                )))
            })),
            start_advisor: Some(Arc::new(move |job_id: &str| {
                advisor::start_advisor_process(&db_path, &config_path, job_id)
            })),
            mode,
        }
    }

    pub fn runner(&mut self) -> Result<Runner, CliError> {
        let binary = executable_path()?;
        let db_raw = if self.db_path.as_os_str().is_empty() {
            resolve_default_db_path()
        } else {
            self.db_path.clone()
        };
        let cfg_raw = if self.config_path.as_os_str().is_empty() {
            resolve_default_config_path()
        } else {
            self.config_path.clone()
        };
        let db_path = abs_path(&db_raw)?;
        let config_path = abs_path(&cfg_raw)?;

        let stdin = std::mem::replace(&mut self.stdin, Box::new(io::empty()));
        let stdout = std::mem::replace(&mut self.stdout, Box::new(io::sink()));
        let stderr = std::mem::replace(&mut self.stderr, Box::new(io::sink()));

        Ok(Runner {
            supervised: false,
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
        let db_path = if self.db_path.as_os_str().is_empty() {
            resolve_default_db_path()
        } else {
            self.db_path.clone()
        };
        let config_path = if self.config_path.as_os_str().is_empty() {
            resolve_default_config_path()
        } else {
            self.config_path.clone()
        };
        advisor::start_advisor_process(&db_path, &config_path, job_id)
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
        name: "install",
        summary: "install hub dispatch, skills and push hooks",
        run: install::run,
    },
    CommandDef {
        name: "install-codex-trust",
        summary: "cache the Codex push hook trust hash",
        run: exec::run_install_codex_trust,
    },
    CommandDef {
        name: "collect",
        summary: "take one usage snapshot per provider",
        run: collect::run,
    },
    CommandDef {
        name: "status",
        summary: "print pools, pace lines and reset advice",
        run: status::run,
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
        let _ = writeln!(w, "  {:<8} {}", cmd.name, cmd.summary);
    }
}

pub fn run_cli() -> i32 {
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
        assert!(err.to_string_lossy().contains("usage: paceyard"));

        let (mut env, _out, err) = test_cli_env("");
        assert_eq!(run_args(&["--help".into()], &mut env), 2);
        let msg = err.to_string_lossy();
        assert!(!msg.contains("unknown command") && msg.contains("usage: paceyard"));

        let (mut env, _out, err) = test_cli_env("");
        assert_eq!(run_args(&["bogus".into()], &mut env), 2);
        let msg = err.to_string_lossy();
        assert!(msg.contains("unknown command \"bogus\"") && msg.contains("usage: paceyard"));
    }

    #[test]
    fn test_run_args_version() {
        let expected = format!("paceyard {}\n", crate::VERSION);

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
}
