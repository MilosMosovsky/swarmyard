//! An update reaches the sessions that are already open.
#![cfg(unix)]

use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientConfig, Implementation, ProtocolVersion,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
use rmcp::transport::TokioChildProcess;
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

fn put(path: &Path, script: &str) {
    let new = path.with_extension("new");
    std::fs::write(&new, script).unwrap();
    // Written by another process, because Linux starts no file that a program we
    // start meanwhile inherits open for writing.
    let run = path.with_extension("run");
    let done = std::process::Command::new("/usr/bin/install")
        .args(["-m", "755"])
        .args([&new, &run])
        .status();
    assert!(done.unwrap().success());
    std::fs::rename(&run, path).unwrap();
}

#[tokio::test]
async fn an_open_session_uses_the_new_version_after_an_update() {
    update_while_open(ClientLifecycleMode::Initialize).await;
}

/// As Claude Code connects since 2.1.354.
#[tokio::test]
async fn so_does_one_that_says_who_it_is_with_every_request() {
    let preferred_versions = vec![ProtocolVersion::V_2026_07_28];
    update_while_open(ClientLifecycleMode::Discover { preferred_versions }).await;
}

async fn update_while_open(lifecycle: ClientLifecycleMode) {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("swarmyard");
    let built = env!("CARGO_BIN_EXE_swarmyard");
    std::fs::copy(built, &program).unwrap();
    let config = dir.path().join("config.yaml");
    std::fs::write(&config, include_str!("../config/default.yaml")).unwrap();
    // A model can be planned only when its CLI is there. This one is never started.
    let clis = dir.path().join("bin");
    std::fs::create_dir(&clis).unwrap();
    put(&clis.join("claude"), "#!/bin/sh\nexit 1\n");
    let mut command = tokio::process::Command::new(&program);
    command
        .arg("serve")
        .env("PATH", format!("{}:/usr/bin:/bin", clis.display()))
        .env("HOME", dir.path())
        .env("SWARMYARD_CONFIG", &config)
        .env("SWARMYARD_DB", dir.path().join("state/swarmyard.db"))
        .env_remove("SWARMYARD_TOKEN")
        .env_remove("SWARMYARD_ADVISOR")
        .current_dir(dir.path());
    let me = Implementation::new("claude-code", "1");
    let client = ClientConfig::new(Default::default(), me)
        .serve_with_lifecycle(TokioChildProcess::new(command).unwrap(), lifecycle)
        .await
        .unwrap();
    let show = || client.call_tool(CallToolRequestParams::new("config_show"));
    show().await.unwrap();

    // The user names a model, and the server knows whose hook noted it.
    let hook = std::process::Command::new(built)
        .args(["prompt", "claude"])
        .env("HOME", dir.path())
        .env("SWARMYARD_CONFIG", &config)
        .env("SWARMYARD_DB", dir.path().join("state/swarmyard.db"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let said = json!({"session_id": "s", "cwd": dir.path(), "prompt": "plan it with opus"});
    let mut stdin = hook.stdin.as_ref().unwrap();
    stdin.write_all(said.to_string().as_bytes()).unwrap();
    assert!(hook.wait_with_output().unwrap().status.success());
    let plan = || {
        let mut call = CallToolRequestParams::new("plan");
        let step =
            json!({"title": "Look", "kind": "exploration", "difficulty": "low", "model": "opus"});
        let plan = json!({"project": dir.path(), "name": "Look", "steps": [step]});
        call.arguments = plan.as_object().cloned();
        client.call_tool(call)
    };
    let model = |answer: CallToolResult| {
        let said = format!("{answer:?}");
        answer.structured_content.expect(&said)["steps"][0]["model"].clone()
    };
    assert_eq!(model(plan().await.unwrap()), "opus");

    // The new version leaves a trace of each start and of what it was asked.
    let trace = dir.path().join("trace");
    let new_version = |tag: &str| {
        format!(
            "#!/bin/sh\necho \"{tag} $*\" >> '{t}'\ntee -a '{t}' | '{built}' \"$@\"\n",
            t = trace.display()
        )
    };
    put(&program, &new_version("two"));
    show().await.unwrap();
    show().await.unwrap();
    assert!(
        client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .any(|t| t.name == "plan")
    );
    let seen = std::fs::read_to_string(&trace).unwrap();
    assert_eq!(model(plan().await.unwrap()), "opus");
    assert_eq!(seen.matches("two serve").count(), 1, "one start: {seen}");
    assert_eq!(seen.matches("config_show").count(), 2, "{seen}");
    // It knows which CLI it works for: `plan` needs that for a named model.
    assert!(seen.contains("claude-code"), "{seen}");
    // Its errors come through as they are.
    let err = client
        .call_tool(CallToolRequestParams::new("nonsense"))
        .await;
    assert!(err.unwrap_err().to_string().contains("unknown tool"));

    // And the one after that.
    put(&program, &new_version("three"));
    show().await.unwrap();
    assert!(
        std::fs::read_to_string(&trace)
            .unwrap()
            .contains("three serve")
    );

    // A version that does not start takes nothing away.
    put(&program, "#!/bin/sh\nexit 1\n");
    show().await.unwrap();
    std::fs::remove_file(&program).unwrap();
    show().await.unwrap();
    client.cancel().await.unwrap();
}
