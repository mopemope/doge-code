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
    let apply = |h: &str| a.run(&["--json", "plan", "apply", id, "--approve", h]);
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
