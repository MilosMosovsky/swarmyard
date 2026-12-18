//! What a swarm's workers and checks can reach: the one list of folders and the
//! one list of environment variables. Both run code or follow text that nobody
//! has looked at, and nobody can name every secret in a home folder. So it says
//! what is open, and each sandbox gets the same list in its own words.

use crate::runner::worker::Cli;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The system's own files.
const SYSTEM: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/libexec",
    "/usr/share",
    "/System",
    "/Library/Apple",
    "/Library/Developer",
    "/Library/Frameworks",
    "/Library/Java",
    // Says whether the user accepted Xcode's licence. Without it, no compiler runs.
    "/Library/Preferences/com.apple.dt.Xcode.plist",
    "/private/etc",
    "/private/var/db/dyld",
    "/private/var/db/timezone",
    "/private/var/db/xcode_select_link",
    "/private/var/select",
    "/dev",
    // Linux. On a Mac these are links or do not exist.
    "/lib",
    "/lib64",
    "/usr/lib64",
    "/etc",
];
const HOMEBREW: &[&str] = &["/opt/homebrew", "/usr/local"];
/// Not all of it: in `var` and `etc`, services keep data and passwords.
const HOMEBREW_PARTS: &[&str] = &[
    "bin",
    "sbin",
    "lib",
    "libexec",
    "share",
    "include",
    "opt",
    "Cellar",
    "Caskroom",
    "Frameworks",
];
/// What programs read from Homebrew's `etc` when they start.
const HOMEBREW_ETC: &[&str] = &["openssl@", "ca-certificates"];

/// A toolchain in the home folder: the variable that names its folder, where it
/// is without that, and the parts that programs need. Never the whole folder
/// where a tool also keeps its passwords there, as cargo does.
const TOOLCHAINS: &[(Option<&str>, &str, &[&str])] = &[
    (Some("CARGO_HOME"), ".cargo", &["bin", "registry", "git"]),
    (Some("RUSTUP_HOME"), ".rustup", &["."]),
    (Some("BUN_INSTALL"), ".bun", &["bin", "install"]),
    (Some("NVM_DIR"), ".nvm", &["versions"]),
    (Some("VOLTA_HOME"), ".volta", &["bin", "tools"]),
    (
        Some("PYENV_ROOT"),
        ".pyenv",
        &["bin", "libexec", "shims", "versions", "version"],
    ),
    (Some("GOPATH"), "go", &["bin", "pkg"]),
    (None, ".local/share/uv", &["python", "tools"]),
    (None, ".local/bin", &["."]),
];
/// Cargo reads this from every folder above a project, and stops when it may not.
const CARGO_CONFIG: &[&str] = &["config.toml", "config"];

/// Variables for everybody. `LC_*` belongs to them.
const COMMON_VARS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "__CF_USER_TEXT_ENCODING",
    "DEVELOPER_DIR",
    "SDKROOT",
    "JAVA_HOME",
    "RUSTUP_TOOLCHAIN",
];
/// How a CLI gets to its provider from a company's network.
const NETWORK_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "CODEX_CA_CERTIFICATE",
];
/// Claude's sign-in, when it is in a variable.
pub(crate) const CLAUDE_SIGN_IN: &str = "CLAUDE_CODE_OAUTH_TOKEN";

fn sign_in_vars(cli: Cli) -> &'static [&'static str] {
    match cli {
        Cli::Claude => &["CLAUDE_CONFIG_DIR", CLAUDE_SIGN_IN],
        Cli::Codex => &["CODEX_HOME"],
        Cli::Agy => &[],
    }
}

/// The variables of a worker, or of a check when there is no `cli`. The caller
/// adds `PATH` and what it sets itself.
pub(crate) fn environment(cli: Option<Cli>) -> Vec<(OsString, OsString)> {
    let more: &[&[&str]] = match cli {
        Some(cli) => &[NETWORK_VARS, sign_in_vars(cli)],
        None => &[],
    };
    let wanted = |key: &str| {
        COMMON_VARS.contains(&key)
            || key.starts_with("LC_")
            || more.iter().any(|list| list.contains(&key))
    };
    let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| key.to_str().is_some_and(wanted))
        .collect();
    // Not from the variable alone: a check has another home folder.
    for (var, folder, _) in toolchains() {
        if let Some(var) = var {
            vars.push((var.into(), folder.into()));
        }
    }
    // The user's own settings are out of reach, and both programs stop when
    // they may not read a file that is there.
    for var in ["GIT_CONFIG_GLOBAL", "NPM_CONFIG_USERCONFIG"] {
        vars.push((var.into(), "/dev/null".into()));
    }
    vars
}

/// The toolchains that are installed, with their folder.
fn toolchains() -> Vec<(Option<&'static str>, PathBuf, &'static [&'static str])> {
    let home = std::env::home_dir().filter(|h| h.is_absolute());
    TOOLCHAINS
        .iter()
        .filter_map(|(var, usual, parts)| {
            let named = var.and_then(std::env::var_os).map(PathBuf::from);
            let folder = named
                .filter(|f| f.is_absolute())
                .or_else(|| Some(home.as_ref()?.join(usual)))?;
            folder.is_dir().then_some((*var, folder, *parts))
        })
        .collect()
}

/// The folders and files that one worker or check can reach. All are real
/// paths, because that is what the kernel compares.
pub(crate) struct Reach {
    read: Vec<PathBuf>,
    write: Vec<PathBuf>,
    /// In a folder of `write`, but only to read.
    keep: Option<PathBuf>,
}

impl Reach {
    /// `read` and `write` are the worker's own folders. `keep` is one in them
    /// that it must not change.
    pub(crate) fn new(read: &[&Path], write: &[&Path], keep: Option<PathBuf>) -> io::Result<Self> {
        let real = |paths: &[&Path]| -> io::Result<Vec<PathBuf>> {
            paths.iter().map(fs::canonicalize).collect()
        };
        let write = real(write)?;
        let mut read = real(read)?;
        read.extend(tools());
        // Codex takes no path twice.
        read.retain(|path| !write.contains(path));
        read.sort();
        read.dedup();
        let keep = keep.map(fs::canonicalize).transpose()?;
        Ok(Self { read, write, keep })
    }

    /// Codex's permission profile. These arguments replace `-s`: with it, Codex
    /// ignores the profile and reads the whole disk.
    pub(crate) fn codex(&self) -> Vec<String> {
        let own = (self.read.iter().map(|p| (p, "read")))
            .chain(self.write.iter().map(|p| (p, "write")))
            .chain(self.keep.iter().map(|p| (p, "read")));
        // Its `:minimal` is what programs need to start, but also all of /tmp.
        let rules: Vec<String> = [(json!(":minimal"), "read"), (json!(":slash_tmp"), "deny")]
            .into_iter()
            .chain(own.map(|(path, access)| (json!(path.to_string_lossy()), access)))
            .map(|(path, access)| format!("{path}=\"{access}\""))
            .collect();
        vec![
            // A Codex that does not know profiles must not start without one.
            "--strict-config".into(),
            "-c".into(),
            r#"default_permissions="swarmyard""#.into(),
            "-c".into(),
            format!("permissions.swarmyard.filesystem={{{}}}", rules.join(",")),
        ]
    }

    /// For the commands of Claude. Its sandbox reads everything that is not
    /// denied. So every folder at the top is, and the list opens its own again.
    pub(crate) fn claude(&self) -> io::Result<Value> {
        let mut deny = Vec::new();
        for entry in fs::read_dir("/")? {
            let entry = entry?;
            // Links such as /etc must stay readable to be followed.
            if entry.file_type()?.is_dir() {
                deny.push(entry.path());
            }
        }
        deny.sort();
        let open: Vec<&PathBuf> = self.read.iter().chain(&self.write).collect();
        let keep = self.keep.as_slice();
        Ok(json!({ "denyRead": deny, "allowRead": open, "denyWrite": keep }))
    }

    /// The rules for files in a profile of `sandbox-exec`.
    pub(crate) fn seatbelt(&self) -> String {
        let rule = |path: &PathBuf| {
            let text = path.to_string_lossy();
            let text = text.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\n  (subpath \"{text}\")")
        };
        let list = |paths: &[PathBuf]| -> String { paths.iter().map(rule).collect() };
        let (read, write) = (list(&self.read), list(&self.write));
        let mut rules = format!(
            "(allow file-read-metadata)\n(allow file-read* (literal \"/\"){read}{write})\n\
             (allow file-write*{write})"
        );
        if let Some(keep) = &self.keep {
            rules.push_str(&format!("\n(deny file-write*{})", rule(keep)));
        }
        rules
    }
}

/// The system and the toolchains: what exists of it here.
fn tools() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = SYSTEM.iter().map(PathBuf::from).collect();
    let named = |dir: &Path, fits: &dyn Fn(&str) -> bool| -> Vec<PathBuf> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries
            .filter(|e| e.file_name().to_str().is_some_and(fits))
            .map(|e| e.path())
            .collect()
    };
    found.extend(named(Path::new("/Applications"), &|name| {
        name.starts_with("Xcode") && name.ends_with(".app")
    }));
    for brew in HOMEBREW.iter().map(Path::new) {
        found.extend(HOMEBREW_PARTS.iter().map(|part| brew.join(part)));
        found.extend(named(&brew.join("etc"), &|name| {
            HOMEBREW_ETC.iter().any(|start| name.starts_with(start))
        }));
    }
    for (var, folder, parts) in toolchains() {
        found.extend(parts.iter().map(|part| folder.join(part)));
        if var == Some("CARGO_HOME") {
            let config = CARGO_CONFIG.iter().map(|name| folder.join(name));
            found.extend(config.filter(|file| !has_credentials(file)));
        }
    }
    let home = std::env::home_dir().and_then(|h| h.canonicalize().ok());
    let mut real: Vec<PathBuf> = found
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        // A link must not open the home folder itself.
        .filter(|p| !home.as_ref().is_some_and(|home| home.starts_with(p)))
        .collect();
    real.sort();
    real.dedup();
    real
}

/// A registry's password may stand in cargo's own settings.
fn has_credentials(file: &Path) -> bool {
    fs::read_to_string(file).is_ok_and(|text| {
        let text = text.to_lowercase();
        ["token", "password", "secret", "credential"]
            .iter()
            .any(|word| text.contains(word))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::PAID_API_ENV;
    use crate::runner::test_support::ProcessGuard;

    fn keys(cli: Option<Cli>) -> Vec<String> {
        let vars = environment(cli).into_iter();
        vars.map(|(key, _)| key.into_string().unwrap()).collect()
    }

    #[test]
    fn a_variable_nobody_listed_reaches_no_worker_and_no_check() {
        let mut guard = ProcessGuard::acquire();
        for key in PAID_API_ENV {
            guard.set_env(key, "paid");
        }
        for key in [
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "GIT_DIR",
            "SSH_AUTH_SOCK",
            "MY_OWN",
        ] {
            guard.set_env(key, "planted");
        }
        for key in ["HTTPS_PROXY", "LC_ALL", CLAUDE_SIGN_IN, "CODEX_HOME"] {
            guard.set_env(key, "x");
        }
        for cli in [None, Some(Cli::Claude), Some(Cli::Codex), Some(Cli::Agy)] {
            let vars = environment(cli);
            assert!(
                vars.iter().all(|(_, v)| v != "planted" && v != "paid"),
                "{cli:?}"
            );
            let keys = keys(cli);
            let has = |key: &str| keys.iter().any(|k| k == key);
            assert!(has("HOME") && has("LC_ALL"));
            assert_eq!(has("HTTPS_PROXY"), cli.is_some());
            // Each CLI gets only its own sign-in.
            assert_eq!(has(CLAUDE_SIGN_IN), cli == Some(Cli::Claude));
            assert_eq!(has("CODEX_HOME"), cli == Some(Cli::Codex));
        }
    }

    #[test]
    fn toolchains_are_open_but_not_what_else_is_in_their_folders() {
        let mut guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        for var in TOOLCHAINS.iter().filter_map(|(var, ..)| *var) {
            guard.remove_env(var);
        }
        guard.set_env("HOME", &home);
        for dir in [".cargo/bin", ".rustup", "elsewhere/bin"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join(".cargo/credentials.toml"), "x").unwrap();
        // A folder for programs that is really the whole home folder.
        fs::create_dir(home.join(".local")).unwrap();
        std::os::unix::fs::symlink(&home, home.join(".local/bin")).unwrap();
        let ours = || -> Vec<String> {
            let inside = tools().into_iter();
            inside
                .filter_map(|p| Some(p.strip_prefix(&home).ok()?.to_string_lossy().into()))
                .collect()
        };
        assert_eq!(ours(), [".cargo/bin", ".rustup"]);

        let config = home.join(".cargo/config.toml");
        fs::write(&config, "[build]\njobs = 2").unwrap();
        assert_eq!(ours(), [".cargo/bin", ".cargo/config.toml", ".rustup"]);
        fs::write(&config, "[registries.a]\ntoken = \"x\"").unwrap();
        assert_eq!(ours(), [".cargo/bin", ".rustup"]);

        guard.set_env("CARGO_HOME", home.join("elsewhere"));
        assert_eq!(ours(), [".rustup", "elsewhere/bin"]);
        assert!(!tools().contains(&"/opt/homebrew/var".into()));
        assert!(!tools().contains(&"/opt/homebrew/etc".into()));
    }

    #[test]
    fn every_sandbox_gets_the_same_list() {
        let _guard = ProcessGuard::acquire();
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap().join("a \"b\"");
        let (dir, keep) = (top.join("app"), top.join(".git"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&keep).unwrap();
        let reach = Reach::new(&[&top], &[&dir], Some(keep.clone())).unwrap();
        let text = |p: &Path| p.to_string_lossy().replace('"', "\\\"");

        let codex = reach.codex();
        assert!(codex.contains(&"--strict-config".to_string()));
        let profile = codex.last().unwrap();
        for rule in [
            "\":minimal\"=\"read\"".to_string(),
            "\":slash_tmp\"=\"deny\"".into(),
            format!("\"{}\"=\"read\"", text(&top)),
            format!("\"{}\"=\"write\"", text(&dir)),
            format!("\"{}\"=\"read\"", text(&keep)),
        ] {
            assert!(profile.contains(&rule), "{rule} is not in {profile}");
        }

        let claude = reach.claude().unwrap();
        let has = |key: &str, path: &Path| claude[key].as_array().unwrap().contains(&json!(path));
        for shut in ["/Users", "/private", "/Library"] {
            assert!(has("denyRead", Path::new(shut)) || !Path::new(shut).is_dir());
        }
        assert!(!has("denyRead", Path::new("/etc")) || has("allowRead", Path::new("/etc")));
        assert!(has("allowRead", &top) && has("allowRead", &dir));
        assert!(!has("allowRead", Path::new("/Users")));
        assert!(has("denyWrite", &keep));

        let seatbelt = reach.seatbelt();
        let (read, write) = seatbelt.split_once("(allow file-write*").unwrap();
        let rule = |p: &Path| format!("(subpath \"{}\")", text(p));
        assert!(read.contains(&rule(&top)) && read.contains(&rule(&dir)));
        assert!(write.contains(&rule(&dir)) && !write.contains(&rule(&top)));
    }
}
