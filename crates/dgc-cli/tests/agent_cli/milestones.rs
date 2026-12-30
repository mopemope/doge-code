use super::*;

pub(super) fn config(a: &AgentEnv, extra: &str) {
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
    let view = json(&a.run(&["workflow", "show", "demo.demo", "--json"]));
    assert_eq!(view["steps"][1]["run_id"], review["run_id"]);
    assert_eq!(view["steps"][1]["stale_dependencies"], true);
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
    let mut paths = Vec::new();
    for (i, t) in run["tasks"].as_array().unwrap().iter().enumerate() {
        a.wait_state(t["attempts"][0]["agent_id"].as_str().unwrap(), "stopped");
        let path = PathBuf::from(
            stdout(&a.run(&["workspace", "path", t["workspace_id"].as_str().unwrap()])).trim(),
        );
        fs::write(path.join("same"), format!("{i}")).unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", "task"]);
        paths.push(path);
    }
    let out = a.run(&["runs", "integrate", id, "--branch", "verify"]);
    assert!(
        !out.status.success() && stderr(&out).contains("conflict"),
        "{}",
        stderr(&out)
    );
    assert!(!a.env.dir.path().join("parallel/same").exists());
    assert!(!stdout(&a.run(&["workspace", "ls"])).contains("verify"));
    let downstream = || {
        a.run(&[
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
            "join",
            "--task",
            "next",
        ])
    };
    let blocked = downstream();
    assert!(!blocked.status.success() && stderr(&blocked).contains("conflict"));
    for (i, path) in paths.iter().enumerate() {
        assert_eq!(
            fs::read_to_string(path.join("same")).unwrap(),
            i.to_string()
        );
        git(path, &["diff", "--exit-code", "HEAD"]);
    }

    // Resolve on one prerequisite branch, keeping both commits as parents.
    git(&paths[0], &["branch", "left"]);
    let right = &paths[1];
    let merge = git_output(right, &["merge", "--no-commit", "left"]);
    assert_eq!(merge.status.code(), Some(1), "{}", stderr(&merge));
    assert!(
        fs::read_to_string(right.join("same"))
            .unwrap()
            .contains("<<<<<<<")
    );
    fs::write(right.join("same"), "both").unwrap();
    git(right, &["add", "same"]);
    git(right, &["commit", "-qm", "resolve"]);
    let joined = json(&downstream());
    let next = parallel_wait(&a, joined["id"].as_str().unwrap(), &["succeeded"]);
    let ws = next["tasks"][0]["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    assert_eq!(fs::read_to_string(path.join("same")).unwrap(), "both");
    assert_eq!(json(&downstream())["id"], joined["id"]);
    assert!(!a.env.dir.path().join("parallel/same").exists());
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

#[test]
fn m14_workflow_pause_resume_review_gates_survive_restart() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("plan.toml");
    fs::write(
        &file,
        r#"
[[workflows.demo.steps]]
name="build"
profile="dev"
prompt="work"
[[workflows.demo.steps]]
name="review"
require_review=true
depends_on=["build"]
[[workflows.demo.steps]]
name="gate"
require_integration=true
depends_on=["build"]
"#,
    )
    .unwrap();
    let advance = || {
        a.run(&[
            "--json",
            "workflow",
            "run",
            "demo",
            "--request-id",
            "one",
            "--file",
            file.to_str().unwrap(),
            "--project",
            &project,
            "--base",
            "main",
        ])
    };
    let result = json(&advance());
    let id = result["id"].as_str().unwrap();
    let run = result["steps"][0]["run_id"].as_str().unwrap();
    parallel_wait(&a, run, &["succeeded"]);
    a.wait_state(result["steps"][0]["agent_id"].as_str().unwrap(), "stopped");
    let change = |action| a.run(&["--json", "workflow", action, id]);
    assert_eq!(json(&change("pause"))["phase"], "paused");
    assert_success(&a.run(&["daemon", "stop"]));
    assert!(!advance().status.success());
    assert_eq!(
        json(&a.run(&["--json", "workflow", "ls"]))["workflows"][0]["id"],
        id
    );
    let resumed = json(&change("resume"));
    assert_eq!(resumed["steps"][0]["run_id"], run);
    assert_eq!(resumed["steps"][1]["status"], "needs_review");
    assert_eq!(resumed["steps"][2]["status"], "needs_integration");
    assert_eq!(change("wait").status.code(), Some(5));
    assert_eq!(json(&change("cancel"))["phase"], "cancelled");
    assert!(!advance().status.success());
    assert!(!change("resume").status.success());
}
#[test]
fn m14_failed_step_retry_is_attempt_scoped() {
    let a = AgentEnv::new("claude_run_failed", None);
    config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("plan.toml");
    fs::write(
        &file,
        "[[workflows.test.steps]]\nname='job'\nprofile='dev'\nprompt='fail'\n",
    )
    .unwrap();
    let result = json(&a.run(&[
        "--json",
        "workflow",
        "run",
        "test",
        "--request-id",
        "one",
        "--file",
        file.to_str().unwrap(),
        "--project",
        &project,
        "--base",
        "main",
    ]));
    let id = result["id"].as_str().unwrap();
    let attempt = result["steps"][0]["attempt_id"].as_str().unwrap();
    assert_eq!(
        a.run(&["workflow", "wait", id, "--timeout", "10s"])
            .status
            .code(),
        Some(3)
    );
    let retry = || a.run(&["workflow", "retry", id, "job", attempt]);
    assert_success(&retry());
    assert!(!retry().status.success());
    let show = json(&a.run(&["workflow", "show", id, "--json"]));
    assert_ne!(show["steps"][0]["attempt_id"], attempt);
}

#[test]
fn m14_manual_gate_does_not_hide_submitted_work_or_adopt_mismatched_plans() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("steps.toml");
    let plan="[[workflows.test.steps]]\nname='first'\nprofile='dev'\nprompt='initial'\n[[workflows.test.steps]]\nname='allow'\nrequire_user=true\ndepends_on=['first']\n[[workflows.test.steps]]\nname='last'\nprofile='dev'\nprompt='finish'\ndepends_on=['allow']\n".to_string();
    fs::write(&file, &plan).unwrap();
    let go = || {
        a.run(&[
            "--json",
            "workflow",
            "run",
            "test",
            "--request-id",
            "one",
            "--file",
            file.to_str().unwrap(),
            "--project",
            &project,
            "--base",
            "main",
            "--confirm",
            "allow",
        ])
    };
    let initial = json(&go());
    parallel_wait(
        &a,
        initial["steps"][0]["run_id"].as_str().unwrap(),
        &["succeeded"],
    );
    a.wait_state(initial["steps"][0]["agent_id"].as_str().unwrap(), "stopped");
    assert_success(&a.run(&["daemon", "stop"]));
    fs::remove_file(a.env.paths.state_dir.join("workflows/test.one.json")).unwrap();
    fs::write(&file, plan.replace("initial", "wrong")).unwrap();
    assert!(!go().status.success());
    assert!(
        !a.env
            .paths
            .state_dir
            .join("workflows/test.one.json")
            .exists()
    );
    fs::write(&file, &plan).unwrap();
    let second = json(&go());
    let show = json(&a.run(&["workflow", "show", "test.one", "--json"]));
    assert!(show["steps"][2]["run_id"].is_string());
    assert_eq!(show["steps"][2]["run_id"], second["steps"][2]["run_id"]);
    assert_eq!(show["steps"][2]["eligible"], false);
}

#[test]
fn m16_review_and_latest_fix_control_completion() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let file = a.env.dir.path().join("feature.toml");
    fs::write(&file,"[[workflows.f.steps]]\nname='build'\nprofile='dev'\nprompt='build'\n[[workflows.f.steps]]\nname='gate'\nrequire_review=true\ndepends_on=['build']").unwrap();
    let result = json(&a.run(&[
        "workflow",
        "run",
        "f",
        "--file",
        file.to_str().unwrap(),
        "--project",
        &project,
        "--base",
        "main",
        "--request-id",
        "case",
        "--json",
    ]));
    let id = result["steps"][0]["agent_id"].as_str().unwrap();
    parallel_wait(
        &a,
        result["steps"][0]["run_id"].as_str().unwrap(),
        &["succeeded"],
    );
    a.wait_state(id, "stopped");
    let ws = PathBuf::from(
        json(&a.run(&["--json", "show", id]))["path"]
            .as_str()
            .unwrap(),
    );
    fs::write(ws.join("file"), "one").unwrap();
    let diff = review_diff(&a, id);
    let snap = diff["diff"]["snapshot"].as_str().unwrap();
    let review = |text: &str| {
        let path = a.env.dir.path().join("review.jsonl");
        fs::write(
            &path,
            fs::read_to_string(scenario("claude_turn"))
                .unwrap()
                .replace("\"pong\"", &serde_json::to_string(text).unwrap()),
        )
        .unwrap();
        write_wrapper(
            &a.env.dir.path().join("bin"),
            "claude",
            CLAUDE_VERSION,
            &path,
        );
        let r = json(&a.run(&[
            "--json",
            "review",
            "request",
            id,
            "--snapshot",
            snap,
            "--provider",
            "claude",
        ]));
        let reviewer = r["agent_id"].as_str().unwrap();
        a.wait_state(reviewer, "stopped");
        json(&a.run(&["--json", "review", "show", reviewer]))
    };
    let status = || json(&a.run(&["--json", "workflow", "show", "f.case"]));
    review("P1: changes required");
    assert_eq!(status()["complete"], false);
    let r = review(
        r#"{"verdict":"changes_requested","findings":[{"severity":"high","file":"file","line":1,"description":"bad","reproduction":"read it"}]}"#,
    );
    assert_eq!(r["verdict"], "changes_requested");
    assert_eq!(status()["complete"], false);
    let import = || {
        a.run(&[
            "review",
            "import",
            r["agent_id"].as_str().unwrap(),
            "--snapshot",
            snap,
        ])
    };
    assert_success(&import());
    assert_success(&import());
    assert_eq!(status()["steps"][1]["open_findings"], 1);
    assert_success(&a.run(&["review", "resolve", id, "1"]));
    assert_eq!(status()["complete"], false);
    review(r#"{"verdict":"approved","findings":[]}"#);
    assert_eq!(status()["complete"], true);
    let latest = review("recheck this change");
    let reviewer = latest["agent_id"].as_str().unwrap();
    assert_success(&a.run(&["archive", reviewer]));
    assert_success(&a.run(&["purge", reviewer]));
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(
        status()["complete"],
        false,
        "purge cannot restore a previous approval"
    );
    review(r#"{"verdict":"approved","findings":[]}"#);
    assert_eq!(status()["complete"], true);
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_run_failed"),
    );
    let notes = a.env.dir.path().join("notes");
    fs::write(&notes, r#"[{"section":"untracked","row":1,"text":"fix"}]"#).unwrap();
    assert_success(&a.run(&[
        "review",
        "send",
        id,
        "--snapshot",
        snap,
        "--notes",
        notes.to_str().unwrap(),
    ]));
    a.wait_state(id, "stopped");
    assert_eq!(status()["complete"], false);
    assert_eq!(status()["reason"], "failed");
}

#[test]
fn m16_integration_needs_current_required_checks() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(repo.join("dgc.json"),r#"{"version":1,"scripts":{"lint":{"command":"exit 0"},"test":{"command":"exit 0"},"bad":{"command":"exit 7"}}}"#).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "scripts"]);
    let file = a.env.dir.path().join("feature.toml");
    fs::write(&file,"[[workflows.f.steps]]\nname='build'\nprofile='dev'\nprompt='build'\n[[workflows.f.steps]]\nname='gate'\nrequire_integration=true\nrequired_checks=['lint','test']\ndepends_on=['build']").unwrap();
    let result = json(&a.run(&[
        "workflow",
        "run",
        "f",
        "--file",
        file.to_str().unwrap(),
        "--project",
        &project,
        "--base",
        "main",
        "--request-id",
        "case",
        "--json",
    ]));
    let run = result["steps"][0]["run_id"].as_str().unwrap();
    let page = parallel_wait(&a, run, &["succeeded"]);
    a.wait_state(result["steps"][0]["agent_id"].as_str().unwrap(), "stopped");
    assert_success(&a.run(&[
        "script",
        "trust",
        "--workspace",
        page["tasks"][0]["workspace_id"].as_str().unwrap(),
        "--yes",
    ]));
    let status = || json(&a.run(&["--json", "workflow", "show", "f.case"]))["complete"].clone();
    let r = json(&a.run(&[
        "--json",
        "runs",
        "integrate",
        run,
        "--branch",
        "lint",
        "--script",
        "lint",
        "--wait",
    ]));
    assert_eq!(status(), false);
    assert_success(&a.run(&[
        "runs",
        "verify",
        r["integrations"][0]["workspace_id"].as_str().unwrap(),
        "--script",
        "test",
        "--wait",
    ]));
    assert_eq!(status(), true);
    assert!(
        !a.run(&[
            "runs",
            "integrate",
            run,
            "--branch",
            "again",
            "--script",
            "bad",
            "--wait"
        ])
        .status
        .success()
    );
    assert_eq!(status(), false);
}

#[test]
fn workflow_resolution_rechecks_before_advancing() {
    let a = AgentEnv::new("claude_turn", None);
    config(&a, "");
    let project = parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(repo.join("same"), "base\n").unwrap();
    fs::write(
        repo.join("dgc.json"),
        r#"{"version":1,"scripts":{"check":{"command":"if grep -qx mutate same; then echo combined > same; fi; grep -qx combined same"}}}"#,
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base files"]);
    let file = a.env.dir.path().join("steps.toml");
    fs::write(
        &file,
        r#"
[[workflows.test.steps]]
name="left"
profile="dev"
prompt="one"
[[workflows.test.steps]]
name="right"
profile="dev"
prompt="two"
[[workflows.test.steps]]
name="join"
profile="dev"
prompt="both"
depends_on=["left","right"]
"#,
    )
    .unwrap();
    let run = |resolve: bool, check: &str| {
        let mut args = vec![
            "workflow",
            "run",
            "test",
            "--json",
            "--file",
            file.to_str().unwrap(),
            "--project",
            &project,
            "--base",
            "main",
            "--request-id",
            "resolve",
        ];
        if resolve {
            args.extend([
                "--resolve",
                "join",
                "--provider",
                "claude",
                "--check",
                check,
                "--timeout",
                "15s",
            ]);
        }
        a.run(&args)
    };
    let invoke = |resolve| run(resolve, "check");
    let first = json(&invoke(false));
    let checkout = |id: &str| {
        let r = parallel_wait(&a, id, &["succeeded"]);
        let t = &r["tasks"][0];
        a.wait_state(
            t["attempts"].as_array().unwrap().last().unwrap()["agent_id"]
                .as_str()
                .unwrap(),
            "stopped",
        );
        PathBuf::from(
            stdout(&a.run(&["workspace", "path", t["workspace_id"].as_str().unwrap()])).trim(),
        )
    };
    let mut sources = Vec::new();
    for i in 0..2 {
        let path = checkout(first["steps"][i]["run_id"].as_str().unwrap());
        fs::write(path.join("same"), format!("side{i}\n")).unwrap();
        git(&path, &["commit", "-qam", "side"]);
        sources.push(path);
    }
    let show = || json(&a.run(&["--json", "workflow", "show", "test.resolve"]));
    let row = &show()["steps"][2];
    assert_eq!(row["status"], "conflict");
    assert_eq!(row["conflicts"], serde_json::json!(["same"]));
    assert!(!invoke(false).status.success());
    // Exercise the same staged RPCs the TUI uses against real Git objects.
    let rpc = |params: Value| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut client = dgc_client::Client::connect(&a.env.paths).await.unwrap();
                client
                    .call::<_, Value>(dgc_protocol::methods::WORKFLOW, &params)
                    .await
            })
    };
    let inspect = || {
        rpc(serde_json::json!({"action":"inspect","id":"test.resolve",
        "preview":{"step":"join","file":0,"hunk":0}}))
        .unwrap()
    };
    let conflict = &inspect()["steps"][2];
    assert_eq!(conflict["preview"]["first"], 1);
    assert_eq!(conflict["preview"]["count"], 1);
    assert!(
        conflict["preview"]["lines"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("side1"))
    );
    let plan: workflow_input::File = toml::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let profiles=serde_json::from_value(serde_json::json!({"profiles":[{"name":"dev","provider":"claude","model":"haiku","auto_approve":false}]})).unwrap();
    let request = workflow_input::request(
        "test.resolve",
        &plan.workflows["test"],
        &None,
        "main",
        &serde_json::from_value(serde_json::json!(project)).unwrap(),
        &profiles,
    )
    .unwrap();
    assert_eq!(request["digest"], first["digest"]);
    let staged = |mode: &str, row: &Value| {
        let mut req = request.clone();
        req["resolve"] = serde_json::json!({"mode":mode,"step":"join","provider":"claude","check":"check","binding":row["binding"],
            "attempt":row["resolver"]["attempt_id"],"expected_snapshot":row["resolver"]["snapshot"]});
        rpc(req)
    };
    assert!(staged("launch", &serde_json::json!({"binding":"obsolete"})).is_err());
    assert!(staged("resume", conflict).is_err());
    let switch = |fixture| {
        write_wrapper(
            &a.env.dir.path().join("bin"),
            "claude",
            CLAUDE_VERSION,
            &scenario(fixture),
        );
    };
    switch("claude_run_failed");
    let failed = invoke(true);
    assert_eq!(failed.status.code(), Some(5), "{failed:?}");
    let failed_row = &show()["steps"][2];
    assert_eq!(failed_row["status"], "resolution_failed");
    let attempt = failed_row["resolver"]["attempt_id"].as_str().unwrap();
    a.wait_state(
        failed_row["resolver"]["agent_id"].as_str().unwrap(),
        "stopped",
    );
    switch("claude_turn");
    let retry = || a.run(&["workflow", "retry", "test.resolve", "join", attempt]);
    assert_success(&retry());
    assert!(!retry().status.success());
    let blocked = invoke(true);
    assert_eq!(blocked.status.code(), Some(5), "{blocked:?}");
    let report: Value = serde_json::from_str(&stdout(&blocked)).unwrap();
    let step = &report["steps"][2];
    assert_eq!(step["status"], "unresolved", "{step}");
    let resolver = &step["resolver"];
    let path = checkout(resolver["run_id"].as_str().unwrap());
    assert!(!run(true, "other").status.success());
    let ws = resolver["workspace_id"].as_str().unwrap();
    assert!(
        fs::read_to_string(path.join("same"))
            .unwrap()
            .contains("<<<<<<<")
    );
    fs::write(path.join("same"), "combined\n").unwrap();
    fs::write(path.join("extra"), "outside scope").unwrap();
    assert_eq!(invoke(true).status.code(), Some(5));
    fs::remove_file(path.join("extra")).unwrap();
    assert_eq!(invoke(true).status.code(), Some(5));
    assert_success(&a.run(&["script", "trust", "--workspace", ws, "--yes"]));
    let ready = &inspect()["steps"][2];
    assert_eq!(ready["status"], "needs_verification");
    let blocked = staged("resume", ready).unwrap();
    assert_eq!(blocked["steps"][2]["status"], "verification_unavailable");
    assert!(blocked["steps"][2]["run_id"].is_null());
    fs::write(path.join("same"), "mutate\n").unwrap();
    assert_eq!(
        staged("verify", ready).unwrap()["steps"][2]["status"],
        "resolution_changed"
    );
    let changed = invoke(true);
    assert_eq!(changed.status.code(), Some(5), "{changed:?}");
    assert!(
        stdout(&changed).contains("resolution_changed"),
        "{changed:?}"
    );
    fs::write(path.join("same"), "<<<<<<< partial\n").unwrap();
    let partial = invoke(true);
    assert_eq!(partial.status.code(), Some(5));
    assert!(stdout(&partial).contains("unresolved"));
    fs::write(path.join("same"), "wrong\n").unwrap();
    let failed = invoke(true);
    assert_eq!(failed.status.code(), Some(5), "{failed:?}");
    assert!(stdout(&failed).contains("check_failed"));
    assert_eq!(
        json(&a.run(&["--json", "runs", "ls"]))["runs"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    fs::write(path.join("same"), "combined\n").unwrap();
    let verification = staged("verify", &inspect()["steps"][2]).unwrap();
    assert_eq!(verification["steps"][2]["status"], "verifying");
    let started = Instant::now();
    loop {
        let row = &inspect()["steps"][2];
        assert!(row["run_id"].is_null());
        if row["status"] == "check_passed" {
            break;
        }
        assert!(started.elapsed() < WAIT, "{row}");
        sleep(Duration::from_millis(50));
    }
    assert_success(&a.run(&["daemon", "stop"]));
    let joined = json(&invoke(true));
    let id = joined["steps"][2]["run_id"].as_str().unwrap();
    let out = checkout(id);
    assert_eq!(fs::read_to_string(out.join("same")).unwrap(), "combined\n");
    assert_eq!(json(&invoke(true))["steps"][2]["run_id"], id);
    assert_eq!(show()["complete"], true);
    assert_eq!(show()["steps"][2]["resolved_by"], resolver["run_id"]);
    assert_eq!(joined["steps"][2]["resolved_by"], resolver["run_id"]);
    assert_eq!(json(&invoke(false))["steps"][2]["run_id"], id);
    assert!(!run(true, "other").status.success());
    let scratch = stdout(&git_output(&path, &["rev-parse", "HEAD"]));
    assert_eq!(
        git_output(
            &out,
            &["merge-base", "--is-ancestor", scratch.trim(), "HEAD"]
        )
        .status
        .code(),
        Some(1)
    );
    for (i, src) in sources.iter().enumerate() {
        assert_eq!(
            fs::read_to_string(src.join("same")).unwrap(),
            format!("side{i}\n")
        );
        let parent = stdout(&git_output(src, &["rev-parse", "HEAD"]));
        git(
            &out,
            &["merge-base", "--is-ancestor", parent.trim(), "HEAD"],
        );
        git(src, &["diff", "--exit-code", "HEAD"]);
    }
    git(
        &sources[0],
        &["commit", "--allow-empty", "-qm", "changed head"],
    );
    assert_eq!(show()["steps"][2]["stale_dependencies"], true);
    assert!(!invoke(true).status.success());
    assert_eq!(fs::read_to_string(repo.join("same")).unwrap(), "base\n");
}
