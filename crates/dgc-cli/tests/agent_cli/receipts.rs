use super::*;
#[test]
fn m12_receipt_replay_after_cancel_and_restart() {
    let a = AgentEnv::new("claude_queue", None).with_workspace(None);
    let start = || created_id(&a.run_agent("claude", &["--request-id", "launch", "first"]));
    let id = start();
    a.wait_permission(&id);
    assert_eq!(start(), id);
    let lookup = |key| json(&a.run(&["--json", "receipt", "show", key]));
    assert!(lookup("launch")["turn_id"].is_string());
    let send = || {
        json(&a.run(&[
            "--json",
            "send",
            &id,
            "--request-id",
            "second",
            "private text",
        ]))
    };
    let (one, two) = std::thread::scope(|scope| {
        let left = scope.spawn(send);
        let right = scope.spawn(send);
        (left.join().unwrap(), right.join().unwrap())
    });
    assert_eq!(one, two);
    let r = lookup("second");
    assert_eq!(r["message_id"], one["message_id"]);
    assert_eq!(r["outcome"], "queued");
    assert_eq!(json(&a.run(&["--json", "queue", "ls", &id]))["count"], 1);
    assert!(
        !a.run(&["send", &id, "--request-id", "second", "other"])
            .status
            .success()
    );
    assert!(
        !a.run(&["send", &id, "--request-id", "launch", "first"])
            .status
            .success()
    );
    assert_success(&a.run(&["queue", "cancel", &id, r["message_id"].as_str().unwrap()]));
    assert_success(&a.run(&["daemon", "stop"]));
    assert_eq!(lookup("second"), r);
    assert_eq!(send(), one);
    assert_eq!(start(), id);
    assert_eq!(json(&a.run(&["--json", "queue", "ls", &id]))["count"], 0);
    for f in fs::read_dir(a.env.paths.state_dir.join("receipts")).unwrap() {
        let s = fs::read_to_string(f.unwrap().path()).unwrap();
        assert!(!s.contains("private text"));
    }
}
#[test]
fn m12_unknown_receipt_is_never_replayed() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let args = ["--request-id", "lost", "hello"];
    let id = created_id(&a.run_agent("claude", &args));
    a.wait_state(&id, "idle");
    let sent = json(&a.run(&["--json", "send", &id, "--request-id", "new", "next"]));
    assert!(sent["turn_id"].is_string());
    assert_success(&a.run(&["daemon", "stop"]));
    for f in fs::read_dir(a.env.paths.state_dir.join("receipts")).unwrap() {
        let path = f.unwrap().path();
        let mut r: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        r["data"]["status"] = "unknown".into();
        fs::write(path, serde_json::to_vec(&r).unwrap()).unwrap();
    }
    assert!(!a.run_agent("claude", &args).status.success());
    assert_eq!(
        json(&a.run(&["--json", "receipt", "show", "lost"]))["status"],
        "unknown"
    );
}

#[test]
fn m12_rejected_receipt_is_terminal() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    let args = ["--request-id", "bad", "--mode", "invalid-mode", "test"];
    assert!(!a.run_agent("claude", &args).status.success());
    assert_eq!(
        json(&a.run(&["--json", "receipt", "show", "bad"]))["status"],
        "rejected"
    );
    assert!(stderr(&a.run_agent("claude", &args)).contains("previous request was rejected"));
}
