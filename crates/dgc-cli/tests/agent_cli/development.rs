use super::*;

fn reply(a: &AgentEnv, text: &str) {
    let file = a.env.dir.path().join("reply.jsonl");
    fs::write(
        &file,
        fs::read_to_string(scenario("claude_turn"))
            .unwrap()
            .replace("\"pong\"", &serde_json::to_string(text).unwrap()),
    )
    .unwrap();
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &file,
    );
}

#[test]
fn m19_approved_plan() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    reply(
        &a,
        r#"{"tasks":[{"name":"a","role":"dev","files":["src"],"prompt":"code","depends_on":[]},{"name":"b","role":"dev","files":["tests"],"prompt":"tests","depends_on":[]}]}"#,
    );
    let out = a
        .env
        .command(&["--json", "plan", "propose", "--provider", "claude", "build"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert_success(&out);
    let receipt = json(&out);
    let id = receipt["run_id"].as_str().unwrap();
    parallel_wait(&a, id, &["succeeded"]);
    let out = a.run(&["--json", "plan", "show", id]);
    assert_success(&out);
    let preview = json(&out);
    let hash = preview["digest"].as_str().unwrap();
    let apply = |h: &str| {
        a.run(&[
            "--json",
            "plan",
            "apply",
            id,
            "--approve",
            h,
            "--until-blocked",
            "15s",
        ])
    };
    assert!(!apply("other").status.success());
    assert!(!a.run(&["plan", "status", id]).status.success());
    reply(&a, "done");
    let out = apply(hash);
    assert_success(&out);
    let steps = json(&out);
    for row in steps["steps"].as_array().unwrap() {
        parallel_wait(&a, row["run_id"].as_str().unwrap(), &["succeeded"]);
    }
    assert_eq!(
        json(&apply(hash))["steps"][0]["run_id"],
        steps["steps"][0]["run_id"]
    );
    let status = || json(&a.run(&["--json", "plan", "status", id]));
    let s = status();
    assert_eq!(s["digest"], hash);
    assert_eq!(s["steps"][1]["report"], "done");
    let ws = s["steps"][0]["workspace_id"].as_str().unwrap();
    assert_ne!(s["steps"][1]["workspace_id"], ws);
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    fs::write(path.join("other"), "extra").unwrap();
    assert_eq!(status()["steps"][0]["outside_scope"][0], "other");
    assert_success(&a.run(&["daemon", "stop"]));
    let path = &a.env.paths.config_file;
    fs::write(
        path,
        fs::read_to_string(path).unwrap().replace("haiku", "sonnet"),
    )
    .unwrap();
    let changed = a.run(&["plan", "status", id]);
    assert!(!changed.status.success());
    assert!(String::from_utf8_lossy(&changed.stderr).contains("workflow or roles changed"));
}

fn drive_setup(command: &str) -> (AgentEnv, Value, PathBuf) {
    let a = AgentEnv::new("claude_turn", None);
    parallel_project(&a);
    let repo = a.env.dir.path().join("parallel");
    fs::write(
        repo.join("dgc.json"),
        serde_json::json!({"version":1,"scripts":{"check":{"command":command}}}).to_string(),
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "check"]);
    let out = a
        .env
        .command(&["--json", "dev", "--provider", "claude", "develop"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert_success(&out);
    let receipt = json(&out);
    parallel_wait(&a, receipt["run_id"].as_str().unwrap(), &["succeeded"]);
    let ws = receipt["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    assert_success(&a.run(&["script", "trust", "--workspace", ws, "--yes"]));
    let status = json(&a.run(&[
        "--json",
        "task",
        "status",
        receipt["task_id"].as_str().unwrap(),
    ]));
    (a, status, path)
}
fn drive(a: &AgentEnv, s: &Value, budget: &str) -> Value {
    let out = a.run(&[
        "--json",
        "task",
        "drive",
        s["task_id"].as_str().unwrap(),
        "--provider",
        "claude",
        "--turn",
        s["latest_turn"].as_str().unwrap(),
        "--max-output-tokens",
        budget,
        "--timeout",
        "20s",
    ]);
    assert!(!out.stdout.is_empty(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}
#[test]
fn m20_no_progress_and_stale_resume() {
    let (a, s, _) = drive_setup("exit 1");
    assert_eq!(drive(&a, &s, "1")["reason"], "token_limit");
    let outcome = drive(&a, &s, "100");
    assert_eq!(outcome["reason"], "no_progress", "{outcome}");
    assert_eq!(outcome["fixes"], 1);
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(drive(&a, &s, "100")["reason"], "task_changed");
}
#[test]
fn m20_reverify_and_review() {
    let (a, s, _) = drive_setup(
        "test -f \"$(git rev-parse --git-path check-once)\" || { touch \"$(git rev-parse --git-path check-once)\"; exit 1; }",
    );
    reply(&a, r#"{"verdict":"approved","findings":[]}"#);
    let outcome = drive(&a, &s, "100");
    assert_eq!(outcome["reason"], "complete", "{outcome}");
    assert_eq!(outcome["fixes"], 1);
}

#[test]
fn m20_review_feedback_is_rechecked() {
    let (a, s, _) = drive_setup("exit 0");
    reply(
        &a,
        r#"{"verdict":"changes_requested","findings":[{"severity":"high","file":"lib.rs","line":1,"description":"wrong value","reproduction":"run test"}]}"#,
    );
    let outcome = drive(&a, &s, "100");
    assert_eq!(outcome["reason"], "no_progress", "{outcome}");
    assert_eq!(outcome["fixes"], 1);
    let status = json(&a.run(&["--json", "task", "status", s["task_id"].as_str().unwrap()]));
    assert_ne!(status["latest_turn"], s["latest_turn"]);
    assert_eq!(status["verdict"], "changes_requested");
}

#[test]
fn m20_continuous_restart_does_not_admit_ready_sibling_after_failure() {
    let a = AgentEnv::new("claude_turn", None);
    milestones::config(&a, "");
    parallel_project(&a);
    reply(
        &a,
        r#"{"tasks":[{"name":"a","role":"dev","files":["a"],"prompt":"a","depends_on":[]},{"name":"b","role":"dev","files":["b"],"prompt":"b","depends_on":[]},{"name":"c","role":"dev","files":["c"],"prompt":"c","depends_on":["b"]}]}"#,
    );
    let receipt = json(
        &a.env
            .command(&["--json", "plan", "propose", "--provider", "claude", "build"])
            .current_dir(a.env.dir.path().join("parallel"))
            .output()
            .unwrap(),
    );
    let id = receipt["run_id"].as_str().unwrap();
    parallel_wait(&a, id, &["succeeded"]);
    let plan = json(&a.run(&["--json", "plan", "show", id]));
    let digest = plan["digest"].as_str().unwrap();
    reply(&a, "ok");
    let first = json(&a.run(&["--json", "plan", "apply", id, "--approve", digest]));
    let run = |n: usize| first["steps"][n]["run_id"].as_str().unwrap();
    let task = parallel_wait(&a, run(0), &["succeeded"]);
    parallel_wait(&a, run(1), &["succeeded"]);
    assert!(first["steps"][2]["run_id"].is_null());
    write_wrapper(
        &a.env.dir.path().join("bin"),
        "claude",
        CLAUDE_VERSION,
        &scenario("claude_run_failed"),
    );
    let target = task["tasks"][0]["id"].as_str().unwrap();
    assert_success(&a.run(&["task", "send", target, "follow up"]));
    assert_eq!(
        a.run(&["task", "wait", target, "--timeout", "10s"])
            .status
            .code(),
        Some(3)
    );
    let out = a.run(&[
        "--json",
        "plan",
        "apply",
        id,
        "--approve",
        digest,
        "--until-blocked",
        "10s",
    ]);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let state: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(state["reason"], "failed");
    assert_eq!(state["steps"][2]["status"], "ready");
    assert!(state["steps"][2]["run_id"].is_null());
}
