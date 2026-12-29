use super::*;

fn limited(key: &str) -> AgentEnv {
    let a = AgentEnv::new("claude_turn", None);
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&a.env.paths.config_file)
            .unwrap(),
        "[limits]\n{key}=1"
    )
    .unwrap();
    a
}
#[test]
fn m11_full_agents_do_not_consume_slots() {
    let a = limited("max_running_agents").with_workspace(None);
    let agent = created_id(&a.run(&[
        "run",
        "--workspace",
        &a.workspace,
        "--provider",
        "claude",
        "idle",
    ]));
    a.wait_state(&agent, "idle");
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "full");
    let id = receipt["id"].as_str().unwrap();
    sleep(Duration::from_millis(400));
    let page = json(&a.run(&["--json", "runs", "show", id]));
    assert_eq!(page["slots_used"], 0, "{page}");
    assert_eq!(
        json(&a.run(&["--json", "capacity"]))["blocked"][0]["reason"],
        "agent_limit"
    );
    assert_success(&a.run(&["archive", &agent]));
    parallel_wait(&a, id, &["succeeded", "succeeded"]);
}

#[test]
fn m11_other_project_bypasses_full_project() {
    let a = limited("max_running_per_project");
    let project = parallel_project(&a);
    let ws = json(&a.run(&["--json", "workspace", "create", "--project", &project]));
    let agent = created_id(&a.run(&[
        "run",
        "--workspace",
        ws["id"].as_str().unwrap(),
        "--provider",
        "claude",
        "idle",
    ]));
    a.wait_state(&agent, "idle");
    let first = parallel_start(&a, &project, "first");
    let repo = a.env.dir.path().join("other");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
    let other = json(&a.run(&["--json", "project", "add", repo.to_str().unwrap()]));
    let second = parallel_start(&a, other["id"].as_str().unwrap(), "second");
    parallel_wait(
        &a,
        second["id"].as_str().unwrap(),
        &["succeeded", "succeeded"],
    );
    assert_eq!(
        json(&a.run(&["--json", "runs", "blocked", "--project", &project]))["blocked"][0]["reason"],
        "project_limit"
    );
    assert_success(&a.run(&["archive", &agent]));
    parallel_wait(
        &a,
        first["id"].as_str().unwrap(),
        &["succeeded", "succeeded"],
    );
}

#[test]
fn m11_zero_limit_rejects_retry_without_recording_a_ticket() {
    let a = AgentEnv::new("claude_run_failed", None);
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "retry");
    let id = receipt["id"].as_str().unwrap();
    let failed = parallel_wait(&a, id, &["failed", "failed"]);
    assert_success(&a.run(&["daemon", "stop"]));
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(&a.env.paths.config_file)
            .unwrap(),
        "[limits]\nmax_running_agents=0"
    )
    .unwrap();
    let retry = a.run(&[
        "runs",
        "retry",
        id,
        failed["tasks"][0]["attempts"][0]["id"].as_str().unwrap(),
    ]);
    assert!(
        stderr(&retry).contains("capacity disabled"),
        "{}",
        stderr(&retry)
    );
    assert_eq!(parallel_start(&a, &project, "retry"), receipt);
    assert_eq!(
        json(&a.run(&["--json", "runs", "show", id]))["tasks"][0]["attempts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
