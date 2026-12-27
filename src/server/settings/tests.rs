use crate::config::{Config, DEFAULT_YAML};
use crate::hub::test_support::TestDb;
use crate::server::test_support::{TestServerEnv, connect, shipped_config};
use crate::server::{
    Deps, SETTINGS_TOOL_NAMES, SwarmyardServer, ToolMode, build_server, fixed_config,
};
use crate::store::Store;
use crate::usage::UsageLog;
use jiff::Timestamp;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

type Client<S = ()> = RunningService<RoleClient, S>;

struct Rig {
    _dir: tempfile::TempDir,
    file: PathBuf,
    env: Arc<TestServerEnv>,
    log: UsageLog,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.yaml");
    std::fs::write(&file, DEFAULT_YAML).unwrap();
    let env = TestServerEnv::new(TestDb::open_memory(), shipped_config(), Timestamp::now());
    Rig {
        _dir: dir,
        file,
        env,
        log: UsageLog::inline(Store::open_memory().unwrap()),
    }
}

impl Rig {
    fn server(&self, mode: ToolMode) -> SwarmyardServer {
        self.env
            .server(mode)
            .with_config_file(self.file.clone())
            .with_usage(self.log.clone())
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }
}

async fn call<S: rmcp::Service<RoleClient>>(
    client: &Client<S>,
    tool: &str,
    args: Value,
) -> CallToolResult {
    let params = CallToolRequestParams::new(tool.to_string())
        .with_arguments(args.as_object().cloned().unwrap_or_default());
    client.call_tool(params).await.expect("a protocol answer")
}

fn says(res: &CallToolResult) -> String {
    res.content
        .iter()
        .filter_map(|c| c.as_text())
        .map(|t| t.text.clone())
        .collect()
}

async fn ok<S: rmcp::Service<RoleClient>>(client: &Client<S>, tool: &str, args: Value) -> Value {
    let res = call(client, tool, args).await;
    assert_ne!(res.is_error, Some(true), "{tool}: {}", says(&res));
    res.structured_content.expect("a structured answer")
}

async fn refused<S: rmcp::Service<RoleClient>>(
    client: &Client<S>,
    tool: &str,
    args: Value,
) -> String {
    let res = call(client, tool, args).await;
    assert_eq!(
        res.is_error,
        Some(true),
        "{tool} should be refused: {res:?}"
    );
    assert!(
        res.meta.is_none(),
        "the recording marker must not leave the server"
    );
    says(&res)
}

#[tokio::test]
async fn only_the_users_own_session_is_offered_the_settings_tools() {
    let rig = rig();
    let full = connect(rig.server(ToolMode::Full)).await;
    let tools = full.list_all_tools().await.unwrap();
    for name in SETTINGS_TOOL_NAMES {
        let tool = tools.iter().find(|t| t.name == *name).expect(name);
        assert_eq!(
            tool.input_schema["type"], "object",
            "{name} needs an object input"
        );
    }
    let change = tools.iter().find(|t| t.name == "config_change").unwrap();
    assert!(change.input_schema["properties"]["edit"].is_object());
    let _ = full.cancel().await;

    // A worker neither sees them nor can call them.
    let worker = connect(rig.server(ToolMode::Worker)).await;
    let names: Vec<String> = worker
        .list_all_tools()
        .await
        .unwrap()
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    for name in SETTINGS_TOOL_NAMES {
        assert!(!names.iter().any(|n| n == name), "worker sees {name}");
        let err = worker
            .call_tool(CallToolRequestParams::new(*name))
            .await
            .expect_err("a worker must be refused");
        assert!(err.to_string().contains("unknown tool"), "{name}: {err}");
    }
    let _ = worker.cancel().await;

    let empty = connect(SwarmyardServer::empty("test")).await;
    for name in SETTINGS_TOOL_NAMES {
        assert!(
            empty
                .call_tool(CallToolRequestParams::new(*name))
                .await
                .is_err()
        );
    }
    let _ = empty.cancel().await;
    assert_eq!(rig.text(), DEFAULT_YAML);
}

#[tokio::test]
async fn a_caller_with_a_token_or_in_an_advisor_is_refused_by_the_server() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let change = json!({"edit": {"op": "set_reserve", "provider": "claude", "reserve": 40}});
    for (advisor, token) in [(Some("1"), None), (None, Some("a-run-token"))] {
        *rig.env.env_advisor.lock().unwrap() = advisor.map(String::from);
        *rig.env.env_token.lock().unwrap() = token.map(String::from);
        for (tool, args) in [
            ("config_show", json!({})),
            ("config_change", change.clone()),
            ("config_undo", json!({})),
            ("usage", json!({})),
        ] {
            let said = refused(&client, tool, args).await;
            assert!(
                said.contains("may not call settings tools"),
                "{tool}: {said}"
            );
        }
    }
    *rig.env.env_advisor.lock().unwrap() = None;
    *rig.env.env_token.lock().unwrap() = None;
    // A token in the arguments is refused too, whoever it belongs to.
    let said = refused(
        &client,
        "config_change",
        json!({"token": "x", "edit": {"op": "set_reserve", "provider": "claude", "reserve": 40}}),
    )
    .await;
    assert!(said.contains("may not call settings tools"), "{said}");
    assert_eq!(rig.text(), DEFAULT_YAML, "nothing was changed");
    let _ = client.cancel().await;
}

#[tokio::test]
async fn a_server_that_was_not_told_the_file_never_guesses_one() {
    let rig = rig();
    let client = connect(rig.env.server(ToolMode::Full).with_usage(rig.log.clone())).await;
    for (tool, args) in [
        ("config_show", json!({})),
        (
            "config_change",
            json!({"edit": {"op": "set_usage_enabled", "enabled": false}}),
        ),
        ("config_undo", json!({})),
        ("usage", json!({})),
    ] {
        let said = refused(&client, tool, args).await;
        assert!(said.contains("without a config file"), "{tool}: {said}");
    }
    let _ = client.cancel().await;
}

#[tokio::test]
async fn an_agent_may_lower_a_swarms_limit_but_not_raise_it() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let share = |s: f64| json!({"edit": {"op": "set_swarm_weekly_share", "weekly_share": s}});
    let said = refused(&client, "config_change", share(90.0)).await;
    assert!(said.contains("cannot be done with chat tools"), "{said}");
    assert_eq!(rig.text(), DEFAULT_YAML);
    let lower = CallToolRequestParams::new("config_change")
        .with_arguments(share(1.0).as_object().unwrap().clone());
    let done = client.call_tool(lower).await.unwrap();
    assert_ne!(done.is_error, Some(true), "{done:?}");
    assert_ne!(rig.text(), DEFAULT_YAML);
    let _ = client.cancel().await;
}

#[tokio::test]
async fn show_change_and_undo_work_through_the_one_editor() {
    let mut guard = crate::runner::test_support::ProcessGuard::acquire();
    let _clis = guard.install_clis();
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;

    let shown = ok(&client, "config_show", json!({})).await;
    let settings = shown["settings"].as_array().unwrap();
    assert!(
        settings.contains(&json!({"what": "Claude: weekly quota kept for you", "value": "10%"}))
    );
    assert!(
        shown["valid_values"]["models"]
            .as_array()
            .unwrap()
            .contains(&json!("opus"))
    );
    assert!(
        !shown["valid_values"]["models"]
            .as_array()
            .unwrap()
            .contains(&json!("fable"))
    );
    assert!(shown["changes"].as_array().unwrap().len() >= 15);
    assert_eq!(shown["can_undo"], false);
    assert!(
        shown["not_possible_here"]
            .as_str()
            .unwrap()
            .contains("paid usage")
    );

    let changed = ok(
        &client,
        "config_change",
        json!({"edit": {"op": "set_reserve", "provider": "claude", "reserve": 20}}),
    )
    .await;
    assert_eq!(changed["applied"], true);
    assert_eq!(
        changed["changes"],
        json!([{"what": "Claude: weekly quota kept for you", "old": "10%", "new": "20%"}])
    );
    assert_eq!(changed["can_undo"], true);
    let message = changed["message"].as_str().unwrap();
    assert!(
        message.contains("was 10%, now 20%") && message.contains("undo"),
        "{message}"
    );
    let on_disk = Config::load(&rig.file).unwrap();
    assert_eq!(on_disk.providers["claude"].reserve, Some(20.0));
    assert!(
        rig.text().contains("# Swarmyard routing table."),
        "comments stay"
    );

    // The same change again changes nothing, and says so.
    let again = ok(
        &client,
        "config_change",
        json!({"edit": {"op": "set_reserve", "provider": "claude", "reserve": 20}}),
    )
    .await;
    assert_eq!(again["applied"], false);
    assert!(again["message"].as_str().unwrap().contains("already"));

    let undone = ok(&client, "config_undo", json!({})).await;
    assert_eq!(undone["changes"][0]["old"], "20%");
    assert_eq!(undone["changes"][0]["new"], "10%");
    assert_eq!(rig.text(), DEFAULT_YAML);
    assert!(
        refused(&client, "config_undo", json!({}))
            .await
            .contains("nothing to undo")
    );
    let _ = client.cancel().await;
}

#[tokio::test]
async fn the_advisor_and_keywords_are_changed_by_talking_and_read_back_as_the_app_would() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let updated = ok(
        &client,
        "config_change",
        json!({
            "edit": {
                "op": "set_advisors",
                "normal": [{"model": "opus", "effort": "auto"}],
                "last_resort": [{"model": "fable", "effort": "auto"}]
            }
        }),
    )
    .await;
    assert_eq!(updated["applied"], true);
    let cfg = Config::load(&rig.file).unwrap();
    let view = crate::settings::advisor_view(&cfg);
    assert!(!view.automatic);
    assert_eq!(view.normal.len(), 1);
    assert_eq!(view.normal[0].model, "opus");

    let kw = ok(
        &client,
        "config_change",
        json!({"edit": {"op": "set_keyword", "word": "fan out", "on": true}}),
    )
    .await;
    assert_eq!(kw["applied"], true);
    assert!(kw["message"].as_str().unwrap().contains("fan out"));
    let cfg = Config::load(&rig.file).unwrap();
    assert_eq!(cfg.swarm.keywords.add, ["fan out"]);
    let _ = client.cancel().await;
}

#[tokio::test]
async fn chat_tools_refuse_turning_an_on_request_model_into_a_tasks_model() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let said = refused(
        &client,
        "config_change",
        json!({"edit": {"op": "edit_model", "model": "fable", "use": "tasks"}}),
    )
    .await;
    assert!(
        said.contains("on-request") && said.contains("Config"),
        "{said}"
    );
    assert_eq!(rig.text(), DEFAULT_YAML);
    let _ = client.cancel().await;
}

#[tokio::test]
async fn what_the_tools_cannot_do_is_refused_in_plain_words_and_changes_nothing() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let beyond = [
        json!({"edit": {"op": "set_allow_paid_usage", "provider": "claude", "allow": true}}),
        json!({"edit": {"op": "set_reserve", "provider": "claude", "reserve": 5, "allow_paid_usage": true}}),
        json!({"edit": {"op": "set_pins", "kind": "docs", "difficulty": "default",
                        "models": [{"model": "fable", "effort": "high"}]}}),
        json!({"edit": {"op": "set_level", "level": "light", "entries": [{"model": "fable", "effort": "auto"}]}}),
        json!({"edit": {"op": "edit_model", "model": "fable", "use": "tasks"}}),
        json!({"edit": {"op": "set_model_tier", "model": "fable", "tier": "light"}}),
        json!({"edit": {"op": "set_advisor_model", "model": "fable", "on": false}}),
        json!({"edit": {"op": "set_reserve", "provider": "grok", "reserve": 5}}),
        json!({"edit": {"op": "set_reserve", "provider": "claude", "reserve": 500}}),
        json!({"edit": {"op": "set_kind_tier", "kind": "docs", "tier": "enormous"}}),
        json!({"edit": null}),
        json!({}),
    ];
    for args in beyond {
        let said = refused(&client, "config_change", args.clone()).await;
        assert!(
            !said.is_empty() && !said.contains("panicked"),
            "{args}: {said}"
        );
    }
    let said = refused(
        &client,
        "config_change",
        json!({"edit": {"op": "set_allow_paid_usage", "provider": "claude", "allow": true}}),
    )
    .await;
    assert!(
        said.contains("paid usage") && said.contains("config file"),
        "{said}"
    );
    assert!(
        said.contains("set_reserve") && said.contains("set_advisors"),
        "the valid changes are named: {said}"
    );
    let said = refused(
        &client,
        "config_change",
        json!({"edit": {"op": "set_kind_tier", "kind": "docs", "tier": "enormous"}}),
    )
    .await;
    assert!(said.contains("light, standard or frontier"), "{said}");
    let said = refused(
        &client,
        "config_change",
        json!({"edit": {"op": "set_provider_enabled", "provider": "grok", "enabled": false}}),
    )
    .await;
    assert!(
        said.contains("claude, codex, antigravity") || said.contains("antigravity"),
        "{said}"
    );
    assert_eq!(rig.text(), DEFAULT_YAML, "not one byte changed");
    let _ = client.cancel().await;
}

async fn dump(log: &UsageLog) -> String {
    log.store_dump()
}

/// The same calls, each of which says something that is not a token, or gives one.
async fn say_things<S: rmcp::Service<RoleClient>>(client: &Client<S>) {
    let _ = ok(client, "status", json!({})).await;
    let _ = ok(client, "config_show", json!({})).await;
    let _ = ok(
        client,
        "config_change",
        json!({"edit": {"op": "set_kind_description", "kind": "docs", "description": "TOP-SECRET-DESCRIPTION"}}),
    )
    .await;
    let _ = refused(
        client,
        "config_change",
        json!({"edit": {"op": "set_reserve", "provider": "nowhere-secret-name", "reserve": 5}}),
    )
    .await;
    let _ = call(client, "join", json!({"token": "TOP-SECRET-TOKEN"})).await;
    // Refused before the tool runs; what it said is still recorded.
    let mut header = CallToolRequestParams::new("inbox");
    header.arguments = json!({"note": "[swarmyard run=1 step=2 token=HEADER-SECRET-TOKEN] hi"})
        .as_object()
        .cloned();
    let _ = client.call_tool(header).await;
    let _ = client
        .call_tool(CallToolRequestParams::new("no_such_tool"))
        .await;
    let _ = refused(client, "config_change", json!({"edit": {"op": "mystery"}})).await;
}

const NEVER_A_TOKEN: [&str; 2] = ["TOP-SECRET-TOKEN", "HEADER-SECRET-TOKEN"];

#[tokio::test]
async fn every_call_is_recorded_in_one_place_with_what_was_said_but_never_a_token() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    say_things(&client).await;

    let usage = ok(&client, "usage", json!({"days": 1})).await;
    assert_eq!(usage["days"], 1);
    assert_eq!(usage["enabled"], true);
    assert_eq!(usage["text"], true);
    assert_eq!(usage["keep_days"], 90);
    let tools: std::collections::BTreeMap<String, (i64, i64)> = usage["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["tool"].as_str().unwrap().to_string(),
                (t["calls"].as_i64().unwrap(), t["failed"].as_i64().unwrap()),
            )
        })
        .collect();
    assert_eq!(tools["status"], (1, 0));
    assert_eq!(tools["config_show"], (1, 0));
    assert_eq!(tools["config_change"], (3, 2));
    assert_eq!(tools["join"], (1, 1));
    assert_eq!(tools["inbox"], (1, 1));
    assert_eq!(tools["unknown"], (1, 1), "a made-up tool name is not kept");
    assert!(!tools.contains_key("no_such_tool"));

    let rows = dump(&rig.log).await;
    for kept in [
        "set_kind_description",
        "missing field",
        "TOP-SECRET-DESCRIPTION",
        "nowhere-secret-name",
        "mystery",
        "[hidden]",
    ] {
        assert!(rows.contains(kept), "{kept} missing: {rows}");
    }
    for never in NEVER_A_TOKEN.iter().chain(&["no_such_tool"]) {
        assert!(!rows.contains(never), "{never} was stored: {rows}");
    }
    let _ = client.cancel().await;
}

#[tokio::test]
async fn without_texts_nothing_that_was_said_is_kept() {
    let rig = rig();
    rig.env.config.lock().unwrap().usage.text = false;
    let client = connect(rig.server(ToolMode::Full)).await;
    say_things(&client).await;
    let rows = dump(&rig.log).await;
    for kept in [
        "config_change",
        "set_kind_description",
        "hub",
        "unknown_tool",
    ] {
        assert!(rows.contains(kept), "{kept} missing: {rows}");
    }
    for never in NEVER_A_TOKEN.iter().chain(&[
        "TOP-SECRET-DESCRIPTION",
        "nowhere-secret-name",
        "mystery",
        "no_such_tool",
    ]) {
        assert!(!rows.contains(never), "{never} was stored: {rows}");
    }
    let _ = client.cancel().await;
}

#[tokio::test]
async fn a_task_kind_the_config_lacks_is_kept_by_name() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let _ = call(
        &client,
        "plan",
        json!({"project": "/", "name": "Try", "steps": [
            {"title": "A", "kind": "docs", "difficulty": "low"},
            {"title": "B", "kind": "translation-qa", "difficulty": "low"}]}),
    )
    .await;
    let usage = ok(&client, "usage", json!({})).await;
    assert_eq!(
        usage["unknown_kinds"],
        json!([{"kind": "translation-qa", "calls": 1}]),
        "{usage}"
    );
    let _ = client.cancel().await;
}

#[tokio::test]
async fn plan_records_what_was_chosen_and_the_cli_comes_from_the_client() {
    let rig = rig();
    let (client_io, server_io) = tokio::io::duplex(65536);
    let server = rig.server(ToolMode::Full);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    let named = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("claude-code", "9"),
    );
    let client = named.serve(client_io).await.unwrap();
    let answer = call(
        &client,
        "plan",
        json!({"project": "/", "name": "Try it", "run": true, "steps": [{"title": "Write", "kind": "docs", "difficulty": "low"}, {"title": "Review", "kind": "review", "difficulty": "medium"}]}),
    )
    .await;
    assert_ne!(answer.is_error, Some(true), "{}", says(&answer));
    let planned = answer.structured_content.unwrap();
    let run_id = planned["run_id"].as_i64().unwrap();
    assert!(run_id > 0);

    let summary = rig
        .log
        .summary(&crate::config::UsageConfig::default(), 7, Timestamp::now());
    assert_eq!(summary.picks.len(), 2, "{summary:?}");
    let chosen: Vec<(String, String)> = planned["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["kind"].as_str().unwrap().to_string(),
                s["model"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    for (kind, model) in chosen {
        assert!(
            summary
                .picks
                .iter()
                .any(|p| p.kind == kind && p.model == model && p.count == 1),
            "{kind} {model} {summary:?}"
        );
    }
    let rows = rig.log.store_dump();
    assert!(
        rows.contains("claude"),
        "the CLI is named from the client: {rows}"
    );
    assert!(
        rows.contains(&format!("|{run_id}|")),
        "the run is kept: {rows}"
    );
    let coordinator = planned["coordinator_token"].as_str().unwrap();
    assert!(
        !coordinator.is_empty() && !rows.contains(coordinator),
        "the coordinator token leaked: {rows}"
    );
    for step in planned["steps"].as_array().unwrap() {
        if let Some(token) = step["token"].as_str() {
            assert!(!rows.contains(token), "a step token was stored");
        }
    }
    let _ = client.cancel().await;
}

#[tokio::test]
async fn records_can_be_switched_off_and_a_broken_table_never_fails_a_call() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    rig.env.config.lock().unwrap().usage.enabled = false;
    let _ = ok(&client, "status", json!({})).await;
    assert_eq!(
        rig.log
            .summary(
                &crate::config::UsageConfig {
                    enabled: false,
                    ..Default::default()
                },
                7,
                Timestamp::now()
            )
            .calls,
        0
    );
    let shown = ok(&client, "usage", json!({})).await;
    assert_eq!(shown["enabled"], false);

    rig.env.config.lock().unwrap().usage.enabled = true;
    rig.log.break_tables();
    let _ = ok(&client, "status", json!({})).await;
    let _ = refused(&client, "join", json!({"token": "x"})).await;
    // A database without the tables reads as empty; the tool answers instead of failing.
    let shown = ok(&client, "usage", json!({})).await;
    assert_eq!(shown["calls"], 0, "{shown}");
    let _ = client.cancel().await;
}

#[tokio::test]
async fn the_real_backend_records_from_its_own_connection_and_names_the_cli() {
    let mut env = crate::runner::test_support::ProcessGuard::acquire();
    env.remove_env(crate::TOKEN_ENV);
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("swarmyard.db")).unwrap();
    let file = dir.path().join("config.yaml");
    std::fs::write(&file, DEFAULT_YAML).unwrap();
    let cfg = Config::load(&file).unwrap();
    let deps = Deps {
        codex_advisor_available: None,
        config: fixed_config(cfg),
        store: store.clone(),
        now: Arc::new(Timestamp::now),
        chooser: None,
        start_advisor: None,
        mode: ToolMode::Full,
        state_dir: None,
    };
    let log = UsageLog::background(store.clone());
    let server = build_server(deps, "test")
        .with_usage(log.clone())
        .with_config_file(file.clone());
    let (client_io, server_io) = tokio::io::duplex(65536);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    let named = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("codex-mcp-client", "1"),
    );
    let client = named.serve(client_io).await.unwrap();
    let _ = ok(&client, "status", json!({})).await;
    let _ = ok(&client, "config_show", json!({})).await;
    log.flush();
    let seen = log.summary(&crate::config::UsageConfig::default(), 7, Timestamp::now());
    assert_eq!(seen.calls, 2, "{seen:?}");
    assert!(log.store_dump().contains("codex"));
    let _ = client.cancel().await;
}

#[tokio::test]
async fn a_provider_is_added_by_talking_once_it_is_supported() {
    let rig = rig();
    let client = connect(rig.server(ToolMode::Full)).await;
    let add = json!({"edit": {"op": "add_provider", "provider": "grok"}});
    let said = refused(&client, "config_change", add.clone()).await;
    assert!(said.contains("cannot run Grok yet"), "{said}");
    assert_eq!(rig.text(), DEFAULT_YAML);
    let _ = client.cancel().await;

    // Without the server, which may answer on another thread.
    let _grok = crate::providers::test_support::support("grok");
    let done = super::change(&rig.file, add.as_object().cloned()).unwrap();
    assert!(done.applied && done.can_undo);
    let told = |what: &str| done.changes.iter().any(|c| c.what == what);
    assert!(told("Grok: used for work") && told("Level standard: models"));
    assert!(!told("Advisor: normal models"), "{:?}", done.changes);
    let again = super::change(&rig.file, add.as_object().cloned()).unwrap();
    assert!(!again.applied);
    super::undo(&rig.file).unwrap();
    assert_eq!(rig.text(), DEFAULT_YAML);
}
