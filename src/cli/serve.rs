//! `swarmyard serve` command: runs the MCP server over stdio.

use crate::cli::CliEnv;
use crate::server::{SwarmyardServer, ToolMode, build_server};
use crate::usage::UsageLog;
use crate::{ADVISOR_ENV, TOKEN_ENV, VERSION};
use rmcp::ServiceExt;
use std::io::Write;
use std::path::PathBuf;

pub(crate) fn tool_mode_from_env(advisor_env: Option<&str>, token_env: Option<&str>) -> ToolMode {
    if advisor_env == Some("1") {
        ToolMode::Empty
    } else if token_env.is_some_and(|v| !v.is_empty()) {
        ToolMode::Worker
    } else {
        ToolMode::Full
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ServeFlags {
    config: Option<PathBuf>,
    db: Option<PathBuf>,
    help: bool,
}

fn parse_flags(args: &[String]) -> Result<ServeFlags, String> {
    let mut flags = ServeFlags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                flags.help = true;
                return Ok(flags);
            }
            "-config" | "--config" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("flag needs an argument: {arg}"));
                };
                flags.config = Some(PathBuf::from(val));
            }
            "-db" | "--db" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("flag needs an argument: {arg}"));
                };
                flags.db = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--config=") => {
                flags.config = Some(PathBuf::from(&arg["--config=".len()..]));
            }
            _ if arg.starts_with("-config=") => {
                flags.config = Some(PathBuf::from(&arg["-config=".len()..]));
            }
            _ if arg.starts_with("--db=") => {
                flags.db = Some(PathBuf::from(&arg["--db=".len()..]));
            }
            _ if arg.starts_with("-db=") => {
                flags.db = Some(PathBuf::from(&arg["-db=".len()..]));
            }
            _ => {
                return Err(format!("unknown argument for serve: {arg:?}"));
            }
        }
        i += 1;
    }
    Ok(flags)
}

fn print_usage(stderr: &mut dyn Write) {
    let _ = writeln!(stderr, "usage: swarmyard serve [--config PATH] [--db PATH]");
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let flags = match parse_flags(args) {
        Ok(f) => f,
        Err(msg) => {
            let _ = writeln!(env.stderr, "serve: {msg}");
            print_usage(&mut env.stderr);
            return 2;
        }
    };
    if flags.help {
        print_usage(&mut env.stderr);
        return 2;
    }
    if let Some(cfg_path) = flags.config {
        env.config_path = cfg_path;
    }
    if let Some(db_path) = flags.db {
        env.db_path = db_path;
    }

    let advisor_env = std::env::var(ADVISOR_ENV).ok();
    let token_env = std::env::var(TOKEN_ENV).ok();
    let mode = tool_mode_from_env(advisor_env.as_deref(), token_env.as_deref());

    if mode == ToolMode::Empty {
        return run_server(env, SwarmyardServer::empty(VERSION));
    }

    // This process stays while updates replace the program.
    crate::outdated::watch();
    let (cfg, store) = match env.open() {
        Ok(pair) => pair,
        Err(err) => {
            let _ = writeln!(env.stderr, "{err}");
            return 1;
        }
    };

    if let Some(note) = cfg.unknown_note() {
        let _ = writeln!(env.stderr, "{note}");
    }
    let mut deps = env.server_deps(env.config_source(), store.clone());
    deps.mode = mode;
    let mut server = build_server(deps, VERSION).with_usage(UsageLog::background(store.clone()));
    if mode == ToolMode::Full {
        crate::config_edit::upgrade_form(&env.config_file(), &store, jiff::Timestamp::now());
        crate::config_edit::adopt_automatic_chooser(
            &env.config_file(),
            &store,
            jiff::Timestamp::now(),
        );
        // The settings tools change the file this server itself reads.
        server = server.with_config_file(env.config_file());
        if let Ok(swarm_deps) = crate::cli::swarm::deps(env, env.config_source(), store) {
            server = server.with_swarm(swarm_deps);
        }
    }
    run_server(env, server)
}

fn run_server(env: &mut CliEnv, server: SwarmyardServer) -> i32 {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(env.stderr, "serve: runtime: {err}");
            return 1;
        }
    };

    let code = rt.block_on(async {
        // One for the whole time, so that no signal falls between two of them.
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);
        let running = tokio::select! {
            res = server.serve(rmcp::transport::stdio()) => match res {
                Ok(r) => r,
                Err(err) => {
                    let _ = writeln!(env.stderr, "serve: {err}");
                    return 1;
                }
            },
            _ = &mut shutdown => return 0,
        };

        tokio::spawn(crate::server::announce_updates(running.peer().clone()));
        let ct = running.cancellation_token();
        tokio::select! {
            res = running.waiting() => match res {
                Ok(_) => 0,
                Err(err) => {
                    let _ = writeln!(env.stderr, "serve: {err}");
                    1
                }
            },
            _ = &mut shutdown => {
                ct.cancel();
                0
            }
        }
    });
    // A thread may still wait for a line on stdin; do not wait for it in turn.
    rt.shutdown_background();
    code
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let ctrl_c = tokio::signal::ctrl_c();
        match sigterm.as_mut() {
            Some(term) => {
                tokio::select! {
                    _ = ctrl_c => {}
                    _ = term.recv() => {}
                }
            }
            None => {
                let _ = ctrl_c.await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::test_support::TestDb;
    use crate::server::test_support::{TestServerEnv, dec7_now, shipped_config};
    use rmcp::ServiceExt;
    use std::collections::BTreeSet;

    #[test]
    fn parse_serve_flags() {
        let f = parse_flags(&[
            "--config".into(),
            "/tmp/c.yaml".into(),
            "-db=/tmp/p.db".into(),
        ])
        .unwrap();
        assert_eq!(f.config, Some(PathBuf::from("/tmp/c.yaml")));
        assert_eq!(f.db, Some(PathBuf::from("/tmp/p.db")));
        assert!(!f.help);

        assert!(parse_flags(&["--help".into()]).unwrap().help);
        assert!(parse_flags(&["--unknown".into()]).is_err());
        assert!(parse_flags(&["--config".into()]).is_err());
    }

    #[tokio::test]
    async fn serve_withholds_tools_from_sessions_the_pacer_started() {
        let env = TestServerEnv::new(TestDb::open_memory(), shipped_config(), dec7_now());

        let cases = [
            (Some("1"), None, false, false),
            (Some("1"), Some("worker"), false, false),
            (None, Some("worker"), false, true),
            (None, None, true, true),
            (None, Some(""), true, true),
        ];

        for (advisor_env, token_env, want_plan, want_join) in cases {
            let mode = tool_mode_from_env(advisor_env, token_env);
            let server = match mode {
                ToolMode::Empty => SwarmyardServer::empty("test"),
                other => env.server(other),
            };
            let (client_io, server_io) = tokio::io::duplex(65536);
            tokio::spawn(async move {
                if let Ok(running) = server.serve(server_io).await {
                    let _ = running.waiting().await;
                }
            });
            let client = ().serve(client_io).await.unwrap();
            let names: BTreeSet<String> = match client.list_all_tools().await {
                Ok(tools) => tools.into_iter().map(|t| t.name.to_string()).collect(),
                Err(_) => BTreeSet::new(),
            };
            let _ = client.cancel().await;

            assert_eq!(
                names.contains("plan"),
                want_plan,
                "advisor={advisor_env:?} token={token_env:?} tools={names:?}"
            );
            assert_eq!(
                names.contains("join"),
                want_join,
                "advisor={advisor_env:?} token={token_env:?} tools={names:?}"
            );
        }
    }
}
