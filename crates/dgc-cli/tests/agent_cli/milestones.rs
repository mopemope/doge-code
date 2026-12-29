use super::*;

fn config(a: &AgentEnv, extra: &str) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&a.env.paths.config_file)
        .unwrap();
    writeln!(file,"{extra}\n[profiles.dev]\nprovider='claude'\nmodel='haiku'\n[profiles.auto]\nprovider='claude'\nmode='bypassPermissions'").unwrap();
}

#[test]
fn milestone_remote_socket_never_spawns_local_daemon() {
    let remote = AgentEnv::new("claude_turn", None).with_workspace(None);
    let local = TestEnv::new();
    let socket = remote.env.paths.socket.to_str().unwrap();
    let cmd = ["--remote-socket", socket, "--json", "workspace", "ls"];
    let response = json(&local.run(&cmd));
    assert!(response.to_string().contains(&remote.workspace));
    assert!(
        !local
            .run(&["--remote-socket", socket, "daemon", "start"])
            .status
            .success()
    );
    assert!(
        !local
            .command(&cmd)
            .env("DGC_SUPERVISED", "1")
            .output()
            .unwrap()
            .status
            .success()
    );
    let link = local.dir.path().join("link");
    std::os::unix::fs::symlink(socket, &link).unwrap();
    assert!(
        !local
            .run(&["--remote-socket", link.to_str().unwrap(), "status"])
            .status
            .success()
    );
    assert_success(&remote.run(&["daemon", "stop"]));
    assert!(!local.run(&cmd).status.success());
    assert!(!local.paths.socket.exists() && local.lock_pid().is_none());
}

#[test]
fn milestone_preview_and_integrate_clean_commits_only() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "integration");
    let id = receipt["id"].as_str().unwrap();
    let run = parallel_wait(&a, id, &["succeeded", "succeeded"]);
    let args = ["--json", "runs", "integrate", id, "--branch", "verify"];
    for (i, t) in run["tasks"].as_array().unwrap().iter().enumerate() {
        let agent = t["attempts"][0]["agent_id"].as_str().unwrap();
        a.wait_state(agent, "stopped");
        let path = PathBuf::from(
            stdout(&a.run(&["workspace", "path", t["workspace_id"].as_str().unwrap()])).trim(),
        );
        fs::write(path.join(format!("task{i}")), "done").unwrap();
        let preview = json(&a.run(&["--json", "resume", agent, "--dry-run"]));
        assert_eq!(preview["last"]["status"], "succeeded", "{preview}");
        assert_eq!(preview["changed_files"], 1, "{preview}");
        assert!(!a.run(&args).status.success());
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", "task"]);
    }
    let integrated = json(&a.run(&args));
    let path = PathBuf::from(integrated["path"].as_str().unwrap());
    for file in ["task0", "task1"] {
        assert!(path.join(file).is_file());
        assert!(!a.env.dir.path().join("parallel").join(file).exists());
    }
    let dependent = json(&a.run(&[
        "--json",
        "runs",
        "start",
        "--project",
        &project,
        "--base",
        "main",
        "--provider",
        "claude",
        "--depends-on",
        id,
        "--request-id",
        "downstream",
        "--task",
        "next",
    ]));
    let result = parallel_wait(&a, dependent["id"].as_str().unwrap(), &["succeeded"]);
    let path = PathBuf::from(
        stdout(&a.run(&[
            "workspace",
            "path",
            result["tasks"][0]["workspace_id"].as_str().unwrap(),
        ]))
        .trim(),
    );
    assert!(path.join("task0").is_file() && path.join("task1").is_file());
}

#[test]
fn milestone_children_require_disjoint_owned_worktrees_and_obey_limits() {
    let a = AgentEnv::new("claude_turn", None);
    config(
        &a,
        "[limits]\nmax_children_per_agent=1\nmax_running_per_project=2",
    );
    let project = parallel_project(&a);
    let workspace = |branch: &str| {
        json(&a.run(&[
            "--json",
            "workspace",
            "create",
            "--project",
            &project,
            "--worktree",
            "--branch",
            branch,
        ]))["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let first = workspace("first");
    let second = workspace("second");
    let parent = json(&a.run(&[
        "--json",
        "run",
        "--profile",
        "dev",
        "--workspace",
        &first,
        "parent",
    ]));
    let id = parent["id"].as_str().unwrap();
    a.wait_state(id, "idle");
    let child = |ws: &str, profile: &str| {
        a.run(&[
            "--json",
            "child",
            id,
            "--workspace",
            ws,
            "--profile",
            profile,
            "test",
        ])
    };
    assert!(!child(&first, "dev").status.success());
    assert!(!child(&second, "auto").status.success());
    let result = json(&child(&second, "dev"));
    assert_eq!(result["parent_id"], id);
    assert_eq!(result["model"], "haiku");
    a.wait_state(result["id"].as_str().unwrap(), "idle");
    assert!(stderr(&child(&second, "dev")).contains("agent_limit_reached"));
}

#[test]
fn milestone_workflow_validates_graph_and_replays_without_duplicate_launches() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("plan.toml");
    let plan = r#"
[[workflows.demo.steps]]
name="dev"
profile="dev"
prompt="implement"

[[workflows.demo.steps]]
name="review"
profile="dev"
prompt="review"
depends_on=["dev"]

[[workflows.demo.steps]]
name="final"
require_user=true
depends_on=["review"]
"#;
    let invoke = |extra: &[&str]| {
        let mut cmd = vec![
            "--json",
            "workflow",
            "run",
            "demo",
            "--project",
            &project,
            "--base",
            "main",
            "--file",
            file.to_str().unwrap(),
            "--request-id",
            "demo",
        ];
        cmd.extend_from_slice(extra);
        a.run(&cmd)
    };
    fs::write(
        &file,
        plan.replace("depends_on=[\"dev\"]", "depends_on=[\"review\"]"),
    )
    .unwrap();
    assert!(!invoke(&["--dry-run"]).status.success());
    fs::write(&file, plan.replace("profile=\"dev\"", "profile=\"auto\"")).unwrap();
    assert!(!invoke(&[]).status.success());
    fs::write(&file, plan).unwrap();
    let first = json(&invoke(&[]));
    let id = first["steps"][0]["run_id"].as_str().unwrap();
    let implementation = parallel_wait(&a, id, &["succeeded"]);
    a.wait_state(first["steps"][0]["agent_id"].as_str().unwrap(), "stopped");
    assert_success(&a.run(&["daemon", "stop"]));
    let second = json(&invoke(&[]));
    assert_eq!(second["steps"][0]["run_id"], id);
    let review = &second["steps"][1];
    parallel_wait(&a, review["run_id"].as_str().unwrap(), &["succeeded"]);
    a.wait_state(review["agent_id"].as_str().unwrap(), "stopped");
    let third = json(&invoke(&[]));
    assert_eq!(third["steps"][2]["status"], "needs_confirmation", "{third}");
    assert_eq!(json(&invoke(&["--confirm", "final"]))["complete"], true);
    // A successful downstream review covered the original commit only.
    let ws = implementation["tasks"][0]["workspace_id"].as_str().unwrap();
    let dir = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    fs::write(dir.join("changed"), "new implementation").unwrap();
    git(&dir, &["add", "changed"]);
    git(&dir, &["commit", "-qm", "later changes"]);
    assert_success(&a.run(&["daemon", "stop"]));
    let stale = invoke(&["--confirm", "final"]);
    assert!(
        !stale.status.success(),
        "stale review accepted: {}",
        stdout(&stale)
    );
    assert!(
        stderr(&stale).contains("prerequisite changed"),
        "{}",
        stderr(&stale)
    );
    fs::write(&file, plan.replace("implement", "different")).unwrap();
    assert!(!invoke(&[]).status.success());
    assert_eq!(
        json(&a.run(&["--json", "runs", "ls"]))["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn milestone_queue_limit_preserves_pending_message_and_rejects_more() {
    let a = AgentEnv::new("claude_queue", None);
    config(&a, "[limits]\nmax_queued_messages=1\nmax_running_agents=1");
    let a = a.with_workspace(None);
    let id = created_id(&a.run_agent("claude", &["first"]));
    a.wait_permission(&id);
    assert_success(&a.run(&["send", &id, "pending"]));
    assert!(stderr(&a.run(&["send", &id, "overflow"])).contains("queue_limit_reached"));
    assert!(stderr(&a.run_agent("claude", &["extra"])).contains("agent_limit_reached"));
    let pending = json(&a.run(&["--json", "queue", "ls", &id]));
    assert_eq!(pending["count"], 1);
    assert_success(&a.run(&["daemon", "stop"]));
    let preview = json(&a.run(&["--json", "resume", "--all", "--dry-run"]));
    assert_eq!(preview["candidates"][0]["queued"], 1, "{preview}");
}

#[test]
fn milestone_integration_conflict_leaves_source_and_main_untouched() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "conflict");
    let id = receipt["id"].as_str().unwrap();
    let run = parallel_wait(&a, id, &["succeeded", "succeeded"]);
    for (i, t) in run["tasks"].as_array().unwrap().iter().enumerate() {
        a.wait_state(t["attempts"][0]["agent_id"].as_str().unwrap(), "stopped");
        let path = PathBuf::from(
            stdout(&a.run(&["workspace", "path", t["workspace_id"].as_str().unwrap()])).trim(),
        );
        fs::write(path.join("same"), format!("{i}")).unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", "task"]);
    }
    let out = a.run(&["runs", "integrate", id, "--branch", "verify"]);
    assert!(
        !out.status.success() && stderr(&out).contains("conflict"),
        "{}",
        stderr(&out)
    );
    assert!(!a.env.dir.path().join("parallel/same").exists());
    assert!(!stdout(&a.run(&["workspace", "ls"])).contains("verify"));
}

#[test]
fn milestone_workflow_script_needs_trust_and_a_current_pass() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("checks.toml");
    fs::write(
        &file,
        r#"
[[workflows.demo.steps]]
name="dev"
profile="dev"
prompt="test"
[[workflows.demo.steps]]
name="check"
script="ok"
depends_on=["dev"]
"#,
    )
    .unwrap();
    let invoke = |start: bool| {
        let mut cmd = vec![
            "--json",
            "workflow",
            "run",
            "demo",
            "--project",
            &project,
            "--base",
            "main",
            "--file",
            file.to_str().unwrap(),
            "--request-id",
            "checks",
        ];
        if start {
            cmd.push("--start-checks");
        }
        a.run(&cmd)
    };
    let run = json(&invoke(false));
    let initial = &run["steps"][0];
    let result = parallel_wait(&a, initial["run_id"].as_str().unwrap(), &["succeeded"]);
    a.wait_state(initial["agent_id"].as_str().unwrap(), "stopped");
    let ws = result["tasks"][0]["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    fs::write(
        path.join("dgc.json"),
        r#"{"version":1,"scripts":{"ok":{"command":"exit 0"}}}"#,
    )
    .unwrap();
    assert!(!invoke(true).status.success());
    assert_success(&a.run(&["script", "trust", "--workspace", ws, "--yes"]));
    assert_eq!(
        json(&invoke(false))["steps"][1]["status"],
        "needs_verification"
    );
    assert_eq!(
        json(&invoke(true))["steps"][1]["status"],
        "verification_started"
    );
    let start = Instant::now();
    while json(&invoke(false))["complete"] != true {
        assert!(start.elapsed() < WAIT);
        sleep(Duration::from_millis(50));
    }
    fs::write(path.join("later"), "changed").unwrap();
    assert_eq!(json(&invoke(false))["complete"], false);
}
