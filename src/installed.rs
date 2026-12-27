//! Which provider CLIs this Mac has right now.
//!
//! The answer is looked up again on every use and never saved, so installing or
//! removing a CLI needs no setting. "Installed" means the command can be started:
//! the search is the one the process itself uses to start it.

use crate::config::PROVIDER_ORDER;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The command of a provider's CLI.
pub fn command_of(provider: &str) -> Option<&'static str> {
    crate::providers::get(provider).map(|p| p.program)
}

/// Grok has a usage reader only. Keep it out of the worker roster.
pub fn grok_installed() -> bool {
    find_command(&path_dirs(), crate::provider::GROK).is_some()
}

/// The first file called `name` in these folders that may be run.
pub fn find_command(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter()
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| runnable(file))
}

pub fn runnable(file: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(file) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// The supported providers whose CLI is not in these folders.
pub fn missing_in(dirs: &[PathBuf]) -> BTreeSet<String> {
    PROVIDER_ORDER
        .iter()
        .filter(|p| command_of(p).is_some_and(|name| find_command(dirs, name).is_none()))
        .map(|p| (*p).to_string())
        .collect()
}

/// The supported providers whose CLI this process cannot start.
pub fn missing() -> BTreeSet<String> {
    missing_in(&path_dirs())
}

/// The folders of PATH, in order.
pub fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default()
}

/// Gives this process one PATH for finding and for starting CLIs: the inherited
/// one, then the usual install folders. An app opened from Finder and a scheduled
/// job inherit only the system's folders.
///
/// # Safety
/// Call it before the process starts another thread.
pub unsafe fn complete_path() {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = completed(path_dirs(), home.as_deref());
    // SAFETY: the caller promises that no other thread reads the environment.
    unsafe { std::env::set_var("PATH", path) };
}

fn completed(mut dirs: Vec<PathBuf>, home: Option<&Path>) -> OsString {
    let mut usual = Vec::new();
    if let Some(home) = home.filter(|h| h.is_absolute()) {
        usual.extend(
            [
                ".local/bin",
                ".claude/local",
                ".grok/bin",
                ".bun/bin",
                ".cargo/bin",
                ".volta/bin",
                ".npm-global/bin",
                ".asdf/shims",
                ".local/share/mise/shims",
                "Library/pnpm",
                ".grok/bin",
                ".opencode/bin",
            ]
            .map(|d| home.join(d)),
        );
        usual.extend(node_versions(&home.join(".nvm/versions/node")));
    }
    usual.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    for dir in usual {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    // A folder name with a colon cannot be part of PATH.
    dirs.retain(|d| !d.to_string_lossy().contains(':'));
    std::env::join_paths(dirs).unwrap_or_default()
}

/// nvm keeps a `bin` per Node version; the newest comes first.
fn node_versions(root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let version = (name.trim_start_matches('v').split('.'))
                .map(|n| n.parse().unwrap_or(0))
                .collect();
            (version, e.path().join("bin"))
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, dir)| dir).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn put(dir: &Path, name: &str, mode: u32) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), "").unwrap();
        std::fs::set_permissions(dir.join(name), PermissionsExt::from_mode(mode)).unwrap();
    }

    #[test]
    fn only_a_command_that_can_be_started_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = [tmp.path().to_path_buf()];
        let all = PROVIDER_ORDER.iter().map(|p| (*p).to_string()).collect();
        assert_eq!(missing_in(&dirs), all);

        put(tmp.path(), "codex", 0o755);
        put(tmp.path(), "claude", 0o644);
        std::fs::create_dir(tmp.path().join("agy")).unwrap();
        assert_eq!(
            missing_in(&dirs),
            BTreeSet::from(["antigravity".to_string(), "claude".to_string()])
        );
        std::fs::remove_file(tmp.path().join("codex")).unwrap();
        assert_eq!(missing_in(&dirs), all);
    }

    #[test]
    fn a_tool_counts_in_its_install_folder_and_not_inside_an_app() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let app = home.join("Library/Application Support/OpenBot/bin");
        put(&app, "grok", 0o755);
        let found = |name| {
            let dirs: Vec<PathBuf> =
                std::env::split_paths(&completed(Vec::new(), Some(home))).collect();
            // Only the folders of this home: the Mac's own could hold a real one.
            let dirs: Vec<PathBuf> = dirs.into_iter().filter(|d| d.starts_with(home)).collect();
            find_command(&dirs, name)
        };
        assert_eq!(found("grok"), None);

        for (folder, name) in [(".grok/bin", "grok"), (".opencode/bin", "opencode")] {
            put(&home.join(folder), name, 0o755);
            assert_eq!(found(name), Some(home.join(folder).join(name)));
        }
    }

    #[test]
    fn the_path_keeps_its_order_and_gains_the_usual_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let node = tmp.path().join(".nvm/versions/node");
        for v in ["v9.1.0", "v22.3.0"] {
            std::fs::create_dir_all(node.join(v).join("bin")).unwrap();
        }
        let path = completed(
            vec!["/usr/bin".into(), "/opt/homebrew/bin".into()],
            Some(tmp.path()),
        );
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(
            dirs[..2],
            ["/usr/bin", "/opt/homebrew/bin"].map(PathBuf::from)
        );
        assert!(dirs.contains(&tmp.path().join(".local/bin")));
        assert_eq!(
            dirs.iter().filter(|d| d.ends_with("homebrew/bin")).count(),
            1
        );
        let at = |v: &str| dirs.iter().position(|d| d == &node.join(v).join("bin"));
        assert!(at("v22.3.0").unwrap() < at("v9.1.0").unwrap());
    }
}
