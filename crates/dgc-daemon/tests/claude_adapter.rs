//! ClaudeAdapter driven against `dgc-fake-provider` replaying scenarios that
//! were converted from real Claude Code 2.1.332 recordings
//! (`tests/fixtures/claude/scenarios/`; synthetic ones say so in their header).
//! The fake checks every line the
//! adapter writes and its argv; a mismatch makes it exit 3 (timeout: 4), which
//! the tests see as an unexpected `Exited` carrying the fake's stderr.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dgc_daemon::agent::{AgentManager, PROVIDER_CALL_TIMEOUT};
use dgc_daemon::config::DaemonConfig;
use dgc_daemon::paths::DaemonPaths;
use dgc_daemon::provider::claude::{
    CONTROL_WAIT_BACKLOG_LIMIT, ClaudeAdapter, EVENT_BACKLOG_LIMIT, EVENT_CHANNEL_CAPACITY,
};
use dgc_daemon::provider::{
    AgentSpec, BoxFut, McpLaunch, PermissionResponse, ProviderAdapter, ProviderError,
    ProviderEvent, ProviderSession,
};
use dgc_daemon::store::Store;
use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::{AgentId, ProjectId, WorkspaceId};
use dgc_protocol::methods::{
    AgentCreateParams, AgentEventsParams, AgentSendParams, PermissionRespondParams,
};
use dgc_protocol::model::{
    Agent, AgentState, Decision, Isolation, PermissionKind, ProviderKind, QuestionAnswer,
    Resolution, SendBehavior, SendOutcome, Workspace, WorkspaceState,
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Instant, timeout, timeout_at};

#[path = "support/provider_args.rs"]
mod provider_args;
use provider_args::{capture_args, read_args};
#[path = "support/provider_events.rs"]
mod provider_events;
use provider_events::{assert_no_rate_limited, rate_limited_details};

/// Longer than the fake's own 10 s wait, so a stuck exchange shows up as the
/// fake's timeout exit (with its stderr) rather than a bare test timeout.
const EVENT_WAIT: Duration = Duration::from_secs(15);
const RESUME_SESSION: &str = "4fb8c693-c0ce-4b19-b4d7-6af541c81886";

fn scenario(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude/scenarios")
        .join(format!("{name}.jsonl"))
}

fn fake_adapter(name: &str) -> ClaudeAdapter {
    fake_adapter_at(&scenario(name))
}

fn fake_adapter_at(path: &Path) -> ClaudeAdapter {
    ClaudeAdapter::with_program(
        PathBuf::from(env!("CARGO_BIN_EXE_dgc-fake-provider")),
        vec![path.display().to_string()],
    )
}

fn spec(dir: &TempDir, model: Option<&str>, resume: Option<&str>) -> AgentSpec {
    AgentSpec {
        effort: None,
        agent_id: AgentId::generate(),
        cwd: dir.path().to_path_buf(),
        model: model.map(str::to_owned),
        mode: None,
        resume_session_id: resume.map(str::to_owned),
        mcp: None,
    }
}

const ORIGINAL_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--permission-prompt-tool",
    "stdio",
    "--model",
    "haiku",
    "--permission-mode",
    "manual",
];
const PLAN_MODE_ARGS: &[&str] = &["--settings", r#"{"useAutoModeDuringPlan":false}"#];

async fn launch_args(
    dir: &TempDir,
    mode: Option<&str>,
    resume: Option<&str>,
    mcp: Option<McpLaunch>,
) -> Vec<String> {
    let capture = dir.path().join("claude.argv");
    let (program, prefix) = capture_args(&capture, &scenario("simple_turn"));
    let adapter = ClaudeAdapter::with_program(program, prefix);
    let session = start(
        &adapter,
        AgentSpec {
            mcp,
            mode: mode.map(str::to_owned),
            ..spec(dir, Some("haiku"), resume)
        },
    )
    .await;
    shutdown_quietly(session).await;
    read_args(&capture)
}

fn permission_mode_arg(argv: &[String]) -> Option<&str> {
    argv.windows(2)
        .find(|args| args[0] == "--permission-mode")
        .map(|args| args[1].as_str())
}

#[tokio::test]
async fn claude_launch_without_mode_passes_manual() {
    let dir = tempdir().expect("tempdir");
    let fresh = launch_args(&dir, None, None, None).await;
    let resumed = launch_args(&dir, None, Some(RESUME_SESSION), None).await;
    assert!(fresh.iter().all(|arg| arg != "--resume"));
    assert!(
        resumed
            .windows(2)
            .any(|args| args == ["--resume", RESUME_SESSION])
    );
    assert_eq!(
        [permission_mode_arg(&fresh), permission_mode_arg(&resumed)],
        [Some("manual"); 2]
    );
}

#[tokio::test]
async fn claude_launch_keeps_explicit_mode() {
    let dir = tempdir().expect("tempdir");
    for mode in ["acceptEdits", "plan"] {
        for resume in [None, Some(RESUME_SESSION)] {
            let argv = launch_args(&dir, Some(mode), resume, None).await;
            assert_eq!(permission_mode_arg(&argv), Some(mode), "{argv:?}");
        }
    }
}

#[tokio::test]
async fn claude_launch_disables_auto_mode_during_plan() {
    let dir = tempdir().expect("tempdir");
    for mode in [None, Some("plan")] {
        let argv = launch_args(&dir, mode, None, None).await;
        assert_eq!(&argv[argv.len() - PLAN_MODE_ARGS.len()..], PLAN_MODE_ARGS);
    }
}

#[tokio::test]
async fn claude_launch_args_include_mcp_config_only_when_enabled() {
    let dir = tempdir().expect("tempdir");
    let command = dir.path().join("dgc \"bin\"");
    let args = vec![
        "mcp".to_owned(),
        "--agent".to_owned(),
        "test-agent".to_owned(),
    ];
    let argv = launch_args(
        &dir,
        Some("manual"),
        None,
        Some(McpLaunch {
            command: command.clone(),
            args: args.clone(),
            env: vec![("DGC_STATE_ROOT".to_owned(), "/tmp/dgc state".to_owned())],
        }),
    )
    .await;
    let (base, extra) = argv.split_at(ORIGINAL_ARGS.len());
    assert_eq!(base, ORIGINAL_ARGS);
    let (mcp, settings) = extra.split_at(2);
    assert_eq!(settings, PLAN_MODE_ARGS);
    let [flag, config] = mcp else {
        panic!("expected one MCP flag and config: {mcp:?}")
    };
    assert_eq!(flag, "--mcp-config");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(config).expect("inline MCP JSON"),
        json!({
            "mcpServers": {"dgc": {"type": "stdio", "command": command, "args": args,
                                   "env": {"DGC_STATE_ROOT": "/tmp/dgc state"}}}
        })
    );
}

#[tokio::test]
async fn agents_without_mcp_get_base_args_and_plan_settings() {
    let dir = tempdir().expect("tempdir");
    assert_eq!(
        launch_args(&dir, Some("manual"), None, None).await,
        [ORIGINAL_ARGS, PLAN_MODE_ARGS].concat()
    );
}

async fn start(adapter: &ClaudeAdapter, spec: AgentSpec) -> Box<dyn ProviderSession> {
    match timeout(EVENT_WAIT, adapter.start(spec)).await {
        Ok(Ok(session)) => session,
        Ok(Err(err)) => panic!("start failed: {err}"),
        Err(_) => panic!("start did not finish"),
    }
}

/// The next event; an `Exited` here means the fake rejected the exchange.
async fn next_event(session: &mut Box<dyn ProviderSession>) -> ProviderEvent {
    let event = timeout(EVENT_WAIT, session.events().recv())
        .await
        .expect("timed out waiting for a provider event")
        .expect("event channel closed");
    if let ProviderEvent::Exited {
        success,
        stderr_tail,
    } = &event
    {
        panic!("fake provider exited (success: {success}); stderr:\n{stderr_tail}");
    }
    event
}

/// Events up to and including the next `TurnCompleted`.
async fn turn_events(session: &mut Box<dyn ProviderSession>) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    loop {
        let event = next_event(session).await;
        let done = matches!(event, ProviderEvent::TurnCompleted { .. });
        events.push(event);
        if done {
            return events;
        }
    }
}

/// Events up to and including the next `PermissionRequested`.
async fn until_permission(session: &mut Box<dyn ProviderSession>) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    loop {
        let event = next_event(session).await;
        let done = matches!(event, ProviderEvent::PermissionRequested { .. });
        events.push(event);
        if done {
            return events;
        }
    }
}

#[tokio::test]
async fn recorded_2_1_347_plans_relay_the_body_of_each_request() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("recorded_2_1_347_plan_written_deny_message");
    let mut session = start(
        &adapter,
        AgentSpec {
            mode: Some("plan".into()),
            ..spec(&dir, Some("haiku"), None)
        },
    )
    .await;
    session
        .send_user("Prepare the plan")
        .await
        .expect("send user");

    let recorded = include_str!("fixtures/claude/plan_written_deny_message.jsonl");
    let (mut plans, mut reasons) = (Vec::new(), Vec::new());
    for line in recorded.lines() {
        let row: Value = serde_json::from_str(line).expect("recorded line");
        let msg = &row["msg"];
        if msg["type"] == "control_request" && msg["request"]["tool_name"] == "ExitPlanMode" {
            plans.push(
                msg["request"]["input"]["plan"]
                    .as_str()
                    .expect("recorded plan")
                    .to_owned(),
            );
        }
        if msg["type"] == "control_response" && msg["response"]["response"]["behavior"] == "deny" {
            reasons.push(
                msg["response"]["response"]["message"]
                    .as_str()
                    .expect("recorded reason")
                    .to_owned(),
            );
        }
    }
    assert_eq!(plans.len(), 2);
    assert_eq!(reasons.len(), plans.len());
    assert_ne!(plans[0], plans[1], "the second plan includes the edit");
    for (plan, reason) in plans.into_iter().zip(reasons) {
        let events = until_permission(&mut session).await;
        let Some(ProviderEvent::PermissionRequested {
            provider_request_id,
            kind: PermissionKind::Plan,
            details,
            ..
        }) = events.last()
        else {
            panic!("expected a plan proposal");
        };
        assert_eq!(details.body.as_deref(), Some(plan.as_str()));
        session
            .respond_permission(
                provider_request_id,
                PermissionResponse {
                    decision: Decision::Deny,
                    answers: None,
                    message: Some(reason),
                },
            )
            .await
            .expect("deny recorded proposal");
    }
    turn_events(&mut session).await;
    session.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn recorded_2_1_347_multi_select_sends_an_array() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("recorded_2_1_347_ask_user_question_multi_array");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user("Ask the questions")
        .await
        .expect("send user");
    let events = until_permission(&mut session).await;
    let Some(ProviderEvent::PermissionRequested {
        provider_request_id,
        kind: PermissionKind::Question,
        details,
        ..
    }) = events.last()
    else {
        panic!("expected a question request");
    };
    let questions = details.questions.as_deref().expect("recorded questions");
    assert_eq!(questions.len(), 2);
    assert!(questions[1].multi_select);
    session
        .respond_permission(
            provider_request_id,
            PermissionResponse {
                decision: Decision::Allow,
                answers: Some(vec![
                    QuestionAnswer {
                        labels: vec!["blue".into()],
                        other: None,
                    },
                    QuestionAnswer {
                        labels: vec!["mushrooms".into(), "olives".into()],
                        other: None,
                    },
                ]),
                message: None,
            },
        )
        .await
        .expect("answer recorded question");
    // The fake expects the exact recorded array and only then completes the turn.
    turn_events(&mut session).await;
    session.shutdown().await.expect("shutdown");
}

fn session_started(id: &str) -> ProviderEvent {
    ProviderEvent::SessionStarted {
        session_id: id.to_owned(),
    }
}

fn text(text: &str) -> ProviderEvent {
    ProviderEvent::Event(EventKind::AssistantText {
        text: text.to_owned(),
        final_: true,
    })
}

fn permission_mode_changed(mode: &str) -> ProviderEvent {
    ProviderEvent::Event(EventKind::PermissionModeChanged {
        mode: mode.to_owned(),
        auto_approve: false,
    })
}

fn usage_output_tokens(event: &ProviderEvent) -> u64 {
    match event {
        ProviderEvent::TurnCompleted {
            turn_id: None,
            usage: Some(usage),
            outcome: dgc_protocol::event::TurnOutcome::Succeeded,
        } => usage["output_tokens"]
            .as_u64()
            .expect("usage.output_tokens"),
        other => panic!("expected TurnCompleted with usage, got {other:?}"),
    }
}

/// Shut down and check that no `Exited` follows.
async fn shutdown_quietly(mut session: Box<dyn ProviderSession>) {
    timeout(EVENT_WAIT, session.shutdown())
        .await
        .expect("shutdown did not finish")
        .expect("shutdown");
    if let Ok(Some(event)) = timeout(Duration::from_millis(200), session.events().recv()).await {
        assert!(
            !matches!(event, ProviderEvent::Exited { .. }),
            "Exited after shutdown: {event:?}"
        );
    }
}

#[test]
fn claude_validate_mode() {
    let adapter = ClaudeAdapter::new(PathBuf::from("claude"));
    assert_eq!(adapter.kind(), ProviderKind::Claude);
    assert_eq!(adapter.validate_mode(None), Ok(false));
    for mode in ["bypassPermissions", "auto", "acceptEdits"] {
        assert_eq!(adapter.validate_mode(Some(mode)), Ok(true), "{mode}");
    }
    for mode in ["manual", "dontAsk", "plan"] {
        assert_eq!(adapter.validate_mode(Some(mode)), Ok(false), "{mode}");
    }
    for mode in ["default", "", "BYPASSPERMISSIONS", "workspace-write"] {
        assert!(adapter.validate_mode(Some(mode)).is_err(), "{mode}");
    }
}

#[tokio::test]
async fn claude_simple_turn() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("simple_turn");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;

    // Steering is unsupported and must not write anything (the fake would
    // reject an unexpected line).
    assert!(!session.steer("ignored").await.expect("steer"));
    session
        .send_user("Reply with exactly the word: pong")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        session_started("a8b19be3-3df1-4ce8-8371-d551a1ec21dd")
    );
    assert_eq!(events[1], text("pong"));
    assert_eq!(usage_output_tokens(&events[2]), 4);
    shutdown_quietly(session).await;
}

async fn rate_limit_turns(name: &str, count: usize) -> Vec<Vec<ProviderEvent>> {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter(name);
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    let mut turns = Vec::new();
    for _ in 0..count {
        session
            .send_user("Reply with exactly the word: pong")
            .await
            .expect("send_user");
        turns.push(turn_events(&mut session).await);
    }
    shutdown_quietly(session).await;
    turns
}

#[tokio::test]
async fn claude_rate_limit_rejected_status_emits_rate_limited() {
    let turns = rate_limit_turns("rate_limited_status", 3).await;
    assert_eq!(
        rate_limited_details(&turns[0]).first().copied(),
        Some(&json!({"provider": "claude", "reason": "rejected", "resets_at": 1700000000}))
    );
}

#[tokio::test]
async fn claude_allowed_warning_status_is_ignored() {
    let turns = rate_limit_turns("rate_limited_status", 3).await;
    assert_no_rate_limited(&turns[1]);
}

#[tokio::test]
async fn claude_overage_turns_complete_without_rate_limits() {
    let turns = rate_limit_turns("rate_limited_overage", 2).await;
    for (turn, reply) in turns.iter().zip(["active overage", "allowed overage"]) {
        assert!(turn.contains(&text(reply)), "{turn:?}");
        assert!(matches!(
            turn.last(),
            Some(ProviderEvent::TurnCompleted { .. })
        ));
    }
    let limits: Vec<_> = turns
        .iter()
        .map(|turn| rate_limited_details(turn))
        .collect();
    assert!(limits.iter().all(Vec::is_empty), "{limits:?}");
}

#[tokio::test]
async fn claude_synthetic_assistant_rows_require_an_error_marker() {
    let turns = rate_limit_turns("synthetic_assistant", 1).await;
    let turn = &turns[0];
    assert!(turn.contains(&text("synthetic reply")), "{turn:?}");
    assert!(
        turn.contains(&text("synthetic reply with null error")),
        "{turn:?}"
    );
    for message in ["synthetic failure", "flagged API failure"] {
        assert!(
            turn.contains(&ProviderEvent::Event(EventKind::Error {
                message: message.to_owned(),
            })),
            "{turn:?}"
        );
        assert!(!turn.contains(&text(message)), "{turn:?}");
    }
}

#[tokio::test]
async fn claude_unknown_status_reason_is_bounded_safe_token() {
    let turns = rate_limit_turns("rate_limited_status", 3).await;
    assert_eq!(
        rate_limited_details(&turns[2]),
        [&json!({
            "provider": "claude",
            "reason": "A_z_9______0123456789abcdefghijklmnopqrstuvwxyz_"
        })]
    );
}

#[tokio::test]
async fn claude_429_result_emits_rate_limited() {
    let turns = rate_limit_turns("rate_limited_429", 2).await;
    for turn in &turns {
        assert_eq!(
            rate_limited_details(turn),
            [&json!({"provider": "claude", "reason": "http_429"})]
        );
    }
    assert!(
        turns[0]
            .iter()
            .any(|event| matches!(event, ProviderEvent::Event(EventKind::Error { .. }))),
        "{:?}",
        turns[0]
    );
    assert!(
        turns[1].contains(&ProviderEvent::Event(EventKind::Error {
            message: "Synthetic rate limit".to_owned(),
        })),
        "{:?}",
        turns[1]
    );
    assert!(
        !turns[1]
            .iter()
            .any(|event| matches!(event, ProviderEvent::Event(EventKind::AssistantText { .. }))),
        "{:?}",
        turns[1]
    );
}

#[tokio::test]
async fn claude_allowed_status_is_ignored() {
    let turns = rate_limit_turns("simple_turn", 1).await;
    assert_no_rate_limited(&turns[0]);
}

#[tokio::test]
async fn rate_limited_is_emitted_once_per_turn() {
    let turns = rate_limit_turns("rate_limited_status", 3).await;
    for turn in [&turns[0], &turns[2]] {
        assert_eq!(rate_limited_details(turn).len(), 1, "{turn:?}");
    }
}

#[tokio::test]
async fn claude_permission_allow() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("permission_allow");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user(
            "Use the Bash tool to run exactly this command: touch hello.txt\n\
             Do not use any other tool. If the command is denied, reply with the single word \
             denied and stop. Otherwise reply with the single word done.",
        )
        .await
        .expect("send_user");

    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        session_started("0db50f53-6482-4f6b-81c4-f6d70eb258b3")
    );
    assert_eq!(
        events[1],
        ProviderEvent::Event(EventKind::tool_call("Bash", "touch hello.txt"))
    );
    let ProviderEvent::PermissionRequested {
        provider_request_id,
        kind,
        summary,
        raw,
        ..
    } = &events[2]
    else {
        panic!("expected PermissionRequested, got {:?}", events[2]);
    };
    assert!(session.permission_is_pending(provider_request_id));
    assert_eq!(*kind, PermissionKind::Command);
    assert!(summary.contains("touch hello.txt"), "{summary}");
    assert_eq!(raw["tool_name"], "Bash");

    // The scenario expects `allow` with the original input as updatedInput.
    session
        .respond_permission(provider_request_id, Decision::Allow.into())
        .await
        .expect("respond");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        ProviderEvent::Event(EventKind::tool_result(
            "(Bash completed with no output)",
            false
        ))
    );
    assert_eq!(events[1], text("done"));
    assert_eq!(usage_output_tokens(&events[2]), 209);
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_permission_deny() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("permission_deny");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user(
            "Use the Bash tool to run exactly this command: touch hello.txt\n\
             Do not use any other tool. If the command is denied, reply with the single word \
             denied and stop. Otherwise reply with the single word done.",
        )
        .await
        .expect("send_user");

    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    let Some(ProviderEvent::PermissionRequested {
        provider_request_id,
        kind,
        ..
    }) = events.last()
    else {
        panic!("expected PermissionRequested, got {events:?}");
    };
    assert_eq!(*kind, PermissionKind::Command);
    session
        .respond_permission(provider_request_id, Decision::Deny.into())
        .await
        .expect("respond");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        ProviderEvent::Event(EventKind::tool_result("Denied by dgc user", true))
    );
    assert_eq!(events[1], text("denied"));
    assert!(matches!(events[2], ProviderEvent::TurnCompleted { .. }));
    // An unknown request id is rejected without writing to the CLI.
    assert!(
        session
            .respond_permission("no-such-request", Decision::Allow.into())
            .await
            .is_err()
    );
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_interrupt() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user("Write a 1500-word story about a dog who learns to sail. Plain text, no tools.")
        .await
        .expect("send_user");
    assert_eq!(
        next_event(&mut session).await,
        session_started("1590b64f-8c2c-4416-b4af-ea380b4d23b9")
    );
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");

    // The interrupted turn's `result` (error_during_execution) arrives after
    // the control response and must be swallowed: the only TurnCompleted is
    // the next turn's, and no Error event appears.
    session
        .send_user("Reply with exactly the word: ok")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        session_started("1590b64f-8c2c-4416-b4af-ea380b4d23b9")
    );
    assert_eq!(events[1], text("ok"));
    assert_eq!(usage_output_tokens(&events[2]), 162);
    shutdown_quietly(session).await;
}

/// Synthetic: the CLI answers the interrupt but the interrupted (started)
/// turn never sends a `result`. The next turn's `system/init` closes the
/// swallow window, so its `result` still completes the turn.
#[tokio::test]
async fn claude_interrupt_without_result_does_not_swallow_next_turn() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt_without_result");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user("Write a 1500-word story about a dog who learns to sail. Plain text, no tools.")
        .await
        .expect("send_user");
    assert_eq!(
        next_event(&mut session).await,
        session_started("1590b64f-8c2c-4416-b4af-ea380b4d23b9")
    );
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    session
        .send_user("Reply with exactly the word: ok")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[1], text("ok"));
    assert_eq!(usage_output_tokens(&events[2]), 162);
    shutdown_quietly(session).await;
}

/// Synthetic: interrupting after the turn's `result` sends nothing (the
/// scenario expects the next user message instead) and succeeds.
#[tokio::test]
async fn claude_interrupt_when_idle_sends_nothing() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt_when_idle");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user("Reply with exactly the word: pong")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    session
        .send_user("Reply with exactly the word: pong")
        .await
        .expect("send_user");
    // The fake answers the expected user line with system/init; a stray
    // interrupt request would have made it exit 3 instead.
    assert_eq!(
        next_event(&mut session).await,
        session_started("a8b19be3-3df1-4ce8-8371-d551a1ec21dd")
    );
    shutdown_quietly(session).await;
}

/// Synthetic: a permission request outstanding at interrupt is denied to the
/// CLI before the interrupt is sent, and the interrupted turn's result is
/// swallowed.
#[tokio::test]
async fn claude_interrupt_denies_pending_permission() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt_denies_pending_permission");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user(
            "Use the Bash tool to run exactly this command: touch hello.txt\n\
             Do not use any other tool. If the command is denied, reply with the single word \
             denied and stop. Otherwise reply with the single word done.",
        )
        .await
        .expect("send_user");
    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    let Some(ProviderEvent::PermissionRequested {
        provider_request_id,
        ..
    }) = events.last()
    else {
        panic!("expected pending permission: {events:?}");
    };
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    // The request was cancelled: answering it now is an error.
    assert!(matches!(
        session
            .respond_permission(provider_request_id, Decision::Allow.into())
            .await,
        Err(ProviderError::PermissionNotFound)
    ));
    session
        .send_user("Reply with exactly the word: ok")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        session_started("0db50f53-6482-4f6b-81c4-f6d70eb258b3")
    );
    assert_eq!(events[1], text("ok"));
    assert_eq!(usage_output_tokens(&events[2]), 162);
    shutdown_quietly(session).await;
}

fn expanded_scenario(dir: &TempDir, name: &str, replacements: &[(&str, &str)]) -> PathBuf {
    let mut template = std::fs::read_to_string(scenario(name)).expect("read scenario template");
    for (marker, replacement) in replacements {
        assert!(
            template.contains(marker),
            "scenario marker {marker} missing"
        );
        template = template.replace(marker, replacement);
    }
    let path = dir.path().join(format!("{name}.jsonl"));
    std::fs::write(&path, template).expect("write scenario");
    path
}

fn burst_adapter(dir: &TempDir, name: &str, count: usize) -> ClaudeAdapter {
    fake_adapter_at(&burst_scenario(dir, name, count))
}

fn burst_scenario(dir: &TempDir, name: &str, count: usize) -> PathBuf {
    expanded_scenario(
        dir,
        name,
        &[(r#"["__BURST__"]"#, &burst_blocks(0..count).to_string())],
    )
}

fn burst_blocks(indices: impl Iterator<Item = usize>) -> Value {
    let blocks = indices
        .map(|index| json!({"type": "text", "text": format!("chunk {index}")}))
        .collect::<Vec<_>>();
    json!(blocks)
}

async fn wait_for_event_buffer(session: &mut dyn ProviderSession, count: usize) {
    timeout(EVENT_WAIT, async {
        while session.events().len() < count {
            assert!(!session.events().is_closed(), "event channel closed");
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider did not fill the expected event slots");
}

#[tokio::test]
async fn claude_interrupt_after_idle_skip_emits_no_late_turn_completed() {
    let dir = tempdir().expect("tempdir");
    let adapter = burst_adapter(&dir, "interrupt_idle_skip", EVENT_CHANNEL_CAPACITY - 1);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user("first").await.expect("send first turn");
    assert_eq!(next_event(&mut session).await, session_started("first"));

    // The last slot can only have been filled by the result's Error event.
    // The reader has applied the result, with its TurnCompleted still waiting
    // for a slot. No actor event is consumed during the interrupt.
    wait_for_event_buffer(session.as_mut(), EVENT_CHANNEL_CAPACITY).await;
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("idle interrupt");
    // Consume the same synchronous snapshot that the actor consumes after an
    // interrupt. A completion already in the channel is safe in that snapshot.
    while session.events().try_recv().is_ok() {}
    session.send_user("next").await.expect("send next turn");

    let events = turn_events(&mut session).await;
    assert_eq!(events.first(), Some(&session_started("next")), "{events:?}");
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[1], text("next"));
    assert_eq!(usage_output_tokens(&events[2]), 2);
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_interrupt_not_blocked_by_full_event_channel() {
    let dir = tempdir().expect("tempdir");
    let count = EVENT_CHANNEL_CAPACITY + EVENT_BACKLOG_LIMIT;
    let adapter = burst_adapter(&dir, "interrupt_full_event_channel", count);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user("first").await.expect("send first turn");
    assert_eq!(next_event(&mut session).await, session_started("first"));
    wait_for_event_buffer(session.as_mut(), EVENT_CHANNEL_CAPACITY).await;

    timeout(Duration::from_secs(5), session.interrupt())
        .await
        .expect("control response stalled behind the full event channel")
        .expect("interrupt");
    session.send_user("next").await.expect("send next turn");
    for index in 0..count {
        assert_eq!(
            next_event(&mut session).await,
            text(&format!("chunk {index}"))
        );
    }
    assert_eq!(next_event(&mut session).await, session_started("next"));
    assert_eq!(usage_output_tokens(&next_event(&mut session).await), 2);
    shutdown_quietly(session).await;
}

/// Start the fake through an exec wrapper so the recorded PID is the child
/// that owns the session, even after the wrapper has been replaced.
async fn start_recording_pid(
    dir: &TempDir,
    scenario: &Path,
) -> (Box<dyn ProviderSession>, libc::pid_t) {
    let pid_file = dir.path().join("fake.pid");
    let adapter = ClaudeAdapter::with_program(
        PathBuf::from("/bin/sh"),
        vec![
            "-c".to_owned(),
            r#"printf '%s\n' "$$" > "$1" && shift && exec "$@""#.to_owned(),
            "claude-backlog-test".to_owned(),
            pid_file.display().to_string(),
            env!("CARGO_BIN_EXE_dgc-fake-provider").to_owned(),
            scenario.display().to_string(),
        ],
    );
    let session = start(&adapter, spec(dir, None, None)).await;
    let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .expect("fake PID file")
        .trim()
        .parse()
        .expect("fake process ID");
    assert!(pid > 0);
    (session, pid)
}

#[tokio::test]
async fn claude_output_flood_applies_backpressure_without_failing() {
    let dir = tempdir().expect("tempdir");
    let count = EVENT_CHANNEL_CAPACITY + EVENT_BACKLOG_LIMIT;
    let adapter = burst_adapter(&dir, "output_flood", count);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user("first").await.expect("send first turn");
    assert_eq!(next_event(&mut session).await, session_started("first"));
    wait_for_event_buffer(session.as_mut(), EVENT_CHANNEL_CAPACITY).await;
    assert_eq!(session.events().len(), EVENT_CHANNEL_CAPACITY);
    assert!(!session.events().is_closed());

    for index in 0..count {
        assert_eq!(
            next_event(&mut session).await,
            text(&format!("chunk {index}"))
        );
    }
    assert_eq!(next_event(&mut session).await, text("after burst"));
    assert_eq!(usage_output_tokens(&next_event(&mut session).await), 1);
    session
        .send_user("next")
        .await
        .expect("send follow-up turn");
    assert_eq!(next_event(&mut session).await, session_started("next"));
    assert_eq!(usage_output_tokens(&next_event(&mut session).await), 2);
    shutdown_quietly(session).await;
}

const CONTROL_BURST_COUNT: usize = EVENT_CHANNEL_CAPACITY + CONTROL_WAIT_BACKLOG_LIMIT;

fn control_backlog_scenario(dir: &TempDir, end_step: &str) -> PathBuf {
    // A normal line crosses the soft limit by one. That event also counts
    // toward the hard cap once interrupt starts reading past the backlog.
    let initial = EVENT_CHANNEL_CAPACITY + EVENT_BACKLOG_LIMIT + 1;
    let midpoint = initial + (CONTROL_BURST_COUNT - initial) / 2;
    expanded_scenario(
        dir,
        "event_backlog_overflow",
        &[
            (r#"["__FILL__"]"#, &burst_blocks(0..initial).to_string()),
            (
                r#"["__CONTROL_FIRST__"]"#,
                &burst_blocks(initial..midpoint).to_string(),
            ),
            (
                r#"["__CONTROL_LAST__"]"#,
                &burst_blocks(midpoint..CONTROL_BURST_COUNT).to_string(),
            ),
            ("// __CONTROL_END__", end_step),
        ],
    )
}

async fn fill_control_backlog(session: &mut Box<dyn ProviderSession>) {
    session.send_user("first").await.expect("send first turn");
    assert_eq!(next_event(session).await, session_started("first"));
    wait_for_event_buffer(session.as_mut(), EVENT_CHANNEL_CAPACITY).await;
}

async fn drain_control_burst(session: &mut Box<dyn ProviderSession>) {
    for index in 0..CONTROL_BURST_COUNT {
        assert_eq!(next_event(session).await, text(&format!("chunk {index}")));
    }
}

#[tokio::test]
async fn claude_control_wait_accepts_exact_backlog_limit() {
    let dir = tempdir().expect("tempdir");
    let scenario = control_backlog_scenario(
        &dir,
        r#"{"send":{"type":"control_response","response":{"request_id":"${interrupt}","subtype":"success","response":{}}}}"#,
    );
    let mut session = start(&fake_adapter_at(&scenario), spec(&dir, None, None)).await;
    fill_control_backlog(&mut session).await;
    timeout(Duration::from_secs(5), session.interrupt())
        .await
        .expect("control response stalled at the hard cap")
        .expect("interrupt at exactly the hard cap");
    assert_eq!(session.events().len(), EVENT_CHANNEL_CAPACITY);
    drain_control_burst(&mut session).await;
    assert!(!session.events().is_closed());
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_event_backlog_overflow_drains_then_exits_once() {
    let dir = tempdir().expect("tempdir");
    let scenario = control_backlog_scenario(
        &dir,
        r#"{"stderr":"synthetic provider stderr before backlog overflow"}
{"send":{"type":"assistant","message":{"content":[{"type":"text","text":"one event over the cap"}]}}}"#,
    );
    let (mut session, pid) = start_recording_pid(&dir, &scenario).await;
    fill_control_backlog(&mut session).await;

    // The fake exceeds the hard cap only after receiving the interrupt.
    // Its own input timeout is 10 s, so the adapter must reject the wait
    // before the fake could exit on its own.
    assert!(matches!(
        timeout(Duration::from_secs(5), session.interrupt())
            .await
            .expect("overflow did not fail the outstanding interrupt"),
        Err(ProviderError::Exited)
    ));
    assert_eq!(session.events().len(), EVENT_CHANNEL_CAPACITY);

    drain_control_burst(&mut session).await;
    let exit = timeout(Duration::from_secs(5), session.events().recv())
        .await
        .expect("timed out waiting for the backlog exit");
    assert_eq!(
        exit,
        Some(ProviderEvent::Exited {
            success: false,
            stderr_tail: "Claude event backlog exceeded the limit".to_owned(),
        })
    );
    assert_eq!(
        timeout(EVENT_WAIT, session.events().recv())
            .await
            .expect("event channel stayed open"),
        None
    );
    // The adapter has reported Exited after waiting on the actual child.
    // Probing the reaped leader avoids the macOS race on a process group.
    // SAFETY: signal zero only probes the recorded child's existence.
    let result = unsafe { libc::kill(pid, 0) };
    let errno = io::Error::last_os_error().raw_os_error();
    shutdown_quietly(session).await;
    assert_eq!(result, -1, "overflow left the fake provider running");
    assert_eq!(errno, Some(libc::ESRCH));
}

const MANY_PENDING_PERMISSIONS: usize = 8;

fn many_permissions_scenario(
    dir: &TempDir,
    before_denials: &str,
    interrupt_response: &str,
) -> PathBuf {
    let requests = (0..MANY_PENDING_PERMISSIONS)
        .map(|i| {
            let request_id = format!("{i}-{}", "x".repeat(1024 * 1024));
            json!({"send": {
                "type": "control_request", "request_id": request_id,
                "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "echo pending"}}
            }})
            .to_string()
        })
        .collect::<Vec<_>>();
    expanded_scenario(
        dir,
        "interrupt_many_permissions",
        &[
            ("// __REQUESTS__", &requests.join("\n")),
            ("// __BEFORE_DENIALS__", before_denials),
            ("// __INTERRUPT_RESPONSE__", interrupt_response),
        ],
    )
}

async fn gather_pending_permissions(session: &mut Box<dyn ProviderSession>) {
    session.send_user("first").await.expect("send first turn");
    assert_eq!(next_event(session).await, session_started("first"));
    for _ in 0..MANY_PENDING_PERMISSIONS {
        assert!(matches!(
            next_event(session).await,
            ProviderEvent::PermissionRequested { .. }
        ));
    }
}

#[tokio::test]
async fn claude_interrupt_denies_pending_permissions_with_full_event_channel() {
    let dir = tempdir().expect("tempdir");
    let count = EVENT_CHANNEL_CAPACITY + EVENT_BACKLOG_LIMIT;
    let burst = json!({"send": {"type": "assistant", "message": {
        "content": burst_blocks(0..count)
    }}});
    // These ignored rows fill the line channel and stdout pipe without
    // consuming any of the hard event cap. The fake can only write the
    // readiness marker once the adapter starts reading through backpressure.
    let ignored =
        json!({"send": {"type": "ignored_test_row", "padding": "x".repeat(8192)}}).to_string();
    let before_denials = format!(
        "{burst}\n{}{}",
        format!("{ignored}\n").repeat(512),
        json!({"stderr": "stdout drained"})
    );
    let path = many_permissions_scenario(
        &dir,
        &before_denials,
        r#"{"send":{"type":"control_response","response":{"request_id":"${interrupt}","subtype":"success","response":{}}}}"#,
    );

    // Forward initialize and the first prompt. Hold further input in dgc's
    // stdin pipe until the fake signals that its stdout burst has drained.
    let gate = dir.path().join("stdout-drained");
    make_fifo(&gate);
    let adapter = ClaudeAdapter::with_program(
        PathBuf::from("/bin/sh"),
        vec![
            "-c".to_owned(),
            r#"
gate=$1
shift
{
    forward() { IFS= read -r line && printf '%s\n' "$line"; }
    forward && forward || exit 1
    IFS= read -r ready <&3 && [ "$ready" = "stdout drained" ] || exit 1
    exec cat
} 3<"$gate" | "$@" 2>"$gate"
"#
            .to_owned(),
            "claude-denial-relay".to_owned(),
            gate.display().to_string(),
            env!("CARGO_BIN_EXE_dgc-fake-provider").to_owned(),
            path.display().to_string(),
        ],
    );
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    gather_pending_permissions(&mut session).await;
    wait_for_event_buffer(session.as_mut(), EVENT_CHANNEL_CAPACITY).await;

    let result = timeout(Duration::from_secs(5), session.interrupt()).await;
    if !matches!(result, Ok(Ok(()))) {
        shutdown_quietly(session).await;
        panic!("interrupt stalled behind full buffers during permission denials: {result:?}");
    }
    assert_eq!(session.events().len(), EVENT_CHANNEL_CAPACITY);
    for index in 0..count {
        assert_eq!(
            next_event(&mut session).await,
            text(&format!("chunk {index}"))
        );
    }
    assert_eq!(next_event(&mut session).await, text("interrupt received"));
    shutdown_quietly(session).await;
}

fn make_fifo(path: &Path) {
    assert!(
        std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo")
            .success()
    );
}

#[tokio::test]
async fn claude_interrupt_with_many_pending_permissions_stays_within_call_timeout() {
    let dir = tempdir().expect("tempdir");
    let path = many_permissions_scenario(&dir, "", "");

    // Direct the fake's stdin through a relay that gates the first two
    // denials. Each request ID is larger than the stdin pipe, so the write
    // cannot complete until its gate opens. The fake never acknowledges the
    // interrupt and keeps stdout open until stdin closes.
    let mut gates = Vec::new();
    let mut args = vec![
        "-c".to_owned(),
        r#"
gate_one=$1 gate_two=$2
shift 2
{
    forward() { IFS= read -r line && printf '%s\n' "$line"; }
    forward && forward || exit 1
    for gate in "$gate_one" "$gate_two"; do
        IFS= read -r release < "$gate" && forward || exit 1
    done
    exec cat
} | DGC_FAKE_TIMEOUT_MS=45000 "$@"
"#
        .to_owned(),
        "claude-stdin-relay".to_owned(),
    ];
    for name in ["first-deny", "second-deny"] {
        let gate = dir.path().join(name);
        make_fifo(&gate);
        gates.push(
            std::fs::File::options()
                .read(true)
                .write(true)
                .open(&gate)
                .expect("open gate"),
        );
        args.push(gate.display().to_string());
    }
    args.push(env!("CARGO_BIN_EXE_dgc-fake-provider").to_owned());
    args.push(path.display().to_string());
    let adapter = ClaudeAdapter::with_program(PathBuf::from("/bin/sh"), args);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    gather_pending_permissions(&mut session).await;

    let result = {
        let deadline = Instant::now() + PROVIDER_CALL_TIMEOUT;
        let mut interrupt = session.interrupt();
        for gate in &mut gates {
            // Consume six seconds of a write budget at each gate. The gate
            // itself, rather than a scheduling delay, prevents forwarding.
            assert!(
                timeout(Duration::from_secs(6), interrupt.as_mut())
                    .await
                    .is_err(),
                "interrupt finished before a denial gate opened"
            );
            gate.write_all(b"release\n").expect("release deny write");
        }
        timeout_at(deadline, interrupt).await
    };
    assert_eq!(next_event(&mut session).await, text("interrupt received"));
    shutdown_quietly(session).await;
    let result = result.expect("adapter exceeded the manager's 30 s interrupt bound");
    assert!(
        matches!(result, Err(ProviderError::TimedOut("interrupt"))),
        "{result:?}"
    );
}

#[tokio::test]
async fn claude_resume_passes_session_id() {
    let dir = tempdir().expect("tempdir");
    // The scenario's expect_args require `--resume <id>`.
    let adapter = fake_adapter("resume");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), Some(RESUME_SESSION))).await;
    session
        .send_user("What was the code word? Reply with just the word.")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(events[0], session_started(RESUME_SESSION));
    assert_eq!(events[1], permission_mode_changed("default"));
    assert_eq!(events[2], text("BLUEFISH"));
    assert!(matches!(events[3], ProviderEvent::TurnCompleted { .. }));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_records_mode_from_second_turn_init() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("synthetic_permission_mode_second_init");
    for mode in [None, Some("manual"), Some("plan")] {
        let mut session = start(
            &adapter,
            AgentSpec {
                mode: mode.map(str::to_owned),
                ..spec(&dir, None, None)
            },
        )
        .await;
        session.send_user("first").await.expect("send first");
        let first = turn_events(&mut session).await;
        session.send_user("second").await.expect("send second");
        let second = turn_events(&mut session).await;
        shutdown_quietly(session).await;

        let mut expected_first = vec![session_started("session")];
        if mode == Some("plan") {
            expected_first.push(permission_mode_changed("default"));
        }
        expected_first.push(ProviderEvent::TurnCompleted {
            turn_id: None,
            usage: None,
            outcome: dgc_protocol::event::TurnOutcome::Succeeded,
        });
        assert_eq!(first, expected_first, "launch mode: {mode:?}");
        assert_eq!(
            second,
            [
                session_started("session"),
                permission_mode_changed("plan"),
                ProviderEvent::TurnCompleted {
                    turn_id: None,
                    usage: None,
                    outcome: dgc_protocol::event::TurnOutcome::Succeeded
                },
            ],
            "launch mode: {mode:?}"
        );
    }
}

#[tokio::test]
async fn claude_invalid_model_reports_error_and_completes_turn() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("error");
    let mut session = start(&adapter, spec(&dir, Some("no-such-model-dgc"), None)).await;
    session
        .send_user("Reply with exactly the word: pong")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(
        events[0],
        session_started("e2d34243-cafe-49fd-a253-96503054c673")
    );
    assert!(matches!(
        events[1],
        ProviderEvent::Event(EventKind::Error { .. })
    ));
    let ProviderEvent::Event(EventKind::Error { message }) = &events[2] else {
        panic!("expected Error, got {:?}", events[2]);
    };
    assert!(
        message.contains("issue with the selected model"),
        "{message}"
    );
    assert!(matches!(
        events[3],
        ProviderEvent::TurnCompleted {
            outcome: dgc_protocol::event::TurnOutcome::Failed,
            ..
        }
    ));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_unexpected_exit_emits_exited_once() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("crash_mid_turn");
    let mut session = start(&adapter, spec(&dir, Some("haiku"), None)).await;
    session
        .send_user("Reply with exactly the word: pong")
        .await
        .expect("send_user");
    assert_eq!(
        next_event(&mut session).await,
        session_started("a8b19be3-3df1-4ce8-8371-d551a1ec21dd")
    );
    let event = timeout(EVENT_WAIT, session.events().recv())
        .await
        .expect("timed out waiting for Exited")
        .expect("event channel closed without Exited");
    assert_no_rate_limited(std::slice::from_ref(&event));
    let ProviderEvent::Exited {
        success,
        stderr_tail,
    } = event
    else {
        panic!("expected Exited, got {event:?}");
    };
    assert!(!success);
    assert!(stderr_tail.contains("synthetic crash"), "{stderr_tail}");
    // Exactly once: the channel then closes.
    let rest = timeout(EVENT_WAIT, session.events().recv())
        .await
        .expect("event channel stayed open after Exited");
    assert!(rest.is_none(), "{rest:?}");
    assert!(matches!(
        session.send_user("next").await,
        Err(ProviderError::ExitedBeforeSend)
    ));
}

/// AgentManager with only the Claude adapter, and one active workspace.
struct Harness {
    _dir: TempDir,
    manager: AgentManager,
    workspace: Workspace,
}

impl Harness {
    fn new(adapter: impl ProviderAdapter + 'static) -> Self {
        let dir = tempdir().expect("tempdir");
        let paths = DaemonPaths::under(dir.path());
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        let ws_path = dir.path().join("ws");
        std::fs::create_dir_all(&ws_path).expect("ws dir");
        let workspace = Workspace {
            id: WorkspaceId::generate(),
            project_id: ProjectId::generate(),
            isolation: Isolation::Local,
            path: ws_path,
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: "2026-11-25T00:00:00.000Z".to_owned(),
        };
        store.put_workspace(&workspace).expect("put workspace");
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(adapter);
        let mut adapters = HashMap::new();
        adapters.insert(ProviderKind::Claude, adapter);
        let manager = AgentManager::new(store, paths, DaemonConfig::default(), adapters);
        Self {
            _dir: dir,
            manager,
            workspace,
        }
    }

    async fn create(&self, model: Option<&str>, prompt: &str) -> Agent {
        self.manager
            .create(AgentCreateParams {
                workspace_id: self.workspace.id.clone(),
                title: "claude".to_owned(),
                provider: Some(ProviderKind::Claude),
                profile: None,
                model: model.map(str::to_owned),
                mode: None,
                initial_prompt: prompt.to_owned(),
                labels: BTreeMap::new(),
                parent_id: None,
                mcp: false,
            })
            .await
            .expect("create")
    }

    async fn wait_state(&self, id: &AgentId, state: AgentState, within: Duration) -> Agent {
        let poll = async {
            loop {
                let agent = self.manager.get(id).expect("get");
                if agent.state == state {
                    return agent;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        match timeout(within, poll).await {
            Ok(agent) => agent,
            Err(_) => {
                let agent = self.manager.get(id).expect("get");
                panic!(
                    "agent never reached {state:?}: {agent:?}\nevents: {:?}",
                    self.events(id)
                );
            }
        }
    }

    fn events(&self, id: &AgentId) -> Vec<EventKind> {
        let mut events = Vec::new();
        let mut since_seq = 0;
        loop {
            let page = self
                .manager
                .events_page(&AgentEventsParams {
                    agent_id: id.clone(),
                    since_seq,
                    limit: 1000,
                    tail: None,
                })
                .expect("events page");
            let Some(last) = page.last() else {
                return events;
            };
            since_seq = last.seq;
            events.extend(page.into_iter().map(|e| e.kind));
        }
    }

    fn error_messages(&self, id: &AgentId) -> Vec<String> {
        self.events(id)
            .into_iter()
            .filter_map(|kind| match kind {
                EventKind::Error { message } => Some(message),
                _ => None,
            })
            .collect()
    }
}

struct PermissionDuringInterruptAdapter(ClaudeAdapter);

impl ProviderAdapter for PermissionDuringInterruptAdapter {
    fn kind(&self) -> ProviderKind {
        self.0.kind()
    }

    fn validate_mode(&self, mode: Option<&str>) -> Result<bool, String> {
        self.0.validate_mode(mode)
    }

    fn start(
        &self,
        spec: AgentSpec,
    ) -> BoxFut<'_, Result<Box<dyn ProviderSession>, ProviderError>> {
        Box::pin(async move {
            let session = self.0.start(spec).await?;
            Ok(Box::new(PermissionDuringInterruptSession(
                session,
                std::sync::OnceLock::new(),
            )) as Box<dyn ProviderSession>)
        })
    }
}

struct PermissionDuringInterruptSession(Box<dyn ProviderSession>, std::sync::OnceLock<String>);

impl ProviderSession for PermissionDuringInterruptSession {
    fn send_turn<'a>(
        &'a mut self,
        turn_id: Option<dgc_protocol::ids::TurnId>,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), ProviderError>> {
        self.0.send_turn(turn_id, text)
    }

    fn steer<'a>(&'a mut self, text: &'a str) -> BoxFut<'a, Result<bool, ProviderError>> {
        self.0.steer(text)
    }

    fn interrupt(&mut self) -> BoxFut<'_, Result<(), ProviderError>> {
        Box::pin(async {
            // The actor is already inside interrupt. The deny releases the
            // second request, which must be queued before Claude's interrupt
            // drains the pending permission map.
            self.0
                .respond_permission(
                    self.1.get().expect("visible request"),
                    Decision::Deny.into(),
                )
                .await?;
            wait_for_event_buffer(self.0.as_mut(), 1).await;
            self.0.interrupt().await
        })
    }

    fn drain_interrupt_events(&mut self) -> Vec<ProviderEvent> {
        self.0.drain_interrupt_events()
    }

    fn permission_is_pending(&self, request_id: &str) -> bool {
        let _ = self.1.get_or_init(|| request_id.to_owned());
        self.0.permission_is_pending(request_id)
    }

    fn respond_permission<'a>(
        &'a mut self,
        request_id: &'a str,
        response: PermissionResponse,
    ) -> BoxFut<'a, Result<(), ProviderError>> {
        self.0.respond_permission(request_id, response)
    }

    fn events(&mut self) -> &mut mpsc::Receiver<ProviderEvent> {
        self.0.events()
    }

    fn shutdown(&mut self) -> BoxFut<'_, Result<(), ProviderError>> {
        self.0.shutdown()
    }
}

async fn wait_for_state_event(events: &mut broadcast::Receiver<AgentEvent>, state: AgentState) {
    timeout(EVENT_WAIT, async {
        while events.recv().await.expect("agent event").kind != (EventKind::StateChanged { state })
        {
        }
    })
    .await
    .unwrap_or_else(|_| panic!("agent did not reach {state:?}"));
}

fn interrupt_order_scenario(
    dir: &TempDir,
    before: &str,
    after: &str,
    before_next_init: &str,
) -> PathBuf {
    expanded_scenario(
        dir,
        "interrupt_content_order",
        &[
            ("// __BEFORE_ACK__", before),
            ("// __AFTER_ACK__", after),
            ("// __BEFORE_NEXT_INIT__", before_next_init),
        ],
    )
}

const INTERRUPTED_RESULT: &str =
    r#"{"send":{"type":"result","is_error":true,"subtype":"error_during_execution"}}"#;

fn assistant_step(content: Value) -> String {
    json!({"send": {"type": "assistant", "message": {"content": content}}}).to_string()
}

fn text_step(text: &str) -> String {
    assistant_step(json!([{"type": "text", "text": text}]))
}

async fn send_next(h: &Harness, agent: &Agent, behavior: SendBehavior) -> SendOutcome {
    h.manager
        .send(AgentSendParams {
            agent_id: agent.id.clone(),
            text: "next".to_owned(),
            behavior,
        })
        .await
        .expect("send next")
}

async fn interrupt_history(path: &Path, replacement: Option<SendBehavior>) -> Vec<String> {
    let h = Harness::new(fake_adapter_at(path));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(None, "first").await;
    wait_for_state_event(&mut live, AgentState::WaitingPermission).await;
    if let Some(behavior) = replacement {
        assert_eq!(
            send_next(&h, &agent, behavior).await,
            SendOutcome::InterruptedAndSent
        );
    } else {
        timeout(Duration::from_secs(5), h.manager.interrupt(&agent.id))
            .await
            .expect("interrupt is bounded")
            .expect("interrupt");
        send_next(&h, &agent, SendBehavior::Queue).await;
    }
    h.wait_state(&agent.id, AgentState::Idle, EVENT_WAIT).await;
    h.manager.shutdown_all(EVENT_WAIT).await;
    content_history(&h, &agent.id)
}

fn content_history(h: &Harness, id: &AgentId) -> Vec<String> {
    h.events(id)
        .into_iter()
        .filter_map(|event| match event {
            EventKind::AssistantText { text, final_: true } => Some(text),
            EventKind::ToolCall { name, .. } => Some(name),
            EventKind::ToolResult { summary, .. } => Some(summary),
            EventKind::Error { message } => Some(message),
            EventKind::PermissionModeChanged { mode, .. } => Some(format!("mode {mode}")),
            EventKind::StateChanged {
                state: AgentState::Idle,
            } => Some("idle".to_owned()),
            EventKind::UserMessage { text, .. } => Some(format!("user {text}")),
            EventKind::TurnStarted => Some("turn started".to_owned()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn claude_interrupt_review_post_response_cap_keeps_session_live() {
    let dir = tempdir().expect("tempdir");
    let before_count = EVENT_CHANNEL_CAPACITY + EVENT_BACKLOG_LIMIT;
    let after_count = 1_100;
    let before = assistant_step(burst_blocks(0..before_count));
    let after = format!(
        "{}\n{}\n{INTERRUPTED_RESULT}",
        assistant_step(burst_blocks(before_count..before_count + after_count)),
        text_step("after the cap"),
    );
    let path = interrupt_order_scenario(&dir, &before, &after, "");
    let h = Harness::new(fake_adapter_at(&path));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(None, "first").await;
    wait_for_state_event(&mut live, AgentState::WaitingPermission).await;

    timeout(Duration::from_secs(5), h.manager.interrupt(&agent.id))
        .await
        .expect("interrupt is bounded")
        .expect("interrupt");
    assert_eq!(
        h.manager.get(&agent.id).expect("agent").state,
        AgentState::Idle
    );
    assert_eq!(
        send_next(&h, &agent, SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    h.wait_state(&agent.id, AgentState::Idle, EVENT_WAIT).await;
    h.manager.shutdown_all(EVENT_WAIT).await;

    let events = content_history(&h, &agent.id);
    let accepted = EVENT_CHANNEL_CAPACITY + CONTROL_WAIT_BACKLOG_LIMIT;
    assert_eq!(
        events
            .iter()
            .filter(|text| text.starts_with("chunk "))
            .count(),
        accepted
    );
    assert_eq!(events[2 + accepted - 1], format!("chunk {}", accepted - 1));
    assert_eq!(
        &events[2 + accepted..],
        ["idle", "user next", "turn started", "next text", "idle"]
    );
}

#[tokio::test]
async fn claude_interrupt_review_stacked_wait_preserves_replacement_output() {
    for first_result in ["", INTERRUPTED_RESULT] {
        let dir = tempdir().expect("tempdir");
        let second_interrupt = format!(
            r#"{{"expect":{{"type":"control_request","request":{{"subtype":"interrupt"}}}}}}
{{"capture":"second","path":"/request_id"}}
{{"send":{{"type":"control_response","response":{{"request_id":"${{second}}","subtype":"success","response":{{}}}}}}}}
{{"sleep_ms":50}}
{}
{first_result}
{{"send":{{"type":"system","subtype":"init","session_id":"session"}}}}
{}
{INTERRUPTED_RESULT}
{{"expect":{{"type":"user","message":{{"content":[{{"type":"text","text":"third"}}]}}}}}}"#,
            text_step("late first text"),
            text_step("interrupted second text")
        );
        let path = interrupt_order_scenario(&dir, "", "", &second_interrupt);
        let h = Harness::new(fake_adapter_at(&path));
        let mut live = h.manager.subscribe(None);
        let agent = h.create(None, "first").await;
        wait_for_state_event(&mut live, AgentState::WaitingPermission).await;
        h.manager
            .interrupt(&agent.id)
            .await
            .expect("interrupt first");
        assert_eq!(
            send_next(&h, &agent, SendBehavior::Queue).await,
            SendOutcome::Sent
        );
        assert_eq!(
            timeout(
                Duration::from_secs(5),
                h.manager.send(AgentSendParams {
                    agent_id: agent.id.clone(),
                    text: "third".to_owned(),
                    behavior: SendBehavior::Interrupt,
                }),
            )
            .await
            .expect("second interrupt is bounded")
            .expect("interrupt second"),
            SendOutcome::InterruptedAndSent
        );
        h.wait_state(&agent.id, AgentState::Idle, Duration::from_secs(3))
            .await;
        h.manager.shutdown_all(EVENT_WAIT).await;
        assert_eq!(
            content_history(&h, &agent.id),
            [
                "user first",
                "turn started",
                "idle",
                "user next",
                "turn started",
                "interrupted second text",
                "user third",
                "turn started",
                "next text",
                "idle",
            ]
        );
    }
}

#[tokio::test]
async fn claude_interrupt_content_order_after_response() {
    let dir = tempdir().expect("tempdir");
    let assistant = assistant_step(json!([
        {"type": "text", "text": "interrupted text"},
        {"type": "tool_use", "id": "tool", "name": "TestTool", "input": {}}
    ]));
    let tool_result = json!({"send": {"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "tool", "content": "interrupted tool result"}
    ]}}});
    let error = json!({"send": {"type": "assistant", "is_api_error_message": true, "message": {
        "content": [{"type": "text", "text": "interrupted error"}]
    }}});
    let path = interrupt_order_scenario(
        &dir,
        "",
        &format!(
            "{}\n{assistant}\n{tool_result}\n{error}\n{INTERRUPTED_RESULT}",
            r#"{"sleep_ms":50}"#
        ),
        "",
    );
    let events = interrupt_history(&path, None).await;
    assert_eq!(
        events,
        [
            "user first",
            "turn started",
            "interrupted text",
            "TestTool",
            "interrupted tool result",
            "interrupted error",
            "idle",
            "user next",
            "turn started",
            "next text",
            "idle"
        ]
    );
}

#[tokio::test]
async fn claude_interrupt_content_order_full_channel() {
    let dir = tempdir().expect("tempdir");
    let count = EVENT_CHANNEL_CAPACITY + EVENT_BACKLOG_LIMIT;
    let before = assistant_step(burst_blocks(0..count));
    let after = format!("{}\n{INTERRUPTED_RESULT}", text_step("interrupted text"));
    let path = interrupt_order_scenario(&dir, &before, &after, "");
    let events = interrupt_history(&path, None).await;
    let mut expected = vec!["user first".to_owned(), "turn started".to_owned()];
    expected.extend((0..count).map(|index| format!("chunk {index}")));
    expected.extend(
        [
            "interrupted text",
            "idle",
            "user next",
            "turn started",
            "next text",
            "idle",
        ]
        .map(str::to_owned),
    );
    let first_difference = events.iter().zip(&expected).position(|(a, b)| a != b);
    assert_eq!(
        first_difference, None,
        "text crossed the interrupt boundary"
    );
    assert_eq!(events.len(), expected.len());
}

#[tokio::test]
async fn claude_interrupt_content_order_for_replacement() {
    let dir = tempdir().expect("tempdir");
    let path = interrupt_order_scenario(
        &dir,
        "",
        &format!(
            "{}\n{}\n{INTERRUPTED_RESULT}",
            r#"{"sleep_ms":50}"#,
            text_step("interrupted text")
        ),
        "",
    );
    for behavior in [SendBehavior::Interrupt, SendBehavior::Steer] {
        assert_eq!(
            interrupt_history(&path, Some(behavior)).await,
            [
                "user first",
                "turn started",
                "interrupted text",
                "user next",
                "turn started",
                "next text",
                "idle"
            ]
        );
    }
}

#[tokio::test]
async fn claude_interrupt_content_order_drops_late_text_without_result() {
    let dir = tempdir().expect("tempdir");
    let path = interrupt_order_scenario(&dir, "", &text_step("in time"), &text_step("too late"));
    assert_eq!(
        interrupt_history(&path, None).await,
        [
            "user first",
            "turn started",
            "in time",
            "idle",
            "user next",
            "turn started",
            "next text",
            "idle"
        ]
    );
}

#[tokio::test]
async fn claude_interrupt_keeps_late_permission_mode_change() {
    let dir = tempdir().expect("tempdir");
    // The interrupted turn never sends a result. The replacement prompt
    // reaches the fake only after the actor's interrupt has returned.
    let late = format!(
        "{}\n{}",
        text_step("too late"),
        r#"{"send":{"type":"system","subtype":"status","permissionMode":"plan"}}"#
    );
    let path = interrupt_order_scenario(&dir, "", "", &late);
    assert_eq!(
        interrupt_history(&path, None).await,
        [
            "user first",
            "turn started",
            "idle",
            "user next",
            "turn started",
            "mode plan",
            "next text",
            "idle",
        ]
    );
}

#[tokio::test]
async fn claude_interrupt_content_order_when_first_turn_never_started() {
    let dir = tempdir().expect("tempdir");
    let path = expanded_scenario(
        &dir,
        "interrupt_before_init",
        &[(r#"["__STILL_QUEUED__"]"#, "[]")],
    );
    let adapter = fake_adapter_at(&path);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user("first").await.expect("send first");
    let outcome = timeout(Duration::from_secs(5), session.interrupt())
        .await
        .expect("bounded interrupt");
    assert!(matches!(outcome, Err(ProviderError::AmbiguousTurn)));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_interrupt_content_order_when_empty_receipt_precedes_old_init() {
    let dir = tempdir().expect("tempdir");
    let old_turn = format!(
        "{}\n{}\n{}\n{INTERRUPTED_RESULT}",
        r#"{"sleep_ms":100}"#,
        r#"{"send":{"type":"system","subtype":"init","session_id":"session"}}"#,
        text_step("old text")
    );
    let path = expanded_scenario(
        &dir,
        "interrupt_before_init",
        &[
            (r#"["__STILL_QUEUED__"]"#, "[]"),
            ("// __AFTER_RESPONSE__", &old_turn),
        ],
    );
    assert_eq!(
        interrupt_before_init_events(&dir, &path, &[session_started("session"), text("old text")],)
            .await,
        [
            session_started("session"),
            text("next text"),
            ProviderEvent::TurnCompleted {
                turn_id: None,
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded
            },
        ]
    );
}

#[tokio::test]
async fn claude_interrupt_content_order_when_first_prompt_stays_queued() {
    let dir = tempdir().expect("tempdir");
    let old = format!(
        "{}\n{}\n{INTERRUPTED_RESULT}",
        r#"{"send":{"type":"system","subtype":"init","session_id":"session"}}"#,
        text_step("old text")
    );
    let path = expanded_scenario(
        &dir,
        "interrupt_before_init",
        &[
            ("__STILL_QUEUED__", "${first_uuid}"),
            ("// __SURVIVING_PROMPT__", &old),
        ],
    );
    assert_eq!(
        interrupt_before_init_events(&dir, &path, &[]).await,
        [
            session_started("session"),
            session_started("session"),
            text("next text"),
            ProviderEvent::TurnCompleted {
                turn_id: None,
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded
            },
        ]
    );
}

#[tokio::test]
async fn claude_interrupt_queued_prompt_after_grace_preserves_replacement() {
    let dir = tempdir().expect("tempdir");
    let events =
        interrupt_before_init_events(&dir, &scenario("interrupt_queued_prompt_after_grace"), &[])
            .await;
    assert_eq!(
        events,
        [
            session_started("session"),
            session_started("session"),
            text("next text"),
            ProviderEvent::TurnCompleted {
                turn_id: None,
                usage: None,
                outcome: dgc_protocol::event::TurnOutcome::Succeeded
            },
        ],
        "the old aborted result must not complete the replacement turn"
    );
}

#[tokio::test]
async fn claude_interrupt_receipt_without_queue_does_not_skip_unstarted_prompt() {
    let dir = tempdir().expect("tempdir");
    let path = expanded_scenario(
        &dir,
        "interrupt_queued_prompt_after_grace",
        &[(r#"{"still_queued":"${queued}"}"#, "{}")],
    );
    let adapter = fake_adapter_at(&path);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user("first").await.expect("send first");
    let outcome = timeout(Duration::from_secs(5), session.interrupt())
        .await
        .expect("bounded interrupt");
    assert!(matches!(outcome, Err(ProviderError::AmbiguousTurn)));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn claude_resume_startup_failure_returns_spawn_error() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("resume_startup_failure");
    let result = timeout(
        EVENT_WAIT,
        adapter.start(spec(&dir, Some("haiku"), Some(RESUME_SESSION))),
    )
    .await
    .expect("startup is bounded");
    match result {
        Err(ProviderError::Spawn(message)) => {
            assert!(message.contains("No conversation found with session ID"));
        }
        Err(error) => panic!("expected a startup Spawn error, got {error}"),
        Ok(session) => {
            shutdown_quietly(session).await;
            panic!("startup succeeded despite missing resume target");
        }
    }
}

async fn interrupt_before_init_events(
    dir: &TempDir,
    path: &Path,
    expected_before_next: &[ProviderEvent],
) -> Vec<ProviderEvent> {
    let adapter = fake_adapter_at(path);
    let mut session = start(&adapter, spec(dir, None, None)).await;
    session.send_user("first").await.expect("send first");
    timeout(Duration::from_secs(5), session.interrupt())
        .await
        .expect("interrupt is bounded")
        .expect("interrupt");
    assert_eq!(session.drain_interrupt_events(), expected_before_next);
    session.send_user("next").await.expect("send next");
    let events = turn_events(&mut session).await;
    shutdown_quietly(session).await;
    events
}

#[tokio::test]
async fn claude_interrupt_drops_buffered_cancelled_permission() {
    let h = Harness::new(PermissionDuringInterruptAdapter(fake_adapter(
        "interrupt_buffered_permission",
    )));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(None, "first").await;
    wait_for_state_event(&mut live, AgentState::WaitingPermission).await;

    let result = h.manager.interrupt(&agent.id).await;
    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;
    assert!(
        result
            .expect_err("fake rejects the interrupt")
            .to_string()
            .contains("interrupt request failed")
    );
    assert_eq!(h.error_messages(&agent.id), ["interrupt_failed"]);
    assert!(
        h.manager
            .pending_permissions(Some(agent.id.clone()))
            .is_empty()
    );
    let events = h.events(&agent.id);
    let requested: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EventKind::PermissionRequested { permission } => Some(permission.summary.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        requested,
        ["Bash: echo visible"],
        "cancelled permission reached the actor"
    );
}

#[tokio::test]
async fn claude_records_permission_mode_change() {
    let h = Harness::new(fake_adapter("enter_plan_mode_relayed"));
    let agent = h.create(None, "Enter plan mode, then use Bash.").await;
    h.wait_state(&agent.id, AgentState::WaitingPermission, EVENT_WAIT)
        .await;
    let pending = h.manager.pending_permissions(Some(agent.id.clone()));
    let [permission] = pending.as_slice() else {
        panic!("expected one Bash permission: {pending:?}");
    };
    assert_eq!(permission.kind, PermissionKind::Command);
    assert_eq!(permission.summary, "Bash: python3 -c 'print(6*7)'");
    h.manager
        .respond_permission(PermissionRespondParams {
            id: permission.id.clone(),
            decision: Decision::Deny,
            answers: None,
            message: None,
        })
        .await
        .expect("deny Bash");
    h.wait_state(&agent.id, AgentState::Idle, EVENT_WAIT).await;
    h.manager.shutdown_all(EVENT_WAIT).await;

    let events = h.events(&agent.id);
    assert!(
        events.contains(&EventKind::PermissionResolved {
            id: permission.id.clone(),
            resolution: Resolution::Decided(Decision::Deny),
        }),
        "{events:?}"
    );
    assert!(
        events.contains(&EventKind::AssistantText {
            text: "denied".to_owned(),
            final_: true,
        }),
        "{events:?}"
    );
    let recorded: Vec<Value> = events.iter().map(|kind| json!(kind)).collect();
    let relevant: Vec<&Value> = recorded
        .iter()
        .filter(|kind| {
            matches!(
                kind["type"].as_str(),
                Some("permission_mode_changed" | "permission_requested")
            )
        })
        .collect();
    let [mode, request] = relevant.as_slice() else {
        panic!("expected a mode change followed by one Bash permission: {relevant:?}");
    };
    assert_eq!(
        **mode,
        json!({"type":"permission_mode_changed", "mode":"plan", "auto_approve":false})
    );
    assert_eq!(request["permission"]["id"], json!(permission.id));
}

#[tokio::test]
async fn claude_manager_simple_turn() {
    let h = Harness::new(fake_adapter("simple_turn"));
    let agent = h
        .create(Some("haiku"), "Reply with exactly the word: pong")
        .await;
    let idle = h.wait_state(&agent.id, AgentState::Idle, EVENT_WAIT).await;
    assert_eq!(
        idle.provider_session_id.as_deref(),
        Some("a8b19be3-3df1-4ce8-8371-d551a1ec21dd")
    );
    assert_eq!(idle.last_error, None);
    let events = h.events(&agent.id);
    assert!(
        !events
            .iter()
            .any(|kind| matches!(kind, EventKind::RateLimited { .. })),
        "{events:?}"
    );
    assert!(
        events.contains(&EventKind::AssistantText {
            text: "pong".to_owned(),
            final_: true,
        }),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|kind| matches!(kind, EventKind::TurnCompleted { .. })),
        "{events:?}"
    );
    assert!(h.error_messages(&agent.id).is_empty(), "{events:?}");

    let archived = timeout(EVENT_WAIT, h.manager.archive(&agent.id))
        .await
        .expect("archive did not finish")
        .expect("archive");
    assert_eq!(archived.state, AgentState::Archived);
}

#[tokio::test]
async fn claude_missing_binary_fails_agent() {
    let h = Harness::new(ClaudeAdapter::new(PathBuf::from(
        "/nonexistent/dgc-test/claude",
    )));
    let agent = h.create(None, "hello").await;
    let failed = h
        .wait_state(&agent.id, AgentState::Failed, Duration::from_secs(5))
        .await;
    let last_error = failed.last_error.expect("last_error");
    assert!(
        last_error.contains("failed to start provider"),
        "{last_error}"
    );
    assert!(!h.error_messages(&agent.id).is_empty());
}

#[tokio::test]
async fn claude_login_error_surfaces_stderr_tail() {
    let h = Harness::new(fake_adapter("login_error"));
    let agent = h.create(None, "hello").await;
    let failed = h
        .wait_state(&agent.id, AgentState::Failed, Duration::from_secs(5))
        .await;
    let last_error = failed.last_error.expect("last_error");
    assert!(last_error.contains("Not logged in"), "{last_error}");
    let errors = h.error_messages(&agent.id);
    assert!(
        errors.iter().any(|m| m.contains("Not logged in")),
        "{errors:?}"
    );
}

#[tokio::test]
async fn ledger_real_actor_binds_fake_provider_to_reserved_turn() {
    use dgc_protocol::event::TurnOutcome;
    use dgc_protocol::run::AttemptState;
    let h = Harness::new(fake_adapter("simple_turn"));
    let params = AgentCreateParams {
        workspace_id: h.workspace.id.clone(),
        title: "ledger".into(),
        provider: Some(ProviderKind::Claude),
        profile: None,
        model: Some("haiku".into()),
        mode: None,
        initial_prompt: "Reply with exactly the word: pong".into(),
        labels: BTreeMap::new(),
        parent_id: None,
        mcp: false,
    };
    let run = h
        .manager
        .reserve_run("lost-response", vec![params.clone()])
        .unwrap();
    let attempt = h.manager.run_record(&run).unwrap().tasks[0].attempts[0].clone();
    let agent = h.manager.launch_attempt(&run, &attempt.id).await.unwrap();
    h.wait_state(&agent, AgentState::Stopped, EVENT_WAIT).await;
    assert_eq!(agent, attempt.agent_id);
    let record = h.manager.run_record(&run).unwrap();
    let final_attempt = &record.tasks[0].attempts[0];
    assert_eq!(
        final_attempt.state,
        AttemptState::Finished {
            outcome: TurnOutcome::Succeeded
        }
    );
    assert!(final_attempt.stop_confirmed);
    assert_eq!(
        h.manager
            .reserve_run("lost-response", vec![params])
            .unwrap(),
        run
    );
    assert_eq!(
        h.manager.launch_attempt(&run, &attempt.id).await.unwrap(),
        agent
    );
    let events = h
        .manager
        .events_page(&AgentEventsParams {
            agent_id: agent,
            since_seq: 0,
            limit: 100,
            tail: None,
        })
        .unwrap();
    let boundaries: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                EventKind::TurnStarted | EventKind::TurnCompleted { .. }
            )
        })
        .collect();
    assert_eq!(boundaries.len(), 2);
    assert!(
        boundaries
            .iter()
            .all(|e| e.turn_id.as_ref() == Some(&attempt.turn_id))
    );
    assert!(matches!(
        boundaries[1].kind,
        EventKind::TurnCompleted {
            outcome: TurnOutcome::Succeeded,
            ..
        }
    ));
}
