//! `swarmyard uninstall [--home DIR] [--db PATH] [--dry-run] [--reset-instructions]` command.

use crate::cli::{CliEnv, CliError};
use crate::install::{self, InstallError, InstallReport, UninstallOptions};
use jiff::Timestamp;
use std::io::Write;
use std::path::{Path, PathBuf};

pub(crate) type RunUninstallFn<'a> = &'a dyn Fn(
    &Path,
    &Path,
    Timestamp,
    Option<&mut dyn Write>,
    UninstallOptions,
) -> Result<InstallReport, InstallError>;

pub(crate) struct UninstallDeps<'a> {
    pub(crate) default_db_path: &'a dyn Fn() -> PathBuf,
    pub(crate) home_db_path: &'a dyn Fn(&Path) -> PathBuf,
    pub(crate) user_home_dir: &'a dyn Fn() -> Option<PathBuf>,
    pub(crate) run_uninstall: RunUninstallFn<'a>,
}

const USAGE: &str =
    "usage: swarmyard uninstall [--home DIR] [--db PATH] [--dry-run] [--reset-instructions]";

pub fn run(env: &mut CliEnv, args: &[String]) -> i32 {
    let run_uninstall =
        |home: &Path,
         db: &Path,
         now: Timestamp,
         diff: Option<&mut dyn Write>,
         opts: UninstallOptions| { install::uninstall(home, db, now, diff, opts) };
    let user_home = || {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
    };
    let deps = UninstallDeps {
        default_db_path: &crate::store::default_db_path,
        home_db_path: &crate::store::home_db_path,
        user_home_dir: &user_home,
        run_uninstall: &run_uninstall,
    };
    run_with(env, args, &deps)
}

pub(crate) fn run_with(env: &mut CliEnv, args: &[String], deps: &UninstallDeps<'_>) -> i32 {
    let mut home = None;
    let mut db = None;
    let mut dry_run = false;
    let mut opts = UninstallOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                let _ = writeln!(env.stderr, "{USAGE}");
                return 0;
            }
            "--dry-run" => dry_run = true,
            "--reset-instructions" => opts.reset_instructions = true,
            "--home" | "--db" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    let _ = writeln!(env.stderr, "flag needs an argument: {arg}");
                    return 2;
                };
                if arg == "--home" {
                    home = Some(PathBuf::from(value));
                } else {
                    db = Some(PathBuf::from(value));
                }
            }
            _ => {
                let _ = writeln!(env.stderr, "{USAGE}");
                return 2;
            }
        }
        i += 1;
    }
    let custom_home = home.is_some();
    let home = match home.or_else(|| (deps.user_home_dir)()) {
        Some(h) => h,
        None => {
            let _ = writeln!(env.stderr, "uninstall: resolve user home: HOME is not set");
            return 1;
        }
    };
    let db = match db {
        Some(d) => d,
        None if custom_home => (deps.home_db_path)(&home),
        None => (deps.default_db_path)(),
    };
    let db = match install::abs_path(&db) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(env.stderr, "uninstall: {}", CliError::from(e));
            return 1;
        }
    };
    let now = (env.now)();
    let diff = if dry_run {
        Some(&mut *env.stdout as &mut dyn Write)
    } else {
        None
    };
    match (deps.run_uninstall)(&home, &db, now, diff, opts) {
        Ok(report) => {
            if !dry_run {
                for line in &report.changes {
                    let _ = writeln!(env.stdout, "{line}");
                }
                let _ = report.write_notices(&mut env.stdout);
            }
            0
        }
        Err(e) => {
            let _ = writeln!(env.stderr, "uninstall: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::test_support::test_cli_env;

    fn run(args: &[&str], deps: &UninstallDeps<'_>) -> (i32, String) {
        let (mut env, _, _) = test_cli_env(Vec::new());
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let code = run_with(&mut env, &owned, deps);
        (code, String::new())
    }

    #[test]
    fn uninstall_passes_home_db_dry_run_and_reset_on() {
        let seen = std::sync::Mutex::new(Vec::new());
        let run_uninstall = |home: &Path,
                             db: &Path,
                             _: Timestamp,
                             diff: Option<&mut dyn Write>,
                             opts: UninstallOptions| {
            seen.lock().unwrap().push((
                home.to_path_buf(),
                db.to_path_buf(),
                diff.is_some(),
                opts.reset_instructions,
            ));
            Ok(InstallReport::default())
        };
        let none = || None;
        let default_db = || PathBuf::from("/default/swarmyard.db");
        let home_db = |h: &Path| h.join("state/swarmyard.db");
        let deps = UninstallDeps {
            default_db_path: &default_db,
            home_db_path: &home_db,
            user_home_dir: &none,
            run_uninstall: &run_uninstall,
        };
        assert_eq!(run(&["--home", "/h", "--dry-run"], &deps).0, 0);
        assert_eq!(run(&["--home", "/h", "--db", "/d/p.db"], &deps).0, 0);
        assert_eq!(
            run(
                &["--home", "/h", "--reset-instructions", "--dry-run"],
                &deps
            )
            .0,
            0
        );
        assert_eq!(run(&[], &deps).0, 1, "no HOME and no --home");
        assert_eq!(run(&["--bogus"], &deps).0, 2);
        assert_eq!(run(&["--home"], &deps).0, 2);
        assert_eq!(run(&["--help"], &deps).0, 0);
        let seen = seen.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                (
                    PathBuf::from("/h"),
                    PathBuf::from("/h/state/swarmyard.db"),
                    true,
                    false
                ),
                (PathBuf::from("/h"), PathBuf::from("/d/p.db"), false, false),
                (
                    PathBuf::from("/h"),
                    PathBuf::from("/h/state/swarmyard.db"),
                    true,
                    true
                ),
            ]
        );
    }
}
