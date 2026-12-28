//! Check every route without a checkout. Exercise the engine and real branches
//! on a few of them, including the Antigravity runner with a stand-in CLI.

use super::*;
use crate::config::{DIFFICULTIES, IMAGE_KIND};
use crate::providers::test_support::{added, remote_providers};
use crate::runner::worker::{self, CliWorkers};
use std::fs;
use std::os::unix::fs::PermissionsExt;

const SAVED: &str = include_str!("../../../tests/fixtures/configs/v0.4.3.yaml");

pub(super) fn usage(provider: &str) -> Reading {
    let mut reading = fresh(provider, t0(), 10., 10.);
    if provider != "claude" {
        reading.windows.remove(0);
    }
    if provider == "antigravity" {
        reading.windows[0].quota = crate::provider::antigravity::QUOTA_GEMINI.into();
    }
    reading
}

fn alone(mut cfg: Config, provider: &str, missing: bool) -> Config {
    let others = cfg
        .providers
        .keys()
        .filter(|p| *p != provider)
        .cloned()
        .collect();
    if missing {
        return cfg.with_missing(others);
    }
    for p in others {
        cfg.providers.get_mut(&p).unwrap().enabled = Some(false);
    }
    cfg
}

#[test]
fn every_kind_can_reach_its_only_worker_for_reading_and_for_editing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yaml");
    for (version, yaml) in [("default", DEFAULT_YAML), ("saved", SAVED)] {
        fs::write(&file, yaml).unwrap();
        let base = Config::load(&file).unwrap();
        let grok = added(yaml, "grok");
        for provider in remote_providers() {
            let config = if provider == "grok" { &grok } else { &base };
            for missing in [true, false] {
                let cfg = alone(config.clone(), provider, missing);
                let input = pace::Input {
                    config: &cfg,
                    now: t0(),
                    readings: BTreeMap::from([(provider.into(), usage(provider))]),
                    pending: vec![],
                    cursors: Default::default(),
                    prefer: vec![],
                    exclude: Default::default(),
                };
                let budget = budget::Budget {
                    input: &input,
                    state: &pace::assess(&input),
                    limits: SwarmLimits::new(&cfg.swarm, None),
                    usage: &Default::default(),
                    spent: &Default::default(),
                    others: &Default::default(),
                };
                for kind in cfg.kind_names() {
                    for &difficulty in DIFFICULTIES {
                        for edits in [false, true] {
                            for choice in [None, Some("best"), Some("cheapest"), Some(provider)] {
                                let task = PlanStepSpec {
                                    kind: kind.clone(),
                                    difficulty: difficulty.into(),
                                    edits,
                                    choice: choice.map(|c| cfg.model_choice(c)),
                                    ..step("work")
                                };
                                let case =
                                    format!("{version}, {provider}, missing={missing}, {task:?}");
                                check_route(&budget, dir.path(), provider, task, &case);
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), yaml);
    }
}

fn check_route(
    budget: &budget::Budget,
    dir: &Path,
    provider: &str,
    task: PlanStepSpec,
    case: &str,
) {
    let cfg = budget.input.config;
    let request = StartRequest {
        name: "Test".into(),
        goal: "Test".into(),
        workspace: dir.to_owned(),
        one_shot: task.choice.is_some(),
        steps: vec![task.clone()],
        ..Default::default()
    };
    let plan = Plan::check(request, cfg, budget.limits.max_total_workers);
    let image = match provider {
        "codex" => Some("sol"),
        "antigravity" => Some("helium"),
        _ => None,
    };
    if task.kind == IMAGE_KIND && image.is_none() {
        let why = plan.expect_err(case);
        assert!(why.contains("images"), "{case}: {why}");
        return;
    }
    plan.expect(case);
    match budget.options(&task) {
        budget::Options::Start(free) => assert_eq!(free, [provider.to_string()].into(), "{case}"),
        budget::Options::Wait(why) => panic!("{case}: {why:?}"),
        budget::Options::Never(why) => panic!("{case}: {why}"),
    }
    let cell = task.cell(cfg).expect(case);
    let output = pace::plan_cells(budget.input, &[task.pace_step()], &[cell]).expect(case);
    let a = &output.assignments[0];
    assert_eq!(a.provider, provider, "{case}");
    assert!(!a.unavailable, "{case}");
    if task.kind == IMAGE_KIND {
        assert_eq!(Some(a.model.as_str()), image, "{case}");
    }
    let spec = WorkerSpec {
        server: None,
        cli: Cli::from_provider(&a.provider).expect(case),
        cli_model_id: a.cli_model_id.clone(),
        effort: a.effort.clone(),
        access: if task.edits {
            Access::Edit
        } else {
            Access::Read
        },
        top: dir.to_owned(),
        dir: dir.to_owned(),
        checks: vec![],
        prompt: task.prompt,
        instructions: None,
        token: "test".into(),
        schema: None,
        deadline: Duration::from_secs(30),
    };
    worker::check(&spec).expect(case);
}

pub(super) fn with_agy(env: &TestEnv) -> SwarmDeps {
    let bin = env.state_dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let agy = bin.join("agy");
    fs::write(
        &agy,
        r#"#!/bin/sh
set -eu
cat >/dev/null
test -f .agents/plugins/swarmyard/mcp_config.json
echo changed > README.md
cp .agents/hooks.json elsewhere
cp -R .agents/plugins/swarmyard backup
mv backup/mcp_config.json moved
echo extra > .agents/plugins/swarmyard/cache
echo '{"event":"init","init":{}}'
echo '{"event":"result","result":{"status":"SUCCESS","response":"edited"}}'
"#,
    )
    .unwrap();
    fs::set_permissions(agy, fs::Permissions::from_mode(0o700)).unwrap();
    SwarmDeps {
        workers: Arc::new(CliWorkers {
            binary: "/opt/bin/swarmyard".into(),
            db_path: env.store.path().into(),
            config_path: env.state_dir.join("config.yaml"),
            search_path: Some(format!("{}:/bin:/usr/bin", bin.display()).into()),
        }),
        ..env.deps()
    }
}

pub(super) fn run_agent(
    env: &TestEnv,
    deps: &SwarmDeps,
    request: AgentRequest,
    provider: &str,
) -> AgentResult {
    let edits = request.edits;
    let start = start_agent(deps, request, Starter::default()).unwrap();
    let id = start.swarm_id.unwrap();
    let view = run_engine(deps, id).unwrap();
    assert_eq!(view.state, SwarmState::Done, "{view:?}");
    let result = agent_result(deps, id, |_| Starter::default()).unwrap();
    assert_eq!(result.provider, provider);
    assert_eq!(result.answer, "edited");
    if edits {
        check_branch(env, &result.branch);
    } else {
        assert!(result.branch.is_empty());
    }
    result
}

fn check_branch(env: &TestEnv, branch: &str) {
    assert!(!branch.is_empty());
    // An unchanged hooks file must have exactly the blob it started with.
    assert_eq!(
        git(&env.repo, &["diff", "--name-only", "HEAD", branch]),
        "README.md"
    );
    assert_eq!(
        git(&env.repo, &["show", &format!("{branch}:README.md")]),
        "changed"
    );
    assert_eq!(
        fs::read_to_string(env.repo.join("README.md")).unwrap(),
        "# repo\n"
    );
}
