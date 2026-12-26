//! Synthetic WP3 exchanges run through the socket, agent actor, and fake CLI.

use super::{
    CLAUDE_INIT, Client, Value, WAIT, connect_with_workspace, create_agent, error_code, executable,
    hermetic_config, json, rpc, start_agents, start_with, tempdir,
};

const DEFAULT_DENY: &str = "Denied by dgc user";

fn question(text: &str, multi: bool) -> Value {
    json!({
        "question": text,
        "header": "Colors",
        "multiSelect": multi,
        "options": [
            {"label": "blue", "description": "Cool", "preview": "Blue sample"},
            {"label": "red", "description": "Warm"}
        ]
    })
}

fn request(id: &str, tool: &str, input: Value) -> Value {
    json!({"send": {"type": "control_request", "request_id": id, "request": {
        "subtype": "can_use_tool", "tool_name": tool, "input": input
    }}})
}

fn reply(id: &str, response: Value) -> Value {
    json!({"expect": {"type": "control_response", "response": {
        "subtype": "success", "request_id": id, "response": response
    }}})
}

fn deny(id: &str, message: &str) -> Value {
    reply(id, json!({"behavior": "deny", "message": message}))
}

fn scenario(steps: impl IntoIterator<Item = Value>) -> String {
    [
        vec!["// SYNTHETIC: question and plan wire from Claude Code 2.1.347.".to_owned()],
        CLAUDE_INIT.map(str::to_owned).to_vec(),
        vec![
            json!({"expect": {"type": "user"}}).to_string(),
            json!({"send": {"type":"system","subtype":"init","session_id":"wp3"}}).to_string(),
        ],
        steps.into_iter().map(|step| step.to_string()).collect(),
        vec![
            json!({"send": {"type": "result", "subtype": "success", "is_error": false}})
                .to_string(),
            json!({"expect_eof":true}).to_string(),
        ],
    ]
    .concat()
    .join("\n")
        + "\n"
}

async fn state(client: &mut Client, agent: &str, expected: &str) {
    tokio::time::timeout(WAIT, async {
        loop {
            let current = client.call_ok("agent.get", json!({"id": agent})).await;
            assert_ne!(current["state"], "failed", "{current}");
            if current["state"] == expected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("agent reached expected state");
}

async fn pending(client: &mut Client, agent: &str) -> Value {
    state(client, agent, "waiting_permission").await;
    let list = client
        .call_ok("permission.list", json!({"agent_id": agent}))
        .await;
    client
        .call_ok("permission.get", json!({"id":list["permissions"][0]["id"]}))
        .await
}

async fn invalid(client: &mut Client, id: &Value, fields: Value) -> Value {
    let mut params = fields;
    params["id"] = id.clone();
    let (response, _) = client.call_collect("permission.respond", params).await;
    assert_eq!(
        error_code(&response),
        i64::from(rpc::INVALID_PARAMS),
        "{response}"
    );
    let listed = client.call_ok("permission.list", json!({})).await;
    assert_eq!(&listed["permissions"][0]["id"], id);
    response
}

#[tokio::test]
async fn ask_user_question_is_question_kind() {
    let scenario = scenario([
        request(
            "q",
            "AskUserQuestion",
            json!({"questions": [question("Color?", true)], "metadata": {"retained": true}}),
        ),
        deny("q", DEFAULT_DENY),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    assert_eq!(permission["kind"], "question");
    assert_eq!(
        permission["questions"],
        json!([{
            "question": "Color?", "header": "Colors", "multi_select": true,
            "options": [{"label":"blue","description":"Cool"},{"label":"red","description":"Warm"}]
        }])
    );
    assert!(permission.get("body").is_none());
    assert_eq!(
        permission["raw"]["input"],
        json!({"metadata": {"retained": true}})
    );
    client
        .call_ok(
            "permission.respond",
            json!({"id": permission["id"], "decision":"deny"}),
        )
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn question_answers_reach_updated_input() {
    let questions = [
        question("Single?", false),
        question("Many?", true),
        question("Free?", false),
    ];
    let scenario = scenario([
        request("q", "AskUserQuestion", json!({"questions": questions})),
        reply(
            "q",
            json!({"behavior":"allow", "updatedInput": {
                "questions": questions,
                "answers": {"Single?":"blue", "Many?":["red", "blue", "aqua"], "Free?":"green, but darker"}
            }}),
        ),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    client
        .call_ok(
            "permission.respond",
            json!({"id": permission["id"], "decision":"allow",
                "answers": [{"labels":["blue"]},{"labels":["red", "blue"],"other":"aqua"},
                            {"labels":[],"other":"green, but darker"}]
            }),
        )
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn question_deny_carries_message() {
    let scenario = scenario([
        request(
            "q",
            "AskUserQuestion",
            json!({"questions": [question("Color?", false)]}),
        ),
        deny("q", "Pick a default.\nPlease continue."),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    client
        .call_ok(
            "permission.respond",
            json!({"id": permission["id"], "decision":"deny",
        "message":"Pick a default.\nPlease continue."}),
        )
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn malformed_question_is_deny_only() {
    let q = question("Color?", false);
    let mut one_option = q.clone();
    one_option["options"] = json!([q["options"][0]]);
    let mut too_many_options = q.clone();
    too_many_options["options"] = json!(
        (0..11)
            .map(|i| json!({"label":i.to_string(),"description":"color"}))
            .collect::<Vec<_>>()
    );
    let mut blank_label = q.clone();
    blank_label["options"][0]["label"] = json!("");
    let mut control_header = q.clone();
    control_header["header"] = json!("Color\u{1b}");
    let mut bidi_header = q.clone();
    bidi_header["header"] = json!("Color\u{202e}");
    let cases = [
        json!([]),
        json!([q, q]),
        json!([one_option]),
        json!([too_many_options]),
        json!([blank_label]),
        json!([control_header]),
        json!([bidi_header]),
        json!(
            (0..5)
                .map(|i| question(&i.to_string(), false))
                .collect::<Vec<_>>()
        ),
    ];
    let scenario = scenario(cases.iter().enumerate().flat_map(|(i, questions)| {
        let id = format!("bad-{i}");
        [
            request(&id, "AskUserQuestion", json!({"questions": questions})),
            deny(&id, DEFAULT_DENY),
        ]
    }));
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    for questions in cases {
        let permission = pending(&mut client, &agent).await;
        assert_eq!(permission["kind"], "question");
        assert!(permission.get("questions").is_none());
        assert_eq!(permission["raw"]["input"]["questions"], questions);
        assert!(
            permission["summary"]
                .as_str()
                .expect("summary")
                .contains("deny")
        );
        let id = &permission["id"];
        invalid(
            &mut client,
            id,
            json!({"decision":"allow", "answers":[{"labels":["blue"]}]}),
        )
        .await;
        invalid(&mut client, id, json!({"decision":"allow_for_session"})).await;
        client
            .call_ok("permission.respond", json!({"id": id, "decision":"deny"}))
            .await;
    }
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn exit_plan_mode_is_plan_kind_with_body() {
    // The final code point crosses the byte limit. The path is still available
    // though the provider payload has exceeded its independent size limit.
    let body = format!("{}\u{20ac}", "x".repeat(65_535));
    let path = "/WORKSPACE/plans/hello.md";
    let input = json!({"plan": body, "planFilePath": path});
    let scenario = scenario([
        request("p1", "ExitPlanMode", input.clone()),
        reply("p1", json!({"behavior":"allow","updatedInput": input})),
        request(
            "p2",
            "ExitPlanMode",
            json!({"plan":"Revised plan","planFilePath":path}),
        ),
        deny("p2", DEFAULT_DENY),
        request("p3", "ExitPlanMode", json!({"plan":17,"planFilePath":path})),
        reply(
            "p3",
            json!({"behavior":"allow","updatedInput":{"plan":17,"planFilePath":path}}),
        ),
        request("p4", "ExitPlanMode", json!({})),
        deny("p4", DEFAULT_DENY),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let first = pending(&mut client, &agent).await;
    assert_eq!(first["kind"], "plan");
    assert_eq!(first["body"], "x".repeat(65_535));
    assert_eq!(first["body_truncated"], true);
    assert_eq!(first["plan_file_path"], path);
    assert_eq!(first["raw"]["input"], json!({"planFilePath": path}));
    invalid(
        &mut client,
        &first["id"],
        json!({"decision":"allow_for_session"}),
    )
    .await;
    invalid(
        &mut client,
        &first["id"],
        json!({"decision":"allow", "answers":[]}),
    )
    .await;
    client
        .call_ok(
            "permission.respond",
            json!({"id":first["id"],"decision":"allow"}),
        )
        .await;
    let second = pending(&mut client, &agent).await;
    assert_eq!(second["body"], "Revised plan");
    assert!(second.get("body_truncated").is_none());
    client
        .call_ok(
            "permission.respond",
            json!({"id":second["id"],"decision":"deny"}),
        )
        .await;
    for (decision, expected_input) in [
        ("allow", json!({"plan":17, "planFilePath": path})),
        ("deny", json!({})),
    ] {
        let missing = pending(&mut client, &agent).await;
        assert_eq!(missing["kind"], "plan");
        assert!(missing.get("body").is_none());
        assert_eq!(missing["raw"]["input"], expected_input);
        assert!(
            missing["summary"]
                .as_str()
                .expect("summary")
                .contains("Claude sent no plan text")
        );
        client
            .call_ok(
                "permission.respond",
                json!({"id":missing["id"],"decision":decision}),
            )
            .await;
    }
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn plan_deny_carries_message() {
    let scenario = scenario([
        request("p", "ExitPlanMode", json!({"plan":"Add a test"})),
        deny("p", "Add a step that runs cat hello.txt"),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    client
        .call_ok(
            "permission.respond",
            json!({"id": permission["id"], "decision":"deny",
        "message":"Add a step that runs cat hello.txt"}),
        )
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn permission_list_pages_large_plans_across_deletion() {
    use dgc_protocol::{MAX_MESSAGE_BYTES, MAX_PLAN_BODY_BYTES};

    let body = "p".repeat(65_000);
    let full_body = "p".repeat(MAX_PLAN_BODY_BYTES);
    let path = "/WORKSPACE/plans/large.md";
    let (daemon, mut client, ws) = start_agents(&scenario(
        (0..18)
            .map(|i| {
                let plan = if i == 0 { &full_body } else { &body };
                request(
                    &format!("plan-{i}"),
                    "ExitPlanMode",
                    json!({
                        "plan": plan, "planFilePath": path, "metadata": "keep"
                    }),
                )
            })
            .chain((0..18).map(|_| deny("${ANY}", DEFAULT_DENY))),
    ))
    .await;
    let agent = create_agent(&mut client, &ws).await;
    let permissions = tokio::time::timeout(WAIT, async {
        loop {
            let list = client
                .call_ok("permission.list", json!({"agent_id": agent}))
                .await;
            let entries = list["permissions"].as_array().expect("permission array");
            if entries.len() == 18 {
                break entries.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("eighteen plan requests");
    let first = client.call_ok("permission.list", json!({"limit":1})).await;
    assert_eq!(first["permissions"], json!([permissions[0]]));
    let cursor = &first["next"];
    assert_eq!(cursor, &permissions[0]["id"]);
    let mut found_full_plan = false;
    let mut total = 0;
    for (index, summary) in permissions.iter().enumerate() {
        assert!(summary.get("body").is_none() && summary.get("raw").is_none());
        let permission = &client
            .call_ok("permission.get", json!({"id":summary["id"]}))
            .await;
        total += serde_json::to_vec(permission).unwrap().len();
        let plan = permission["body"].as_str().expect("plan body");
        assert!(plan == body || plan == full_body);
        if plan.len() == MAX_PLAN_BODY_BYTES {
            found_full_plan = true;
            let bytes = serde_json::to_vec(permission)
                .expect("permission size")
                .len();
            assert!(
                bytes <= MAX_PLAN_BODY_BYTES + 1024,
                "one plan uses {bytes} bytes"
            );
        }
        assert_eq!(
            permission["raw"]["input"],
            json!({"planFilePath":path, "metadata":"keep"})
        );

        client
            .call_ok(
                "permission.respond",
                json!({"id":permission["id"], "decision":"deny"}),
            )
            .await;
        if index == 0 {
            let rest = client
                .call_ok("permission.list", json!({"after":cursor}))
                .await;
            assert_eq!(rest["permissions"], json!(&permissions[1..]));
            for method in ["permission.get", "permission.respond"] {
                let (reply, _) = client
                    .call_collect(method, json!({"id":cursor,"decision":"allow"}))
                    .await;
                assert_eq!(error_code(&reply), i64::from(rpc::NOT_FOUND));
            }
        }
    }
    assert!(found_full_plan && total > MAX_MESSAGE_BYTES);
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn blank_claude_denial_uses_fixed_message() {
    for message in ["", " \t\n\u{2003}"] {
        let (daemon, mut client, ws) = start_agents(&scenario([
            request("blank", "Bash", json!({"command":"echo sample"})),
            deny("blank", DEFAULT_DENY),
        ]))
        .await;
        let agent = create_agent(&mut client, &ws).await;
        let request = pending(&mut client, &agent).await;
        client
            .call_ok(
                "permission.respond",
                json!({"id":request["id"],"decision":"deny","message":message}),
            )
            .await;
        state(&mut client, &agent, "idle").await;
        daemon.stop().await.expect("clean stop");
    }
}

#[tokio::test]
async fn respond_validates_question_answers() {
    let scenario = scenario([
        request(
            "q",
            "AskUserQuestion",
            json!({"questions":[question("Single?",false),question("Many?",true)]}),
        ),
        deny("q", DEFAULT_DENY),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    let id = &permission["id"];
    let no_answer = invalid(&mut client, id, json!({"decision":"allow"})).await;
    assert_eq!(
        no_answer["error"]["message"],
        "this request is a question; answer it with dgc permit answer"
    );
    let good = json!({"labels":["blue"]});
    let bad_singles = [
        json!({"labels":["untrusted-answer"]}),
        json!({"labels":["red","blue"]}),
        json!({"labels":["blue"],"other":"both"}),
        json!({"labels":[],"other":" "}),
        json!({"labels":[],"other":"x".repeat(4_097)}),
    ];
    for bad in bad_singles {
        let response = invalid(
            &mut client,
            id,
            json!({"decision":"allow", "answers":[bad,good]}),
        )
        .await;
        assert!(!response.to_string().contains("untrusted-answer"));
    }
    for bad in [json!({"labels":[]}), json!({"labels":["red","red"]})] {
        invalid(
            &mut client,
            id,
            json!({"decision":"allow", "answers":[good,bad]}),
        )
        .await;
    }
    for request in [
        json!({"decision":"allow", "answers":[good]}),
        json!({"decision":"allow", "answers":[good,good,good]}),
        json!({"decision":"allow", "answers":[good,good], "message":"for deny only"}),
        json!({"decision":"allow_for_session", "answers":[good,good]}),
        json!({"decision":"deny", "answers":[good,good]}),
        json!({"decision":"deny", "message":"x".repeat(16_385)}),
    ] {
        invalid(&mut client, id, request).await;
    }
    let bad = invalid(
        &mut client,
        id,
        json!({"decision":"malformed-sensitive-value"}),
    )
    .await;
    assert!(
        !bad.to_string().contains("malformed-sensitive-value"),
        "{bad}"
    );
    client
        .call_ok("permission.respond", json!({"id":id,"decision":"deny"}))
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn respond_rejects_answers_for_non_question() {
    let scenario = scenario([
        request("bash", "Bash", json!({"command":"echo example"})),
        deny("bash", "A reason for an ordinary Claude request"),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    let id = &permission["id"];
    invalid(&mut client, id, json!({"decision":"allow","answers":[]})).await;
    invalid(
        &mut client,
        id,
        json!({"decision":"allow","message":"deny only"}),
    )
    .await;
    client
        .call_ok(
            "permission.respond",
            json!({"id":id,"decision":"deny",
        "message":"A reason for an ordinary Claude request"}),
        )
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn question_answer_queued_behind_interrupt_is_not_found() {
    let scenario = scenario([
        request(
            "q",
            "AskUserQuestion",
            json!({"questions":[question("Color?", false)]}),
        ),
        deny("q", DEFAULT_DENY),
        json!({"expect":{"type":"control_request","request_id":"${ANY}","request":{"subtype":"interrupt"}}}),
        json!({"capture":"interrupt","path":"/request_id"}),
        json!({"sleep_ms":100}),
        json!({"send":{"type":"control_response","response":{"request_id":"${interrupt}",
            "subtype":"success","response":{"still_queued":[]}}}}),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let permission = pending(&mut client, &agent).await;
    // Both requests are in flight before the CLI acknowledges the interrupt.
    // The same socket gives the daemon an unambiguous ordering.
    client
        .send_raw(&format!(
            "{}\n{}\n",
            json!({"jsonrpc":"2.0","id":201,"method":"agent.interrupt","params":{"id":agent}}),
            json!({"jsonrpc":"2.0","id":202,"method":"permission.respond",
            "params":{"id":permission["id"],"decision":"allow","answers":[{"labels":["blue"]}]}})
        ))
        .await;
    let interrupted = client.recv().await;
    assert_eq!(interrupted["id"], 201);
    assert!(interrupted["error"].is_null(), "{interrupted}");
    let cancelled = client.recv().await;
    assert_eq!(cancelled["id"], 202);
    assert_eq!(
        error_code(&cancelled),
        i64::from(rpc::NOT_FOUND),
        "{cancelled}"
    );
    let permissions = client.call_ok("permission.list", json!({})).await;
    assert_eq!(permissions["permissions"], json!([]));
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn respond_rejects_message_for_codex() {
    let dir = tempdir().expect("tempdir");
    let project = std::fs::canonicalize(dir.path()).expect("canon");
    let wrapper = dir.path().join("codex");
    let scenario = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex/scenarios/permissions_approval_deny.jsonl");
    executable::write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\n             if [ \"$1\" = \"--version\" ]; then echo 'codex-cli {}'; exit 0; fi\n             exec '{}' '{}' \"$@\"\n",
            dgc_daemon::provider::resolve::CODEX_TESTED_VERSION,
            env!("CARGO_BIN_EXE_dgc-fake-provider"),
            scenario.display()
        ),
        0o700,
    );
    let daemon = start_with(
        dir,
        dgc_daemon::config::DaemonConfig {
            codex_path: Some(wrapper),
            ..hermetic_config()
        },
    )
    .await;
    let (mut client, ws) = connect_with_workspace(&daemon, &project).await;
    let agent = client
        .call_ok(
            "agent.create",
            json!({
                "workspace_id":ws, "provider":"codex", "model":"gpt-6-luna", "title":"WP3",
                "initial_prompt":"Reply with exactly the word: pong"
            }),
        )
        .await;
    let agent = agent["id"].as_str().expect("agent id");
    let permission = pending(&mut client, agent).await;
    let id = &permission["id"];
    for request in [
        json!({"decision":"deny","message":"internal rejection reason"}),
        json!({"decision":"allow","message":"internal reason"}),
        json!({"decision":"allow","answers":[{"labels":["blue"]}]}),
        json!({"decision":"deny","answers":[{"labels":["blue"]}]}),
    ] {
        invalid(&mut client, id, request).await;
    }
    client
        .call_ok("permission.respond", json!({"id":id,"decision":"deny"}))
        .await;
    state(&mut client, agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn provider_withdraws_one_question_without_receiving_an_answer() {
    let scenario = scenario([
        request(
            "q",
            "AskUserQuestion",
            json!({"questions":[question("Color?", false)]}),
        ),
        request("before", "Bash", json!({"command":"echo before"})),
        deny("before", DEFAULT_DENY),
        json!({"send":{"type":"control_cancel_request","request_id":"q"}}),
        // The replacement reuses the same CLI ID. An answer for the withdrawn
        // question must not affect this Bash permission.
        request("q", "Bash", json!({"command":"echo after"})),
        deny("q", DEFAULT_DENY),
    ]);
    let (daemon, mut client, ws) = start_agents(&scenario).await;
    let agent = create_agent(&mut client, &ws).await;
    let id = pending_id(&mut client, "question", "/kind").await;
    let before = pending_id(&mut client, "Bash: echo before", "/summary").await;
    client
        .call_ok("permission.respond", json!({"id":before,"decision":"deny"}))
        .await;
    let after = pending_id(&mut client, "Bash: echo after", "/summary").await;

    let (cancelled, _) = client
        .call_collect(
            "permission.respond",
            json!({
                "id":id, "decision":"allow", "answers":[{"labels":["blue"]}]
            }),
        )
        .await;
    assert_eq!(
        error_code(&cancelled),
        i64::from(rpc::NOT_FOUND),
        "{cancelled}"
    );
    client
        .call_ok("permission.respond", json!({"id":after,"decision":"deny"}))
        .await;
    state(&mut client, &agent, "idle").await;
    let page = client
        .call_ok("agent.events", json!({"agent_id":agent}))
        .await;
    assert!(
        page["events"]
            .as_array()
            .expect("event list")
            .iter()
            .any(|event| {
                event["kind"]["type"] == "permission_resolved"
                    && event["kind"]["id"] == id
                    && event["kind"]["resolution"] == "cancelled"
            }),
        "{page}"
    );
    daemon.stop().await.expect("clean stop");
}

#[tokio::test]
async fn duplicate_live_wire_id_revokes_both_requests() {
    let (daemon, mut client, ws) = start_agents(&scenario([
        request("same", "Bash", json!({"command":"echo first"})),
        request("gate", "Bash", json!({"command":"echo gate"})),
        deny("gate", DEFAULT_DENY),
        request("same", "Bash", json!({"command":"echo duplicate"})),
        deny("same", DEFAULT_DENY),
        request("next", "Bash", json!({"command":"echo next"})),
        deny("next", DEFAULT_DENY),
    ]))
    .await;
    let agent = create_agent(&mut client, &ws).await;
    let first = pending_id(&mut client, "Bash: echo first", "/summary").await;
    let gate = pending_id(&mut client, "Bash: echo gate", "/summary").await;
    client
        .call_ok("permission.respond", json!({"id":gate,"decision":"deny"}))
        .await;
    let next = pending_id(&mut client, "Bash: echo next", "/summary").await;
    let list = client.call_ok("permission.list", json!({})).await;
    assert_eq!(
        list["permissions"]
            .as_array()
            .expect("permission list")
            .len(),
        1
    );
    let (late_reply, _) = client
        .call_collect("permission.respond", json!({"id":first,"decision":"allow"}))
        .await;
    assert_eq!(error_code(&late_reply), i64::from(rpc::NOT_FOUND));
    client
        .call_ok("permission.respond", json!({"id":next,"decision":"deny"}))
        .await;
    state(&mut client, &agent, "idle").await;
    daemon.stop().await.expect("clean stop");
}

async fn pending_id(client: &mut Client, value: &str, pointer: &str) -> Value {
    tokio::time::timeout(WAIT, async {
        loop {
            let result = client.call_ok("permission.list", json!({})).await;
            for row in result["permissions"].as_array().expect("permission list") {
                // A withdrawn row can disappear before permission.get. Identify the
                // request using only fields from the same list response.
                if row.pointer(pointer).and_then(Value::as_str) == Some(value) {
                    return row["id"].clone();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permission appeared")
}
