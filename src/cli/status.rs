//! `swarmyard status [--json]` command: print pools, pace lines, credits, reset advice,
//! and the coding tools found on this computer.

use crate::cli::{CliEnv, CliError, Flag, parse_flags};
use crate::detect::{self, State, Tool};
use crate::forecast::{self, Forecast};
use crate::provider::Credit;
use crate::server::{self, StatusResult};
use crate::store::Store;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::io::Write;
use std::path::Path;

/// Load the current pacing status using the CLI's default config and database
/// paths when `config_path` or `db_path` is `None`.
///
/// Opens an existing database read-only; when the database file does not exist
/// yet, evaluates against an empty in-memory store without creating files.
pub fn load_status(
    config_path: Option<&Path>,
    db_path: Option<&Path>,
) -> Result<StatusResult, CliError> {
    let mut env = CliEnv::new_default();
    if let Some(p) = config_path {
        env.config_path = p.to_path_buf();
    }
    if let Some(p) = db_path {
        env.db_path = p.to_path_buf();
    }
    load_status_with_env(&env)
}

/// The status and the limit forecasts, read from the same store.
pub fn load_status_and_forecasts() -> Result<(StatusResult, Vec<Forecast>), CliError> {
    let (status, history) = load_status_and_history()?;
    let forecasts = forecast::forecasts(&status, &history);
    Ok((status, forecasts))
}

/// Desktop consumers share the same history for forecasts and output estimates.
pub fn load_status_and_history() -> Result<(StatusResult, Vec<crate::provider::Reading>), CliError>
{
    let (status, store) = load_with_store(&CliEnv::new_default())?;
    let history = forecast::history(&store, &status)?;
    Ok((status, history))
}

pub(crate) fn load_status_with_env(env: &CliEnv) -> Result<StatusResult, CliError> {
    Ok(load_with_store(env)?.0)
}

fn status_and_tools(env: &CliEnv) -> Result<(StatusResult, Vec<Tool>), CliError> {
    let (status, store) = load_with_store(env)?;
    let readings = store.view(|tx| tx.latest_readings())?;
    Ok((status, detect::tools(&readings)))
}

fn load_with_store(env: &CliEnv) -> Result<(StatusResult, Store), CliError> {
    let cfg = env.load_config()?;
    let store = Store::open_read_only_or_empty(env.database())?;
    let deps = env.server_deps(server::fixed_config(cfg), store.clone());
    let status = server::status(&deps).map_err(|e| CliError::Message(format!("status: {e}")))?;
    Ok((status, store))
}

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let json = match parse_flags(env, args, true, &[Flag::Bool("json")]) {
        Ok((pos, set)) if pos.is_empty() => set.contains_key("json"),
        Ok(_) => {
            let _ = writeln!(env.stderr, "usage: {} status [--json]", crate::APP_NAME);
            return 2;
        }
        Err(code) => return code,
    };

    if let Some(note) = env.load_config().ok().and_then(|cfg| cfg.unknown_note()) {
        let _ = writeln!(env.stderr, "{note}");
    }
    let (res, tools) = match status_and_tools(env) {
        Ok(loaded) => loaded,
        Err(e) => {
            let _ = writeln!(env.stderr, "{e}");
            return 1;
        }
    };

    if json {
        let out = StatusOutput {
            status: &res,
            tools: &tools,
        };
        if let Err(e) = serde_json::to_writer_pretty(&mut env.stdout, &out) {
            let _ = writeln!(env.stderr, "status: {e}");
            return 1;
        }
        let _ = writeln!(env.stdout);
        return 0;
    }

    let written =
        format_status(&res, &mut env.stdout).and_then(|()| format_tools(&tools, &mut env.stdout));
    if let Err(e) = written {
        let _ = writeln!(env.stderr, "status: {e}");
        return 1;
    }
    0
}

/// What `status --json` prints: the status, with the found tools beside it.
#[derive(serde::Serialize)]
struct StatusOutput<'a> {
    #[serde(flatten)]
    status: &'a StatusResult,
    tools: &'a [Tool],
}

/// Older commands omit `tools` or list the provider as unsupported.
pub fn command_supports(binary: &Path, provider: &str) -> Result<bool, String> {
    let mut command = std::process::Command::new(binary);
    command.args(["status", "--json"]);
    let out = crate::git::output_within(command, &[], std::time::Duration::from_secs(30))
        .map_err(|e| format!("Could not start the swarmyard command. {e}"))?
        .ok_or("The swarmyard command did not answer in time.")?;
    if !out.status.success() {
        return Err(format!(
            "Could not check the swarmyard command. {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    #[derive(serde::Deserialize)]
    struct Found {
        #[serde(default)]
        tools: Vec<CommandTool>,
    }
    #[derive(serde::Deserialize)]
    struct CommandTool {
        provider: String,
        state: State,
    }
    let status: Found = serde_json::from_slice(&out.stdout)
        .map_err(|_| "Could not read the response from swarmyard status.")?;
    // The app checks sign-in and the tool version with a fresh reading.
    // The command only knows the last stored one.
    Ok(status
        .tools
        .iter()
        .any(|t| t.provider == provider && t.state != State::NotSupported))
}

fn format_tools(tools: &[Tool], stdout: &mut dyn Write) -> std::io::Result<()> {
    if tools.is_empty() {
        return writeln!(stdout, "found tools: none");
    }
    writeln!(stdout, "found tools:")?;
    for t in tools {
        write!(stdout, "  {}: {}", t.product, t.state.label())?;
        match (t.state, t.min_version) {
            (State::NameOnly, _) => write!(stdout, " (its quota cannot be read)")?,
            (State::UpdateNeeded, Some(min)) => {
                match crate::providers::get(t.provider).and_then(|p| p.unsupported_from) {
                    Some(end) => write!(stdout, " (to {min} or newer, below {end})")?,
                    None => write!(stdout, " (to {min} or newer)")?,
                }
            }
            _ => {}
        }
        writeln!(stdout)?;
    }
    Ok(())
}

pub fn format_status(res: &StatusResult, stdout: &mut dyn Write) -> std::io::Result<()> {
    let tz = TimeZone::system();
    for p in &res.providers {
        let state = match p.state.as_str() {
            "no_quota" => "available on this computer, no quota",
            other => other,
        };
        let mut line = format!("{}: {state}", p.provider);
        if res.prioritized.as_deref() == Some(&p.provider) {
            line.push_str(match res.priority_state {
                Some(server::plan::PriorityState::Unavailable) => " (priority paused)",
                Some(server::plan::PriorityState::Spent) => " (prioritized, quota used)",
                _ => " (prioritized)",
            });
        }
        if !p.reason.is_empty() {
            line.push_str(&format!(" ({})", p.reason));
        }
        if let Some(t) = p.reading_taken_at {
            line.push_str(&format!(", read {}", format_local_md_hm(t, &tz)));
        }
        writeln!(stdout, "{line}")?;

        for q in &p.quotas {
            let state = match q.ahead {
                Some(ahead) => {
                    let mut s = format!("{ahead:+.1} vs pace");
                    if p.monitor_only {
                        s.push_str(", monitoring only");
                    } else if let Some(t) = q.stopped_until {
                        s.push_str(&format!(
                            ", at its limit, not used until {}",
                            format_local_md_hm(t, &tz)
                        ));
                    } else if q.depleted {
                        s.push_str(&format!(", {}", format_ahead_until(q.free_at, &tz)));
                    } else {
                        s.push_str(", eligible");
                    }
                    if let Some(speed) = q.speed {
                        s.push_str(&format!(", {speed:.1}x speed"));
                    }
                    s
                }
                None => "unknown".to_string(),
            };
            writeln!(
                stdout,
                "  {} (target {:.0}%, pending {:.1}): {}",
                if q.monthly { "monthly" } else { &q.quota },
                q.target_pct,
                q.pending_pct,
                state
            )?;

            for a in &q.accounts {
                let mut tags = Vec::new();
                if !a.account.is_empty() {
                    tags.push(format!("acct {}", a.account));
                }
                if a.stale {
                    tags.push("stale".to_string());
                }
                if a.inactive {
                    tags.push("(not the active account, not pooled)".to_string());
                }
                writeln!(
                    stdout,
                    "    {} used {:.1}%, line {:.1}%, resets {}",
                    tags.join(" "),
                    a.used_pct,
                    a.line_pct,
                    format_local_md_hm(a.resets_at, &tz)
                )?;
            }
        }

        for c in &p.credits {
            writeln!(stdout, "  {}", format_credit(c, &tz))?;
        }
    }

    if res.reset_advice.is_empty() {
        writeln!(stdout, "reset advice: none")?;
    }
    for a in &res.reset_advice {
        writeln!(stdout, "reset advice: {}", a.message)?;
    }
    Ok(())
}

/// Format a timestamp as `Dec 18 09:28` in `tz`.
fn format_local_md_hm(t: Timestamp, tz: &TimeZone) -> String {
    t.to_zoned(tz.clone()).strftime("%b %-d %H:%M").to_string()
}

/// Format a timestamp as `Fri Dec 18 09:28` in `tz`.
fn format_local_weekday_md_hm(t: Timestamp, tz: &TimeZone) -> String {
    t.to_zoned(tz.clone())
        .strftime("%a %b %-d %H:%M")
        .to_string()
}

/// Format the depleted `ahead until <time>` phrase used by the status output.
fn format_ahead_until(free_at: Option<Timestamp>, tz: &TimeZone) -> String {
    let free_str = free_at
        .map(|t| format_local_md_hm(t, tz))
        .unwrap_or_default();
    format!("ahead until {free_str}")
}

/// Format a single reset credit line (used by the status output).
fn format_credit(c: &Credit, tz: &TimeZone) -> String {
    format!(
        "credit {}: {}, expires {}",
        c.id,
        c.status,
        format_local_weekday_md_hm(c.expires_at, tz)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Credit;
    use crate::server::{AccountStatus, ProviderStatus, QuotaStatus};

    #[cfg(unix)]
    #[test]
    fn status_reads_an_uninitialised_database_as_empty_and_refuses_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(&config, crate::config::DEFAULT_YAML).unwrap();

        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        let res = load_status(Some(&config), Some(&empty)).expect("empty database");
        assert!(res.providers.iter().all(|p| p.reading_taken_at.is_none()));
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0, "written to");

        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&empty, &link).unwrap();
        let err = load_status(Some(&config), Some(&link)).unwrap_err();
        assert!(
            err.to_string().contains("expected a regular database file"),
            "{err}"
        );

        // The command itself: same exit codes as the loader's results.
        for (db, want) in [(&empty, 0), (&link, 1)] {
            let mut env = CliEnv::with_io(
                Box::new(std::io::empty()),
                Box::new(std::io::sink()),
                Box::new(std::io::sink()),
            );
            env.config_path = config.clone();
            env.db_path = db.clone();
            assert_eq!(run(&mut env, &[]), want, "{}", db.display());
        }
    }

    #[test]
    fn format_status_renders_providers_quotas_credits_and_advice() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let res = StatusResult {
            now,
            prioritized: Some("codex".into()),
            priority_state: None,
            providers: vec![ProviderStatus {
                monitor_only: false,
                provider: "codex".to_string(),
                state: "fresh".to_string(),
                reason: String::new(),
                reading_taken_at: Some(now),
                quotas: vec![QuotaStatus {
                    monthly: false,
                    quota: "weekly".to_string(),
                    target_pct: 100.0,
                    ahead: Some(5.2),
                    speed: None,
                    pending_pct: 1.5,
                    depleted: true,
                    free_at: Some("2026-12-08T12:00:00Z".parse().unwrap()),
                    stopped_until: None,
                    accounts: vec![AccountStatus {
                        account: String::new(),
                        used_pct: 80.0,
                        line_pct: 74.8,
                        ahead: 5.2,
                        resets_at: "2026-12-10T08:00:00Z".parse().unwrap(),
                        stale: false,
                        inactive: false,
                    }],
                }],
                credits: vec![Credit {
                    id: "credit-1".to_string(),
                    status: "available".to_string(),
                    expires_at: "2026-12-12T23:51:00Z".parse().unwrap(),
                }],
                available_credits: 1,
            }],
            reset_advice: vec![],
        };

        let mut out = Vec::new();
        format_status(&res, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("codex: fresh (prioritized), read "));
        assert!(text.contains("weekly (target 100%, pending 1.5): +5.2 vs pace, ahead until "));
        assert!(text.contains("used 80.0%, line 74.8%, resets "));
        assert!(text.contains("credit credit-1: available, expires "));
        assert!(text.contains("reset advice: none"));
    }

    #[test]
    fn found_tools_are_listed_and_json_only_gains_a_field() {
        let tool = |product, state, min_version| Tool {
            provider: "grok",
            product,
            company: "xAI",
            rank: crate::providers::Rank::Backup,
            path: "/bin/grok".into(),
            state,
            min_version,
        };
        let tools = [
            tool("One", State::NotSupported, None),
            tool("Two", State::NameOnly, None),
            tool("Three", State::UpdateNeeded, Some("2.0")),
            Tool {
                provider: "opencode",
                ..tool("Four", State::UpdateNeeded, Some("1.19.3"))
            },
        ];
        let mut out = Vec::new();
        format_tools(&tools, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "found tools:\n  One: found, not supported yet\n  \
             Two: works by name only (its quota cannot be read)\n  \
             Three: update needed (to 2.0 or newer)\n  \
             Four: update needed (to 1.19.3 or newer, below 2.0)\n"
        );

        let status = StatusResult {
            now: "2026-12-07T17:30:00Z".parse().unwrap(),
            prioritized: None,
            priority_state: None,
            providers: vec![],
            reset_advice: vec![],
        };
        let before = serde_json::to_value(&status).unwrap();
        let mut after = serde_json::to_value(StatusOutput {
            status: &status,
            tools: &tools[..1],
        })
        .unwrap();
        assert_eq!(
            after.as_object_mut().unwrap().remove("tools").unwrap(),
            serde_json::json!([{
                "provider": "grok", "product": "One", "company": "xAI", "rank": "backup",
                "path": "/bin/grok", "state": "not_supported",
            }])
        );
        assert_eq!(after, before);
    }

    #[test]
    fn load_status_handles_missing_and_existing_db() {
        use crate::provider::{QUOTA_WEEKLY, Reading, ReadingStatus, Window};
        use jiff::SignedDuration;
        use tempfile::TempDir;

        let mut guard = crate::runner::test_support::ProcessGuard::acquire();
        let _clis = guard.install_clis();
        let dir = TempDir::new().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        std::fs::write(&cfg_path, crate::config::DEFAULT_YAML).unwrap();
        let db_path = dir.path().join("swarmyard.db");

        // Missing DB: succeeds without creating the file; all providers unknown with no reading.
        let empty = load_status(Some(&cfg_path), Some(&db_path)).unwrap();
        assert!(!db_path.exists(), "read-only status must not create the DB");
        assert!(!empty.providers.is_empty());
        assert!(
            empty
                .providers
                .iter()
                .all(|p| p.state == "unknown" && p.reading_taken_at.is_none())
        );

        // Existing DB with a reading: loads and assesses it.
        let store = Store::open(&db_path).unwrap();
        let now = Timestamp::now();
        store
            .save_reading(&Reading {
                provider: "codex".to_string(),
                taken_at: now,
                status: ReadingStatus::Ok,
                err: String::new(),
                windows: vec![Window {
                    quota: QUOTA_WEEKLY.to_string(),
                    account: String::new(),
                    used_pct: 53.0,
                    resets_at: now + SignedDuration::from_hours(72),
                    length: SignedDuration::from_hours(7 * 24),
                    read_at: now,
                    ok: true,
                    active: true,
                }],
                credits: vec![],
                available_credits: 0,
                newer_err: String::new(),
                plan: String::new(),
            })
            .unwrap();
        drop(store);

        let loaded = load_status(Some(&cfg_path), Some(&db_path)).unwrap();
        let codex = loaded
            .providers
            .iter()
            .find(|p| p.provider == "codex")
            .unwrap();
        assert_eq!(codex.state, "fresh");
        assert_eq!(codex.quotas.len(), 1);
        assert_eq!(codex.quotas[0].accounts[0].used_pct, 53.0);

        // CLI `status` and `status --json` include the quota's needed speed.
        #[derive(Clone, Default)]
        struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf_text = SharedBuf::default();
        let mut env_text = CliEnv::with_io(
            Box::new(std::io::empty()),
            Box::new(buf_text.clone()),
            Box::new(std::io::sink()),
        );
        env_text.config_path = cfg_path.clone();
        env_text.db_path = db_path.clone();
        assert_eq!(run(&mut env_text, &[]), 0);
        let text = String::from_utf8(buf_text.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains("1.1x speed"), "status text: {text}");

        let buf_json = SharedBuf::default();
        let mut env_json = CliEnv::with_io(
            Box::new(std::io::empty()),
            Box::new(buf_json.clone()),
            Box::new(std::io::sink()),
        );
        env_json.config_path = cfg_path;
        env_json.db_path = db_path;
        assert_eq!(run(&mut env_json, &["--json".to_string()]), 0);
        let json_bytes = buf_json.0.lock().unwrap().clone();
        let json_val: serde_json::Value = serde_json::from_slice(&json_bytes).unwrap();
        let codex_q = json_val["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "codex")
            .unwrap()["quotas"][0]
            .as_object()
            .unwrap();
        let sp = codex_q["speed"].as_f64().unwrap();
        assert!((sp - 1.096_667).abs() < 0.01, "got speed {sp}");
    }
}
