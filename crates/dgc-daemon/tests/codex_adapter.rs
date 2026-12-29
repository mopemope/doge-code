//! CodexAdapter driven against `dgc-fake-provider` replaying scenarios that
//! were converted from real codex-cli 0.172.0 recordings
//! (`tests/fixtures/codex/scenarios/`; synthetic ones say so in their header).
//! The fake checks every line the adapter writes and its argv; a mismatch makes
//! it exit 3 (timeout: 4), which the tests see as an unexpected `Exited`
//! carrying the fake's stderr.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dgc_daemon::agent::AgentManager;
use dgc_daemon::config::DaemonConfig;
use dgc_daemon::handlers;
use dgc_daemon::paths::DaemonPaths;
use dgc_daemon::provider::codex::{CodexAdapter, EVENT_CHANNEL_CAPACITY};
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
    Agent, AgentState, Decision, Isolation, PermissionKind, ProviderKind, Resolution, SendBehavior,
    SendOutcome, Workspace, WorkspaceState,
};
use dgc_protocol::rpc::NOT_FOUND;
use dgc_protocol::{MAX_PERMISSION_RAW_BYTES, MAX_SUMMARY_BYTES};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

#[path = "support/provider_args.rs"]
mod provider_args;
use provider_args::{capture_args, read_args};
#[path = "support/provider_events.rs"]
mod provider_events;
use provider_events::{assert_no_rate_limited, rate_limited_details};

/// Longer than the fake's own 10 s wait, so a stuck exchange shows up as the
/// fake's timeout exit (with its stderr) rather than a bare test timeout.
const EVENT_WAIT: Duration = Duration::from_secs(15);
const MODEL: &str = "gpt-6-luna";

fn scenario(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex/scenarios")
        .join(format!("{name}.jsonl"))
}

fn fake_adapter(name: &str) -> CodexAdapter {
    CodexAdapter::with_program(
        PathBuf::from(env!("CARGO_BIN_EXE_dgc-fake-provider")),
        vec![scenario(name).display().to_string()],
    )
}

fn spec(dir: &TempDir, mode: Option<&str>, resume: Option<&str>) -> AgentSpec {
    AgentSpec {
        effort: None,
        agent_id: AgentId::generate(),
        cwd: dir.path().to_path_buf(),
        model: Some(MODEL.to_owned()),
        mode: mode.map(str::to_owned),
        resume_session_id: resume.map(str::to_owned),
        mcp: None,
    }
}

async fn launch_args(dir: &TempDir, mcp: Option<McpLaunch>) -> Vec<String> {
    launch_args_in_mode(dir, mcp, None).await
}

async fn launch_args_in_mode(
    dir: &TempDir,
    mcp: Option<McpLaunch>,
    mode: Option<&str>,
) -> Vec<String> {
    let capture = dir.path().join("codex.argv");
    let fixture = if mode == Some("full-access") {
        "mcp_launch_full_access"
    } else {
        "simple_turn"
    };
    let (program, prefix) = capture_args(&capture, &scenario(fixture));
    let adapter = CodexAdapter::with_program(program, prefix);
    let session = start(
        &adapter,
        AgentSpec {
            mcp,
            ..spec(dir, mode, None)
        },
    )
    .await;
    shutdown_quietly(session).await;
    read_args(&capture)
}

#[tokio::test]
async fn codex_launch_args_include_mcp_overrides_only_when_enabled() {
    let dir = tempdir().expect("tempdir");
    let command = dir.path().join("dgc \"bin\" \\ path");
    let args = vec![
        "mcp".to_owned(),
        "--agent".to_owned(),
        "test-agent".to_owned(),
    ];
    let state_root = "/tmp/dgc state\nwith a newline\u{7f}";
    let mcp = McpLaunch {
        command: command.clone(),
        args: args.clone(),
        env: vec![
            ("HOME".to_owned(), "/tmp/dgc home".to_owned()),
            ("DGC_STATE_ROOT".to_owned(), state_root.to_owned()),
        ],
    };
    let required = json!({
        "mcp_servers": {"dgc": {"command": command, "args": args,
                               "env": {"HOME": "/tmp/dgc home", "DGC_STATE_ROOT": state_root},
                               "tool_timeout_sec": 360, "required": true}}
    });
    let mut prompted = required.clone();
    prompted["mcp_servers"]["dgc"]["default_tools_approval_mode"] = json!("prompt");
    for (mode, expected) in [(None, prompted), (Some("full-access"), required)] {
        let argv = launch_args_in_mode(&dir, Some(mcp.clone()), mode).await;
        let (app_server, overrides) = argv.split_last().expect("app-server argument");
        assert_eq!(app_server, "app-server");
        let (pairs, remainder) = overrides.as_chunks::<2>();
        assert!(remainder.is_empty(), "{argv:?}");
        let mut settings = String::new();
        for pair in pairs {
            assert_eq!(pair[0], "-c");
            assert!(pair[1].starts_with("mcp_servers.dgc."), "{pair:?}");
            settings.push_str(&pair[1]);
            settings.push('\n');
        }
        let parsed: toml::Value = toml::from_str(&settings).expect("inline MCP TOML");
        assert_eq!(
            serde_json::to_value(parsed).expect("MCP settings"),
            expected
        );
    }
    assert_eq!(launch_args(&dir, None).await, ["app-server"]);
}

#[tokio::test]
async fn agents_without_mcp_keep_their_launch_args() {
    let dir = tempdir().expect("tempdir");
    assert_eq!(launch_args(&dir, None).await, ["app-server"]);
}

async fn start(adapter: &CodexAdapter, spec: AgentSpec) -> Box<dyn ProviderSession> {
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

/// Events up to and including the first one matching `done`.
async fn events_until(
    session: &mut Box<dyn ProviderSession>,
    done: impl Fn(&ProviderEvent) -> bool,
) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    loop {
        let event = next_event(session).await;
        let last = done(&event);
        events.push(event);
        if last {
            return events;
        }
    }
}

/// Events up to and including the next `TurnCompleted`.
async fn turn_events(session: &mut Box<dyn ProviderSession>) -> Vec<ProviderEvent> {
    events_until(session, |e| {
        matches!(e, ProviderEvent::TurnCompleted { .. })
    })
    .await
}

/// Events up to and including the next `PermissionRequested`.
async fn until_permission(session: &mut Box<dyn ProviderSession>) -> Vec<ProviderEvent> {
    events_until(session, |e| {
        matches!(e, ProviderEvent::PermissionRequested { .. })
    })
    .await
}

fn session_started(id: &str) -> ProviderEvent {
    ProviderEvent::SessionStarted {
        session_id: id.to_owned(),
    }
}

fn text(text: &str, final_: bool) -> ProviderEvent {
    ProviderEvent::Event(EventKind::AssistantText {
        text: text.to_owned(),
        final_,
    })
}

/// `usage.total.totalTokens` of a `TurnCompleted`.
fn usage_total_tokens(event: &ProviderEvent) -> u64 {
    match event {
        ProviderEvent::TurnCompleted {
            turn_id: None,
            usage: Some(usage),
            outcome: dgc_protocol::event::TurnOutcome::Succeeded,
        } => usage["total"]["totalTokens"]
            .as_u64()
            .expect("usage.total.totalTokens"),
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
fn codex_validate_mode() {
    let adapter = CodexAdapter::new(PathBuf::from("codex"));
    assert_eq!(adapter.kind(), ProviderKind::Codex);
    assert_eq!(adapter.validate_mode(None), Ok(false));
    for mode in ["read-only", "workspace-write", "untrusted"] {
        assert_eq!(adapter.validate_mode(Some(mode)), Ok(false), "{mode}");
    }
    assert_eq!(adapter.validate_mode(Some("full-access")), Ok(true));
    for mode in [
        "",
        "never",
        "danger-full-access",
        "bypassPermissions",
        "READ-ONLY",
    ] {
        assert!(adapter.validate_mode(Some(mode)).is_err(), "{mode}");
    }
}

const SIMPLE_THREAD: &str = "01a211f1-bc33-7f61-8c4c-87addf26aa23";
const PONG: &str = "Reply with exactly the word: pong";

#[tokio::test]
async fn codex_simple_turn() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("simple_turn");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0], session_started(SIMPLE_THREAD));
    assert_eq!(events[1], text("pong", true));
    assert_eq!(usage_total_tokens(&events[2]), 23806);
    shutdown_quietly(session).await;
}

/// Routine `account/rateLimits/updated` notifications (sent with every model
/// reply, `rateLimitReachedType: null`) are not a reached limit: no
/// `RateLimited` event comes out of a turn that carried one.
#[tokio::test]
async fn codex_rate_limit_event_routine_update_is_dropped() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("simple_turn");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    shutdown_quietly(session).await;
}

async fn rate_limit_turns(name: &str, count: usize) -> Vec<Vec<ProviderEvent>> {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter(name);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    let mut turns = Vec::new();
    for _ in 0..count {
        session.send_user(PONG).await.expect("send_user");
        turns.push(turn_events(&mut session).await);
    }
    shutdown_quietly(session).await;
    turns
}

#[tokio::test]
async fn codex_usage_limit_error_emits_rate_limited() {
    let turns = rate_limit_turns("rate_limited_error", 3).await;
    for (turn, reason) in [
        (&turns[0], "usageLimitExceeded"),
        (&turns[2], "rateLimitExceeded"),
    ] {
        assert_eq!(
            rate_limited_details(turn),
            [&json!({"provider": "codex", "reason": reason})]
        );
        assert!(
            turn.iter()
                .any(|event| matches!(event, ProviderEvent::Event(EventKind::Error { .. }))),
            "{turn:?}"
        );
    }
}

#[tokio::test]
async fn codex_retried_limit_errors_are_ignored() {
    let turns = rate_limit_turns("rate_limited_error", 3).await;
    assert_no_rate_limited(&turns[1]);
    assert!(
        !turns[1]
            .iter()
            .any(|event| matches!(event, ProviderEvent::Event(EventKind::Error { .. }))),
        "{:?}",
        turns[1]
    );
}

#[tokio::test]
async fn codex_rate_limit_reached_type_emits_rate_limited() {
    let turns = rate_limit_turns("rate_limited_snapshot", 4).await;
    let details = rate_limited_details(&turns[0]);
    let detail = details
        .first()
        .expect("reached limit event with a reset time");
    assert_eq!(detail["reason"], "rate_limit_reached");
    assert_eq!(detail["resets_at"], 1700007200);
}

#[tokio::test]
async fn codex_reset_time_prefers_blocked_windows() {
    let turns = rate_limit_turns("rate_limited_snapshot", 4).await;
    let details = rate_limited_details(&turns[0]);
    assert_eq!(details[0]["resets_at"], 1700007200);

    // The blocked window without a reset time still takes precedence.
    assert_eq!(
        rate_limited_details(&turns[1]),
        [&json!({"provider": "codex", "reason": "workspace_owner_usage_limit_reached"})]
    );
    // When neither window is blocked, use the earliest overall.
    let details = rate_limited_details(&turns[3]);
    assert_eq!(details[0]["resets_at"], 1700003600);
}

#[tokio::test]
async fn codex_snapshot_reason_is_bounded_safe_token() {
    let turns = rate_limit_turns("rate_limited_snapshot", 4).await;
    let details = rate_limited_details(&turns[3]);
    assert_eq!(
        details[0]["reason"],
        "A_z_9______0123456789abcdefghijklmnopqrstuvwxyz_"
    );
}

#[tokio::test]
async fn codex_null_reached_type_is_ignored() {
    let turns = rate_limit_turns("rate_limited_snapshot", 4).await;
    assert_no_rate_limited(&turns[2]);
}

#[tokio::test]
async fn rate_limited_is_emitted_once_per_turn() {
    let turns = rate_limit_turns("rate_limited_snapshot", 4).await;
    for turn in &turns[..2] {
        assert_eq!(rate_limited_details(turn).len(), 1, "{turn:?}");
    }
}

#[tokio::test]
async fn rate_limited_detail_carries_no_account_data() {
    let turns = rate_limit_turns("rate_limited_snapshot", 4).await;
    assert_eq!(
        rate_limited_details(&turns[0]).first().copied(),
        Some(&json!({
            "provider": "codex", "reason": "rate_limit_reached", "resets_at": 1700007200
        }))
    );
}

/// With no turn running, steer returns false and neither steer nor interrupt
/// writes anything: the fake expects turn/start next and would reject a
/// stray turn/steer or turn/interrupt.
#[tokio::test]
async fn codex_steer_without_active_turn_returns_false() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("simple_turn");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    assert!(!session.steer("ignored").await.expect("steer"));
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events[1], text("pong", true), "{events:?}");
    // The turn has ended: steering is refused again.
    assert!(!session.steer("ignored").await.expect("steer"));
    shutdown_quietly(session).await;
}

const TOUCH: &str = "Run the shell command `touch hello.txt` in the current directory, then reply with the single word done.";

#[tokio::test]
async fn codex_command_approval_accept() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("command_approval_accept");
    let mut session = start(&adapter, spec(&dir, Some("untrusted"), None)).await;
    session.send_user(TOUCH).await.expect("send_user");

    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        session_started("01a211f2-3872-7012-b4c1-2f886e8c2d11")
    );
    assert_eq!(
        events[1],
        ProviderEvent::Event(EventKind::tool_call(
            "commandExecution",
            "/usr/bin/bash -lc 'touch hello.txt'"
        ))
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
    assert_eq!(provider_request_id, "0");
    assert_eq!(*kind, PermissionKind::Command);
    assert!(summary.contains("touch hello.txt"), "{summary}");
    assert_eq!(raw["itemId"], "exec-7acfc6ea-b6be-498a-873b-32294f48186e");

    // The scenario expects {"id":0,"result":{"decision":"accept"}}.
    session
        .respond_permission(provider_request_id, Decision::Allow.into())
        .await
        .expect("respond");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        ProviderEvent::Event(EventKind::tool_result("completed (exit 0)", false))
    );
    assert_eq!(events[1], text("done", true));
    assert_eq!(usage_total_tokens(&events[2]), 42991);
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_file_change_decline() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("file_change_decline");
    let mut session = start(&adapter, spec(&dir, Some("read-only"), None)).await;
    session
        .send_user(
            "Use your file editing tool (apply_patch) to create a file named hello.txt \
             containing the text hi. Do not use shell commands. If the change is declined, \
             reply with the single word declined and stop.",
        )
        .await
        .expect("send_user");

    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[1],
        ProviderEvent::Event(EventKind::tool_call(
            "fileChange",
            "add /WORKSPACE/hello.txt"
        ))
    );
    let ProviderEvent::PermissionRequested {
        provider_request_id,
        kind,
        summary,
        ..
    } = &events[2]
    else {
        panic!("expected PermissionRequested, got {:?}", events[2]);
    };
    assert_eq!(*kind, PermissionKind::FileChange);
    // The diff is not in the request; the summary comes from item/started.
    assert!(summary.contains("/WORKSPACE/hello.txt"), "{summary}");

    // No availableDecisions on file changes: Deny → `decline`.
    session
        .respond_permission(provider_request_id, Decision::Deny.into())
        .await
        .expect("respond");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(
        events[0],
        ProviderEvent::Event(EventKind::tool_result("declined", true))
    );
    assert_eq!(events[1], text("declined", true));
    assert!(matches!(events[2], ProviderEvent::TurnCompleted { .. }));
    // An unknown request id is a protocol error, and nothing is written.
    assert!(
        session
            .respond_permission("no-such-request", Decision::Allow.into())
            .await
            .is_err()
    );
    shutdown_quietly(session).await;
}

const STORY: &str = "Write a 1500-word story about a dog who learns to sail. Plain text, no tools.";
const STORY_START: &str = "Mara had never been farther from shore than the end of the pier.";

#[tokio::test]
async fn codex_interrupt_uses_turn_id() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(STORY).await.expect("send_user");
    // The scenario expects turn/interrupt with the recorded turn id.
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");

    // The interrupted turn's turn/completed (status interrupted) arrives after
    // the response and is dropped. The partial message never completed and is
    // flushed as non-final text when the interrupt is answered.
    let mut events = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_millis(500), session.events().recv()).await {
        events.push(event);
    }
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(
        events[0],
        session_started("01a211f2-a71f-75e3-8a25-56d053ab0126")
    );
    let ProviderEvent::Event(EventKind::AssistantText { text, final_ }) = &events[1] else {
        panic!("expected AssistantText, got {:?}", events[1]);
    };
    assert!(!final_);
    assert!(text.starts_with(STORY_START), "{text}");
    assert_eq!(text.len(), 332);
    shutdown_quietly(session).await;
}

/// Synthetic: the interrupted turn's turn/completed arrives only after the
/// next turn has started. It is matched by turn id, so it is dropped while
/// the next turn's turn/completed is delivered.
#[tokio::test]
async fn codex_interrupt_suppresses_only_that_turn() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt_then_next_turn");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(STORY).await.expect("send_user");
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    let completed: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, ProviderEvent::TurnCompleted { .. }))
        .collect();
    assert_eq!(completed.len(), 1, "{events:?}");
    assert_eq!(usage_total_tokens(completed[0]), 23806);
    assert_eq!(events[events.len() - 2], text("pong", true), "{events:?}");
    shutdown_quietly(session).await;
}

/// Synthetic: an approval pending at interrupt is answered `cancel` before
/// turn/interrupt is sent, counts as cancelled (answering it later fails),
/// and the interrupted turn's turn/completed is dropped.
#[tokio::test]
async fn codex_interrupt_cancels_pending_approval() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("interrupt_cancels_pending_approval");
    let mut session = start(&adapter, spec(&dir, Some("untrusted"), None)).await;
    session.send_user(TOUCH).await.expect("send_user");
    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    let Some(ProviderEvent::PermissionRequested {
        provider_request_id,
        ..
    }) = events.last()
    else {
        panic!("expected PermissionRequested, got {events:?}");
    };
    let request_id = provider_request_id.clone();
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    assert!(
        session
            .respond_permission(&request_id, Decision::Allow.into())
            .await
            .is_err()
    );
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0], text("pong", true));
    assert_eq!(usage_total_tokens(&events[1]), 23806);
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_steer_uses_expected_turn_id() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("steer");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session
        .send_user(
            "Write a numbered list of 40 different fruits, one per line. Plain text, no tools.",
        )
        .await
        .expect("send_user");
    // The scenario expects turn/steer with expectedTurnId = the running turn.
    let steered = timeout(
        EVENT_WAIT,
        session.steer(
            "Change of plan: stop the list now and just reply with the single word steered.",
        ),
    )
    .await
    .expect("steer did not finish")
    .expect("steer");
    assert!(steered);

    // The steered-away message never gets item/completed: it is flushed as
    // non-final text when the next message starts, and does not leak into it.
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(
        events[0],
        session_started("01a211f2-d8ae-7202-9b8f-f918f0c86ea6")
    );
    assert_eq!(
        events[1],
        text("1. Apple\n2. Apricot\n3. Avocado\n4. Banana", false)
    );
    assert_eq!(events[2], text("steered", true));
    assert_eq!(usage_total_tokens(&events[3]), 47692);
    shutdown_quietly(session).await;
}

const STEER_TEXT: &str =
    "Change of plan: stop the list now and just reply with the single word steered.";

/// Synthetic: Codex rejects the steer with -32600 "no active turn to steer"
/// before the turn's turn/completed has arrived. That is "cannot steer"
/// (`Ok(false)`), not a failure. The manager's fallback then interrupts (also
/// answered -32600) and starts the text as a new turn; the first turn's late
/// turn/completed is dropped.
#[tokio::test]
async fn codex_steer_rejected_on_ended_turn_returns_false() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("steer_rejected_turn_ended");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let steered = timeout(EVENT_WAIT, session.steer(STEER_TEXT))
        .await
        .expect("steer did not finish")
        .expect("steer");
    assert!(!steered);
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    session.send_user(STEER_TEXT).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0], session_started(SIMPLE_THREAD));
    assert_eq!(events[1], text("pong", true));
    assert_eq!(usage_total_tokens(&events[2]), 23806);
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_resume_calls_thread_resume() {
    let dir = tempdir().expect("tempdir");
    let thread = "01a211f3-13c3-7ca1-94f9-426849436da7";
    // The scenario expects thread/resume {threadId, model, excludeTurns: true,
    // approvalPolicy: "on-request", sandbox: "workspace-write"}: the default
    // mode's policy is sent even though no mode was given.
    let adapter = fake_adapter("resume");
    let mut session = start(&adapter, spec(&dir, None, Some(thread))).await;
    session
        .send_user("What was the code word? Reply with just the word.")
        .await
        .expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0], session_started(thread));
    assert_eq!(events[1], text("BLUEFISH", true));
    let ProviderEvent::TurnCompleted {
        turn_id: None,
        usage: Some(usage),
        outcome: dgc_protocol::event::TurnOutcome::Succeeded,
    } = &events[2]
    else {
        panic!("expected TurnCompleted with usage, got {:?}", events[2]);
    };
    assert_eq!(usage["last"]["outputTokens"], Value::from(7));
    shutdown_quietly(session).await;
}

/// Synthetic: a server request dgc does not handle is answered with a
/// JSON-RPC error -32601 (checked by the fake) and reported as an `Error`.
#[tokio::test]
async fn codex_unknown_server_request_is_rejected() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("unknown_server_request");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 4, "{events:?}");
    let ProviderEvent::Event(EventKind::Error { message }) = &events[1] else {
        panic!("expected Error, got {:?}", events[1]);
    };
    assert!(message.contains("item/tool/requestUserInput"), "{message}");
    assert_eq!(events[2], text("pong", true));
    assert!(matches!(events[3], ProviderEvent::TurnCompleted { .. }));
    shutdown_quietly(session).await;
}

async fn elicitation_approval(session: &mut Box<dyn ProviderSession>) -> ProviderEvent {
    let mut events = events_until(session, |event| {
        matches!(
            event,
            ProviderEvent::PermissionRequested { .. }
                | ProviderEvent::Event(EventKind::Error { .. })
        )
    })
    .await;
    let approval = events.pop().expect("approval or error");
    assert!(
        matches!(approval, ProviderEvent::PermissionRequested { .. }),
        "expected MCP tool approval, got {approval:?}"
    );
    approval
}

#[tokio::test]
async fn codex_mcp_elicitation_is_relayed_as_permission() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("mcp_elicitation_decisions");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    for (id, summary, tool, decision) in [
        (
            "0",
            r#"dgc: create_agent {"prompt":"Reply OK."}"#,
            "create_agent",
            Decision::Allow,
        ),
        (
            r#""other-request""#,
            r#"calendar: create_event {"title":"Test event"}"#,
            "create_event",
            Decision::Deny,
        ),
    ] {
        let ProviderEvent::PermissionRequested {
            provider_request_id,
            kind,
            summary: actual,
            raw,
            ..
        } = elicitation_approval(&mut session).await
        else {
            unreachable!("elicitation_approval requires PermissionRequested");
        };
        assert_eq!(provider_request_id, id);
        assert_eq!(kind, PermissionKind::Tool);
        assert_eq!(actual, summary);
        assert_eq!(raw["_meta"]["tool_name"], tool);
        session
            .respond_permission(id, decision.into())
            .await
            .expect("respond");
    }
    let events = turn_events(&mut session).await;
    assert_eq!(events[0], text("pong", true), "{events:?}");
    assert!(matches!(events[1], ProviderEvent::TurnCompleted { .. }));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_mcp_elicitation_cancelled_on_interrupt() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("mcp_elicitation_interrupt");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    elicitation_approval(&mut session).await;
    timeout(EVENT_WAIT, session.interrupt())
        .await
        .expect("interrupt did not finish")
        .expect("interrupt");
    assert!(
        session
            .respond_permission("0", Decision::Allow.into())
            .await
            .is_err()
    );
    session.send_user(PONG).await.expect("send next turn");
    let events = events_until(&mut session, |event| {
        matches!(
            event,
            ProviderEvent::PermissionRequested { .. } | ProviderEvent::TurnCompleted { .. }
        )
    })
    .await;
    assert!(
        matches!(
            events.as_slice(),
            [
                ProviderEvent::Event(EventKind::Error { message: first }),
                ProviderEvent::Event(EventKind::Error { message: second }),
                ProviderEvent::TurnCompleted { .. },
            ] if first == "unsupported Codex MCP elicitation" && first == second
        ),
        "{events:?}"
    );
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_mcp_elicitation_cancelled_on_shutdown() {
    let dir = tempdir().expect("tempdir");
    let completion = dir.path().join("fake-exit");
    // The session accepts any child exit status on shutdown. Record the
    // fixture's status to check that it received cancel before stdin closed.
    let adapter = CodexAdapter::with_program(
        PathBuf::from("/bin/sh"),
        vec![
            "-c".to_owned(),
            r#"completion=$1; shift; "$0" "$@"; printf '%s' "$?" > "$completion""#.to_owned(),
            env!("CARGO_BIN_EXE_dgc-fake-provider").to_owned(),
            completion.display().to_string(),
            scenario("mcp_elicitation_shutdown").display().to_string(),
        ],
    );
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    elicitation_approval(&mut session).await;
    shutdown_quietly(session).await;
    assert_eq!(
        std::fs::read_to_string(completion).expect("fake exit status"),
        "0"
    );
}

#[tokio::test]
async fn codex_form_elicitation_is_declined_with_error() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("mcp_elicitation_form");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let events = events_until(&mut session, |event| {
        matches!(
            event,
            ProviderEvent::PermissionRequested { .. } | ProviderEvent::TurnCompleted { .. }
        )
    })
    .await;
    let [
        ProviderEvent::SessionStarted { .. },
        forms @ ..,
        answer,
        ProviderEvent::TurnCompleted { .. },
    ] = events.as_slice()
    else {
        panic!("expected form errors and a completed turn, got {events:?}");
    };
    assert_eq!(forms.len(), 10);
    for event in forms {
        assert_eq!(
            *event,
            ProviderEvent::Event(EventKind::Error {
                message: "unsupported Codex MCP elicitation".to_owned(),
            })
        );
    }
    assert_eq!(*answer, text("pong", true), "{events:?}");
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_inactive_elicitation_is_cancelled_with_error() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("mcp_elicitation_inactive");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert!(matches!(
        events.as_slice(),
        [
            ProviderEvent::SessionStarted { .. },
            ProviderEvent::TurnCompleted { .. }
        ]
    ));

    // The fixture exits successfully only after checking the cancel reply.
    let mut events = Vec::new();
    loop {
        let event = timeout(EVENT_WAIT, session.events().recv())
            .await
            .expect("event deadline")
            .expect("provider event");
        if let ProviderEvent::Exited {
            success,
            stderr_tail,
        } = event
        {
            assert!(success, "fake did not receive cancel: {stderr_tail}");
            break;
        }
        events.push(event);
    }
    shutdown_quietly(session).await;
    assert_eq!(
        events,
        [ProviderEvent::Event(EventKind::Error {
            message: "unsupported Codex MCP elicitation".to_owned(),
        })]
    );
}

#[tokio::test]
async fn codex_elicitation_payload_is_bounded_with_json_escaped_arguments() {
    let dir = tempdir().expect("tempdir");
    let fixture = std::fs::read_to_string(scenario("mcp_elicitation_bounds")).expect("scenario");
    let path = dir.path().join("mcp_elicitation_bounds.jsonl");
    std::fs::write(
        &path,
        fixture.replace("LONG_ARGUMENT", &"あ".repeat(MAX_PERMISSION_RAW_BYTES)),
    )
    .expect("write large scenario");
    let adapter = CodexAdapter::with_program(
        PathBuf::from(env!("CARGO_BIN_EXE_dgc-fake-provider")),
        vec![path.display().to_string()],
    );
    let harness = Harness::new(adapter);
    let agent = harness.create(None, PONG).await;
    let outcome = timeout(EVENT_WAIT, async {
        loop {
            if let Some(permission) = harness
                .manager
                .pending_permissions(Some(agent.id.clone()))
                .pop()
            {
                break Some(permission);
            }
            if !harness.error_messages(&agent.id).is_empty() {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("wait for permission");
    if let Some(permission) = &outcome {
        harness
            .manager
            .respond_permission(PermissionRespondParams {
                id: permission.id.clone(),
                decision: Decision::Deny,
                answers: None,
                message: None,
            })
            .await
            .expect("deny");
        harness
            .wait_state(&agent.id, AgentState::Idle, EVENT_WAIT)
            .await;
    }
    harness.manager.shutdown_all(EVENT_WAIT).await;
    let permission = outcome.expect("expected MCP tool approval");
    assert_eq!(permission.kind, PermissionKind::Tool);
    assert!(
        permission
            .summary
            .starts_with(r#"dgc: create_agent {"prompt":"\u001b"#)
    );
    assert!(permission.summary.contains(r"\n"));
    assert!(!permission.summary.chars().any(char::is_control));
    assert!(permission.summary.contains("…(truncated, "));
    assert!(permission.summary.len() <= MAX_SUMMARY_BYTES);
    assert_eq!(permission.raw, json!({"truncated": true}));
}

/// Synthetic (shapes from the 0.172.0 schema): `item/permissions/requestApproval`
/// becomes an `Other` permission request; `decision` is answered per the
/// response schema, which the scenario checks.
async fn permissions_request(scenario: &str, decision: Decision) {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter(scenario);
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    let events = until_permission(&mut session).await;
    assert_no_rate_limited(&events);
    let Some(ProviderEvent::PermissionRequested {
        provider_request_id,
        kind,
        summary,
        raw,
        ..
    }) = events.last()
    else {
        panic!("expected PermissionRequested, got {events:?}");
    };
    assert_eq!(provider_request_id, "0");
    assert_eq!(*kind, PermissionKind::Other);
    assert_eq!(
        summary,
        "permissions: network access, write /WORKSPACE/../outside, read tmpdir \
         (reason: need to fetch deps)"
    );
    assert_eq!(raw["permissions"]["network"]["enabled"], true);
    session
        .respond_permission(provider_request_id, decision.into())
        .await
        .expect("respond");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events[0], text("pong", true), "{events:?}");
    assert!(matches!(events[1], ProviderEvent::TurnCompleted { .. }));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_permissions_request_allow_for_session_grants_requested() {
    permissions_request("permissions_approval_session", Decision::AllowForSession).await;
}

#[tokio::test]
async fn codex_permissions_request_deny_grants_nothing() {
    permissions_request("permissions_approval_deny", Decision::Deny).await;
}

#[tokio::test]
async fn codex_failed_turn_reports_error_and_completes() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("error");
    let mut session = start(
        &adapter,
        AgentSpec {
            model: Some("no-such-model-dgc".to_owned()),
            ..spec(&dir, None, None)
        },
    )
    .await;
    session.send_user(PONG).await.expect("send_user");
    let events = turn_events(&mut session).await;
    assert_no_rate_limited(&events);
    assert_eq!(events.len(), 3, "{events:?}");
    let ProviderEvent::Event(EventKind::Error { message }) = &events[1] else {
        panic!("expected Error, got {:?}", events[1]);
    };
    assert!(message.contains("model is not supported"), "{message}");
    assert!(matches!(
        events[2],
        ProviderEvent::TurnCompleted {
            turn_id: None,
            usage: None,
            outcome: dgc_protocol::event::TurnOutcome::Failed
        }
    ));
    shutdown_quietly(session).await;
}

#[tokio::test]
async fn codex_unexpected_exit_emits_exited_once() {
    let dir = tempdir().expect("tempdir");
    let adapter = fake_adapter("crash_mid_turn");
    let mut session = start(&adapter, spec(&dir, None, None)).await;
    session.send_user(PONG).await.expect("send_user");
    assert_eq!(
        next_event(&mut session).await,
        session_started(SIMPLE_THREAD)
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
    let rest = timeout(EVENT_WAIT, session.events().recv())
        .await
        .expect("event channel stayed open after Exited");
    assert!(rest.is_none(), "{rest:?}");
    assert!(matches!(
        session.send_user(PONG).await,
        Err(ProviderError::ExitedBeforeSend)
    ));
}

/// AgentManager with only the Codex adapter, and one active workspace.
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
        adapters.insert(ProviderKind::Codex, adapter);
        let manager = AgentManager::new(store, paths, DaemonConfig::default(), adapters);
        Self {
            _dir: dir,
            manager,
            workspace,
        }
    }

    async fn create(&self, model: Option<&str>, prompt: &str) -> Agent {
        self.create_with_mcp(model, prompt, false).await
    }

    async fn create_with_mcp(&self, model: Option<&str>, prompt: &str, mcp: bool) -> Agent {
        self.manager
            .create(AgentCreateParams {
                workspace_id: self.workspace.id.clone(),
                title: "codex".to_owned(),
                provider: Some(ProviderKind::Codex),
                profile: None,
                model: model.map(str::to_owned),
                mode: None,
                initial_prompt: prompt.to_owned(),
                labels: BTreeMap::new(),
                parent_id: None,
                mcp,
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
        self.manager
            .events_page(&AgentEventsParams {
                agent_id: id.clone(),
                since_seq: 0,
                limit: 1000,
                tail: None,
            })
            .expect("events page")
            .into_iter()
            .map(|e| e.kind)
            .collect()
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

/// Use the real Codex adapter with a dgc MCP command that cannot be executed.
struct MissingMcpCommand {
    adapter: CodexAdapter,
    command: PathBuf,
}

impl ProviderAdapter for MissingMcpCommand {
    fn kind(&self) -> ProviderKind {
        self.adapter.kind()
    }

    fn validate_mode(&self, mode: Option<&str>) -> Result<bool, String> {
        self.adapter.validate_mode(mode)
    }

    fn start(
        &self,
        mut spec: AgentSpec,
    ) -> BoxFut<'_, Result<Box<dyn ProviderSession>, ProviderError>> {
        spec.mcp.as_mut().expect("MCP enabled").command = self.command.clone();
        self.adapter.start(spec)
    }
}

#[tokio::test]
async fn codex_required_mcp_startup_failure_fails_agent() {
    let dir = tempdir().expect("tempdir");
    let command = dir.path().join("missing-dgc");
    let command_override = format!(
        "mcp_servers.dgc.command={}",
        toml::Value::String(command.to_str().expect("MCP command path").to_owned())
    );
    // Mimic app-server's required-server behavior. The optional case can
    // still run a turn. Check the missing executable as well as the flag.
    let adapter = CodexAdapter::with_program(
        PathBuf::from("/bin/sh"),
        vec![
            "-c".to_owned(),
            r#"
required=$1; optional=$2; command=$3; expected=$4; shift 4
scenario=$optional
attached=false
for arg do
    case "$arg" in
        "$expected") attached=true ;;
        mcp_servers.dgc.required=true) scenario=$required ;;
    esac
done
test "$attached" = true && test ! -e "$command" || exit 1
exec "$0" "$scenario" "$@"
"#
            .to_owned(),
            env!("CARGO_BIN_EXE_dgc-fake-provider").to_owned(),
            scenario("mcp_required_startup_failure")
                .display()
                .to_string(),
            scenario("simple_turn").display().to_string(),
            command.display().to_string(),
            command_override,
        ],
    );
    let h = Harness::new(MissingMcpCommand { adapter, command });
    let agent = h.create_with_mcp(Some(MODEL), PONG, true).await;
    let settled = timeout(EVENT_WAIT, async {
        loop {
            let current = h.manager.get(&agent.id).expect("get");
            if matches!(current.state, AgentState::Idle | AgentState::Failed) {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("agent reached a terminal state for the turn");
    h.manager.shutdown_all(EVENT_WAIT).await;
    assert_eq!(settled.state, AgentState::Failed);
    assert!(settled.provider_session_id.is_none());
    let events = h.events(&agent.id);
    assert!(
        events.iter().any(|kind| matches!(
            kind,
            EventKind::Error { message } if message.contains("required MCP server dgc")
        )),
        "{events:?}"
    );
    assert!(!events.contains(&EventKind::StateChanged {
        state: AgentState::Running
    }));
    let completions: Vec<_> = events
        .into_iter()
        .filter(|kind| matches!(kind, EventKind::TurnCompleted { .. }))
        .collect();
    assert_eq!(
        completions,
        [EventKind::TurnCompleted {
            outcome: dgc_protocol::event::TurnOutcome::Failed,
            usage: None,
        }]
    );
}

#[tokio::test]
async fn codex_manager_simple_turn() {
    let h = Harness::new(fake_adapter("simple_turn"));
    let agent = h.create(Some(MODEL), PONG).await;
    let idle = h.wait_state(&agent.id, AgentState::Idle, EVENT_WAIT).await;
    assert_eq!(idle.provider_session_id.as_deref(), Some(SIMPLE_THREAD));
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

const AFTER_INTERRUPT_PROMPT: &str = "Reply with exactly the word: ready";
const CONTINUE_TURN: &str = "Continue the current turn";

struct SteerBeforeInterruptAdapter(CodexAdapter, usize);

impl ProviderAdapter for SteerBeforeInterruptAdapter {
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
            Ok(Box::new(SteerBeforeInterruptSession(session, self.1)) as Box<dyn ProviderSession>)
        })
    }
}

struct SteerBeforeInterruptSession(Box<dyn ProviderSession>, usize);

impl ProviderSession for SteerBeforeInterruptSession {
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
            // The steer releases fake output while the actor is inside
            // interrupt and cannot consume any provider events.
            assert!(self.0.steer(CONTINUE_TURN).await.expect("release output"));
            timeout(EVENT_WAIT, async {
                while self.0.events().len() < self.1 {
                    assert!(!self.0.events().is_closed());
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("provider did not fill the expected slots");
            self.0.interrupt().await
        })
    }

    fn drain_interrupt_events(&mut self) -> Vec<ProviderEvent> {
        self.0.drain_interrupt_events()
    }

    fn permission_is_pending(&self, request_id: &str) -> bool {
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
        loop {
            let event = events.recv().await.expect("agent event");
            if event.kind == (EventKind::StateChanged { state }) {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("agent did not reach {state:?}"));
}

fn completion_count(events: &[EventKind]) -> usize {
    events
        .iter()
        .filter(|kind| matches!(kind, EventKind::TurnCompleted { .. }))
        .count()
}

async fn send_to_codex(
    h: &Harness,
    id: &AgentId,
    text: &str,
    behavior: SendBehavior,
) -> SendOutcome {
    timeout(
        EVENT_WAIT,
        h.manager.send(AgentSendParams {
            agent_id: id.clone(),
            text: text.to_owned(),
            behavior,
        }),
    )
    .await
    .expect("send did not finish")
    .expect("send")
}

#[tokio::test]
async fn codex_interrupt_error_after_turn_completed_recovers() {
    let h = Harness::new(fake_adapter("interrupt_error_after_turn_completed"));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(Some(MODEL), PONG).await;
    wait_for_state_event(&mut live, AgentState::Running).await;

    handlers::agent_interrupt(&h.manager, json!({"id": agent.id}))
        .await
        .expect("the turn already completed");
    wait_for_state_event(&mut live, AgentState::Idle).await;
    assert_eq!(
        h.manager.get(&agent.id).expect("agent").state,
        AgentState::Idle
    );
    assert_eq!(completion_count(&h.events(&agent.id)), 1);
    let pending = handlers::permission_list(&h.manager, json!({"agent_id": agent.id}))
        .expect("permission.list");
    assert_eq!(pending, json!({"permissions": []}));
    assert_eq!(
        send_to_codex(&h, &agent.id, AFTER_INTERRUPT_PROMPT, SendBehavior::Queue).await,
        SendOutcome::Sent
    );
    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;

    assert_eq!(completion_count(&h.events(&agent.id)), 2);
}

#[tokio::test]
async fn codex_interrupt_error_while_turn_still_running_recovers() {
    let h = Harness::new(fake_adapter("interrupt_error_while_turn_running"));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(Some(MODEL), PONG).await;
    wait_for_state_event(&mut live, AgentState::Running).await;

    let interrupted = handlers::agent_interrupt(&h.manager, json!({"id": agent.id})).await;
    let state = h.manager.get(&agent.id).expect("agent").state;
    let errors = h.error_messages(&agent.id);
    let pending = handlers::permission_list(&h.manager, json!({"agent_id": agent.id}))
        .expect("permission.list");
    let queued = send_to_codex(&h, &agent.id, AFTER_INTERRUPT_PROMPT, SendBehavior::Queue).await;

    // The fake emits turn/completed only after this steer reaches it.
    let steered = send_to_codex(&h, &agent.id, CONTINUE_TURN, SendBehavior::Steer).await;
    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;

    let error = interrupted.expect_err("the turn was still active");
    assert!(error.message.contains("-32603"), "{error:?}");
    assert_eq!(state, AgentState::Running);
    assert_eq!(errors, ["interrupt_failed"]);
    assert!(
        !error.message.contains("synthetic private interrupt detail"),
        "{error:?}"
    );
    assert_eq!(queued, SendOutcome::Queued);
    assert_eq!(steered, SendOutcome::Steered);
    assert_eq!(pending, json!({"permissions": []}));
    assert_eq!(completion_count(&h.events(&agent.id)), 2);
}

#[tokio::test]
async fn codex_interrupt_error_with_pending_approval_resolves_it() {
    let h = Harness::new(fake_adapter("interrupt_error_with_pending_approval"));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(Some(MODEL), PONG).await;
    wait_for_state_event(&mut live, AgentState::WaitingPermission).await;
    let permission = h
        .manager
        .pending_permissions(Some(agent.id.clone()))
        .pop()
        .expect("pending command approval");
    let queued = send_to_codex(&h, &agent.id, AFTER_INTERRUPT_PROMPT, SendBehavior::Queue).await;

    let interrupted = handlers::agent_interrupt(&h.manager, json!({"id": agent.id})).await;
    let state = h.manager.get(&agent.id).expect("agent").state;
    let pending = handlers::permission_list(&h.manager, json!({"agent_id": agent.id}))
        .expect("permission.list");
    let cancelled = h
        .events(&agent.id)
        .contains(&EventKind::PermissionResolved {
            id: permission.id.clone(),
            resolution: Resolution::Cancelled,
        });
    let response = handlers::permission_respond(
        &h.manager,
        json!({"id": permission.id, "decision": "allow"}),
    )
    .await;
    // The fake expects exactly one cancel before the interrupt, then this steer.
    let steered = send_to_codex(&h, &agent.id, CONTINUE_TURN, SendBehavior::Steer).await;

    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;

    let error = interrupted.expect_err("the turn was still active");
    assert!(error.message.contains("-32603"), "{error:?}");
    assert_eq!(state, AgentState::Running);
    assert!(cancelled, "permission should be resolved as cancelled");
    assert_eq!(pending, json!({"permissions": []}));
    assert_eq!(response.expect_err("stale approval").code, NOT_FOUND);
    assert_eq!(queued, SendOutcome::Queued);
    assert_eq!(steered, SendOutcome::Steered);
    assert_eq!(completion_count(&h.events(&agent.id)), 2);
}

#[tokio::test]
async fn codex_interrupt_error_drops_buffered_cancelled_approval() {
    let h = Harness::new(SteerBeforeInterruptAdapter(
        fake_adapter("interrupt_error_with_buffered_approval"),
        1,
    ));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(Some(MODEL), PONG).await;
    wait_for_state_event(&mut live, AgentState::Running).await;

    let interrupted = handlers::agent_interrupt(&h.manager, json!({"id": agent.id})).await;
    let fresh = timeout(EVENT_WAIT, async {
        loop {
            let event = live.recv().await.expect("agent event");
            if let EventKind::PermissionRequested { permission } = event.kind
                && permission.summary == "ls"
            {
                break permission;
            }
        }
    })
    .await
    .expect("approval after the interrupt error");
    let pending = handlers::permission_list(&h.manager, json!({"agent_id": agent.id}))
        .expect("permission.list");
    let detail =
        handlers::permission_get(&h.manager, json!({"id":fresh.id})).expect("permission.get");
    handlers::permission_respond(&h.manager, json!({"id": fresh.id, "decision": "deny"}))
        .await
        .expect("deny the new approval");
    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;

    let error = interrupted.expect_err("the turn was still active");
    assert!(error.message.contains("-32603"), "{error:?}");
    assert_eq!(
        pending,
        json!({"permissions": [dgc_protocol::model::PermissionSummary::from(&fresh)]})
    );
    assert_eq!(detail, json!(fresh));
    let events = h.events(&agent.id);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EventKind::PermissionRequested { .. }))
            .count(),
        1,
        "{events:?}"
    );
}

#[tokio::test]
async fn codex_interrupt_review_idle_skip_keeps_replacement_running() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("interrupt_idle_skip.jsonl");
    let template = std::fs::read_to_string(scenario("interrupt_idle_skip")).expect("template");
    let fillers = (0..EVENT_CHANNEL_CAPACITY - 1)
        .map(|n| {
            json!({"send":{"method":"item/started","params":{
                "threadId":"thread","turnId":"first",
                "item":{"id":format!("item-{n}"),"type":"commandExecution","command":"echo test"}
            }}})
            .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, template.replace("// __FILL_CHANNEL__", &fillers)).expect("scenario");
    let adapter = CodexAdapter::with_program(
        PathBuf::from(env!("CARGO_BIN_EXE_dgc-fake-provider")),
        vec![path.display().to_string()],
    );
    let h = Harness::new(SteerBeforeInterruptAdapter(adapter, EVENT_CHANNEL_CAPACITY));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(Some(MODEL), PONG).await;
    wait_for_state_event(&mut live, AgentState::Running).await;
    assert_eq!(
        send_to_codex(
            &h,
            &agent.id,
            AFTER_INTERRUPT_PROMPT,
            SendBehavior::Interrupt
        )
        .await,
        SendOutcome::InterruptedAndSent
    );
    // The last channel slot held the old completion's Error. The reader
    // processed that same wire line before the interrupt, and B's text
    // follows it in both the channel and the actor's history.
    timeout(EVENT_WAIT, async {
        loop {
            match live.recv().await {
                Ok(event) if matches!(event.kind, EventKind::AssistantText { ref text, .. } if text == "B started") => break,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(error) => panic!("agent events unavailable: {error}"),
            }
        }
    })
    .await
    .expect("replacement output");
    assert_eq!(
        h.manager.get(&agent.id).expect("agent").state,
        AgentState::Running
    );
    assert_eq!(
        send_to_codex(&h, &agent.id, CONTINUE_TURN, SendBehavior::Steer).await,
        SendOutcome::Steered
    );
    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;
}

#[tokio::test]
async fn codex_interrupt_success_replies_discard_an_earlier_completion() {
    let h = Harness::new(fake_adapter("interrupt_replies_after_turn_completed"));
    let mut live = h.manager.subscribe(None);
    let agent = h.create(Some(MODEL), PONG).await;
    wait_for_state_event(&mut live, AgentState::Running).await;

    // The same sequence runs for an empty success and then a -32600 reply.
    for count in 1..=2 {
        handlers::agent_interrupt(&h.manager, json!({"id": agent.id}))
            .await
            .expect("interrupt succeeded");
        wait_for_state_event(&mut live, AgentState::Idle).await;
        assert_eq!(completion_count(&h.events(&agent.id)), count);
        assert_eq!(
            send_to_codex(&h, &agent.id, AFTER_INTERRUPT_PROMPT, SendBehavior::Queue).await,
            SendOutcome::Sent
        );
        assert_eq!(completion_count(&h.events(&agent.id)), count);
        assert_eq!(
            send_to_codex(&h, &agent.id, CONTINUE_TURN, SendBehavior::Steer).await,
            SendOutcome::Steered
        );
    }

    wait_for_state_event(&mut live, AgentState::Idle).await;
    h.manager.shutdown_all(EVENT_WAIT).await;
    let events = h.events(&agent.id);
    assert_eq!(completion_count(&events), 3);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                EventKind::TurnCompleted {
                    outcome: dgc_protocol::event::TurnOutcome::Interrupted,
                    ..
                }
            ))
            .count(),
        2
    );
}

/// Synthetic (see `codex_steer_rejected_on_ended_turn_returns_false`): a
/// steer send whose turn already ended falls back to interrupt-and-send and
/// the agent does not fail.
#[tokio::test]
async fn codex_manager_steer_on_ended_turn_sends_new_turn() {
    let h = Harness::new(fake_adapter("steer_rejected_turn_ended"));
    let agent = h.create(Some(MODEL), PONG).await;
    h.wait_state(&agent.id, AgentState::Running, EVENT_WAIT)
        .await;
    let outcome = timeout(
        EVENT_WAIT,
        h.manager.send(AgentSendParams {
            agent_id: agent.id.clone(),
            text: STEER_TEXT.to_owned(),
            behavior: SendBehavior::Steer,
        }),
    )
    .await
    .expect("send did not finish")
    .expect("send");
    assert_eq!(outcome, SendOutcome::InterruptedAndSent);
    let idle = h.wait_state(&agent.id, AgentState::Idle, EVENT_WAIT).await;
    assert_eq!(idle.last_error, None);
    let events = h.events(&agent.id);
    assert!(
        !events
            .iter()
            .any(|kind| matches!(kind, EventKind::RateLimited { .. })),
        "{events:?}"
    );
    assert!(h.error_messages(&agent.id).is_empty(), "{events:?}");
    assert!(
        !events.contains(&EventKind::StateChanged {
            state: AgentState::Failed
        }),
        "{events:?}"
    );
    use dgc_protocol::event::TurnOutcome;
    let outcomes: Vec<_> = events
        .iter()
        .filter_map(|kind| match kind {
            EventKind::TurnCompleted { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes, [TurnOutcome::Interrupted, TurnOutcome::Succeeded]);
    assert!(
        events.contains(&EventKind::AssistantText {
            text: "pong".to_owned(),
            final_: true,
        }),
        "{events:?}"
    );
    let archived = timeout(EVENT_WAIT, h.manager.archive(&agent.id))
        .await
        .expect("archive did not finish")
        .expect("archive");
    assert_eq!(archived.state, AgentState::Archived);
}

#[tokio::test]
async fn codex_missing_binary_fails_agent() {
    let h = Harness::new(CodexAdapter::new(PathBuf::from(
        "/nonexistent/dgc-test/codex",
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
async fn m18_codex_interactive() {
    let dir = tempdir().unwrap();
    let adapter = fake_adapter("interactive");
    let mut config = spec(&dir, None, None);
    config.effort = Some("high".into());
    let mut session = start(&adapter, config).await;
    session.send_user(PONG).await.unwrap();
    let events = events_until(&mut session, |e| {
        matches!(
            e,
            ProviderEvent::PermissionRequested { .. } | ProviderEvent::Exited { .. }
        )
    })
    .await;
    let ProviderEvent::PermissionRequested {
        details,
        provider_request_id,
        ..
    } = events.last().unwrap()
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        details.questions.as_ref().unwrap()[0].options[0].label,
        "Blue"
    );
    for expected in ["[>] Build", "Working"] {
        assert!(events.iter().any(|e|matches!(e,ProviderEvent::Event(EventKind::Progress{text}) if text.contains(expected))));
    }
    session
        .respond_permission(
            provider_request_id,
            dgc_daemon::provider::PermissionResponse {
                decision: Decision::Allow,
                answers: Some(vec![dgc_protocol::model::QuestionAnswer {
                    labels: vec!["Blue".into()],
                    other: None,
                }]),
                message: None,
            },
        )
        .await
        .unwrap();
    assert!(
        turn_events(&mut session)
            .await
            .contains(&text("pong", true))
    );
    shutdown_quietly(session).await;
}
