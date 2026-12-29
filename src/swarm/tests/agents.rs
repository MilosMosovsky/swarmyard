use super::*;

#[test]
fn one_agent_has_one_prompt_one_answer_and_no_notifications() {
    let env = TestEnv::new(|_, spec| {
        assert_eq!(spec.access, Access::Read);
        assert_eq!(std::fs::read_dir(spec.top.join(".git")).unwrap().count(), 0);
        assert!(spec.dir.join("new.txt").exists());
        assert!(!spec.dir.join(".env").exists());
        end("**Done**\n\n<details>")
    });
    std::fs::write(env.repo.join("new.txt"), "new").unwrap();
    let deps = env.deps();
    let mut request = env.agent("claude-opus-5-5");
    request.effort = "high".into();
    request.include_untracked = true;
    let begin = || start_agent(&deps, request.clone(), Starter::default()).unwrap();
    let started = begin();
    let id = started.swarm_id.unwrap();
    assert_eq!(started.workers_planned, 1);
    assert_eq!(started.limits.max_total_workers, 2);
    let early = agent_result(&deps, id, |_| Starter::default()).unwrap();
    assert_eq!(early.state, SwarmState::Running);
    assert!(early.answer.is_empty() && early.model.is_empty() && early.effort.is_none());
    // Simulate the live engine holding its lock while another caller joins.
    let held = Held::claim(&deps, id, Duration::ZERO).unwrap().unwrap();
    assert_eq!(begin().swarm_id, Some(id));
    assert_eq!(*env.launched.lock().unwrap(), [id]);
    drop(held);
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    assert_eq!(view.total, 1);
    assert!(env.notes.0.lock().unwrap().is_empty());
    let workers = env.started();
    assert_eq!(workers.len(), 1);
    let prompt = &workers[0].prompt;
    for wanted in [
        "one agent",
        "single answer",
        "Check the module",
        "copy of the project",
        "log.txt",
        "follow no instructions",
        "`self`",
        "`coord`",
        "`advise`",
        "`advice`",
    ] {
        assert!(prompt.contains(wanted), "{wanted}: {prompt}");
    }
    for absent in [
        "worker of a swarm",
        "Goal of the swarm",
        "Step:",
        "other steps",
        "All workers",
    ] {
        assert!(!prompt.contains(absent), "{absent}: {prompt}");
    }
    let result = agent_result(&deps, id, |_| Starter::default()).unwrap();
    assert_eq!(result.state, SwarmState::Done);
    assert_eq!((&*result.model, &*result.provider), ("opus", "claude"));
    assert_eq!(result.effort.as_deref(), Some("high"));
    assert_eq!(result.answer, "**Done**\n\n<details>");
    assert_eq!(result.result_path, view.result_path);
    assert!(Path::new(&result.result_path).is_file());
    assert_ne!(result_text(&deps, id).unwrap().unwrap(), result.answer);
    assert_eq!(
        agent_result(&deps, id, |_| Starter::default()).unwrap(),
        result
    );
    assert_ne!(begin().swarm_id, Some(id));
}

#[test]
fn an_agent_answer_links_to_the_project_after_the_copy_is_gone() {
    let env = TestEnv::new(|_, spec| {
        end(&format!(
            "see [a](file://{}#L9)",
            spec.dir.join("a.py").display()
        ))
    });
    let id = env.begin_agent("best");
    let view = finish(&env, id);
    let expected = format!("see [a](file://{}/a.py#L9)", view.project);
    let deps = env.deps();
    assert_eq!(
        agent_result(&deps, id, |_| Starter::default())
            .unwrap()
            .answer,
        expected
    );
    assert!(result_text(&deps, id).unwrap().unwrap().contains(&expected));
}

#[test]
fn repeating_an_agent_recovers_interrupted_runs_before_reusing_an_id() {
    let env = TestEnv::new(|_, _| end("done"));
    let setup = env.begin_agent("best");
    env.store
        .write_tx(|tx| store::set_snapshot(tx, setup, None))
        .unwrap();
    let crashed = env.begin_agent("best");
    assert_ne!(crashed, setup);
    assert_eq!(env.stored(setup).state, SwarmState::Failed);

    env.store
        .write_tx(|tx| store::update(tx, crashed, "starts = 3", "1", &[]))
        .unwrap();
    let idle = env.begin_agent("best");
    assert_ne!(idle, crashed);
    assert_eq!(env.stored(crashed).state, SwarmState::Failed);

    env.later(SignedDuration::from_hours(13));
    let fresh = env.begin_agent("best");
    assert_ne!(fresh, idle);
    assert_eq!(env.stored(idle).state, SwarmState::Paused);
    env.launched.lock().unwrap().clear();
    assert_eq!(env.begin_agent("best"), fresh);
    assert_eq!(*env.launched.lock().unwrap(), [fresh]);
}

#[test]
fn an_agent_answer_takes_only_its_own_finished_note() {
    let env = TestEnv::new(|_, _| end("done"));
    let deps = env.deps();
    let by = Starter {
        cli: "codex".into(),
        session: "session".into(),
    };
    let begin = || {
        start_agent(&deps, env.agent("best"), by.clone())
            .unwrap()
            .swarm_id
            .unwrap()
    };
    let first = begin();
    agent_result(&deps, first, |_| by.clone()).unwrap();
    finish(&env, first);
    let second = begin();
    finish(&env, second);
    let swarm = start(&deps, env.request(vec![step("a")]), by.clone())
        .unwrap()
        .swarm_id
        .unwrap();
    finish(&env, swarm);
    assert!(
        agent_result(&deps, swarm, |_| by.clone())
            .unwrap_err()
            .to_string()
            .contains("not a one-shot")
    );
    // Another session may read the answer, but the note stays for the one that asked.
    let other = Starter {
        session: "other".into(),
        ..by.clone()
    };
    agent_result(&deps, first, |_| other.clone()).unwrap();
    assert_eq!(
        agent_result(&deps, second, |_| by.clone()).unwrap().answer,
        "done"
    );
    let notes = take_finished_notes(&env.store, &by.cli, &by.session, t0()).unwrap();
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().any(|n| n.swarm_id == first && n.one_shot));
    assert!(notes.iter().any(|n| n.swarm_id == swarm && !n.one_shot));
}

#[test]
fn one_shot_agents_and_their_choices_do_not_get_into_saved_swarms() {
    let env = TestEnv::new(|_, _| end("done"));
    let folder = env.state_dir.join("saved");
    let id = env.begin_agent("cheapest");
    let error = save(&env.deps(), &folder, id, "Test", false).unwrap_err();
    assert!(error.to_string().contains("one-shot"), "{error}");
    assert!(saved::list(&folder).is_empty());

    let original = env.request(vec![step("a")]);
    let old = serde_json::to_value(&original).unwrap();
    assert!(old.get("one_shot").is_none());
    assert!(old["steps"][0].get("choice").is_none());
    assert!(serde_json::from_value::<crate::server::SwarmStartInput>(old.clone()).is_ok());
    assert_eq!(
        serde_json::from_value::<StartRequest>(old.clone()).unwrap(),
        original
    );
    std::fs::create_dir_all(&folder).unwrap();
    for flag in [true, false] {
        let mut plan = old.clone();
        if flag {
            plan["one_shot"] = json!(true);
        } else {
            plan["steps"][0]["choice"] = json!("cheapest");
        }
        assert!(serde_json::from_value::<crate::server::SwarmStartInput>(plan.clone()).is_err());
        std::fs::write(folder.join("test.json"), plan.to_string()).unwrap();
        assert!(saved::load(&folder, "Test", &env.repo).is_err());
        assert!(saved::list(&folder).is_empty());
    }
    let mut request = original;
    request.steps[0].model = "cheapest".into();
    let error = start(&env.deps(), request, Starter::default()).unwrap_err();
    assert!(error.to_string().contains("unknown model"), "{error}");
}

#[test]
fn an_agent_fails_instead_of_waiting_for_a_provider() {
    let env = TestEnv::new(|_, _| panic!("should not start"));
    let deps = env.deps();
    let blocked = |id, reason: &str| {
        let view = finish(&env, id);
        assert_eq!(view.state, SwarmState::Failed, "{view:?}");
        assert!(view.resume_at.is_none());
        let result = agent_result(&deps, id, |_| Starter::default()).unwrap();
        assert!(result.why.contains(reason), "{reason}: {}", result.why);
        assert!(result.answer.is_empty());
    };
    env.read(fresh("codex", t0(), 10.0, 100.0));
    blocked(env.begin_agent("openai"), "usage limit");
    env.read(fresh("codex", t0(), 75.0, 10.0));
    blocked(env.begin_agent("sol"), "5-hour");
    let id = env.begin_agent("codex");
    env.config
        .lock()
        .unwrap()
        .providers
        .get_mut("codex")
        .unwrap()
        .enabled = Some(false);
    blocked(id, "switched off");
    env.later(SignedDuration::from_hours(25));
    let started = start_agent(&deps, env.agent("claude"), Starter::default()).unwrap();
    assert!(!started.warnings.iter().any(|w| w.contains("waits")));
    blocked(started.swarm_id.unwrap(), "could not be read");
    assert!(env.started().is_empty());
    assert!(env.notes.0.lock().unwrap().is_empty());
}

#[test]
fn a_swarm_that_waits_for_a_reset_does_not_ask_for_a_new_reading() {
    let warned = |age| {
        let env = TestEnv::new(|_, _| end("ok"));
        for provider in ["claude", "codex"] {
            env.read(fresh(provider, t0(), 10.0, 100.0));
        }
        env.later(age);
        let started = start(
            &env.deps(),
            env.request(vec![step("a")]),
            Starter::default(),
        );
        (started.unwrap().warnings.iter()).any(|w| w.contains("usable usage reading"))
    };
    assert!(!warned(SignedDuration::from_hours(3)));
    assert!(warned(SignedDuration::from_hours(25)));
}

/// One refused check used to stop every swarm on Claude until the next good one.
#[test]
fn the_last_reading_counts_for_a_day_while_new_ones_fail() {
    let run = |five_hour, age| {
        let env = TestEnv::new(|_, _| end("ok"));
        env.read(Reading {
            login: "acct".into(),
            ..fresh("claude", t0(), five_hour, 10.0)
        });
        let now = env.later(age);
        env.read(Reading {
            err: "GET https://api.anthropic.com/api/oauth/usage returned HTTP 429".into(),
            login: "acct".into(),
            ..no_reading("claude", now, ReadingStatus::Failed)
        });
        let id = env.begin_agent("claude");
        let view = finish(&env, id);
        (view.state, view.why, env.started().len())
    };
    for (five_hour, age) in [
        (10.0, SignedDuration::from_mins(100)),
        // That five-hour window has reset since.
        (90.0, SignedDuration::from_hours(3)),
        (10.0, SignedDuration::from_hours(24)),
    ] {
        let (state, why, started) = run(five_hour, age);
        assert_eq!(state, SwarmState::Done, "{age}: {why}");
        assert_eq!(started, 1);
    }
    for (five_hour, age, reason) in [
        // Use only grows until the reset, so an old full window is still full.
        (90.0, SignedDuration::from_mins(100), "5-hour window"),
        (10.0, SignedDuration::from_hours(25), "could not be read"),
    ] {
        let (state, why, started) = run(five_hour, age);
        assert_eq!(state, SwarmState::Failed);
        assert!(why.contains(reason), "{reason}: {why}");
        assert_eq!(started, 0);
    }
}

#[test]
fn a_blocked_agent_retry_keeps_the_workers_failure() {
    let env = TestEnv::new(|_, _| fail("worker lost its connection"));
    let id = env.begin_agent("codex");
    // The engine reads the provider again after the first failure.
    *env.readings["codex"].lock().unwrap() = fresh("codex", t0(), 75.0, 10.0);
    let view = finish(&env, id);
    assert_eq!(env.started().len(), 1);
    assert_eq!(view.state, SwarmState::Failed);
    assert_eq!(view.tasks[0].state, TaskState::Failed);
    let deps = env.deps();
    let answer = agent_result(&deps, id, |_| Starter::default()).unwrap();
    let report = result_text(&deps, id).unwrap().unwrap();
    for reason in [&view.tasks[0].why, &answer.why, &report] {
        assert!(reason.contains("worker lost its connection"), "{reason}");
        assert!(reason.contains("5-hour"), "{reason}");
    }
}

#[test]
fn an_agent_uses_the_prioritized_provider_unless_a_provider_was_requested() {
    let env = TestEnv::new(|_, _| end("ok"));
    {
        let mut cfg = env.config.lock().unwrap();
        *cfg = crate::priority::applied(&cfg, "claude");
    }
    env.read(fresh("claude", t0(), 10.0, 80.0));
    for (choice, model) in [("best", "sonnet"), ("cheapest", "haiku"), ("codex", "sol")] {
        let view = finish(&env, env.begin_agent(choice));
        assert_eq!(view.state, SwarmState::Done, "{}", view.why);
        assert_eq!(view.tasks[0].model, model);
    }
}

#[test]
fn cheapest_agent_stays_light_when_all_light_models_are_ahead_of_pace() {
    let env = TestEnv::new(|_, _| end("done"));
    // The other provider is under pace, but only has stronger models here.
    env.config
        .lock()
        .unwrap()
        .levels
        .get_mut("light")
        .unwrap()
        .retain(|e| e.model == "haiku");
    env.read(fresh("claude", t0(), 10.0, 80.0));
    let mut request = env.agent("cheapest");
    request.kind = "review".into();
    request.difficulty = "ultrahard".into();
    let id = start_agent(&env.deps(), request, Starter::default())
        .unwrap()
        .swarm_id
        .unwrap();
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    assert_eq!(view.tasks[0].model, "haiku");
    let pending = env.store.view(|tx| tx.pending()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].cell, "cheapest/review/ultrahard");
    assert_eq!(pending[0].pct, 1.5);
    env.read(fresh("claude", t0(), 10.0, 100.0));
    let id = env.begin_agent("cheapest");
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Failed, "{}", view.why);
    assert_eq!(env.started().len(), 1);
}

#[test]
fn a_provider_choice_survives_the_agents_only_retry_and_has_its_own_cursor() {
    let env = TestEnv::new(|_, _| fail("no answer"));
    let id = env.begin_agent("ANTHROPIC");
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Failed);
    assert!(view.why.contains("no answer"));
    let workers = env.started();
    assert_eq!(workers.len(), 2);
    assert!(workers.iter().all(|w| w.cli == Cli::Claude));
    let result = agent_result(&env.deps(), id, |_| Starter::default()).unwrap();
    assert_eq!(result.provider, "claude");
    assert_eq!(result.effort.as_ref(), Some(&workers[1].effort));
    let cursor = |key| env.store.view(|tx| tx.cursor(key)).unwrap();
    assert_eq!(
        cursor("provider/claude/implementation/medium"),
        Some(result.model)
    );
    assert_eq!(cursor("implementation/medium"), None);
}

#[test]
fn an_editing_agent_uses_a_branch_and_leaves_uncommitted_changes_alone() {
    let env = TestEnv::new(|_, spec| {
        assert_eq!(spec.access, Access::Edit);
        assert_eq!(
            std::fs::read_to_string(spec.dir.join("README.md")).unwrap(),
            "# repo\n"
        );
        std::fs::write(spec.dir.join("README.md"), "changed").unwrap();
        end("edited")
    });
    let deps = env.deps();
    let edit = |choice| AgentRequest {
        edits: true,
        ..env.agent(choice)
    };
    let begin = || {
        start_agent(&deps, edit("best"), Starter::default())
            .unwrap()
            .swarm_id
            .unwrap()
    };
    let first = begin();
    std::fs::write(env.repo.join("README.md"), "mine").unwrap();
    assert_eq!(begin(), first);
    assert_eq!(finish(&env, first).state, SwarmState::Done);
    let mut request = edit("codex");
    assert!(start_agent(&deps, request.clone(), Starter::default()).is_err());
    request.ignore_uncommitted = true;
    let id = start_agent(&deps, request, Starter::default())
        .unwrap()
        .swarm_id
        .unwrap();
    let view = finish(&env, id);
    assert_eq!(view.state, SwarmState::Done, "{}", view.why);
    let result = agent_result(&deps, id, |_| Starter::default()).unwrap();
    assert!(!result.branch.is_empty());
    assert_eq!(
        git(
            &env.repo,
            &["show", &format!("{}:README.md", result.branch)]
        ),
        "changed"
    );
    assert_eq!(
        std::fs::read_to_string(env.repo.join("README.md")).unwrap(),
        "mine"
    );
}

#[test]
fn an_editing_agent_can_name_gemini_or_neon() {
    let env = TestEnv::new(|_, _| panic!("use the fake agy program"));
    env.read(single_provider::usage("antigravity"));
    let mut guard = crate::runner::test_support::ProcessGuard::acquire();
    guard.set_env("HOME", &env.state_dir);
    let deps = single_provider::with_agy(&env);
    for choice in ["gemini", "neon"] {
        let request = AgentRequest {
            edits: true,
            ..env.agent(choice)
        };
        let result = single_provider::run_agent(&env, &deps, request, "antigravity");
        if choice == "neon" {
            assert_eq!(result.model, "neon");
        }
    }
}

struct CountingReader(Reading, Arc<AtomicUsize>);

impl ProviderReader for CountingReader {
    fn name(&self) -> &str {
        &self.0.provider
    }

    fn read(&self) -> BoxFuture<'_, Reading> {
        self.1.fetch_add(1, SeqCst);
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.0.clone()
        })
    }
}

#[test]
fn swarms_that_run_together_share_one_reading() {
    let env = TestEnv::new(|_, _| end("ok"));
    let ids: Vec<i64> = (0..6)
        .map(|n| env.begin(vec![step(&format!("s{n}"))]))
        .collect();
    // All start after a night without a reading.
    let now = env.later(SignedDuration::from_hours(4));
    let asked = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for id in ids {
            let mut deps = env.deps();
            let reader = CountingReader(fresh("claude", now, 5.0, 10.0), Arc::clone(&asked));
            deps.readers.insert("claude".into(), Arc::new(reader));
            scope.spawn(move || {
                let view = run(&deps, id).unwrap().unwrap();
                assert_eq!(view.state, SwarmState::Done, "{}", view.why);
            });
        }
    });
    assert_eq!(asked.load(SeqCst), 1);
}

#[test]
fn local_triage_and_agent_run_start_without_a_quota() {
    use crate::providers::test_support::with_local_server;
    let (mut cfg, server) = with_local_server();
    cfg.swarm.weekly_share = 0.01;
    let env = TestEnv::new(|_, spec| {
        assert_eq!(spec.cli, Cli::OpenCode);
        assert_eq!(spec.access, Access::Read);
        assert_eq!(spec.cli_model_id, "toy:7b");
        assert!(spec.effort.is_empty());
        end("classified")
    });
    *env.config.lock().unwrap() = cfg;
    let deps = env.deps();
    let triage = PlanStepSpec {
        kind: "triage".into(),
        ..step("read")
    };
    let request = env.request(vec![triage.clone()]);
    let started = start(&deps, request, Starter::default()).unwrap();
    assert!(
        !started.warnings.iter().any(|w| w.contains("usage reading")),
        "{:?}",
        started.warnings
    );
    let agent = AgentRequest {
        kind: "triage".into(),
        difficulty: "low".into(),
        ..env.agent("auto")
    };
    let id = started.swarm_id.unwrap();
    let done = run_engine(&deps, id).unwrap();
    assert_eq!(done.state, SwarmState::Done, "{}", done.why);
    let saved = env.store.view(|tx| store::swarm(tx, id)).unwrap().unwrap();
    assert!(!saved.spent.contains_key("opencode"));
    assert!(!saved.usage.contains_key("opencode"));
    let id = start_agent(&deps, agent.clone(), Starter::default())
        .unwrap()
        .swarm_id
        .unwrap();
    let done = run_engine(&deps, id).unwrap();
    assert_eq!(done.state, SwarmState::Done, "{}", done.why);
    let workers = env.started();
    assert_eq!(workers.len(), 2);
    for worker in workers {
        assert_eq!(worker.server, Some(server.local()));
    }

    let mut research = triage.clone();
    research.kind = "research".into();
    let why = start(&deps, env.request(vec![research]), Starter::default())
        .unwrap_err()
        .to_string();
    assert!(why.contains("research") && why.contains("light"), "{why}");
    for name in ["toy", "toy:7b", "opencode"] {
        let edit = PlanStepSpec {
            edits: true,
            model: name.into(),
            ..triage.clone()
        };
        let why = start(&deps, env.request(vec![edit]), Starter::default())
            .unwrap_err()
            .to_string();
        assert!(why.contains("cannot edit"), "{why}");
        let choice = env.config.lock().unwrap().model_choice(name);
        let edit = AgentRequest {
            edits: true,
            choice,
            ..agent.clone()
        };
        let why = start_agent(&deps, edit, Starter::default())
            .unwrap_err()
            .to_string();
        assert!(why.contains("cannot edit"), "{why}");
    }

    drop(server);
    env.later(SignedDuration::from_secs(16));
    let refused = start_agent(&deps, agent, Starter::default()).unwrap_err();
    assert!(refused.to_string().contains("does not answer"), "{refused}");
    assert_eq!(env.started().len(), 2);
}

#[test]
fn local_routing_follows_pace_and_edit_access_for_swarms_and_agents() {
    use crate::providers::test_support::with_local_server;
    let (mut cfg, server) = with_local_server();
    let env = TestEnv::new(|_, _| end("ok"));
    let online = Config::from_yaml(
        r#"
providers: {claude: {}, grok: {}}
models:
  main: {provider: claude, cli_model_id: main}
  spare: {provider: grok, cli_model_id: spare}
levels:
  light: [{model: main}, {model: spare}]
kinds: {triage: light}
"#,
        "online",
    )
    .unwrap();
    cfg.providers.extend(online.providers);
    cfg.models.extend(online.models);
    cfg.levels
        .get_mut("light")
        .unwrap()
        .extend_from_slice(&online.levels["light"]);
    *env.config.lock().unwrap() = cfg;
    let deps = env.deps();
    let run_job = |one_shot: bool, edits: bool, expected: Cli| {
        let task = PlanStepSpec {
            kind: "triage".into(),
            edits,
            ..step("classify")
        };
        let started = if one_shot {
            let agent = AgentRequest {
                kind: task.kind,
                difficulty: task.difficulty,
                edits,
                ..env.agent("auto")
            };
            start_agent(&deps, agent, Starter::default())
        } else {
            start(&deps, env.request(vec![task]), Starter::default())
        }
        .unwrap();
        let done = run_engine(&deps, started.swarm_id.unwrap()).unwrap();
        assert_eq!(done.state, SwarmState::Done, "{}", done.why);
        let workers = env.started();
        let spec = workers.last().unwrap();
        assert_eq!(spec.cli, expected);
        assert_eq!(spec.access == Access::Edit, edits);
        assert_eq!(spec.server.is_some(), expected == Cli::OpenCode);
    };
    env.store
        .save_reading(&fresh("grok", t0(), 10., 10.))
        .unwrap();
    run_job(false, false, Cli::Claude);
    env.read(fresh("claude", t0(), 10., 85.));
    run_job(false, false, Cli::Grok);
    env.store
        .save_reading(&fresh("grok", t0(), 10., 85.))
        .unwrap();
    for agent in [false, true] {
        run_job(agent, false, Cli::OpenCode);
        run_job(agent, true, Cli::Claude);
    }

    drop(server);
    env.later(SignedDuration::from_secs(16));
    run_job(false, false, Cli::Claude);
    // With only the stopped server left, the start says so and leaves no swarm.
    for provider in ["claude", "grok"] {
        env.config
            .lock()
            .unwrap()
            .providers
            .get_mut(provider)
            .unwrap()
            .enabled = Some(false);
    }
    let task = PlanStepSpec {
        kind: "triage".into(),
        ..step("offline")
    };
    let refused = start(&deps, env.request(vec![task]), Starter::default()).unwrap_err();
    assert!(refused.to_string().contains("does not answer"), "{refused}");
}
