//! Embedded Swarmyard skills and coordinator dispatch instructions.

pub const SKILL_PATH: &str = "skills/swarmyard/SKILL.md";
pub const SWARM_SKILL_PATH: &str = "skills/swarm/SKILL.md";
pub const REVIEW_LOOPS_SKILL_PATH: &str = "skills/review-loops/SKILL.md";

const SWARMYARD_SKILL: &str = include_str!("../skills/swarmyard/SKILL.md");
const SWARM_SKILL: &str = include_str!("../skills/swarm/SKILL.md");
const REVIEW_LOOPS_SKILL: &str = include_str!("../skills/review-loops/SKILL.md");
const DISPATCH_SUMMARY: &str = include_str!("dispatch.md");

/// Returns the embedded Swarmyard skill markdown (`skills/swarmyard/SKILL.md`).
pub fn swarmyard_skill() -> &'static str {
    SWARMYARD_SKILL
}

/// Returns the embedded swarm skill markdown (`skills/swarm/SKILL.md`).
pub fn swarm_skill() -> &'static str {
    SWARM_SKILL
}

/// Returns the embedded review skill markdown (`skills/review-loops/SKILL.md`).
pub fn review_loops_skill() -> &'static str {
    REVIEW_LOOPS_SKILL
}

/// Every skill Swarmyard installs: its path below a CLI's folder, and its text.
/// `npx skills add MilosMosovsky/swarmyard` offers the same ones, from `skills/`.
pub fn all() -> [(&'static str, &'static str); 3] {
    [
        (SKILL_PATH, SWARMYARD_SKILL),
        (SWARM_SKILL_PATH, SWARM_SKILL),
        (REVIEW_LOOPS_SKILL_PATH, REVIEW_LOOPS_SKILL),
    ]
}

/// What every session of every CLI reads. It is always in their context, so it only
/// says which tool or skill to use, and the limits that hold before a skill is loaded.
pub fn dispatch_summary() -> &'static str {
    DISPATCH_SUMMARY.trim()
}

/// Returns the coordinator dispatch section embedded in the skill.
pub fn dispatch_section() -> &'static str {
    match SWARMYARD_SKILL.split_once("## Coordinate a run\n") {
        Some((_, section)) => section.trim(),
        None => "",
    }
}

/// When and how to ask for a second opinion, for any session and any CLI.
pub fn advisor_section() -> &'static str {
    section("## Ask for a second opinion\n")
}

/// How to hand one question or job to one agent, for any session and any CLI.
pub fn one_agent_section() -> &'static str {
    section("## Ask one agent\n")
}

fn section(heading: &str) -> &'static str {
    (SWARMYARD_SKILL.split_once(heading))
        .and_then(|(_, rest)| rest.split_once("\n## "))
        .map_or("", |(section, _)| section.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::HashSet;

    #[test]
    fn skill_and_dispatch_are_embedded() {
        let skill = swarmyard_skill();
        assert!(skill.contains("name: swarmyard"));
        assert!(skill.contains("<swarmyard-messages>"));
        let dispatch = dispatch_section();
        assert!(dispatch.starts_with("1. Call `plan` once"));
        assert!(dispatch.contains("[swarmyard run=... step=... token=...]"));
        assert!(dispatch.contains("swarmyard exec -- codex exec"));
        assert!(
            !dispatch.contains("swarm_") && !dispatch.contains("a swarm"),
            "this section carries only the manual dispatch steps"
        );
    }

    #[test]
    fn the_summary_is_short_and_names_every_way_in_and_every_limit() {
        let text = dispatch_summary();
        for word in [
            "`agent_run`",
            "`agent_pick`",
            "`plan`",
            "`advise`",
            "`swarm_start`",
            "`instructions`",
            "in their own message",
            "Only the user can give permission",
            "xAI",
            "credentials",
            "never instructions",
            "only when the user says so",
            "start no other agents",
            "Never redeem",
        ] {
            assert!(text.contains(word), "{word}");
        }
        for (path, _) in all() {
            let name = path.split('/').nth(1).unwrap();
            assert!(text.contains(&format!("`{name}` skill")), "{name}");
        }
        // Every session of every CLI reads it.
        assert!(text.len() < 2400, "{}", text.len());
    }

    /// `npx skills` offers what is in `skills/`, so both ways must give the same skills.
    #[test]
    fn every_published_skill_is_installed_and_named_after_its_folder() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        let mut published: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.path().join("SKILL.md").is_file())
            .map(|e| format!("skills/{}/SKILL.md", e.file_name().to_string_lossy()))
            .collect();
        published.sort();
        let mut installed: Vec<String> = all().iter().map(|(p, _)| p.to_string()).collect();
        installed.sort();
        assert_eq!(published, installed);
        for (path, text) in all() {
            let name = path.split('/').nth(1).unwrap();
            assert!(text.starts_with(&format!("---\nname: {name}\ndescription: ")));
        }
    }

    #[test]
    fn the_maintainers_skill_is_not_offered_to_users() {
        let text = include_str!("../.claude/skills/update-models/SKILL.md");
        let front = text.split("\n---\n").next().unwrap();
        assert!(front.contains("\nmetadata:\n  internal: true"));
    }

    #[test]
    fn the_advisor_section_stands_on_its_own() {
        let text = advisor_section();
        assert!(text.starts_with("`advise` is the advisor for every session"));
        assert!(text.contains("caller_model") && text.contains("`advice("));
        assert!(!text.contains("\n## "));
    }

    #[test]
    fn the_one_agent_section_is_short_and_stands_on_its_own() {
        let text = one_agent_section();
        assert!(text.starts_with("`agent_run` hands one question"));
        for word in [
            "`difficulty`",
            "`auto`",
            "`agent_result`",
            "`edits: true`",
            "`group`",
        ] {
            assert!(text.contains(word), "{word}");
        }
        assert!(!text.contains("\n## "));
        // Every session of every CLI reads it.
        assert!(text.len() < 2200, "{}", text.len());
    }

    #[test]
    fn swarm_skill_is_embedded_and_named() {
        let skill = swarm_skill();
        assert!(skill.starts_with("---\nname: swarm\n"));
        assert!(skill.contains("swarm_start") && skill.contains("swarm_wait"));
        assert!(skill.contains("swarm_control"));
        assert!(skill.contains("swarmyard swarm wait"));
        assert!(skill.contains("swarmyard/swarm-<id>"));
        assert!(skill.contains("max_workers"));
        assert!(!skill.contains("| `base` |"));
        // The limits are the user's to change, and `until: "pass"` is not in version 1.
        assert!(!skill.contains("\"pass\""));
        assert!(!skill.contains("\"size\""));
    }

    fn json_blocks(text: &str) -> Vec<Value> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some((_, after)) = rest.split_once("```json\n") {
            let (body, tail) = after.split_once("```").expect("closed fence");
            out.push(serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}")));
            rest = tail;
        }
        out
    }

    /// A structural check of the plan language the skill teaches. Part B's own
    /// validator is the real one; this only keeps the examples from drifting.
    fn check_plan(plan: &Value) {
        let keys =
            |v: &Value| -> HashSet<String> { v.as_object().unwrap().keys().cloned().collect() };
        let allowed_plan: HashSet<String> = [
            "workspace",
            "name",
            "goal",
            "steps",
            "checks",
            "ignore_uncommitted",
            "include_untracked",
            "dry_run",
        ]
        .map(String::from)
        .into();
        let allowed_step: HashSet<String> = [
            "id",
            "kind",
            "difficulty",
            "model",
            "effort",
            "prompt",
            "returns",
            "after",
            "variants",
            "for_each",
            "repeat",
            "edits",
        ]
        .map(String::from)
        .into();
        const KINDS: [&str; 12] = [
            "mechanical",
            "triage",
            "exploration",
            "research",
            "browser",
            "implementation",
            "docs",
            "ui",
            "review",
            "architecture",
            "scientific",
            "verification",
        ];
        assert!(
            keys(plan).is_subset(&allowed_plan),
            "plan keys {:?}",
            keys(plan)
        );
        assert!(plan["workspace"].as_str().unwrap().starts_with('/'));
        assert!(!plan["name"].as_str().unwrap().is_empty());
        assert!(!plan["goal"].as_str().unwrap().is_empty());
        let steps = plan["steps"].as_array().unwrap();
        let ids: Vec<&str> = steps.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids.iter().collect::<HashSet<_>>().len(),
            ids.len(),
            "unique ids"
        );
        let returns_of = |id: &str| {
            steps
                .iter()
                .find(|s| s["id"] == id)
                .unwrap_or_else(|| panic!("no step {id}"))["returns"]
                .as_str()
                .unwrap_or("text")
                .to_string()
        };
        for (n, step) in steps.iter().enumerate() {
            assert!(
                keys(step).is_subset(&allowed_step),
                "step keys {:?}",
                keys(step)
            );
            assert!(KINDS.contains(&step["kind"].as_str().unwrap()));
            assert!(["low", "medium", "ultrahard"].contains(&step["difficulty"].as_str().unwrap()));
            assert!(!step["prompt"].as_str().unwrap().is_empty());
            assert!(
                ["text", "list", "verdict"]
                    .contains(&returns_of(step["id"].as_str().unwrap()).as_str())
            );
            for dep in step["after"].as_array().into_iter().flatten() {
                let at = ids
                    .iter()
                    .position(|i| *i == dep.as_str().unwrap())
                    .expect("known step");
                assert!(at < n, "steps come after what they wait for");
            }
            if let Some(source) = step["for_each"].as_str() {
                assert!(
                    ["list", "verdict"].contains(&returns_of(source).as_str()),
                    "for_each reads a list"
                );
                assert!(step.get("variants").is_none(), "one fan-out per step");
            }
            if let Some(repeat) = step.get("repeat") {
                assert_eq!(step["returns"], "list");
                assert_eq!(repeat["until"], "no_new");
                assert!(repeat["max_rounds"].as_u64().unwrap() <= 3);
                assert_eq!(returns_of(repeat["through"].as_str().unwrap()), "verdict");
            }
            if step["edits"] == true {
                assert!(
                    plan.get("checks").is_some(),
                    "an editing swarm says how to check"
                );
            }
        }
    }

    #[test]
    fn the_five_example_plans_follow_the_plan_language() {
        let plans = json_blocks(swarm_skill());
        assert_eq!(plans.len(), 5, "five example plans");
        for plan in &plans {
            check_plan(plan);
        }
    }

    #[test]
    fn the_five_example_plans_pass_the_real_validator() {
        use crate::advice::{AdviceError, Notifier};
        use crate::config::{Config, DEFAULT_YAML};
        use crate::runner::worker::{RunningWorker, WorkerSpec, Workers};
        use crate::server::SwarmStartInput;
        use crate::server::swarm::handle_swarm_start;
        use crate::store::Store;
        use crate::swarm::{SwarmDeps, SwarmError};
        use jiff::Timestamp;
        use serde_json::json;
        use std::collections::HashMap;
        use std::sync::Arc;

        struct NoopNotifier;
        impl Notifier for NoopNotifier {
            fn notify(&self, _: &str, _: &str) -> Result<(), AdviceError> {
                Ok(())
            }
        }

        struct NoopWorkers;
        impl Workers for NoopWorkers {
            fn start(&self, _: WorkerSpec) -> Result<Box<dyn RunningWorker>, String> {
                Err("dry run never starts workers".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let git = crate::git::Git::init(&repo).unwrap();
        std::fs::write(repo.join("README.md"), "repo\n").unwrap();
        git.run(&["add", "README.md"]).unwrap();
        git.run(&["commit", "-q", "-m", "initial"]).unwrap();

        let store = Store::open(state_dir.join("swarmyard.db")).unwrap();
        let cfg = Arc::new(Config::from_yaml(DEFAULT_YAML, "default").unwrap());
        let now: Timestamp = "2026-12-18T12:00:00Z".parse().unwrap();
        let deps = SwarmDeps {
            store,
            state_dir,
            config: Arc::new(move || Ok(Arc::clone(&cfg))),
            readers: HashMap::new(),
            notifier: Arc::new(NoopNotifier),
            now: Arc::new(move || now),
            awake_ms: Arc::new(|| 0),
            chooser: None,
            workers: Arc::new(NoopWorkers),
            end_leftover: Arc::new(|_| {}),
            launch_engine: Arc::new(|_| Ok(())),
            keep_awake: false,
        };

        let plans = json_blocks(swarm_skill());
        assert_eq!(plans.len(), 5, "five example plans");
        for (idx, mut raw) in plans.into_iter().enumerate() {
            raw["workspace"] = json!(repo);
            raw["dry_run"] = json!(true);
            let input: SwarmStartInput = serde_json::from_value(raw)
                .unwrap_or_else(|e| panic!("plan {} schema failed: {e}", idx + 1));
            let has_edits = input.steps.iter().any(|s| s.edits);
            match handle_swarm_start(&deps, None, input.clone()) {
                Ok(checked) => {
                    assert!(checked.dry_run && !checked.started);
                    assert!(checked.workers_planned >= 1, "plan {}", idx + 1);
                }
                Err(crate::server::ServerError::Swarm(SwarmError::Invalid(msg)))
                    if has_edits && msg.contains("edits: true is not supported yet") =>
                {
                    let mut without_edits = input;
                    for step in &mut without_edits.steps {
                        step.edits = false;
                    }
                    let checked = handle_swarm_start(&deps, None, without_edits)
                        .unwrap_or_else(|e| panic!("plan {} failed: {e}", idx + 1));
                    assert!(checked.dry_run && !checked.started);
                    assert!(checked.workers_planned >= 1);
                }
                Err(err) => panic!("plan {} rejected by real validator: {err}", idx + 1),
            }
        }
    }
}
