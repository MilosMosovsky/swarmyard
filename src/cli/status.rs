//! `paceyard status [--json]` command: print pools, pace lines, credits, and reset advice.

use crate::cli::{CliEnv, Flag, parse_flags};
use crate::server::{self, StatusResult};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::io::Write;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let json = match parse_flags(env, args, true, &[Flag::Bool("json")]) {
        Ok((pos, set)) if pos.is_empty() => set.contains_key("json"),
        Ok(_) => {
            let _ = writeln!(env.stderr, "usage: {} status [--json]", crate::APP_NAME);
            return 2;
        }
        Err(code) => return code,
    };

    let (cfg, store) = match env.open() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(env.stderr, "{e}");
            return 1;
        }
    };

    let deps = env.server_deps(server::fixed_config(cfg), store);
    let res = match server::status(&deps) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(env.stderr, "status: {e}");
            return 1;
        }
    };

    if json {
        if let Err(e) = serde_json::to_writer_pretty(&mut env.stdout, &res) {
            let _ = writeln!(env.stderr, "status: {e}");
            return 1;
        }
        let _ = writeln!(env.stdout);
        return 0;
    }

    if let Err(e) = format_status(&res, &mut env.stdout) {
        let _ = writeln!(env.stderr, "status: {e}");
        return 1;
    }
    0
}

pub fn format_status(res: &StatusResult, stdout: &mut dyn Write) -> std::io::Result<()> {
    for p in &res.providers {
        let mut line = format!("{}: {}", p.provider, p.state);
        if !p.reason.is_empty() {
            line.push_str(&format!(" ({})", p.reason));
        }
        if let Some(t) = p.reading_taken_at {
            line.push_str(&format!(", read {}", local_md_hm(t)));
        }
        writeln!(stdout, "{line}")?;

        for q in &p.quotas {
            let state = match q.ahead {
                Some(ahead) => {
                    let mut s = format!("{ahead:+.1} vs pace");
                    if q.depleted {
                        let free_str = q.free_at.map(local_md_hm).unwrap_or_default();
                        s.push_str(&format!(", ahead until {free_str}"));
                    } else {
                        s.push_str(", eligible");
                    }
                    s
                }
                None => "unknown".to_string(),
            };
            writeln!(
                stdout,
                "  {} (target {:.0}%, pending {:.1}): {}",
                q.quota, q.target_pct, q.pending_pct, state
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
                    local_md_hm(a.resets_at)
                )?;
            }
        }

        for c in &p.credits {
            writeln!(
                stdout,
                "  credit {}: {}, expires {}",
                c.id,
                c.status,
                local_weekday_md_hm(c.expires_at)
            )?;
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

fn local_md_hm(t: Timestamp) -> String {
    t.to_zoned(TimeZone::system())
        .strftime("%b %-d %H:%M")
        .to_string()
}

fn local_weekday_md_hm(t: Timestamp) -> String {
    t.to_zoned(TimeZone::system())
        .strftime("%a %b %-d %H:%M")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Credit;
    use crate::server::{AccountStatus, ProviderStatus, QuotaStatus};

    #[test]
    fn format_status_renders_providers_quotas_credits_and_advice() {
        let now: Timestamp = "2026-12-07T17:30:00Z".parse().unwrap();
        let res = StatusResult {
            now,
            providers: vec![ProviderStatus {
                provider: "codex".to_string(),
                state: "fresh".to_string(),
                reason: String::new(),
                reading_taken_at: Some(now),
                quotas: vec![QuotaStatus {
                    quota: "weekly".to_string(),
                    target_pct: 100.0,
                    ahead: Some(5.2),
                    pending_pct: 1.5,
                    depleted: true,
                    free_at: Some("2026-12-08T12:00:00Z".parse().unwrap()),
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
        assert!(text.contains("codex: fresh, read "));
        assert!(text.contains("weekly (target 100%, pending 1.5): +5.2 vs pace, ahead until "));
        assert!(text.contains("used 80.0%, line 74.8%, resets "));
        assert!(text.contains("credit credit-1: available, expires "));
        assert!(text.contains("reset advice: none"));
    }
}
