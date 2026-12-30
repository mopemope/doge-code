//! Drive the real daemon with isolated worktrees and fixture providers.
use super::*;
use std::os::unix::fs::PermissionsExt;
const ID: &str = "build.x";
const GRAPH: &str = r#"
[[workflows.build.steps]]
name="a"
profile="dev"
prompt="first task"
[[workflows.build.steps]]
name="b"
profile="dev"
prompt="second task"
[[workflows.build.steps]]
name="join"
profile="dev"
prompt="private dependent prompt"
depends_on=["a","b"]
"#;

fn start(a: &AgentEnv, project: &str) -> Value {
    let file = a.env.dir.path().join("plan.toml");
    fs::write(&file, GRAPH).unwrap();
    json(&a.run(&[
        "--json",
        "workflow",
        "run",
        "build",
        "--background",
        "--project",
        project,
        "--file",
        file.to_str().unwrap(),
        "--request-id",
        "x",
        "--base",
        "main",
    ]))
}

fn control(a: &AgentEnv, action: &str) -> Value {
    json(&a.run(&["--json", "workflow", action, ID]))
}

fn record(a: &AgentEnv) -> PathBuf {
    a.env.paths.state_dir.join("workflows/build.x.json")
}

fn wait_for(a: &AgentEnv, predicate: impl Fn(&Value) -> bool) -> Value {
    let since = Instant::now();
    loop {
        let state = control(a, "show");
        if predicate(&state) {
            return state;
        }
        assert!(since.elapsed() < WAIT, "{state}");
        sleep(Duration::from_millis(100));
    }
}

#[test]
fn daemon_workflow_runs_without_client_and_clears_private_plan() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let initial = start(&a, &project);
    assert_eq!(initial["auto_advance"], true);
    assert_eq!(
        start(&a, &project)["steps"][0]["run_id"],
        initial["steps"][0]["run_id"]
    );
    assert!(!initial.to_string().contains("private dependent"));
    assert_eq!(
        fs::metadata(record(&a)).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::remove_file(a.env.dir.path().join("plan.toml")).unwrap();
    let result = json(&a.run(&["--json", "workflow", "wait", ID, "--timeout", "15s"]));
    assert_eq!(result["complete"], true);
    wait_for(&a, |v| v["auto_advance"] == false);
    assert!(
        !fs::read_to_string(record(&a))
            .unwrap()
            .contains("private dependent")
    );
    assert!(
        !fs::read_to_string(a.env.paths.state_dir.join("daemon.log"))
            .unwrap()
            .contains("private dependent")
    );
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(control(&a, "show")["steps"], result["steps"]);
    assert_eq!(
        json(&a.run(&["--json", "runs", "ls"]))["runs"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn daemon_workflow_restores_only_authorized_queue_across_pause_and_restart() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let other = parallel_start(&a, &project, "other");
    let other = other["id"].as_str().unwrap();
    parallel_wait(&a, other, &["waiting_permission", "waiting_permission"]);
    let submitted = start(&a, &project);
    let rows = &submitted["steps"];
    assert_eq!(rows[0]["status"], "queued");
    assert_eq!(rows[1]["status"], "queued");
    assert_eq!(control(&a, "pause")["phase"], "paused");
    assert_success(&a.run(&["daemon", "stop"]));
    // Simulate a crash between Run reservation and persisting its receipt.
    let mut envelope: Value = serde_json::from_slice(&fs::read(record(&a)).unwrap()).unwrap();
    envelope["data"]["driver"]["receipts"][1] = Value::Null;
    fs::write(record(&a), serde_json::to_vec(&envelope).unwrap()).unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_turn"),
    );
    parallel_wait(&a, other, &["interrupted", "interrupted"]);
    for i in [0, 1] {
        let r = parallel_wait(&a, rows[i]["run_id"].as_str().unwrap(), &["succeeded"]);
        assert_eq!(r["tasks"][0]["attempts"][0]["id"], rows[i]["attempt_id"]);
    }
    let paused = control(&a, "show");
    assert_eq!(paused["phase"], "paused");
    assert!(paused["steps"][2]["run_id"].is_null());
    assert_eq!(control(&a, "resume")["auto_advance"], true);
    wait_for(&a, |v| v["complete"] == true);
}

#[test]
fn daemon_workflow_stop_auto_blocks_successors_and_cancel_survives_restart() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let submitted = start(&a, &project);
    let waiting = wait_for(&a, |v| v["reason"] == "waiting_permission");
    assert_eq!(waiting["auto_advance"], true);
    assert_eq!(control(&a, "stop-auto")["auto_advance"], false);
    assert!(
        !fs::read_to_string(record(&a))
            .unwrap()
            .contains("private dependent")
    );
    assert_eq!(control(&a, "cancel")["phase"], "cancelled");
    assert_success(&a.run(&["daemon", "stop"]));
    let state = control(&a, "show");
    assert_eq!(state["phase"], "cancelled");
    assert_eq!(
        state["steps"][0]["attempt_id"],
        submitted["steps"][0]["attempt_id"]
    );
    assert!(state["steps"][2]["run_id"].is_null());
}

#[test]
fn daemon_workflow_changed_profile_does_not_launch_queued_work() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let other = parallel_start(&a, &project, "other");
    parallel_wait(
        &a,
        other["id"].as_str().unwrap(),
        &["waiting_permission", "waiting_permission"],
    );
    start(&a, &project);
    assert_success(&a.run(&["daemon", "stop"]));
    let path = &a.env.paths.config_file;
    fs::write(
        path,
        fs::read_to_string(path).unwrap().replace("haiku", "sonnet"),
    )
    .unwrap();
    let state = wait_for(&a, |v| v["auto_advance"] == false);
    assert_eq!(state["auto_stop"], "configuration_changed");
    assert_eq!(state["steps"][0]["status"], "interrupted");
    assert!(state["steps"][2]["run_id"].is_null());
}

#[test]
fn daemon_workflow_lost_state_requires_explicit_rearm() {
    let a = AgentEnv::new("claude_permit_plan", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let submitted = start(&a, &project);
    wait_for(&a, |v| {
        (0..2).all(|i| v["steps"][i]["status"] == "waiting_permission")
    });
    let saved = a.env.dir.path().join("saved.json");
    fs::rename(record(&a), &saved).unwrap();
    sleep(Duration::from_secs(3));
    fs::rename(saved, record(&a)).unwrap();
    let state = control(&a, "show");
    assert_eq!(state["auto_stop"], "driver_unavailable");
    assert_eq!(state["auto_advance"], false);
    let resumed = start(&a, &project);
    assert_eq!(resumed["auto_advance"], true);
    assert_eq!(
        resumed["steps"][0]["attempt_id"],
        submitted["steps"][0]["attempt_id"]
    );
    assert_success(&a.run(&["daemon", "stop"]));
    let interrupted = wait_for(&a, |v| v["auto_advance"] == false);
    assert_eq!(interrupted["reason"], "interrupted");
    assert!(interrupted["steps"][2]["run_id"].is_null());
    assert_eq!(
        json(&a.run(&["--json", "runs", "ls"]))["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn daemon_workflow_rejects_manual_authority_and_unsafe_modes() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("gates.toml");
    for plan in [
        format!(
            "{GRAPH}\n[[workflows.build.steps]]\nname='gate'\nrequire_user=true\ndepends_on=['join']\n"
        ),
        GRAPH.replace("profile=\"dev\"", "profile=\"auto\""),
    ] {
        fs::write(&file, plan).unwrap();
        assert!(
            !a.run(&[
                "workflow",
                "run",
                "build",
                "--background",
                "--project",
                &project,
                "--file",
                file.to_str().unwrap(),
                "--request-id",
                "x",
                "--base",
                "main"
            ])
            .status
            .success()
        );
        assert!(!record(&a).exists());
    }
}
