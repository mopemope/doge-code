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
