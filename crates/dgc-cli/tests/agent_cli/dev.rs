use super::*;

#[test]
fn m17_dev_single_task_round_trip() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(
        repo.join("dgc.json"),
        r#"{"version":1,"scripts":{"check":{"command":"exit 0"}}}"#,
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "config"]);
    fs::write(repo.join("mine"), "private").unwrap();
    let dev = |text: &str| {
        a.env
            .command(&[
                "--json",
                "dev",
                "--provider",
                "claude",
                "--request-id",
                "one",
                text,
            ])
            .current_dir(repo.join("src"))
            .output()
            .unwrap()
    };
    let r = json(&dev("work"));
    assert_eq!(r["project_id"], project);
    assert_eq!(r["task_id"], json(&dev("work"))["task_id"]);
    assert!(!dev("different").status.success());
    let id = r["task_id"].as_str().unwrap();
    let agent = r["agent_id"].as_str().unwrap();
    parallel_wait(&a, r["run_id"].as_str().unwrap(), &["succeeded"]);
    a.wait_state(agent, "stopped");
    let status = || json(&a.run(&["--json", "task", "status", id]));
    let s = status();
    assert_eq!(s["complete"], false);
    let ws = s["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    assert!(!path.join("mine").exists());
    assert_success(&a.run(&["task", "send", id, "continue"]));
    a.wait_state(agent, "stopped");
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(
        json(&a.run(&["--json", "task", "history", id]))["turns"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(status()["latest_outcome"], "succeeded");
    assert_success(&a.run(&["script", "trust", "--workspace", ws, "--yes"]));
    assert_success(&a.run(&["task", "verify", id, "check"]));
    let start = Instant::now();
    while status()["state"] != "needs_review" {
        assert!(start.elapsed() < WAIT);
        sleep(Duration::from_millis(100));
    }
    let file = a.env.dir.path().join("ok.jsonl");
    fs::write(
        &file,
        fs::read_to_string(scenario("claude_turn"))
            .unwrap()
            .replace(
                "\"pong\"",
                &serde_json::to_string(r#"{"verdict":"approved","findings":[]}"#).unwrap(),
            ),
    )
    .unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &file,
    );
    let r = json(&a.run(&["--json", "task", "review", id, "--provider", "claude"]));
    a.wait_state(r["agent_id"].as_str().unwrap(), "stopped");
    assert_success(&a.run(&["task", "wait", id, "--timeout", "3s"]));
    fs::write(path.join("other"), "diff").unwrap();
    assert_eq!(status()["complete"], false);
    assert_eq!(fs::read_to_string(repo.join("mine")).unwrap(), "private");
}

#[test]
fn m18_untracked_preview_bound_to_snapshot() {
    let (a, agent, _, dir) = review_checkout();
    let path = dir.join("new.txt");
    fs::write(&path, "hello\n").unwrap();
    let show = || json(&a.run(&["--json", "diff", &agent, "--file", "new.txt"]));
    let snap = review_diff(&a, &agent);
    assert!(snap["diff"]["preview"].is_null());
    assert_eq!(show()["diff"]["preview"], "hello\n");
    fs::write(&path, "updated").unwrap();
    assert!(
        !a.run(&[
            "diff",
            &agent,
            "--file",
            "new.txt",
            "--snapshot",
            snap["diff"]["snapshot"].as_str().unwrap()
        ])
        .status
        .success()
    );
    for content in ["x".repeat(32768), "a\0b".into()] {
        fs::write(&path, content).unwrap();
        assert!(show()["diff"]["preview"].is_null());
    }
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("dgc.json", &path).unwrap();
    assert!(show()["diff"]["preview"].is_null());
}

#[test]
fn m18_dev_effort_and_question_round_trip() {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    let scenario = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../dgc-daemon/tests/fixtures/codex/scenarios/interactive.jsonl");
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "codex",
        CODEX_VERSION,
        &scenario,
    );
    parallel_project(&a);
    let launch = json(
        &a.env
            .command(&["--json", "dev", "--effort", "high", "work"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    let agent = launch["agent_id"].as_str().unwrap();
    let request = a.wait_permission(agent);
    let id = request["id"].as_str().unwrap();
    assert_eq!(request["kind"], "question");
    assert!(!a.run(&["permit", "allow", id]).status.success());
    assert!(
        !a.run(&["permit", "answer", id, "--choice", "1=Red"])
            .status
            .success()
    );
    assert_success(&a.run(&["permit", "answer", id, "--choice", "1=Blue"]));
    a.wait_state(agent, "stopped");
    let logs = stdout(&a.run(&["logs", agent]));
    assert!(
        logs.contains("assistant: pong") && logs.contains("progress: Working"),
        "{logs}"
    );
}

#[test]
fn m16_unfinished_review_is_inconclusive() {
    let a = AgentEnv::new("claude_turn", Some("codex_schedule_start"));
    let path = a.env.dir.path().join("partial.jsonl");
    let scenario = fs::read_to_string(scenario("codex_schedule_start")).unwrap()
        + r#"{"send":{"method":"item/agentMessage/delta","params":{"threadId":"thread-1","turnId":"turn-1","itemId":"m","delta":"{\"verdict\":\"approved\",\"findings\":[]}"}}}
{"send":{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"completed"}}}}
{"expect_eof":true}
"#;
    fs::write(&path, scenario).unwrap();
    write_wrapper(&a.env.dir.path().join("bin"), "codex", CODEX_VERSION, &path);
    parallel_project(&a);
    let launch = json(
        &a.env
            .command(&["--json", "dev", "--provider", "claude", "work"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    parallel_wait(&a, launch["run_id"].as_str().unwrap(), &["succeeded"]);
    a.wait_state(launch["agent_id"].as_str().unwrap(), "stopped");
    let review = json(&a.run(&[
        "--json",
        "task",
        "review",
        launch["task_id"].as_str().unwrap(),
        "--provider",
        "codex",
    ]));
    let id = review["agent_id"].as_str().unwrap();
    a.wait_state(id, "stopped");
    assert_eq!(
        json(&a.run(&["--json", "review", "show", id]))["verdict"],
        "inconclusive"
    );
}

#[test]
fn m17_wait_observes_follow_up_failure_after_idle() {
    let a = AgentEnv::new("claude_turn", None);
    parallel_project(&a);
    let launch = json(
        &a.env
            .command(&["--json", "dev", "--provider", "claude", "work"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    parallel_wait(&a, launch["run_id"].as_str().unwrap(), &["succeeded"]);
    a.wait_state(launch["agent_id"].as_str().unwrap(), "stopped");
    let path = a.env.dir.path().join("slow-exit.jsonl");
    let data = fs::read_to_string(scenario("claude_run_failed"))
        .unwrap()
        .replace(
            r#"{"expect_eof":true}"#,
            "{\"sleep_ms\":800}\n{\"expect_eof\":true}",
        );
    fs::write(&path, data).unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &path,
    );
    let id = launch["task_id"].as_str().unwrap();
    assert_success(&a.run(&["task", "send", id, "follow up"]));
    let waited = a.run(&["task", "wait", id, "--timeout", "6s"]);
    assert_eq!(
        waited.status.code(),
        Some(3),
        "{} {}",
        stdout(&waited),
        stderr(&waited)
    );
}

#[test]
fn m17_wait_prioritizes_resumed_permission_over_original_failure() {
    let a = AgentEnv::new("claude_run_failed", None);
    parallel_project(&a);
    let launch = json(
        &a.env
            .command(&["--json", "dev", "--provider", "claude", "work"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    let task = launch["task_id"].as_str().unwrap();
    let agent = launch["agent_id"].as_str().unwrap();
    parallel_wait(&a, launch["run_id"].as_str().unwrap(), &["failed"]);
    a.wait_state(agent, "stopped");
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_permission"),
    );
    assert_success(&a.run(&["task", "send", task, "follow up"]));
    let permission = a.wait_permission(agent);
    let wait = || a.run(&["task", "wait", task, "--timeout", "6s"]);
    let waiting = wait();
    assert_eq!(
        waiting.status.code(),
        Some(4),
        "{} {}",
        stdout(&waiting),
        stderr(&waiting)
    );
    assert_success(&a.run(&["permit", "allow", permission["id"].as_str().unwrap()]));
    a.wait_state(agent, "stopped");
    assert_eq!(wait().status.code(), Some(3));
}

#[test]
fn delivery_review_config_change_invalidates_ignored_verification() {
    let (a, agent, ws, dir) = review_checkout();
    fs::write(dir.join(".gitignore"), "dgc.json\n").unwrap();
    let configure = |code| {
        fs::write(
            dir.join("dgc.json"),
            serde_json::json!({"version":1,"scripts":{"check":{"command":format!("exit {code}")}}})
                .to_string(),
        )
        .unwrap();
        assert_success(&a.run(&["script", "trust", "--workspace", &ws, "--yes"]));
    };
    configure(0);
    let initial = review_diff(&a, &agent);
    let snapshot = initial["diff"]["snapshot"].as_str().unwrap();
    assert_success(&a.run(&["review", "verify", &agent, "check", "--snapshot", snapshot]));
    let deadline = Instant::now() + WAIT;
    while review_diff(&a, &agent)["verification"] != "passed" {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(50));
    }
    configure(1);
    let diff = review_diff(&a, &agent);
    assert_eq!(diff["diff"]["snapshot"], snapshot);
    assert_eq!(diff["verification"], "stale");
    assert_eq!(diff["checks"][0]["verdict"], "stale");
    fs::remove_file(dir.join("dgc.json")).unwrap();
    assert_eq!(review_diff(&a, &agent)["verification"], "stale");
}

#[test]
fn delivery_review_inherit_large_clean_checkout() {
    let (a, agent, _, dir) = review_checkout();
    fs::write(dir.join("large.txt"), "line\n".repeat(8192)).unwrap();
    git(&dir, &["add", "large.txt"]);
    git(&dir, &["commit", "-qm", "large"]);
    let diff = review_diff(&a, &agent);
    assert!(diff["diff"]["pages"].as_u64().unwrap() > 1);
    let create = || {
        a.run(&[
            "--json",
            "task",
            "create",
            "--from-agent",
            &agent,
            "--provider",
            "claude",
            "continue",
        ])
    };
    assert_eq!(json(&create())["base"], diff["diff"]["head"]);
    fs::write(dir.join("large.txt"), "changed").unwrap();
    assert!(!create().status.success());
}

#[test]
fn delivery_review_resolve_explicit_head_in_managed_worktree() {
    let (a, agent, _, dir) = review_checkout();
    git(&dir, &["commit", "--allow-empty", "-qm", "local"]);
    let diff = review_diff(&a, &agent);
    let launch = json(
        &a.env
            .command(&[
                "--json",
                "dev",
                "--base",
                "HEAD",
                "--provider",
                "claude",
                "continue",
            ])
            .current_dir(&dir)
            .output()
            .unwrap(),
    );
    assert_eq!(launch["base"], diff["diff"]["head"]);
}

#[test]
fn delivery_review_long_turn_can_still_be_reviewed() {
    let a = AgentEnv::new("claude_turn", None);
    parallel_project(&a);
    let path = a.env.dir.path().join("long-turn.jsonl");
    let data = fs::read_to_string(scenario("claude_turn")).unwrap();
    let tool=serde_json::json!({"send":{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","id":"read","input":{"file_path":"x".repeat(900)}}]}}}).to_string();
    let marker = r#"{"send":{"type":"assistant""#;
    let repeated = format!("{tool}\n").repeat(1001);
    fs::write(
        &path,
        data.replacen(marker, &format!("{repeated}{marker}"), 1),
    )
    .unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &path,
    );
    let receipt = json(
        &a.env
            .command(&["--json", "dev", "--provider", "claude", "long"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    parallel_wait(&a, receipt["run_id"].as_str().unwrap(), &["succeeded"]);
    let target = receipt["agent_id"].as_str().unwrap();
    a.wait_state(target, "stopped");
    assert_eq!(
        json(&a.run(&["--json", "review", "status", target]))["latest_outcome"],
        "succeeded"
    );
}
