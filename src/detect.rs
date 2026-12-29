//! Find installed coding tools. Only supported tools with a minimum version
//! need to run. Sign-in status comes from usage readings.

use crate::installed::{find_command, path_dirs};
use crate::provider::{Reading, ReadingStatus};
use crate::providers::{PROVIDERS, Provider, Rank};
use serde::Serialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// A usage reader puts these words in [`Reading::err`] when its tool has no
/// account.
pub const NOT_SIGNED_IN: &str = "not signed in";
const CODEX_SIGNED_OUT: &str = "codex account authentication required";

const VERSION_LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ready,
    /// Signed in, but its quota cannot be read, so it gets work on its own only
    /// while no main provider is in use.
    NameOnly,
    NotSignedIn,
    UpdateNeeded,
    NotSupported,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NameOnly => "quota cannot be read",
            Self::NotSignedIn => "not signed in",
            Self::UpdateNeeded => "update needed",
            Self::NotSupported => "found, not supported yet",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tool {
    pub provider: &'static str,
    pub product: &'static str,
    pub company: &'static str,
    pub rank: Rank,
    pub path: PathBuf,
    pub state: State,
    /// The version to update to, with [`State::UpdateNeeded`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_version: Option<&'static str>,
}

impl Tool {
    /// Refresh the account state without running the version check again.
    pub fn update_reading(&mut self, reading: &Reading) {
        if self.provider == reading.provider
            && !matches!(self.state, State::NotSupported | State::UpdateNeeded)
        {
            self.state = account(self.provider, self.rank, Some(reading));
        }
    }
}

/// Returns tools in catalog order. Version checks can block the calling thread.
pub fn tools(readings: &BTreeMap<String, Reading>) -> Vec<Tool> {
    tools_in(PROVIDERS, &path_dirs(), readings, version_of)
}

pub fn tools_in(
    providers: &[Provider],
    dirs: &[PathBuf],
    readings: &BTreeMap<String, Reading>,
    version: impl Fn(&Path) -> Option<String>,
) -> Vec<Tool> {
    providers
        .iter()
        .filter_map(|p| {
            let path = find_command(dirs, p.program)?;
            let state = state_of(p, &path, readings.get(p.name), &version);
            Some(Tool {
                provider: p.name,
                product: p.product,
                company: p.company,
                rank: p.rank,
                path,
                state,
                min_version: p.min_version.filter(|_| state == State::UpdateNeeded),
            })
        })
        .collect()
}

fn state_of(
    provider: &Provider,
    path: &Path,
    reading: Option<&Reading>,
    version: &impl Fn(&Path) -> Option<String>,
) -> State {
    if !provider.supported {
        return State::NotSupported;
    }
    version_problem(provider, path, version)
        .unwrap_or_else(|| account(provider.name, provider.rank, reading))
}

/// Why the installed version may not run. A tool without a version rule is not
/// started to find out.
fn version_problem(
    provider: &Provider,
    path: &Path,
    version: &impl Fn(&Path) -> Option<String>,
) -> Option<State> {
    let local = provider.rank == Rank::Local;
    if !local && provider.min_version.is_none() && provider.unsupported_from.is_none() {
        return None;
    }
    let found = version(path).and_then(|text| parse_version(&text));
    // A local worker relies on the permissions of a known version range.
    if local && found.is_none() {
        return Some(State::NotSupported);
    }
    let before = |limit: Option<&str>| {
        let limit = parse_version(limit?)?;
        Some(older(found.as_ref()?, &limit))
    };
    if before(provider.min_version) == Some(true) {
        Some(State::UpdateNeeded)
    } else if before(provider.unsupported_from) == Some(false) {
        Some(State::NotSupported)
    } else {
        None
    }
}

/// Checked again before a worker starts: the tool may have changed since it was
/// added.
pub fn version_allows(provider: &Provider, program: &Path, search_path: &OsStr) -> bool {
    let version = |program: &Path| {
        let mut command = Command::new(program);
        command.env("PATH", search_path);
        version_from(command)
    };
    version_problem(provider, program, &version).is_none()
}

fn account(name: &str, rank: Rank, reading: Option<&Reading>) -> State {
    if reading.is_some_and(signed_out)
        || name == crate::provider::GROK && !reading.is_some_and(crate::provider::grok::signed_in)
    {
        State::NotSignedIn
    } else if rank == Rank::Backup && !reading.is_some_and(measured) {
        State::NameOnly
    } else {
        State::Ready
    }
}

/// The newest read decides: after a failed one the store hands out the last good
/// reading with the failure in `newer_err`.
fn signed_out(reading: &Reading) -> bool {
    let err = if !reading.newer_err.is_empty() {
        &reading.newer_err
    } else if reading.status != ReadingStatus::Ok {
        &reading.err
    } else {
        return false;
    };
    let err = err.to_lowercase();
    err.contains(NOT_SIGNED_IN) || err.contains(CODEX_SIGNED_OUT)
}

fn measured(reading: &Reading) -> bool {
    reading.status == ReadingStatus::Ok
        && reading.newer_err.is_empty()
        && reading.windows.iter().any(|w| w.ok)
}

fn version_of(path: &Path) -> Option<String> {
    version_from(Command::new(path))
}

fn version_from(mut command: Command) -> Option<String> {
    command.arg("--version");
    let output = crate::git::output_within(command, &[], VERSION_LIMIT).ok()??;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The first dotted number in `text`, such as `1.2.3` in `tool v1.2.3-beta`.
fn parse_version(text: &str) -> Option<Vec<u64>> {
    text.split_whitespace().find_map(|word| {
        let word = word.trim_start_matches(['v', '(']);
        let end = word.find(|c: char| !c.is_ascii_digit() && c != '.');
        let number = word[..end.unwrap_or(word.len())].trim_end_matches('.');
        if !number.contains('.') {
            return None;
        }
        number.split('.').map(|n| n.parse().ok()).collect()
    })
}

/// Compares number by number; a missing one counts as zero.
fn older(found: &[u64], min: &[u64]) -> bool {
    let at = |v: &[u64], i| v.get(i).copied().unwrap_or(0);
    (0..found.len().max(min.len()))
        .map(|i| at(found, i).cmp(&at(min, i)))
        .find(|order| order.is_ne())
        .is_some_and(|order| order.is_lt())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::provider::{QUOTA_WEEKLY, Window};
    use jiff::{SignedDuration, Timestamp};
    use std::os::unix::fs::PermissionsExt;

    fn put(dir: &Path, name: &str, script: &str) {
        std::fs::write(dir.join(name), script).unwrap();
        std::fs::set_permissions(dir.join(name), PermissionsExt::from_mode(0o755)).unwrap();
    }

    /// The shipped list with a runner for Grok, and a minimum version on request.
    fn with_grok(min_version: Option<&'static str>) -> Vec<Provider> {
        let mut providers = PROVIDERS.to_vec();
        let grok = providers.iter_mut().find(|p| p.name == "grok").unwrap();
        grok.min_version = min_version;
        providers
    }

    fn reading(status: ReadingStatus, err: &str, measured: bool) -> Reading {
        let now = Timestamp::UNIX_EPOCH;
        Reading {
            provider: "grok".into(),
            taken_at: now,
            status,
            err: err.into(),
            windows: vec![Window {
                quota: QUOTA_WEEKLY.into(),
                account: String::new(),
                used_pct: 10.0,
                resets_at: now,
                length: SignedDuration::from_hours(7 * 24),
                read_at: now,
                ok: measured,
                active: true,
            }],
            credits: vec![],
            available_credits: 0,
            plan: String::new(),
            newer_err: String::new(),
            login: String::new(),
        }
    }

    fn state(providers: &[Provider], reading: Option<Reading>, version: &str) -> State {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "grok", "");
        let readings = reading.map(|r| ("grok".to_string(), r)).into_iter();
        let found = tools_in(
            providers,
            &[dir.path().to_path_buf()],
            &readings.collect(),
            |_| Some(version.to_string()),
        );
        assert_eq!(found.len(), 1);
        found[0].state
    }

    #[test]
    fn a_tool_without_support_is_found_and_never_started() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let script = format!("#!/bin/sh\n: > '{}'\necho 0.1.0\n", ran.display());
        put(dir.path(), "cursor-agent", &script);
        let mut providers = PROVIDERS.to_vec();
        for p in &mut providers {
            p.min_version = Some("9.0");
        }

        let found = tools_in(
            &providers,
            &[dir.path().to_path_buf()],
            &BTreeMap::new(),
            version_of,
        );

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].provider, "cursor");
        assert_eq!(found[0].state, State::NotSupported);
        assert_eq!(found[0].state.label(), "found, not supported yet");
        assert!(!ran.exists(), "the program was started");
    }

    #[test]
    fn a_tool_without_a_version_rule_is_not_started() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["claude", "codex", "agy"] {
            put(dir.path(), name, "#!/bin/sh\n");
        }
        let found = tools_in(
            PROVIDERS,
            &[dir.path().to_path_buf()],
            &BTreeMap::new(),
            |path| panic!("{} was started", path.display()),
        );
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn a_supported_tool_below_its_minimum_version_needs_an_update() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "grok", "#!/bin/sh\necho 'grok 0.9.1 (abc)'\n");
        let look = |min| {
            tools_in(
                &with_grok(Some(min)),
                &[dir.path().to_path_buf()],
                &BTreeMap::new(),
                version_of,
            )
            .remove(0)
        };

        let old = look("0.10");
        assert_eq!(old.state, State::UpdateNeeded);
        assert_eq!(old.min_version, Some("0.10"));
        let new = look("0.9");
        assert_eq!(new.state, State::NotSignedIn);
        assert_eq!(new.min_version, None);
    }

    #[test]
    fn versions_compare_by_number() {
        let providers = with_grok(Some("1.2.0"));
        let good = Some(reading(ReadingStatus::Ok, "", true));
        for (says, want) in [
            ("1.1.9", State::UpdateNeeded),
            ("v1.2", State::Ready),
            ("tool 1.10.0-beta.1", State::Ready),
            ("no number here", State::Ready),
        ] {
            assert_eq!(state(&providers, good.clone(), says), want, "{says}");
        }
    }

    #[test]
    fn a_version_that_is_too_new_is_not_supported_yet() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "opencode", "");
        for (says, want) in [
            ("1.19.2", State::UpdateNeeded),
            ("1.19.3", State::Ready),
            ("1.40.0", State::Ready),
            ("2.0.0-beta.1", State::NotSupported),
            ("3.1.0", State::NotSupported),
            ("no number here", State::NotSupported),
        ] {
            let found = tools_in(
                PROVIDERS,
                &[dir.path().to_path_buf()],
                &BTreeMap::new(),
                |_| Some(says.to_string()),
            );
            assert_eq!(found[0].state, want, "{says}");
        }
    }

    #[test]
    fn the_reading_tells_whether_a_tool_is_signed_in_and_readable() {
        use ReadingStatus::{Failed, Ok};
        let providers = with_grok(None);
        let look = |r| state(&providers, r, "");
        assert_eq!(look(Some(reading(Ok, "", true))), State::Ready);
        assert_eq!(look(None), State::NotSignedIn);
        assert_eq!(look(Some(reading(Ok, "", false))), State::NameOnly);
        let team = reading(
            Failed,
            "Grok is managed by your team. Its quota cannot be read",
            false,
        );
        assert_eq!(look(Some(team)), State::NameOnly);
        for err in [
            "grok did not answer in time",
            "Sign in to a personal plan in the Grok CLI to see usage",
            "Not signed in: run grok login",
            "codex app-server error -32600: codex account authentication required to read rate limits",
        ] {
            let failed = reading(Failed, err, false);
            assert_eq!(look(Some(failed)), State::NotSignedIn, "{err}");
        }

        // Signed out after a good read: the store keeps the old numbers.
        let mut later = reading(Ok, "", true);
        later.newer_err = "Grok is managed by your team. Its quota cannot be read".into();
        assert_eq!(look(Some(later.clone())), State::NameOnly);
        later.newer_err = NOT_SIGNED_IN.into();
        assert_eq!(look(Some(later)), State::NotSignedIn);
        // Some other account of a measured reading does not sign the tool out.
        let other = reading(Ok, "second account: not signed in", true);
        assert_eq!(look(Some(other)), State::Ready);
    }

    #[test]
    fn a_main_provider_is_ready_without_a_reading() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["claude", "codex", "agy"] {
            put(dir.path(), name, "");
        }
        let found = tools_in(
            PROVIDERS,
            &[dir.path().to_path_buf()],
            &BTreeMap::new(),
            |_| None,
        );
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|t| t.state == State::Ready), "{found:?}");
    }
}
