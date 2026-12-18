//! `swarmyard update`, and the daily update after a collection.

use crate::cli::{CliEnv, collect, parse_flags};
use crate::update;
use std::io::Write;

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let check = args.iter().any(|a| a == "--check");
    let rest: Vec<String> = args.iter().filter(|a| *a != "--check").cloned().collect();
    match parse_flags(env, &rest, true, &[]) {
        Ok((pos, _)) if pos.is_empty() => {}
        Ok(_) => {
            let _ = writeln!(env.stderr, "usage: {} update [--check]", crate::APP_NAME);
            return 2;
        }
        Err(code) => return code,
    }
    let done = match update::newer(crate::VERSION) {
        Ok(None) => Ok(format!("{} is the latest version", crate::VERSION)),
        Ok(Some(v)) if check => Ok(format!("{v} is available; you have {}", crate::VERSION)),
        Ok(Some(v)) => update::target()
            .and_then(|target| update::install(&v, &target))
            .map(|()| {
                format!(
                    "updated from {} to {v}; open sessions use it after a restart",
                    crate::VERSION
                )
            }),
        Err(err) => Err(err),
    };
    match done {
        Ok(said) => {
            let _ = writeln!(env.stdout, "{said}");
            0
        }
        Err(err) => {
            let _ = writeln!(env.stderr, "update: {err}");
            1
        }
    }
}

/// `swarmyard collect` runs on a schedule, so it also keeps the command current:
/// once a day, when the settings allow it. It never makes the collection fail.
pub fn collect_then_update(env: &mut CliEnv, args: &[String]) -> i32 {
    let code = collect::run(env, args);
    // A build from source is somebody's work in progress.
    if code != 2 && !cfg!(debug_assertions) && due(env) && update::target().is_ok() {
        run(env, &[]);
    }
    code
}

/// Whether today's look for an update is still to be made. Asking uses it up.
fn due(env: &mut CliEnv) -> bool {
    let now = (env.now)();
    let day = now.to_zoned(jiff::tz::TimeZone::UTC).date();
    let Ok((cfg, store)) = env.open() else {
        return false;
    };
    // The engine of a swarm starts its workers from this file.
    let idle = matches!(store.view(crate::swarm::running), Ok(None));
    cfg.app.auto_update
        && idle
        && matches!(
            store.claim_notification(&format!("update-check:{day}"), now),
            Ok(true)
        )
}
