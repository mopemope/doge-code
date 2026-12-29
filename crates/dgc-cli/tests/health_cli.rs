//! Health reports use an isolated daemon and synthetic provider replay.
mod common;
use common::{
    CLAUDE_VERSION, CODEX_VERSION, TestEnv, assert_success, scenario, stdout, write_wrapper,
};
use serde_json::Value;
use std::{fs, os::unix::fs::symlink};

fn read(env: &TestEnv, args: &[&str]) -> Value {
    let result = env.run(args);
    assert_success(&result);
    serde_json::from_slice(&result.stdout).expect("JSON report")
}

fn online() -> (TestEnv, String) {
    let env = TestEnv::new();
    let dir = env.dir.path();
    let replay = scenario("claude_turn");
    let claude = write_wrapper(dir, "private-claude", CLAUDE_VERSION, &replay);
    let codex = write_wrapper(dir, "private-codex", CODEX_VERSION, &replay);
    fs::create_dir_all(env.paths.config_file.parent().unwrap()).unwrap();
    fs::write(
        &env.paths.config_file,
        format!("claude_path = {:?}\ncodex_path = {:?}\n", claude, codex),
    )
    .unwrap();
    let project = dir.join("private-project");
    fs::create_dir(&project).unwrap();
    let id = read(
        &env,
        &["project", "add", project.to_str().unwrap(), "--json"],
    )["id"]
        .as_str()
        .unwrap()
        .to_owned();
    (env, id)
}

#[test]
fn health_doctor_reports_offline_without_starting_daemon() {
    let env = TestEnv::new();
    let result = env.run(&["doctor", "--json"]);
    assert!(!result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["daemon"], "not_running");
    assert!(!env.paths.state_dir.exists());
}

#[test]
fn health_doctor_and_usage_do_not_disclose_paths_or_agent_text() {
    let (env, project) = online();
    let workspace = read(
        &env,
        &["workspace", "create", "--project", &project, "--json"],
    );
    let cmd = env.run(&[
        "run",
        "--workspace",
        workspace["id"].as_str().unwrap(),
        "--provider",
        "claude",
        "private-message",
    ]);
    assert_success(&cmd);
    let id = stdout(&cmd);
    let id = id.trim();
    assert_success(&env.run(&["wait", id, "--timeout", "10s"]));
    let health = read(&env, &["doctor", "--project", &project, "--json"]);
    assert_eq!(health["workspaces"], 1);
    assert_eq!(health["providers"]["claude"]["found"], true);
    assert!(!health.to_string().contains("private-"));
    for args in [
        vec!["usage", "--project", &project, "--json"],
        vec![
            "usage",
            "--agent",
            id,
            "--include-children",
            "--today",
            "--json",
        ],
    ] {
        let report = read(&env, &args);
        assert_eq!(report["claude"]["output_tokens"]["observed"], 1);
        assert!(report["claude"]["input_tokens"]["observed"].is_null());
        assert_eq!(report["claude"]["input_tokens"]["unknown_turns"], 1);
        assert_eq!(report["active"], 1);
        assert!(!report.to_string().contains("private-"));
    }
    fs::rename(
        env.dir.path().join("private-project"),
        env.dir.path().join("moved"),
    )
    .unwrap();
    let result = env.run(&["doctor", "--project", &project, "--json"]);
    assert!(!result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["missing_workspaces"][0], workspace["id"]);
    assert!(!report.to_string().contains("private-"));
}

#[test]
fn health_storage_warns_without_following_symlinks_or_deleting() {
    use dgc_daemon::store::Store;
    use dgc_protocol::ids::{AgentId, WorkspaceId};
    use dgc_protocol::model::Agent;

    let (env, _) = online();
    let store = Store::open(&env.paths.state_dir).unwrap();
    // Synthetic old records make both candidates eligible without changing the clock.
    let mut archived: Agent = serde_json::from_value(serde_json::json!({
        "id":AgentId::generate(), "workspace_id":WorkspaceId::generate(),
        "title":"private-title", "provider":"claude","state":"archived",
        "auto_approve":false, "labels":{}, "created_at":"2024-01-01T00:00:00Z",
        "archived_at":"2024-02-01T00:00:00Z"
    }))
    .unwrap();
    let parent = archived.id.clone();
    store.put_agent(&archived).unwrap();
    archived.id = AgentId::generate();
    archived.parent_id = Some(parent.clone());
    archived.depth = 1;
    store.put_agent(&archived).unwrap();
    let before = read(&env, &["storage", "--json"]);
    let agents = env.paths.state_dir.join("agents");
    let outside = env.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("unrelated"), [0; 4096]).unwrap();
    symlink(&outside, agents.join("ignored")).unwrap();
    let report = read(&env, &["storage", "--warn-bytes", "1", "--json"]);
    assert_eq!(report["warning"], true);
    assert_eq!(report["purge_candidates"], 2);
    assert_eq!(
        report["storage_bytes"]["agents"],
        before["storage_bytes"]["agents"]
    );
    assert!(store.get_agent(&parent).unwrap().is_some());
    assert!(store.get_agent(&archived.id).unwrap().is_some());
    let direct = read(&env, &["usage", "--agent", parent.as_str(), "--json"]);
    let tree = read(
        &env,
        &[
            "usage",
            "--agent",
            parent.as_str(),
            "--include-children",
            "--json",
        ],
    );
    assert_eq!(direct["agents"], 1);
    assert_eq!(tree["agents"], 2);
    assert_eq!(tree["claude"]["agents_with_incomplete_history"], 2);
    assert_eq!(fs::metadata(outside.join("unrelated")).unwrap().len(), 4096);
    assert!(report["preview"].as_str().unwrap().ends_with("--dry-run"));
}
