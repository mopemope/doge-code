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
