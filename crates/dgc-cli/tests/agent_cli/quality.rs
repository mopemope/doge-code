//! The fake provider runs in real isolated worktrees.
use super::*;

#[test]
fn run_review_turns_and_findings_survive_restart_without_sending() {
    let (a, agent, _, dir) = review_checkout();
    let turns = || json(&a.run(&["--json", "turns", &agent]));
    let report = review_diff(&a, &agent);
    let history = turns();
    assert_eq!(history[0]["turn_id"], report["turn_id"]);
    assert_eq!(history[0]["outcome"], "succeeded");
    assert!(report["diff"]["snapshot"].is_string());
    for boundary in ["before", "after"] {
        assert_eq!(history[0][boundary]["snapshot"], report["diff"]["snapshot"]);
        assert_eq!(history[0][boundary]["incomplete"], false);
    }
    let snapshot = report["diff"]["snapshot"].as_str().unwrap();
    let add = || {
        a.run(&[
            "--json",
            "review",
            "note",
            &agent,
            "--snapshot",
            snapshot,
            "--text",
            "finding\u{202e}one",
        ])
    };
    let finding = json(&add());
    assert_eq!(finding["number"], 1);
    assert_eq!(finding["turn_id"], report["turn_id"]);
    assert_eq!(finding["resolved"], false);
    fs::write(dir.join("new"), "new").unwrap();
    assert!(!add().status.success());
    assert!(!a.run(&["review", "resolve", &agent, "2"]).status.success());
    assert_success(&a.run(&["review", "resolve", &agent, "1"]));
    assert_success(&a.run(&["daemon", "stop"]));
    let status = || json(&a.run(&["--json", "review", "status", &agent]));
    assert_eq!(status()["open_findings"], 0);
    let text = stdout(&a.run(&["review", "ls", &agent]));
    assert!(
        text.contains("resolved") && text.contains("outdated") && !text.contains('\u{202e}'),
        "{text}"
    );
    assert_success(&a.run(&["review", "resolve", &agent, "1", "--reopen"]));
    assert_eq!(status()["open_findings"], 1);
    assert_eq!(turns(), history);
    assert_eq!(
        stdout(&a.run(&["logs", &agent]))
            .matches("turn started")
            .count(),
        1
    );
}

#[test]
fn run_review_compare_finds_exact_paths_and_independent_reviewer() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let receipt = parallel_start(&a, &project, "compare");
    let id = receipt["id"].as_str().unwrap();
    let run = parallel_wait(&a, id, &["succeeded", "succeeded"]);
    for (i, task) in run["tasks"].as_array().unwrap().iter().enumerate() {
        let ws = task["workspace_id"].as_str().unwrap();
        let path: PathBuf = stdout(&a.run(&["workspace", "path", ws])).trim().into();
        fs::write(path.join("common file"), "data").unwrap();
        fs::write(path.join(format!("unique{i}")), "data").unwrap();
        if i == 0 {
            git(&path, &["add", "common file"]);
        }
    }
    let agent = run["tasks"][0]["attempts"][0]["agent_id"].as_str().unwrap();
    let report = review_diff(&a, agent);
    let review = json(&a.run(&[
        "--json",
        "review",
        "request",
        agent,
        "--provider",
        "claude",
        "--snapshot",
        report["diff"]["snapshot"].as_str().unwrap(),
    ]));
    a.wait_state(review["agent_id"].as_str().unwrap(), "stopped");
    let result = json(&a.run(&["--json", "runs", "compare", id]));
    assert_eq!(result["incomplete"], false, "{result}");
    assert_eq!(result["overlaps"].as_object().unwrap().len(), 1);
    assert_eq!(
        result["overlaps"]["common file"].as_array().unwrap().len(),
        2
    );
    let evidence = &result["tasks"][0]["report"];
    assert_eq!(evidence["reviews"][0]["agent_id"], review["agent_id"]);
    assert_eq!(evidence["reviews"][0]["matches_snapshot"], true);
    assert!(evidence["model_report"].as_str().unwrap().contains("pong"));
    assert!(
        evidence["reviews"][0]["answer"]
            .as_str()
            .unwrap()
            .contains("pong")
    );
    assert!(evidence["checks"].as_array().unwrap().is_empty());
    assert!(stdout(&a.run(&["runs", "compare", id])).contains("common file"));
}
