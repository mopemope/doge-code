use super::*;

#[test]
fn m13_history_tracks_exact_checks_and_invalidates_edits() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(repo.join("dgc.json"),r#"{"version":1,"scripts":{"ok":{"command":"exit 0"},"bad":{"command":"exit 7"},"slow":{"command":"sleep 2"}}}"#).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "scripts"]);
    let ws = json(&a.run(&["--json", "workspace", "create", "--project", &project]));
    let receipt = parallel_start(&a, &project, "checks");
    let id = receipt["id"].as_str().unwrap();
    let r = parallel_wait(&a, id, &["succeeded", "succeeded"]);
    for t in r["tasks"].as_array().unwrap() {
        a.wait_state(t["attempts"][0]["agent_id"].as_str().unwrap(), "stopped");
    }
    let list = || json(&a.run(&["--json", "runs", "integrations", id]))["integrations"].clone();
    assert!(
        !a.run(&[
            "runs",
            "integrate",
            id,
            "--branch",
            "untrusted",
            "--script",
            "ok",
            "--wait"
        ])
        .status
        .success()
    );
    assert_eq!(list()[0]["passed"], false);
    assert_success(&a.run(&[
        "script",
        "trust",
        "--workspace",
        ws["id"].as_str().unwrap(),
        "--yes",
    ]));
    let failed = a.run(&[
        "--json",
        "runs",
        "integrate",
        id,
        "--branch",
        "combined",
        "--script",
        "ok",
        "--script",
        "bad",
        "--wait",
    ]);
    assert!(!failed.status.success());
    let output: Value =
        serde_json::from_slice(&failed.stdout).unwrap_or_else(|_| panic!("{}", stderr(&failed)));
    let item = &output["integrations"][0];
    assert_eq!(item["checks"][0]["verdict"], "passed", "{item}");
    assert_eq!(item["checks"][1]["exit_code"], 7);
    assert_eq!(item["heads"].as_array().unwrap().len(), 2);
    let checked = json(&a.run(&[
        "--json",
        "runs",
        "integrate",
        id,
        "--branch",
        "green",
        "--script",
        "ok",
        "--wait",
    ]));
    let green = &checked["integrations"][0];
    assert_eq!(green["passed"], true);
    let workspace = green["workspace_id"].as_str().unwrap();
    let inspect = || {
        list()
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["workspace_id"] == workspace)
            .unwrap()
            .clone()
    };
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(inspect()["passed"], true);
    let source = r["tasks"][0]["attempts"][0]["agent_id"].as_str().unwrap();
    assert_success(&a.run(&["archive", source]));
    assert_success(&a.run(&["purge", source]));
    assert_eq!(inspect()["unavailable_sources"][0], source);
    assert_eq!(
        a.run(&[
            "runs",
            "verify",
            workspace,
            "--script",
            "slow",
            "--wait",
            "--timeout",
            "1s"
        ])
        .status
        .code(),
        Some(124)
    );
    let start = Instant::now();
    while inspect()["running"] == true {
        assert!(start.elapsed() < WAIT);
        sleep(Duration::from_millis(100));
    }
    assert_eq!(inspect()["passed"], true);
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", workspace])).trim());
    fs::write(path.join("new"), "change").unwrap();
    assert_eq!(inspect()["checks"][0]["verdict"], "stale");
    assert!(
        !a.run(&["runs", "verify", workspace, "--script", "ok", "--wait"])
            .status
            .success()
    );
}
