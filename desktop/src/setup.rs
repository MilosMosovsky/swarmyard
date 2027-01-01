//! The page gets only the proposed sections. The exact plan stays in memory
//! while the user reads it, even if they hide the window or switch tabs.

use crate::{swarm_view, tray};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;
use swarmyard::config::{ChooserConfig, Config};
use swarmyard::install::{self, DispatchDecision, DispatchProposal, PreparedSync};
use swarmyard::provider::Reading;
use swarmyard::store::{Store, default_db_path};
use swarmyard::{installed, instructions_check};
use tauri::AppHandle;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picker {
    provider: String,
    cli_model_id: String,
    label: String,
}

impl Picker {
    pub fn chosen(cfg: &Config, readings: &BTreeMap<String, Reading>) -> Option<Self> {
        instructions_check::picker(cfg, readings).map(|(who, label)| Self::new(&who, &label))
    }

    pub fn disclosed(shown: Option<&Self>, who: &ChooserConfig, label: &str) -> bool {
        shown.is_some_and(|p| {
            p.provider == who.provider && p.cli_model_id == who.cli_model_id && p.label == label
        })
    }

    fn new(who: &ChooserConfig, label: &str) -> Self {
        Self {
            provider: who.provider.clone(),
            cli_model_id: who.cli_model_id.clone(),
            label: label.into(),
        }
    }
}

/// The settings as they are now, and the last readings of the providers.
pub fn load() -> Result<(Config, BTreeMap<String, Reading>), String> {
    let path = swarmyard::config::default_path();
    let cfg = Config::load_or_builtin(&path)
        .map(|cfg| cfg.with_missing(installed::missing()))
        .map_err(|e| format!("Your settings could not be read: {e}"))?;
    // No database yet is no readings, not an error.
    let readings = Store::open_read_only_or_empty(default_db_path())
        .and_then(|store| store.view(|tx| tx.latest_readings()))
        .unwrap_or_default();
    Ok((cfg, readings))
}

pub fn current_picker() -> Option<Picker> {
    let (cfg, readings) = load().ok()?;
    Picker::chosen(&cfg, &readings)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Prepare { picker: Option<Picker> },
    Apply { id: u64 },
    Keep { id: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Review {
    id: u64,
    cli: Option<String>,
    proposals: Vec<DispatchProposal>,
    plain: Vec<String>,
}

#[derive(Default, Serialize)]
pub struct Outcome {
    pub review: Option<Review>,
    notices: Vec<String>,
}

// Separate the welcome window's Finish from Connected apps. Only the latter
// can also be answered from the live card. Never hold the lock over I/O.
#[derive(Default)]
struct Pending<T> {
    last: u64,
    plan: Option<(Review, T)>,
}

impl<T> Pending<T> {
    fn show(&self) -> Option<Review> {
        self.plan.as_ref().map(|(review, _)| review.clone())
    }

    /// Return the plan for immediate installation only if nothing needs consent.
    fn stage(
        &mut self,
        cli: Option<String>,
        proposals: Vec<DispatchProposal>,
        plain: Vec<String>,
        plan: T,
    ) -> Result<T, Review> {
        self.plan = None;
        if proposals.is_empty() {
            return Ok(plan);
        }
        self.last += 1;
        let review = Review {
            id: self.last,
            cli,
            proposals,
            plain,
        };
        self.plan = Some((review.clone(), plan));
        Err(review)
    }

    fn decide(&mut self, action: Action) -> Result<(T, DispatchDecision), String> {
        let (id, decision) = match action {
            Action::Apply { id } => (id, DispatchDecision::Accept),
            Action::Keep { id } => (id, DispatchDecision::Keep),
            Action::Prepare { .. } => return Err("Choose Apply or Keep mine.".into()),
        };
        let (_, plan) = self
            .plan
            .take_if(|(review, _)| review.id == id)
            .ok_or("This review is out of date. Try again.")?;
        Ok((plan, decision))
    }
}

pub struct Updates(Mutex<Pending<PreparedSync>>);

impl Updates {
    const fn new() -> Self {
        Self(Mutex::new(Pending {
            last: 0,
            plan: None,
        }))
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Pending<PreparedSync>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn review(&self) -> Option<Review> {
        self.pending().show()
    }

    pub fn clear(&self) {
        self.pending().plan = None;
    }

    pub fn run(
        &self,
        app: &AppHandle,
        cli: Option<String>,
        action: Action,
    ) -> Result<Outcome, String> {
        tray::begin_sync(app)?;
        let result = self.update(cli, action);
        tray::finish_sync(app, swarm_view::check_clis());
        result
    }

    fn update(&self, cli: Option<String>, action: Action) -> Result<Outcome, String> {
        self.update_with(cli, action, swarm_view::prepare_clis)
    }

    fn update_with(
        &self,
        cli: Option<String>,
        action: Action,
        prepare: impl FnOnce(Option<&str>, Option<&Picker>) -> Result<PreparedSync, String>,
    ) -> Result<Outcome, String> {
        let (plan, decision) = match action {
            Action::Prepare { picker } => {
                let plan = prepare(cli.as_deref(), picker.as_ref())?;
                let staged = self.pending().stage(
                    cli,
                    plan.proposals().to_vec(),
                    plan.plain_updates().to_vec(),
                    plan,
                );
                match staged {
                    Ok(plan) => (plan, DispatchDecision::Defer),
                    Err(review) => {
                        return Ok(Outcome {
                            review: Some(review),
                            notices: vec![],
                        });
                    }
                }
            }
            choice => self.pending().decide(choice)?,
        };
        let mut notices =
            completion_notes(decision, plan.plain_updates(), !plan.notices().is_empty());
        let report = install::apply_sync(plan, Timestamp::now(), decision)
            .map_err(swarm_view::plain_error)?;
        notices.extend(report.notices);
        Ok(Outcome {
            review: None,
            notices,
        })
    }
}

fn completion_notes(decision: DispatchDecision, plain: &[String], unchecked: bool) -> Vec<String> {
    let mut notices = Vec::new();
    if unchecked && !plain.is_empty() {
        notices.push(format!(
            "Updated Swarmyard’s section in {}.",
            plain.join(", ")
        ));
    }
    if decision == DispatchDecision::Keep {
        notices.push("Kept your instructions in the sections you reviewed.".into());
    }
    notices
}

pub static APPS: Updates = Updates::new();
pub static WELCOME: Updates = Updates::new();

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn proposal() -> DispatchProposal {
        DispatchProposal {
            file: "~/.codex/AGENTS.md".into(),
            before: "My <rule>".into(),
            after: "Ask me first.".into(),
            reasons: vec!["You require approval.".into()],
        }
    }

    #[test]
    fn only_the_disclosed_reader_can_see_the_text() {
        let mut who = ChooserConfig {
            provider: "codex".into(),
            cli_model_id: "one".into(),
            ..ChooserConfig::default()
        };
        let shown = Picker::new(&who, "One");
        assert!(Picker::disclosed(Some(&shown), &who, "One"));
        assert!(!Picker::disclosed(None, &who, "One"));
        assert!(!Picker::disclosed(Some(&shown), &who, "Two"));
        who.cli_model_id = "two".into();
        assert!(!Picker::disclosed(Some(&shown), &who, "One"));
        who.cli_model_id = "one".into();
        who.provider = "claude".into();
        assert!(!Picker::disclosed(Some(&shown), &who, "One"));
    }

    #[test]
    fn plain_update_needs_no_answer() {
        let mut pending = Pending::default();
        assert_eq!(pending.stage(None, vec![], vec!["file".into()], 1), Ok(1));
        assert!(pending.show().is_none());
        assert!(pending.decide(Action::Apply { id: 1 }).is_err());
    }

    #[test]
    fn reopening_shows_only_the_review_and_one_choice_consumes_the_plan() {
        for (kind, expected) in [
            ("apply", DispatchDecision::Accept),
            ("keep", DispatchDecision::Keep),
        ] {
            let mut pending = Pending::default();
            let review = pending
                .stage(
                    Some("codex".into()),
                    vec![proposal()],
                    vec![],
                    "unrelated text",
                )
                .unwrap_err();
            let id = review.id;
            assert_eq!(pending.show(), Some(review));
            assert_eq!(
                serde_json::to_value(pending.show()).unwrap(),
                json!({"id": id, "cli":"codex", "proposals":[proposal()], "plain":[]})
            );
            let action = serde_json::from_value(json!({"kind":kind,"id":id})).unwrap();
            let (plan, decision) = pending.decide(action).unwrap();
            assert!(decision == expected);
            assert_eq!(plan, "unrelated text");
            assert!(pending.decide(Action::Apply { id }).is_err());
            assert!(pending.show().is_none());
        }
    }

    #[test]
    fn a_stale_window_cannot_approve_or_discard_a_different_plan() {
        let mut pending = Pending::default();
        let first = pending
            .stage(None, vec![proposal()], vec![], 1)
            .unwrap_err();
        let second = pending
            .stage(None, vec![proposal()], vec![], 2)
            .unwrap_err();
        assert!(pending.decide(Action::Apply { id: first.id }).is_err());
        assert!(pending.decide(Action::Keep { id: first.id }).is_err());
        assert_eq!(pending.show(), Some(second));
        assert!(serde_json::from_value::<Action>(json!({"kind":"apply"})).is_err());
    }

    #[test]
    fn an_unchecked_standard_update_is_reported_separately_from_kept_sections() {
        let notes = completion_notes(DispatchDecision::Keep, &["~/rules".into()], true);
        assert!(notes[0].contains("Updated") && notes[0].contains("~/rules"));
        assert!(notes[1].contains("Kept"));
        assert!(completion_notes(DispatchDecision::Defer, &[], true).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn app_path_settles_identical_custom_without_review_or_update_claim() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        use swarmyard::install::{SyncOptions, UltracodeChoice};
        use swarmyard::trigger::Host;

        const ENV_GUARD: &str = "SWARMYARD_APP_REVIEW_CHILD";
        const DISPATCH_START: &str = "<!-- swarmyard dispatch -->";
        const DISPATCH_END: &str = "<!-- /swarmyard dispatch -->";
        const OWN: &str =
            "- **Many steps:** Follow the standing swarm permission under Routing work.";
        const RULE: &str = "Routing work\nStanding permission to delegate to a swarm.";

        fn temp_dir(tag: &str) -> std::path::PathBuf {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("sw-setup-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        let stock = swarmyard::skills::dispatch_summary()
            .lines()
            .find(|line| line.starts_with("- **Many steps:"))
            .unwrap();
        let bundled = format!(
            "{DISPATCH_START}\n## Swarmyard run dispatch\n\n{}\n{DISPATCH_END}",
            swarmyard::skills::dispatch_summary()
        );
        let answer =
            json!({"edits":[{"old":stock,"new":OWN,"why":"Keep your standing swarm permission."}]});

        if std::env::var_os(ENV_GUARD).is_none() {
            let bin_dir = temp_dir("bin");
            let payload = serde_json::to_string(&json!([
                {"type":"system","subtype":"init","tools":[],"mcp_servers":[]},
                {"type":"result","subtype":"success","is_error":false,"result":answer.to_string()},
            ]))
            .unwrap();
            let data = bin_dir.join("answer.json");
            std::fs::write(&data, payload).unwrap();
            let script = bin_dir.join("claude");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"mcp\" ]; then exit 0; fi\n/bin/cat >/dev/null\n/bin/cat \"{}\"\n",
                    data.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cfg_file = bin_dir.join("config.yaml");
            std::fs::write(&cfg_file, swarmyard::config::DEFAULT_YAML).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "setup::tests::app_path_settles_identical_custom_without_review_or_update_claim",
                ])
                .env(ENV_GUARD, "1")
                .env("PATH", &bin_dir)
                .env("SWARMYARD_CONFIG", &cfg_file)
                .status()
                .unwrap();
            let _ = std::fs::remove_dir_all(&bin_dir);
            assert!(status.success());
            return;
        }

        let dir = temp_dir("home");
        let home = dir.join("home");
        let state = home.join(".local/state/swarmyard");
        let db = state.join("swarmyard.db");
        let bin = dir.join("swarmyard");
        let current = bundled.replace(stock, OWN);
        let full = format!("{RULE}\n\n{current}\n");
        std::fs::create_dir_all(home.join(".agents")).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(home.join(".agents/INSTRUCTIONS.md"), &full).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            json!({"mcpServers":{"swarmyard":{"type":"stdio","command":bin.to_string_lossy(),"args":["serve"],"env":{}}}}).to_string(),
        )
        .unwrap();
        let seed = json!({
            "version": 1,
            "binary": bin.to_string_lossy(),
            "files": [],
            "dispatch": {
                ".agents/INSTRUCTIONS.md": {
                    "section_sha": "",
                    "bundled": bundled.replace("Always:", "Earlier version:")
                }
            },
            "links": [],
            "claude_mcp": false
        })
        .to_string();
        std::fs::write(state.join("install.json"), &seed).unwrap();

        let opts = SyncOptions {
            only: Some(Host::Claude),
            ultracode: UltracodeChoice::Auto,
        };
        let updates = Updates::new();
        let outcome = updates
            .update_with(
                Some("claude".into()),
                Action::Prepare { picker: None },
                |_, _| install::prepare_sync(&home, &bin, &db, opts).map_err(|e| e.to_string()),
            )
            .unwrap();
        assert!(outcome.review.is_none());
        assert!(
            outcome
                .notices
                .iter()
                .all(|n| !n.contains("Updated") && !n.contains("INSTRUCTIONS.md")),
            "unexpected notices: {:?}",
            outcome.notices
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".agents/INSTRUCTIONS.md")).unwrap(),
            full
        );
        assert!(
            home.join(".claude/CLAUDE.md").is_symlink(),
            "notices: {:?}",
            outcome.notices
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("install.json")).unwrap()).unwrap();
        assert_eq!(
            saved["dispatch"][".agents/INSTRUCTIONS.md"]["bundled"],
            bundled
        );
        assert!(
            !saved["dispatch"][".agents/INSTRUCTIONS.md"]["section_sha"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        let baks = std::fs::read_dir(home.join(".agents"))
            .unwrap()
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|x| x == "bak"))
            .count();
        assert_eq!(baks, 0);

        // With a second file having a real proposal, only that file is reviewed
        // and the settled file is not listed in `plain`.
        std::fs::remove_file(home.join(".claude/CLAUDE.md")).unwrap();
        let second = format!("{RULE}\n\n{}\n", bundled.replace("Always:", "Old:"));
        std::fs::write(home.join(".claude/CLAUDE.md"), &second).unwrap();
        std::fs::write(state.join("install.json"), &seed).unwrap();
        let outcome = updates
            .update_with(
                Some("claude".into()),
                Action::Prepare { picker: None },
                |_, _| install::prepare_sync(&home, &bin, &db, opts).map_err(|e| e.to_string()),
            )
            .unwrap();
        let review = outcome.review.expect("second file needs review");
        assert_eq!(review.proposals.len(), 1);
        assert_eq!(review.proposals[0].file, "~/.claude/CLAUDE.md");
        assert!(review.plain.is_empty());

        let outcome = updates
            .update_with(
                Some("claude".into()),
                Action::Keep { id: review.id },
                |_, _| unreachable!("apply uses pending plan"),
            )
            .unwrap();
        assert!(outcome.review.is_none());
        assert!(
            outcome
                .notices
                .iter()
                .all(|n| !n.contains("Updated") && !n.contains("INSTRUCTIONS.md")),
            "unexpected notices: {:?}",
            outcome.notices
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".claude/CLAUDE.md")).unwrap(),
            second
        );
        assert_eq!(
            std::fs::read_to_string(home.join(".agents/INSTRUCTIONS.md")).unwrap(),
            full
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("install.json")).unwrap()).unwrap();
        assert_eq!(
            saved["dispatch"][".agents/INSTRUCTIONS.md"]["bundled"],
            bundled
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
