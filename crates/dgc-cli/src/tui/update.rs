//! `update`: the single place where events change the [`AppState`].

use dgc_protocol::event::{AgentEvent, EventKind};
use dgc_protocol::ids::{AgentId, PermissionId, WorkspaceId};
use dgc_protocol::methods::{
    AGENT_ARCHIVE, AGENT_CREATE, AGENT_HANDOFF, AGENT_INTERRUPT, AGENT_RESUME, AGENT_SEND,
    AgentCreateParams, AgentHandoffResult, AgentIdParams, AgentSendParams, PERMISSION_RESPOND,
    PROFILE_LIST, PermissionRespondParams, ProfileListResult, WORKSPACE_CREATE,
    WorkspaceCreateParams,
};
use dgc_protocol::model::{
    Agent, AgentState, Decision, Isolation, PendingPermission, PermissionKind, PermissionSummary,
    QuestionAnswer, SendBehavior, SendOutcome, Workspace,
};
use dgc_protocol::{MAX_ANSWER_BYTES, MAX_DENY_MESSAGE_BYTES};

use super::input::{Key, KeyInput, LineEditor};
use super::layout::handoff_layout;
use super::state::{
    AgentField, AppState, Dialog, ERROR_TICKS, Focus, HandoffField, HandoffForm, NewAgentForm,
    NewWorkspaceForm, NodeId, PermissionChange, PermissionInput, PermissionInputKind,
    PermissionNotice, SNAPSHOT_REFRESH_TICKS, STREAM_CAP, ScrollMotion, default_title,
};
use super::{AppEvent, ConnectionState, Effect, RequestTag};
use crate::output::escape_line;

/// Apply `event` to `state`; the returned effects are for the runtime to run.
pub fn update(state: &mut AppState, event: AppEvent) -> Vec<Effect> {
    let mut fx = Vec::new();
    match event {
        AppEvent::Files(token, result) => super::files::done(state, token, result),
        AppEvent::Attention(token, result) => {
            if let Some(Dialog::Attention {
                rows,
                selected,
                loading,
                error,
            }) = &mut state.dialog
                && loading.as_ref() == Some(&token)
            {
                *loading = None;
                match result {
                    Err(message) => *error = Some(escape_line(&message)),
                    Ok(items) => {
                        let prior = rows.get(*selected).and_then(|(id, _)| id.clone());
                        *rows = items
                            .into_iter()
                            .map(|item| {
                                let id = item["agent_id"]
                                    .as_str()
                                    .and_then(|s| s.parse::<AgentId>().ok());
                                let kind = escape_line(item["kind"].as_str().unwrap_or("unknown"));
                                let target = id
                                    .as_ref()
                                    .map(AgentId::as_str)
                                    .or_else(|| item["schedule_id"].as_str())
                                    .unwrap_or("-");
                                let detail = id
                                    .as_ref()
                                    .and_then(|id| state.tree.agent(id))
                                    .map(|a| escape_line(&a.title))
                                    .or_else(|| {
                                        item["consecutive"].as_u64().map(|n| format!("x{n}"))
                                    })
                                    .unwrap_or_default();
                                let line = format!("{kind:16} {} {detail}", escape_line(target));
                                (id, line)
                            })
                            .collect();
                        *selected = prior
                            .and_then(|id| rows.iter().position(|r| r.0.as_ref() == Some(&id)))
                            .unwrap_or(0);
                    }
                }
            }
        }
        AppEvent::Key(key) => on_key(state, key, &mut fx),
        AppEvent::Snapshot {
            projects,
            workspaces,
            agents,
            permissions,
        } => {
            state.snapshot_pending = false;
            for agent in &agents {
                if agent.state == AgentState::Archived {
                    state.rate_limits.remove(&agent.id);
                }
            }
            state.tree.replace(projects, workspaces, agents);
            state.unread.retain(|id| state.tree.agent(id).is_some());
            if !state.permissions_ready && !state.snapshot_refresh_again {
                state.rearm_permission();
                state.permissions_ready = true;
            }
            state.permissions = permissions;
            // The snapshot may predate live permission events: apply them again.
            for change in std::mem::take(&mut state.permission_log) {
                match change {
                    PermissionChange::Added(permission) => add_permission(state, permission),
                    PermissionChange::Resolved(id) => state.permissions.retain(|p| p.id != id),
                }
            }
            let pending = &state.permissions;
            state
                .permission_details
                .retain(|id, _| pending.iter().any(|p| &p.id == id));
            state
                .dismissed
                .retain(|id| pending.iter().any(|p| &p.id == id));
            if std::mem::take(&mut state.snapshot_refresh_again) {
                request_snapshot(state, &mut fx, false);
            }
        }
        AppEvent::AgentEvent(event) => on_agent_event(state, event, &mut fx),
        AppEvent::History {
            agent_id,
            events,
            done,
            generation,
        } => on_history(state, &agent_id, &events, done, generation, &mut fx),
        AppEvent::RpcDone { request, result } => on_rpc_done(state, request, result, &mut fx),
        AppEvent::PermissionUnavailable { id } => {
            finish_failed_permission_reply(state, &id);
            remove_permission(state, &id);
            state.set_notice("permission request is no longer pending");
        }
        AppEvent::HandoffChanged { generation } => refresh_handoff(state, generation, &mut fx),
        AppEvent::Connection(connection) => on_connection(state, connection, &mut fx),
        AppEvent::Lagged => {
            state.permissions_ready = false;
            fx.push(Effect::Resubscribe);
            request_snapshot(state, &mut fx, true);
            catch_up_selected(state, &mut fx);
        }
        AppEvent::Resize { width, height } => {
            if state.size != (width, height) {
                state.size = (width, height);
                // The summary wraps differently now: read it again. Rows
                // can now count as seen before this size was ever drawn,
                // so a key typed before the resize must not answer.
                state.sync_permission_view(true);
                state.rearm_permission();
                if let Some(Dialog::Handoff(form)) = &mut state.dialog {
                    form.rearm();
                }
            }
        }
        AppEvent::Paste(text) => on_paste(state, &text),
        AppEvent::Tick => on_tick(state, &mut fx),
    }
    settle(state, &mut fx);
    fx
}

/// Bring the derived state in line after any change: the stream follows the
/// selected agent (the input's target while typing), and a pending permission
/// may open its dialog.
fn settle(state: &mut AppState, fx: &mut Vec<Effect>) {
    // In the tree the input shows the selected agent's own draft.
    if state.focus == Focus::Tree
        && let Some(agent_id) = state.selected_agent_id()
    {
        state.bind_draft(&agent_id);
    }
    if state.dialog.is_none()
        && let Some(id) = state.selected_agent_id()
    {
        state.unread.remove(&id);
    }
    let wanted = state.stream_agent_id();
    if state.stream.agent_id() != wanted.as_ref() {
        state.stream.reset(wanted.clone());
        if let Some(agent_id) = wanted {
            fx.push(Effect::LoadHistory {
                agent_id,
                since_seq: 0,
                tail: Some(STREAM_CAP as u32),
                generation: state.stream.generation(),
            });
        }
    }
    if let Some(
        dialog @ Dialog::Permission {
            permission,
            sending,
            ..
        },
    ) = &state.dialog
        && !state.permissions.iter().any(|p| p.id == permission.id)
    {
        if !*sending {
            // Keep focus while keystrokes for the vanished dialog may still arrive.
            state.open_dialog(Dialog::PermissionNotice(
                PermissionNotice::ResolvedElsewhere,
            ));
        } else if dialog.pending_reason_denial().is_none() {
            // A reason submission keeps focus until its RPC result arrives.
            state.close_dialog();
        }
    }
    if let Some(Dialog::PermissionNotice(PermissionNotice::Loading(id))) = &state.dialog
        && !state.permissions.iter().any(|p| &p.id == id)
    {
        state.open_dialog(Dialog::PermissionNotice(
            PermissionNotice::ResolvedElsewhere,
        ));
    }
    open_pending_permission(state, fx);
}

/// Open the dialog of the selected agent's next pending permission, but only
/// from the tree with an empty input. It never opens over the input or over
/// another dialog: keys typed there must not answer a request, and even here
/// the dialog ignores a/s/d for its first ticks.
fn open_pending_permission(state: &mut AppState, fx: &mut Vec<Effect>) {
    if state.focus != Focus::Tree {
        return;
    }
    let Some(agent_id) = state.selected_agent_id() else {
        return;
    };
    // Only the selected agent's own draft counts.
    if !state.draft_is_empty(&agent_id) {
        return;
    }
    let next = state
        .permissions
        .iter()
        .find(|p| p.agent_id == agent_id && !state.dismissed.contains(&p.id))
        .cloned();
    if let Some(permission) = next {
        review_permission(state, permission, fx);
    }
}

fn review_permission(state: &mut AppState, summary: PermissionSummary, fx: &mut Vec<Effect>) {
    if let Some(detail) = state.permission_details.get(&summary.id)
        && PermissionSummary::from(detail) == summary
    {
        state.open_dialog(Dialog::permission(detail.clone()));
        return;
    }
    let id = summary.id;
    state.open_dialog(Dialog::PermissionNotice(PermissionNotice::Loading(
        id.clone(),
    )));
    fx.push(Effect::Call {
        request: RequestTag::PermissionDetail {
            permission_id: id.clone(),
        },
        method: dgc_protocol::methods::PERMISSION_GET,
        params: serde_json::json!({"id":id}),
    });
}

pub(super) fn request_snapshot(
    state: &mut AppState,
    fx: &mut Vec<Effect>,
    refresh_after_pending: bool,
) {
    if state.status.connection != ConnectionState::Connected {
        return;
    }
    if state.snapshot_pending {
        state.snapshot_refresh_again |= refresh_after_pending;
        return;
    }
    state.snapshot_pending = true;
    state.ticks_since_snapshot = 0;
    fx.push(Effect::LoadSnapshot);
}

/// Reload the selected agent's events, retrying an interrupted initial tail.
fn catch_up_selected(state: &mut AppState, fx: &mut Vec<Effect>) {
    if let Some(agent_id) = state.stream.agent_id().cloned() {
        state.stream.begin_catch_up();
        fx.push(Effect::LoadHistory {
            agent_id,
            since_seq: state.stream.last_seq(),
            tail: state.stream.initial_tail().then_some(STREAM_CAP as u32),
            generation: state.stream.generation(),
        });
    }
}

fn on_connection(state: &mut AppState, connection: ConnectionState, fx: &mut Vec<Effect>) {
    state.permissions_ready = false;
    let connected = connection == ConnectionState::Connected;
    state.status.connection = match connection {
        ConnectionState::Disconnected { reason } => ConnectionState::Disconnected {
            reason: escape_line(&reason),
        },
        other => other,
    };
    if connected {
        request_snapshot(state, fx, false);
        catch_up_selected(state, fx);
    } else {
        if let Some(Dialog::Workflows(board)) = &mut state.dialog {
            board.disconnected();
        }
        if let Some(Dialog::Conflicts(pane)) = &mut state.dialog {
            pane.disconnected();
        }
        if let Some(Dialog::Attention {
            loading,
            error,
            rows,
            selected,
        }) = &mut state.dialog
        {
            *loading = None;
            *error = Some("Disconnected. Reopen to refresh.".into());
            rows.clear();
            *selected = 0;
        }
        state.snapshot_pending = false;
        state.snapshot_refresh_again = false;
        state.ticks_since_snapshot = 0;
        state.permission_log.clear();
    }
}

fn on_tick(state: &mut AppState, fx: &mut Vec<Effect>) {
    if let Some(Dialog::Workflows(board)) = &mut state.dialog
        && state.status.connection == ConnectionState::Connected
    {
        board.tick(fx);
    }
    if let Some(Dialog::Conflicts(pane)) = &mut state.dialog
        && state.status.connection == ConnectionState::Connected
    {
        pane.tick(fx);
    }
    if let Some(Dialog::Runs(browser)) = &mut state.dialog
        && state.status.connection == ConnectionState::Connected
    {
        browser.tick(fx);
    }
    if let Some(Dialog::Handoff(form)) = &mut state.dialog {
        form.ticks_until_armed = form.ticks_until_armed.saturating_sub(1);
    }
    if let Some(Dialog::Permission {
        ticks_until_armed, ..
    }) = &mut state.dialog
    {
        *ticks_until_armed = ticks_until_armed.saturating_sub(1);
    }
    if state.status.error.is_some() || state.status.notice.is_some() {
        state.status.error_ticks += 1;
        if state.status.error_ticks >= ERROR_TICKS {
            state.clear_error();
        }
    }
    if !state.snapshot_pending && state.status.connection == ConnectionState::Connected {
        // Projects and workspaces added or archived elsewhere have no live
        // event, so reload the tree periodically.
        state.ticks_since_snapshot += 1;
        if state.ticks_since_snapshot >= SNAPSHOT_REFRESH_TICKS {
            request_snapshot(state, fx, false);
        }
    }
}

fn on_agent_event(state: &mut AppState, event: AgentEvent, fx: &mut Vec<Effect>) {
    if state.tree.agent(&event.agent_id).is_none() {
        request_snapshot(state, fx, false);
    }
    track_rate_limit(state, &event);
    if matches!(
        event.kind,
        EventKind::TurnCompleted { .. }
            | EventKind::StateChanged {
                state: AgentState::Failed
            }
    ) {
        state.unread.insert(event.agent_id.clone());
    }
    match &event.kind {
        EventKind::StateChanged { state: agent_state } => {
            state.tree.set_agent_state(&event.agent_id, *agent_state);
        }
        EventKind::PermissionRequested { permission } => {
            if state.snapshot_pending {
                state
                    .permission_log
                    .push(PermissionChange::Added(permission.clone()));
            }
            add_permission(state, permission.clone());
        }
        EventKind::PermissionResolved { id, .. } => remove_permission(state, id),
        _ => {}
    }
    if state.stream.agent_id() == Some(&event.agent_id) {
        state.stream.live(&event);
    }
}

fn track_rate_limit(state: &mut AppState, event: &AgentEvent) {
    match event.kind {
        EventKind::StateChanged {
            state: AgentState::Archived,
        } => {
            state.rate_limits.remove(&event.agent_id);
        }
        EventKind::TurnStarted
        | EventKind::TurnCompleted { .. }
        | EventKind::RateLimited { .. }
            if state
                .tree
                .agent(&event.agent_id)
                .is_none_or(|agent| agent.state != AgentState::Archived) =>
        {
            state
                .rate_limits
                .entry(event.agent_id.clone())
                .or_default()
                .observe(event);
        }
        _ => {}
    }
}

fn add_permission(state: &mut AppState, permission: PendingPermission) {
    if !state.permissions.iter().any(|p| p.id == permission.id) {
        state.permissions.push((&permission).into());
        state
            .permission_details
            .insert(permission.id.clone(), permission);
    }
}

/// A permission ended (resolved, cancelled or answered by us).
fn remove_permission(state: &mut AppState, id: &PermissionId) {
    if state.snapshot_pending {
        state
            .permission_log
            .push(PermissionChange::Resolved(id.clone()));
    }
    state.permissions.retain(|p| &p.id != id);
    state.permission_details.remove(id);
    state.dismissed.remove(id);
}

fn on_history(
    state: &mut AppState,
    agent_id: &AgentId,
    events: &[AgentEvent],
    done: bool,
    generation: u64,
    fx: &mut Vec<Effect>,
) {
    // A page of an older load (the user moved on, or a reconnect started a
    // new one) must not move `last_seq` past what the current load fetches.
    if state.stream.agent_id() != Some(agent_id) || generation != state.stream.generation() {
        return;
    }
    // A live turn may already be ahead of this history page. Record the
    // last completion first so the older starts can still follow it by seq.
    if let Some(completion) = events
        .iter()
        .rfind(|event| matches!(event.kind, EventKind::TurnCompleted { .. }))
    {
        track_rate_limit(state, completion);
    }
    for event in events {
        track_rate_limit(state, event);
    }
    let advanced = state.stream.history_page(events);
    // A tail, an empty page or one that shows nothing new ends the paging.
    if done || events.is_empty() || !advanced {
        if state.stream.pending_needs_catch_up() {
            catch_up_selected(state, fx);
        } else {
            state.stream.finish_history();
        }
    } else {
        fx.push(Effect::LoadHistory {
            agent_id: agent_id.clone(),
            since_seq: state.stream.last_seq(),
            tail: None,
            generation,
        });
    }
}

// ---- RPC results ----

fn on_rpc_done(
    state: &mut AppState,
    request: RequestTag,
    result: Result<serde_json::Value, String>,
    fx: &mut Vec<Effect>,
) {
    if let RequestTag::Conflict { token } = request {
        if let Some(Dialog::Workflows(board)) = &mut state.dialog {
            board.done(token, result, fx);
        } else if let Some(Dialog::Conflicts(pane)) = &mut state.dialog {
            pane.done(token, result, fx);
        }
        return;
    }
    if let RequestTag::Desk { token, method } = request {
        super::desk::done(state, token, method, result, fx);
        return;
    }
    if let RequestTag::PrepareFollowup { agent_id } = request {
        let send = RequestTag::Send {
            agent_id: agent_id.clone(),
            behavior: SendBehavior::Queue,
        };
        if let Ok(status) = result
            && status["agent_id"] == serde_json::json!(agent_id)
            && status["latest_turn"].is_string()
            && status["snapshot"].is_string()
            && let Some((owner, text)) = &state.unsent
            && owner == &agent_id
        {
            fx.push(Effect::Call{request:send,method:dgc_protocol::methods::REVIEW_SEND,
                params:serde_json::json!({"agent_id":agent_id,"snapshot":status["snapshot"],"expected_turn":status["latest_turn"],"message":text,"notes":[]})});
        } else {
            on_rpc_error(
                state,
                send,
                "Cannot continue this task. Check D or resume with r.".to_owned(),
            );
        }
        return;
    }
    if let RequestTag::Review { token, method } = request {
        if let Some(Dialog::Review(pane)) = &mut state.dialog {
            pane.done(token, method, result);
        }
        return;
    }
    if let RequestTag::Runs { token, mutation } = request {
        if let Some(Dialog::Runs(browser)) = &mut state.dialog {
            browser.done(token, mutation, result, fx);
        }
        return;
    }
    match result {
        Ok(value) => on_rpc_ok(state, request, value, fx),
        Err(message) => on_rpc_error(state, request, escape_line(&message)),
    }
}

fn on_rpc_error(state: &mut AppState, request: RequestTag, message: String) {
    match request {
        RequestTag::LoadProfiles { generation } => {
            if generation == state.profile_generation
                && let Some(Dialog::NewAgent(form)) = &mut state.dialog
            {
                form.error = Some(message);
                return;
            }
            if let Some(form) = current_handoff(state, generation) {
                form.error = Some(message);
            }
            return;
        }
        RequestTag::Handoff {
            generation,
            preview,
        } => {
            if let Some(form) = current_handoff(state, generation) {
                form.submitting = false;
                form.preview_failed = preview;
                form.error = Some(message);
            } else if !preview {
                state.set_error(message);
            }
            return;
        }
        RequestTag::Send { agent_id, .. } => {
            if let Some((sent_to, text)) = state.unsent.take()
                && sent_to == agent_id
                && state
                    .tree
                    .agent(&agent_id)
                    .is_some_and(|a| a.state != AgentState::Archived)
            {
                if state.draft_is_empty(&agent_id) {
                    state.draft_mut(&agent_id).set_text(&text);
                } else {
                    state.failed_drafts.entry(agent_id).or_default().push(text);
                    state.set_error(format!(
                        "{message} · Ctrl-Y in original input recovers failed draft"
                    ));
                    return;
                }
            }
        }
        RequestTag::PermissionDetail { permission_id } => {
            if matches!(&state.dialog,Some(Dialog::PermissionNotice(PermissionNotice::Loading(id))) if *id==permission_id)
            {
                state.dismissed.insert(permission_id);
                state.open_dialog(Dialog::PermissionNotice(PermissionNotice::LoadFailed));
            }
            return;
        }
        RequestTag::Respond { permission_id } => {
            finish_failed_permission_reply(state, &permission_id);
        }
        RequestTag::CreateAgent => {
            if let Some(Dialog::NewAgent(form)) = &mut state.dialog {
                form.submitting = false;
                form.error = Some(message.clone());
            }
        }
        RequestTag::CreateWorkspace => {
            if let Some(Dialog::NewWorkspace(form)) = &mut state.dialog {
                form.submitting = false;
                form.error = Some(message.clone());
            }
        }
        RequestTag::Conflict { .. }
        | RequestTag::Desk { .. }
        | RequestTag::PrepareFollowup { .. }
        | RequestTag::Review { .. }
        | RequestTag::Runs { .. }
        | RequestTag::Interrupt { .. }
        | RequestTag::Resume { .. }
        | RequestTag::Archive { .. }
        | RequestTag::LoadHistory { .. } => {}
    }
    state.set_error(message);
}

fn finish_failed_permission_reply(state: &mut AppState, id: &PermissionId) {
    if let Some(Dialog::Permission {
        permission,
        sending,
        ..
    }) = &mut state.dialog
        && &permission.id == id
    {
        // A pending request can be retried. Settle shows a notice if it is gone.
        *sending = false;
    }
}

fn on_rpc_ok(
    state: &mut AppState,
    request: RequestTag,
    value: serde_json::Value,
    fx: &mut Vec<Effect>,
) {
    if !matches!(
        request,
        RequestTag::LoadProfiles { .. } | RequestTag::Handoff { preview: true, .. }
    ) {
        state.clear_error();
    }
    match request {
        RequestTag::LoadProfiles { generation } => {
            if generation != state.profile_generation {
                return;
            }
            match serde_json::from_value::<ProfileListResult>(value) {
                Ok(mut result) => {
                    result.profiles.sort_by(|a, b| a.name.cmp(&b.name));
                    match &mut state.dialog {
                        Some(Dialog::NewAgent(form)) => form.profiles = result.profiles,
                        Some(Dialog::Handoff(form)) => form.profiles = result.profiles,
                        _ => {}
                    }
                }
                Err(_) => on_rpc_error(state, request, "could not read profiles".to_owned()),
            }
        }
        RequestTag::Handoff {
            generation,
            preview,
        } => {
            let result = serde_json::from_value::<AgentHandoffResult>(value);
            match result {
                Ok(result) if preview && result.agent.is_none() => {
                    if let Some(form) = current_handoff(state, generation) {
                        form.preview = Some(result.prompt);
                        form.rearm();
                    }
                }
                Ok(AgentHandoffResult {
                    agent: Some(agent), ..
                }) if !preview => {
                    let waiting =
                        current_handoff(state, generation).is_some_and(|form| form.submitting);
                    if waiting {
                        state.close_dialog();
                    }
                    insert_created_agent(state, agent, waiting);
                }
                _ => on_rpc_error(state, request, "could not read handoff result".to_owned()),
            }
        }
        RequestTag::Send { behavior, .. } => {
            state.unsent = None;
            if behavior != SendBehavior::Queue {
                state.send_mode = SendBehavior::Queue;
            }
            // A queued message shows in the stream only once delivered:
            // say it was accepted, or the user may send it again.
            if let Ok(outcome) = serde_json::from_value::<SendOutcome>(value["outcome"].clone()) {
                state.set_notice(outcome_notice(outcome));
            } else if value["sent"] == true {
                state.set_notice("Follow-up sent");
            }
        }
        RequestTag::PermissionDetail { ref permission_id } => {
            if !matches!(&state.dialog,Some(Dialog::PermissionNotice(PermissionNotice::Loading(id))) if id==permission_id)
            {
                return;
            }
            match serde_json::from_value::<PendingPermission>(value) {
                Ok(detail)
                    if detail.id == *permission_id
                        && state
                            .permissions
                            .contains(&PermissionSummary::from(&detail)) =>
                {
                    state.open_dialog(Dialog::permission(detail));
                }
                _ => on_rpc_error(state, request, "invalid permission detail".into()),
            }
        }
        RequestTag::Respond { permission_id } => {
            if state
                .dialog
                .as_ref()
                .and_then(Dialog::pending_reason_denial)
                == Some(&permission_id)
            {
                state.open_dialog(Dialog::PermissionNotice(PermissionNotice::DenialSent));
            }
            remove_permission(state, &permission_id);
        }
        RequestTag::CreateAgent => {
            // Only the form that submitted (still open) is closed, and only
            // then does the new agent take the cursor: after Esc the user
            // has moved on, and x/r/A must keep acting on their selection.
            let waiting = matches!(&state.dialog, Some(Dialog::NewAgent(form)) if form.submitting);
            if waiting {
                state.close_dialog();
            }
            match serde_json::from_value::<Agent>(value) {
                Ok(agent) => insert_created_agent(state, agent, waiting),
                Err(_) => request_snapshot(state, fx, false),
            }
        }
        RequestTag::CreateWorkspace => {
            let waiting =
                matches!(&state.dialog, Some(Dialog::NewWorkspace(form)) if form.submitting);
            if waiting {
                state.close_dialog();
            }
            match serde_json::from_value::<Workspace>(value) {
                Ok(workspace) => {
                    let node = NodeId::Workspace(workspace.id.clone());
                    state.tree.insert_workspace(workspace);
                    if waiting && state.focus != Focus::Input {
                        state.tree.reveal(&node);
                    }
                }
                Err(_) => request_snapshot(state, fx, false),
            }
        }
        RequestTag::Conflict { .. }
        | RequestTag::Desk { .. }
        | RequestTag::PrepareFollowup { .. }
        | RequestTag::Review { .. }
        | RequestTag::Runs { .. }
        | RequestTag::Interrupt { .. }
        | RequestTag::Resume { .. }
        | RequestTag::Archive { .. }
        | RequestTag::LoadHistory { .. } => {}
    }
}

fn current_handoff(state: &mut AppState, generation: u64) -> Option<&mut HandoffForm> {
    match &mut state.dialog {
        Some(Dialog::Handoff(form)) if form.generation == generation => Some(form),
        _ => None,
    }
}

fn insert_created_agent(state: &mut AppState, agent: Agent, reveal: bool) {
    let node = NodeId::Agent(agent.id.clone());
    state.tree.insert_agent(agent);
    if reveal && state.focus != Focus::Input {
        state.tree.reveal(&node);
    }
}

/// The status line's word on how `agent.send` delivered a message.
fn outcome_notice(outcome: SendOutcome) -> &'static str {
    match outcome {
        SendOutcome::Queued => "queued \u{2014} delivered when the turn ends",
        SendOutcome::Sent => "sent",
        SendOutcome::Steered => "steered",
        SendOutcome::InterruptedAndSent => "interrupted and sent",
    }
}

/// The call effect for `method` with the serialized `params`.
fn call(
    request: RequestTag,
    method: &'static str,
    params: serde_json::Result<serde_json::Value>,
) -> Result<Effect, String> {
    match params {
        Ok(params) => Ok(Effect::Call {
            request,
            method,
            params,
        }),
        Err(_) => Err("could not encode the request".to_owned()),
    }
}

/// Push `effect`, or show why there is none.
fn push_call(state: &mut AppState, fx: &mut Vec<Effect>, effect: Result<Effect, String>) {
    match effect {
        Ok(effect) => fx.push(effect),
        Err(message) => state.set_error(message),
    }
}

// ---- keys ----

fn on_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    if key.ctrl
        && key.key == Key::Char('c')
        && !matches!(state.dialog, Some(Dialog::PermissionNotice(_)))
    {
        fx.push(Effect::Quit);
        return;
    }
    match state.focus {
        Focus::Tree => tree_key(state, key, fx),
        Focus::Input => input_key(state, key, fx),
        Focus::Dialog => dialog_key(state, key, fx),
    }
}

/// Paste inserts one line into the focused text field. It never acts as keys.
fn on_paste(state: &mut AppState, text: &str) {
    let editor = match state.focus {
        Focus::Input => Some(&mut state.input),
        Focus::Dialog => match &mut state.dialog {
            Some(Dialog::Handoff(form)) if form.field == HandoffField::Mode && !form.submitting => {
                form.rearm();
                form.mode_editor()
            }
            Some(Dialog::Handoff(_) | Dialog::Attention { .. }) => None,
            Some(Dialog::Desk(form)) => {
                if form.editor().is_some() {
                    form.selected = 0;
                    form.anchor = None;
                    form.offset = 0;
                }
                form.editor()
            }
            Some(Dialog::Workflows(board)) => board.editor(),
            Some(Dialog::Conflicts(pane)) => pane.editor(),
            Some(Dialog::Review(pane)) => pane.editor(),
            Some(Dialog::Runs(browser)) => browser.editor(),
            Some(Dialog::NewAgent(form)) => form.editor_mut(),
            Some(Dialog::NewWorkspace(form)) => form.editor_mut(),
            Some(Dialog::Permission {
                input: Some(input),
                sending: false,
                ..
            }) => Some(&mut input.editor),
            Some(
                Dialog::Permission { .. }
                | Dialog::PermissionNotice(_)
                | Dialog::ConfirmArchive { .. },
            )
            | None => None,
        },
        Focus::Tree => None,
    };
    if let Some(editor) = editor {
        editor.paste(text);
    }
}

/// Keys that work in both the tree and the input: send mode and scrolling.
fn common_key(state: &mut AppState, key: &KeyInput) -> bool {
    if key.ctrl || key.alt {
        return false;
    }
    match key.key {
        Key::Tab => state.send_mode = next_mode(state.send_mode, true),
        Key::BackTab => state.send_mode = next_mode(state.send_mode, false),
        Key::PageUp => state.stream.scroll_up(state.page_lines()),
        Key::PageDown => state.stream.scroll_down(state.page_lines()),
        _ => return false,
    }
    true
}

fn next_mode(mode: SendBehavior, forward: bool) -> SendBehavior {
    use SendBehavior::{Interrupt, Queue, Steer};
    match (mode, forward) {
        (Queue, true) | (Interrupt, false) => Steer,
        (Steer, true) | (Queue, false) => Interrupt,
        (Interrupt, true) | (Steer, false) => Queue,
    }
}

fn tree_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    if common_key(state, &key) || key.ctrl || key.alt {
        return;
    }
    match key.key {
        Key::Up => move_cursor(state, -1),
        Key::Down => move_cursor(state, 1),
        Key::Left => collapse_or_go_to_parent(state),
        Key::Right => expand_or_enter(state),
        Key::Enter => toggle_or_enter(state),
        Key::Char(c) => tree_char(state, c, fx),
        _ => {}
    }
}

pub(super) fn tree_char(state: &mut AppState, c: char, fx: &mut Vec<Effect>) {
    use super::desk::{Action, Desk};
    match c {
        'g' => state.fold_tools = !state.fold_tools,
        'N' | 'P' | '?' | '/' | 'l' | 'f' | 'T' => {
            let action = match c {
                '?' => Action::Palette(state.tree.cursor().cloned()),
                '/' => Action::Search(
                    state
                        .tree
                        .agents_in_order()
                        .iter()
                        .map(|a| {
                            let branch = state
                                .tree
                                .workspace(&a.workspace_id)
                                .and_then(|w| w.branch.as_deref())
                                .unwrap_or("");
                            (
                                a.id.clone(),
                                format!(
                                    "{} · {} · {}",
                                    escape_line(&a.title),
                                    escape_line(branch),
                                    a.id
                                ),
                            )
                        })
                        .collect(),
                ),
                'T' if !crate::endpoint::remote() => Action::Files(super::files::Page::Opened),
                'f' if !crate::endpoint::remote() => {
                    Action::Files(super::files::Page::Paths(vec![]))
                }
                'P' if !crate::endpoint::remote() => Action::Project,
                'N' => {
                    let Some(p) = cursor_project(state) else {
                        state.set_error("Select project first".into());
                        return;
                    };
                    Action::Task(p)
                }
                'l' => {
                    let Some(w) = cursor_workspace(state) else {
                        state.set_error("Select workspace first".into());
                        return;
                    };
                    Action::Logs(w)
                }
                _ => {
                    state.set_error("File browsing and registration are local only".into());
                    return;
                }
            };
            let mut form = Desk::new(action);
            if matches!(c, 'f' | 'l' | 'T') && !crate::endpoint::remote() {
                let Some(w) = cursor_workspace(state).and_then(|id| state.tree.workspace(&id))
                else {
                    state.set_error("Select workspace first".into());
                    return;
                };
                form.target = Some(super::files::Target {
                    workspace: w.id.clone(),
                    root: w.path.clone(),
                    agent: state.selected_agent_id(),
                });
                if c == 'T' {
                    super::files::request(&mut form, super::files::ReadRequest::Tmux(None), fx)
                } else if c == 'f' {
                    super::files::request(&mut form, super::files::ReadRequest::List, fx)
                }
            }
            state.open_dialog(Dialog::Desk(Box::new(form)));
        }
        'z' => state.zoom = !state.zoom,
        'k' => move_cursor(state, -1),
        'j' => move_cursor(state, 1),
        'i' => focus_input(state),
        'q' => fx.push(Effect::Quit),
        'x' => agent_call(state, fx, AGENT_INTERRUPT, |agent_id| {
            RequestTag::Interrupt { agent_id }
        }),
        'r' => agent_call(state, fx, AGENT_RESUME, |agent_id| RequestTag::Resume {
            agent_id,
        }),
        'D' => {
            if let Some(id) = state
                .selected_agent()
                .map(|a| a.id.to_string())
                .or_else(|| cursor_workspace(state).map(|w| w.to_string()))
            {
                state.open_dialog(Dialog::Review(Box::new(super::review::Pane::new(
                    id, None, fx,
                ))));
            }
        }
        '!' => {
            let mut entries = Vec::new();
            for p in &state.permissions {
                entries.push((
                    &p.created_at,
                    p.agent_id.clone(),
                    crate::output::permission_kind(p.kind),
                ));
            }
            for a in state.tree.agents_in_order() {
                if a.state == AgentState::Failed {
                    entries.push((&a.created_at, a.id.clone(), "failed"));
                }
            }
            entries.sort_by(|a, b| b.0.cmp(a.0));
            let rows = entries
                .into_iter()
                .map(|(_, id, label)| {
                    let name = state
                        .tree
                        .agent(&id)
                        .map(|a| escape_line(&a.title))
                        .unwrap_or_default();
                    let line = format!("{label:9} {id}  {name}");
                    (Some(id), line)
                })
                .collect();
            let token = dgc_protocol::ids::RunId::generate();
            fx.push(Effect::LoadAttention(token.clone()));
            state.open_dialog(Dialog::Attention {
                rows,
                selected: 0,
                loading: Some(token),
                error: None,
            });
        }
        'G' => state.open_dialog(Dialog::Workflows(Box::new(super::workflows::Board::new(
            cursor_project(state),
            fx,
        )))),
        'W' => state.open_dialog(Dialog::Conflicts(Box::new(super::conflicts::Pane::new(fx)))),
        'B' => state.open_dialog(Dialog::Runs(Box::new(super::runs::Browser::new(
            cursor_project(state),
            fx,
        )))),
        'H' => open_handoff(state, fx),
        'A' => match state.selected_agent() {
            Some(agent) => {
                let dialog = Dialog::ConfirmArchive {
                    agent_id: agent.id.clone(),
                    title: escape_line(&agent.title),
                };
                state.open_dialog(dialog);
            }
            None => state.set_error("select an agent first".to_owned()),
        },
        'n' => match cursor_workspace(state) {
            Some(workspace_id) => {
                state.open_dialog(Dialog::NewAgent(NewAgentForm::new(workspace_id)));
                state.profile_generation = state.profile_generation.wrapping_add(1);
                fx.push(Effect::Call {
                    request: RequestTag::LoadProfiles {
                        generation: state.profile_generation,
                    },
                    method: PROFILE_LIST,
                    params: serde_json::json!({}),
                });
            }
            None => state.set_error("select a workspace first".to_owned()),
        },
        'w' => match cursor_project(state) {
            Some(project_id) => {
                state.open_dialog(Dialog::NewWorkspace(NewWorkspaceForm::new(project_id)));
            }
            None => state.set_error("select a project first".to_owned()),
        },
        'p' => go_to_next_waiting_agent(state, fx),
        'R' => {
            if state.status.connection == ConnectionState::Connected {
                request_snapshot(state, fx, false);
            } else {
                state.set_error("not connected to the daemon".to_owned());
            }
        }
        _ => {}
    }
}

fn open_handoff(state: &mut AppState, fx: &mut Vec<Effect>) {
    let Some((agent_id, provider)) = state
        .selected_agent()
        .map(|agent| (agent.id.clone(), agent.provider.other()))
    else {
        state.set_error("select an agent first".to_owned());
        return;
    };
    state.profile_generation = state.profile_generation.wrapping_add(1);
    let generation = state.profile_generation;
    let form = HandoffForm::new(agent_id, provider, generation);
    let preview = handoff_call(&form, true);
    state.open_dialog(Dialog::Handoff(form));
    push_call(state, fx, preview);
    fx.push(Effect::Call {
        request: RequestTag::LoadProfiles { generation },
        method: PROFILE_LIST,
        params: serde_json::json!({}),
    });
}

fn refresh_handoff(state: &mut AppState, generation: u64, fx: &mut Vec<Effect>) {
    let Some(form) = current_handoff(state, generation).filter(|form| form.submitting) else {
        return;
    };
    form.submitting = false;
    form.error = None;
    form.preview = None;
    form.preview_failed = false;
    form.preview_changed = true;
    form.scroll = 0;
    form.rearm();
    let preview = handoff_call(form, true);
    push_call(state, fx, preview);
}

fn handoff_call(form: &HandoffForm, preview: bool) -> Result<Effect, String> {
    call(
        RequestTag::Handoff {
            generation: form.generation,
            preview,
        },
        AGENT_HANDOFF,
        serde_json::to_value(form.params(preview)),
    )
}

/// `method` with the selected agent's id, for interrupt and resume.
fn agent_call(
    state: &mut AppState,
    fx: &mut Vec<Effect>,
    method: &'static str,
    tag: impl FnOnce(AgentId) -> RequestTag,
) {
    let Some(agent_id) = state.selected_agent_id() else {
        state.set_error("select an agent first".to_owned());
        return;
    };
    let params = AgentIdParams {
        id: agent_id.clone(),
    };
    push_call(
        state,
        fx,
        call(tag(agent_id), method, serde_json::to_value(&params)),
    );
}

pub(super) fn cursor_workspace(state: &AppState) -> Option<WorkspaceId> {
    match state.tree.cursor()? {
        NodeId::Workspace(id) => Some(id.clone()),
        NodeId::Agent(id) => state.tree.agent(id).map(|a| a.workspace_id.clone()),
        NodeId::Project(_) => None,
    }
}

fn cursor_project(state: &AppState) -> Option<dgc_protocol::ids::ProjectId> {
    match state.tree.cursor()? {
        NodeId::Project(id) => Some(id.clone()),
        NodeId::Workspace(id) => state.tree.workspace(id).map(|w| w.project_id.clone()),
        NodeId::Agent(id) => {
            let workspace_id = &state.tree.agent(id)?.workspace_id;
            state
                .tree
                .workspace(workspace_id)
                .map(|w| w.project_id.clone())
        }
    }
}

fn move_cursor(state: &mut AppState, delta: isize) {
    let rows = state.rows();
    if rows.is_empty() {
        return;
    }
    let target = match state.cursor_index() {
        Some(index) => index
            .saturating_add_signed(delta)
            .min(rows.len().saturating_sub(1)),
        None => 0,
    };
    state.tree.set_cursor(rows[target].node.clone());
}

fn focus_input(state: &mut AppState) {
    if let Some(agent_id) = state.selected_agent_id() {
        state.bind_draft(&agent_id);
        state.focus = Focus::Input;
    } else {
        state.set_error("select an agent first".to_owned());
    }
}

fn toggle_or_enter(state: &mut AppState) {
    let rows = state.rows();
    let Some(row) = state.cursor_index().map(|i| &rows[i]) else {
        return;
    };
    match row.expanded {
        Some(true) => state.tree.collapse(row.node.clone()),
        Some(false) => state.tree.expand(&row.node),
        None => focus_input(state),
    }
}

fn expand_or_enter(state: &mut AppState) {
    let rows = state.rows();
    let Some(index) = state.cursor_index() else {
        return;
    };
    let row = &rows[index];
    match row.expanded {
        Some(false) => state.tree.expand(&row.node),
        Some(true) => {
            if let Some(child) = rows.get(index + 1).filter(|r| r.depth > row.depth) {
                state.tree.set_cursor(child.node.clone());
            }
        }
        None => focus_input(state),
    }
}

fn collapse_or_go_to_parent(state: &mut AppState) {
    let rows = state.rows();
    let Some(index) = state.cursor_index() else {
        return;
    };
    let row = &rows[index];
    if row.expanded == Some(true) {
        state.tree.collapse(row.node.clone());
    } else if let Some(parent) = &row.parent {
        state.tree.set_cursor(parent.clone());
    }
}

/// `p`: move to the next agent with a pending permission request (wrapping)
/// and show its dialog even if it was closed before.
fn go_to_next_waiting_agent(state: &mut AppState, fx: &mut Vec<Effect>) {
    let agents = state.tree.agents_in_order();
    let current = state
        .selected_agent_id()
        .and_then(|id| agents.iter().position(|a| a.id == id));
    let waiting = |agent: &Agent| state.permissions.iter().any(|p| p.agent_id == agent.id);
    let start = current.map_or(0, |i| i + 1);
    let next = agents[start.min(agents.len())..]
        .iter()
        .chain(agents[..start.min(agents.len())].iter())
        .find(|a| waiting(a))
        .map(|a| a.id.clone());
    let Some(agent_id) = next else {
        state.set_error(
            if state.permissions_ready {
                "no permission request is pending"
            } else {
                "pending permissions unknown"
            }
            .to_owned(),
        );
        return;
    };
    let permission = state
        .permissions
        .iter()
        .find(|p| p.agent_id == agent_id)
        .cloned();
    state.tree.reveal(&NodeId::Agent(agent_id));
    if let Some(permission) = permission {
        state.dismissed.remove(&permission.id);
        review_permission(state, permission, fx);
    }
}

fn input_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    if key.ctrl && !key.alt {
        match key.key {
            Key::Char('y') => {
                if let Some(id) = state.input_target().map(|a| a.id.clone())
                    && let Some(items) = state.failed_drafts.get_mut(&id)
                    && let Some(previous) = items.pop()
                {
                    if !state.input.is_empty() {
                        items.push(state.input.take());
                    }
                    state.input.set_text(&previous);
                }
                return;
            }
            Key::Char('n') => {
                state.input.newline();
                return;
            }
            Key::Char('f') => {
                if crate::endpoint::remote() {
                    state.set_error("Path completion is local only".into());
                    return;
                }
                if let Some(root) = state
                    .input_target()
                    .and_then(|a| state.tree.workspace(&a.workspace_id))
                    .map(|w| w.path.clone())
                    && let Err(msg) = state.input.complete_path(&root)
                {
                    state.set_error(msg);
                }
                return;
            }
            _ => {}
        }
    }
    if common_key(state, &key) {
        return;
    }
    match key.key {
        Key::Esc if !key.ctrl && !key.alt => state.focus = Focus::Tree,
        Key::Enter if !key.ctrl && !key.alt => send_message(state, fx),
        _ => {
            state.input.handle(&key);
        }
    }
}

fn send_message(state: &mut AppState, fx: &mut Vec<Effect>) {
    let text = state.input.text().to_owned();
    if text.trim().is_empty() {
        return;
    }
    let Some(agent_id) = state.input_target().map(|a| a.id.clone()) else {
        state.set_error("select an agent first".to_owned());
        return;
    };
    if state.unsent.is_some() {
        state.set_error("Waiting for previous send".into());
        return;
    }
    if state
        .input_target()
        .is_some_and(|a| a.state == AgentState::Stopped && a.stop_when_idle)
    {
        if state.send_mode != SendBehavior::Queue {
            state.set_error("Use queue for a one-turn follow-up".into());
            return;
        }
        fx.push(Effect::Call {
            request: RequestTag::PrepareFollowup {
                agent_id: agent_id.clone(),
            },
            method: dgc_protocol::methods::REVIEW_STATUS,
            params: serde_json::json!({"id":agent_id}),
        });
        state.unsent = Some((agent_id, state.input.take()));
        return;
    }
    let params = AgentSendParams {
        agent_id: agent_id.clone(),
        text: text.clone(),
        behavior: state.send_mode,
    };
    let request = RequestTag::Send {
        agent_id: agent_id.clone(),
        behavior: params.behavior,
    };
    match call(request, AGENT_SEND, serde_json::to_value(&params)) {
        Ok(effect) => {
            fx.push(effect);
            state.input.take();
            state.unsent = Some((agent_id, text));
            // Follow the conversation again.
            state.stream.scroll_down(usize::MAX);
        }
        Err(message) => state.set_error(message),
    }
}

// ---- dialogs ----

fn dialog_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    match &state.dialog {
        Some(Dialog::Workflows(_)) => {
            let Some(Dialog::Workflows(board)) = &mut state.dialog else {
                return;
            };
            use super::workflows::Navigation;
            match board.key(key, state.size, fx) {
                Navigation::Stay => (),
                Navigation::Close => state.close_dialog(),
                Navigation::Step => {
                    if let Some(Dialog::Workflows(board)) = state.dialog.take() {
                        state.dialog = Some(Dialog::Conflicts(Box::new(
                            super::conflicts::Pane::for_step(board, fx),
                        )));
                    }
                }
            }
        }
        Some(Dialog::Conflicts(current)) => {
            if key.printable() == Some('D')
                && let Some(target) = current.review_target()
            {
                let previous = state.dialog.take().map(Box::new);
                state.dialog = Some(Dialog::Review(Box::new(super::review::Pane::new(
                    target, previous, fx,
                ))));
            } else if let Some(Dialog::Conflicts(pane)) = &mut state.dialog
                && pane.key(key, state.size, fx)
            {
                if let Some(mut previous) = pane.previous.take() {
                    previous.refresh(fx);
                    state.dialog = Some(Dialog::Workflows(previous));
                } else {
                    state.close_dialog();
                }
            }
        }
        Some(Dialog::Desk(_)) => super::desk::key(state, key, fx),
        Some(Dialog::Attention { .. }) => {
            if let Some(Dialog::Attention { rows, selected, .. }) = &mut state.dialog {
                match key.key {
                    Key::Esc => state.close_dialog(),
                    Key::Up => *selected = selected.saturating_sub(1),
                    Key::Down => *selected = (*selected + 1).min(rows.len().saturating_sub(1)),
                    Key::Enter => {
                        let target = rows.get(*selected).and_then(|(id, _)| id.clone());
                        state.close_dialog();
                        if let Some(id) = target
                            && state.tree.agent(&id).is_some()
                        {
                            state.tree.reveal(&NodeId::Agent(id));
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Dialog::Permission { .. }) => permission_key(state, &key, fx),
        Some(Dialog::PermissionNotice(notice)) => {
            if key.key == Key::Esc && !key.ctrl && !key.alt {
                if let PermissionNotice::Loading(id) = notice {
                    state.dismissed.insert(id.clone());
                }
                state.close_dialog();
                state.focus = Focus::Tree;
            }
        }
        Some(Dialog::Review(_)) => {
            if let Some(Dialog::Review(pane)) = &mut state.dialog
                && pane.key(key, fx)
            {
                if let Some(previous) = pane.previous.take() {
                    state.dialog = Some(*previous);
                } else {
                    state.close_dialog();
                }
            }
        }
        Some(Dialog::Runs(current))
            if key.printable() == Some('D') && current.review_target().is_some() =>
        {
            if let Some(Dialog::Runs(previous)) = state.dialog.take()
                && let Some(target) = previous.review_target()
            {
                state.dialog = Some(Dialog::Review(Box::new(super::review::Pane::new(
                    target,
                    Some(Box::new(Dialog::Runs(previous))),
                    fx,
                ))));
            }
        }
        Some(Dialog::Runs(_)) => {
            if let Some(Dialog::Runs(browser)) = &mut state.dialog
                && browser.key(key, fx)
            {
                state.close_dialog();
            }
        }
        Some(Dialog::Handoff(_)) => handoff_key(state, key, fx),
        Some(Dialog::NewAgent(_)) => agent_form_key(state, key, fx),
        Some(Dialog::NewWorkspace(_)) => workspace_form_key(state, key, fx),
        Some(Dialog::ConfirmArchive { .. }) => archive_key(state, &key, fx),
        None => state.focus = state.focus_before_dialog,
    }
}

fn handoff_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    let Some(Dialog::Handoff(form)) = &mut state.dialog else {
        return;
    };
    if form.submitting || key.ctrl || key.alt {
        return;
    }
    match key.key {
        Key::Esc => state.close_dialog(),
        Key::Enter => {
            if form.ticks_until_armed > 0 || form.preview.is_none() {
                return;
            }
            let preview = form.preview.as_deref().unwrap_or_default();
            let layout = handoff_layout(state.size, preview, form.auto_approve_mode());
            if layout.visible_rows == 0 {
                return;
            }
            if let Err(error) =
                dgc_daemon::provider::validate_mode(form.provider, form.mode_value())
            {
                form.error = Some(escape_line(&error));
                return;
            }
            match handoff_call(form, false) {
                Ok(effect) => {
                    form.error = None;
                    form.submitting = true;
                    fx.push(effect);
                }
                Err(error) => form.error = Some(error),
            }
        }
        Key::Tab | Key::BackTab if form.field == HandoffField::Profile => {
            form.cycle_profile(key.key == Key::Tab);
        }
        Key::Tab if form.field == HandoffField::Provider => form.toggle_provider(),
        Key::BackTab | Key::Up => form.move_field(false),
        Key::Down => form.move_field(true),
        Key::PageUp | Key::PageDown => {
            if let Some(preview) = &form.preview {
                let layout = handoff_layout(state.size, preview, form.auto_approve_mode());
                let scroll = form.scroll.min(layout.max_scroll());
                form.scroll = if key.key == Key::PageUp {
                    scroll.saturating_sub(layout.visible_rows)
                } else {
                    (scroll + layout.visible_rows).min(layout.max_scroll())
                };
            }
        }
        _ => {
            if let Some(editor) = form.mode_editor() {
                editor.handle(&key);
                form.rearm();
            }
        }
    }
}

fn permission_key(state: &mut AppState, key: &KeyInput, fx: &mut Vec<Effect>) {
    if matches!(
        &state.dialog,
        Some(Dialog::Permission { input: Some(_), .. })
    ) {
        permission_input_key(state, key, fx);
        return;
    }
    if key.ctrl || key.alt {
        return;
    }
    let Some(Dialog::Permission {
        permission,
        sending,
        ticks_until_armed,
        seen_end,
        ..
    }) = &state.dialog
    else {
        return;
    };
    if key.key == Key::Esc {
        // Closing leaves the request pending.
        state.dismissed.insert(permission.id.clone());
        state.close_dialog();
        return;
    }
    let motion = match key.key {
        Key::Up => Some(ScrollMotion::Lines(-1)),
        Key::Down => Some(ScrollMotion::Lines(1)),
        Key::PageUp => Some(ScrollMotion::PageUp),
        Key::PageDown => Some(ScrollMotion::PageDown),
        Key::Home => Some(ScrollMotion::Home),
        Key::End => Some(ScrollMotion::End),
        _ => None,
    };
    if let Some(motion) = motion {
        state.scroll_permission(motion);
        return;
    }
    if *sending || *ticks_until_armed > 0 {
        return;
    }
    let kind = permission.kind;
    let can_approve = *seen_end;
    match key.key {
        Key::Char('d') => send_permission(state, fx, Decision::Deny, None, None),
        Key::Char('m') if state.permission_can_explain_denial(permission) => {
            open_permission_input(state, PermissionInputKind::Reason);
        }
        _ if kind == PermissionKind::Question => question_key(state, key, fx, can_approve),
        Key::Char('a') if can_approve => {
            send_permission(state, fx, Decision::Allow, None, None);
        }
        Key::Char('s')
            if can_approve && permission.session_scope && kind != PermissionKind::Plan =>
        {
            send_permission(state, fx, Decision::AllowForSession, None, None);
        }
        _ => {}
    }
}

fn question_key(state: &mut AppState, key: &KeyInput, fx: &mut Vec<Effect>, can_approve: bool) {
    let Some(Dialog::Permission {
        permission, draft, ..
    }) = &mut state.dialog
    else {
        return;
    };
    let Some(questions) = permission.questions.as_deref() else {
        return;
    };
    let Some(question) = questions.get(draft.current) else {
        return;
    };
    let submit = key.key == Key::Enter && can_approve && draft.complete();
    let Some(answer) = draft.answers.get_mut(draft.current) else {
        return;
    };
    match key.key {
        Key::Enter if submit => {
            let answers = Some(draft.answers.clone());
            send_permission(state, fx, Decision::Allow, answers, None);
        }
        Key::Tab | Key::BackTab => {
            let len = questions.len();
            let delta = if key.key == Key::Tab { 1 } else { len - 1 };
            draft.current = (draft.current + delta) % len;
            draft.option_cursor = None;
            state.reveal_question();
        }
        Key::Char('o') => open_permission_input(state, PermissionInputKind::Other),
        Key::Char(c @ '1'..='9') => {
            let index = (c as usize) - ('1' as usize);
            if let Some(option) = question.options.get(index) {
                draft.option_cursor = Some(index);
                if !question.multi_select {
                    answer.labels = vec![option.label.clone()];
                    if answer.other.take().is_some() {
                        state.sync_permission_view(true);
                    }
                }
            }
        }
        Key::Char(' ') if question.multi_select => {
            if let Some(option) = draft.option_cursor.and_then(|i| question.options.get(i)) {
                if let Some(index) = answer
                    .labels
                    .iter()
                    .position(|label| label == &option.label)
                {
                    answer.labels.remove(index);
                } else {
                    answer.labels.push(option.label.clone());
                }
            }
        }
        _ => {}
    }
}

fn open_permission_input(state: &mut AppState, kind: PermissionInputKind) {
    if let Some(Dialog::Permission { draft, input, .. }) = &mut state.dialog {
        let mut editor = LineEditor::default();
        if kind == PermissionInputKind::Other
            && let Some(text) = draft
                .answers
                .get(draft.current)
                .and_then(|answer| answer.other.as_deref())
        {
            editor.set_text(text);
        }
        *input = Some(PermissionInput { kind, editor });
    }
    state.sync_permission_view(false);
}

fn permission_input_key(state: &mut AppState, key: &KeyInput, fx: &mut Vec<Effect>) {
    // A resize can hide the editor. A confirmation must target a visible field.
    let confirms = key.key == Key::Enter && !key.ctrl && !key.alt;
    if confirms
        && !state
            .permission_layout(state.size)
            .is_some_and(|layout| !layout.too_small)
    {
        return;
    }
    let Some(Dialog::Permission {
        permission,
        draft,
        input,
        ticks_until_armed,
        sending: false,
        ..
    }) = &mut state.dialog
    else {
        return;
    };
    let Some(field) = input.as_mut() else {
        return;
    };
    let mut changed_rows = false;
    if confirms {
        if *ticks_until_armed != 0 {
            return;
        }
        let text = field.editor.text();
        match field.kind {
            PermissionInputKind::Other => {
                if text.len() > MAX_ANSWER_BYTES {
                    state.set_error(format!("other answer exceeds {MAX_ANSWER_BYTES} bytes"));
                    return;
                }
                let answer = &mut draft.answers[draft.current];
                // Blank input clears a previous free-text answer. A
                // single-select choice remains selected if nothing was added.
                let saved = (!text.trim().is_empty()).then(|| text.to_owned());
                if saved.is_some()
                    && permission
                        .questions
                        .as_ref()
                        .is_some_and(|questions| !questions[draft.current].multi_select)
                {
                    answer.labels.clear();
                }
                // Saved text changes wrapped rows and invalidates old reading progress.
                changed_rows = answer.other != saved;
                answer.other = saved;
            }
            PermissionInputKind::Reason => {
                let reason = (!text.trim().is_empty()).then(|| text.to_owned());
                if text.len() > MAX_DENY_MESSAGE_BYTES {
                    state.set_error(format!(
                        "denial reason exceeds {MAX_DENY_MESSAGE_BYTES} bytes"
                    ));
                    return;
                }
                send_permission(state, fx, Decision::Deny, None, reason);
                return;
            }
        }
    } else if key.key != Key::Esc || key.ctrl || key.alt {
        field.editor.handle(key);
        return;
    }
    *input = None;
    state.sync_permission_view(changed_rows);
    state.rearm_permission();
}

fn send_permission(
    state: &mut AppState,
    fx: &mut Vec<Effect>,
    decision: Decision,
    answers: Option<Vec<QuestionAnswer>>,
    message: Option<String>,
) {
    if !state.permissions_ready {
        return;
    }
    if decision != Decision::Deny
        && !state
            .permission_layout(state.size)
            .is_some_and(|layout| !layout.too_small)
    {
        return;
    }
    // Confirm the owner still supports reason text after any snapshot update.
    if message.is_some()
        && !matches!(&state.dialog, Some(Dialog::Permission { permission, .. })
            if state.permission_can_explain_denial(permission))
    {
        return;
    }
    let Some(Dialog::Permission {
        permission,
        sending,
        ..
    }) = &mut state.dialog
    else {
        return;
    };
    let params = PermissionRespondParams {
        id: permission.id.clone(),
        decision,
        answers,
        message,
    };
    let request = RequestTag::Respond {
        permission_id: permission.id.clone(),
    };
    match call(request, PERMISSION_RESPOND, serde_json::to_value(&params)) {
        Ok(effect) => {
            *sending = true;
            fx.push(effect);
        }
        Err(message) => state.set_error(message),
    }
}

fn archive_key(state: &mut AppState, key: &KeyInput, fx: &mut Vec<Effect>) {
    let Some(Dialog::ConfirmArchive { agent_id, .. }) = &state.dialog else {
        return;
    };
    let agent_id = agent_id.clone();
    match (key.key, key.printable()) {
        (Key::Esc, _) | (_, Some('n')) => state.close_dialog(),
        (Key::Enter, _) | (_, Some('y')) => {
            state.close_dialog();
            let params = AgentIdParams {
                id: agent_id.clone(),
            };
            let request = RequestTag::Archive { agent_id };
            push_call(
                state,
                fx,
                call(request, AGENT_ARCHIVE, serde_json::to_value(&params)),
            );
        }
        _ => {}
    }
}

fn agent_form_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    let Some(Dialog::NewAgent(form)) = &mut state.dialog else {
        return;
    };
    match key.key {
        Key::Esc => state.close_dialog(),
        Key::Enter => submit_agent(state, fx),
        Key::Char('e') if key.ctrl && !key.alt => form.cycle_effort(),
        Key::Tab | Key::BackTab if form.field == AgentField::Profile => {
            form.cycle_profile(key.key == Key::Tab);
        }
        Key::Tab => form.toggle_provider(),
        Key::BackTab | Key::Up => form.move_field(false),
        Key::Down => form.move_field(true),
        _ => {
            if let Some(editor) = form.editor_mut() {
                editor.handle(&key);
            }
        }
    }
}

fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn submit_agent(state: &mut AppState, fx: &mut Vec<Effect>) {
    let Some(Dialog::NewAgent(form)) = &mut state.dialog else {
        return;
    };
    if form.submitting {
        return;
    }
    let prompt = form.prompt.text().to_owned();
    if prompt.trim().is_empty() {
        form.error = Some("prompt is required".to_owned());
        return;
    }
    let model = form
        .selected_profile()
        .and_then(|profile| profile.model.as_ref())
        .filter(|model| !model.trim().is_empty() && model.as_str() == form.model.text())
        .cloned()
        .or_else(|| non_empty(form.model.text()));
    let params = AgentCreateParams {
        workspace_id: form.workspace_id.clone(),
        title: non_empty(form.title.text()).unwrap_or_else(|| default_title(&prompt)),
        provider: Some(form.provider),
        // Submit the displayed settings. An empty mode uses the provider
        // default even when the selected profile originally filled it.
        profile: None,
        model,
        mode: non_empty(form.mode.text()),
        initial_prompt: prompt,
        labels: form
            .effort
            .map(|value| ("dgc.effort".into(), value.into()))
            .into_iter()
            .collect(),
        parent_id: None,
        mcp: form.mcp_enabled(),
    };
    match call(
        RequestTag::CreateAgent,
        AGENT_CREATE,
        serde_json::to_value(&params),
    ) {
        Ok(effect) => {
            form.submitting = true;
            form.error = None;
            fx.push(effect);
        }
        Err(message) => form.error = Some(message),
    }
}

fn workspace_form_key(state: &mut AppState, key: KeyInput, fx: &mut Vec<Effect>) {
    let Some(Dialog::NewWorkspace(form)) = &mut state.dialog else {
        return;
    };
    match key.key {
        Key::Esc => state.close_dialog(),
        Key::Enter => submit_workspace(state, fx),
        Key::Tab => form.toggle_isolation(),
        Key::BackTab | Key::Up | Key::Down => {
            if form.isolation == Isolation::Worktree {
                form.move_field();
            }
        }
        _ => {
            if let Some(editor) = form.editor_mut() {
                editor.handle(&key);
            }
        }
    }
}

fn submit_workspace(state: &mut AppState, fx: &mut Vec<Effect>) {
    let Some(Dialog::NewWorkspace(form)) = &mut state.dialog else {
        return;
    };
    if form.submitting {
        return;
    }
    let (branch, base_ref) = match form.isolation {
        Isolation::Local => (None, None),
        Isolation::Worktree => {
            let Some(branch) = non_empty(form.branch.text()) else {
                form.error = Some("branch is required for a worktree".to_owned());
                return;
            };
            (Some(branch), non_empty(form.base.text()))
        }
    };
    let params = WorkspaceCreateParams {
        project_id: form.project_id.clone(),
        isolation: form.isolation,
        branch,
        base_ref,
        slug: None,
    };
    match call(
        RequestTag::CreateWorkspace,
        WORKSPACE_CREATE,
        serde_json::to_value(&params),
    ) {
        Ok(effect) => {
            form.submitting = true;
            form.error = None;
            fx.push(effect);
        }
        Err(message) => form.error = Some(message),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dgc_protocol::ids::{AgentId, PermissionId, ProjectId, WorkspaceId};
    use dgc_protocol::model::{
        AgentState, PendingPermission, PermissionKind, Project, ProviderKind, Resolution,
        WorkspaceState,
    };
    use serde_json::json;

    use super::*;
    use crate::tui::state::{AgentField, PERMISSION_ARM_TICKS, STREAM_CAP, Tree};

    fn key(state: &mut AppState, key: KeyInput) -> Vec<Effect> {
        update(state, AppEvent::Key(key))
    }

    fn press(state: &mut AppState, c: char) -> Vec<Effect> {
        key(state, KeyInput::char(c))
    }

    fn press_key(state: &mut AppState, k: Key) -> Vec<Effect> {
        key(state, KeyInput::new(k))
    }

    fn type_text(state: &mut AppState, text: &str) {
        for c in text.chars() {
            press(state, c);
        }
    }

    fn project(name: &str) -> Project {
        Project {
            id: ProjectId::generate(),
            path: PathBuf::from("/p"),
            name: name.to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn workspace(project_id: &ProjectId, created_at: &str) -> Workspace {
        Workspace {
            id: WorkspaceId::generate(),
            project_id: project_id.clone(),
            isolation: Isolation::Local,
            path: PathBuf::from("/p"),
            branch: None,
            base_ref: None,
            state: WorkspaceState::Active,
            owned: false,
            created_at: created_at.to_owned(),
        }
    }

    fn agent(
        workspace_id: &WorkspaceId,
        title: &str,
        provider: ProviderKind,
        created_at: &str,
    ) -> Agent {
        Agent {
            id: AgentId::generate(),
            workspace_id: workspace_id.clone(),
            title: title.to_owned(),
            provider,
            model: None,
            mode: None,
            auto_approve: false,
            stop_when_idle: false,
            provider_session_id: None,
            state: AgentState::Idle,
            parent_id: None,
            mcp: false,
            depth: 0,
            labels: Default::default(),
            created_at: created_at.to_owned(),
            archived_at: None,
            last_error: None,
        }
    }

    fn permission(agent_id: &AgentId) -> PendingPermission {
        PendingPermission::new(
            PermissionId::generate(),
            agent_id.clone(),
            PermissionKind::Command,
            "rm -rf target".to_owned(),
            serde_json::Value::Null,
            String::new(),
        )
    }

    fn event(agent_id: &AgentId, seq: u64, kind: EventKind) -> AgentEvent {
        AgentEvent {
            turn_id: None,
            agent_id: agent_id.clone(),
            seq,
            at: String::new(),
            kind,
        }
    }

    fn text(agent_id: &AgentId, seq: u64, text: &str) -> AgentEvent {
        event(
            agent_id,
            seq,
            EventKind::AssistantText {
                text: text.to_owned(),
                final_: true,
            },
        )
    }

    struct Fixture {
        state: AppState,
        project: Project,
        workspace: Workspace,
        a1: Agent,
        a2: Agent,
    }

    impl Fixture {
        /// One project, one workspace and two agents (claude, then codex);
        /// the cursor is on the project row.
        fn new() -> Self {
            let project = project("doge");
            let workspace = workspace(&project.id, "2026-01-01T00:00:01Z");
            let a1 = agent(
                &workspace.id,
                "first",
                ProviderKind::Claude,
                "2026-01-01T00:00:02Z",
            );
            let a2 = agent(
                &workspace.id,
                "second",
                ProviderKind::Codex,
                "2026-01-01T00:00:03Z",
            );
            let mut state = AppState::default();
            update(
                &mut state,
                AppEvent::Snapshot {
                    projects: vec![project.clone()],
                    workspaces: vec![workspace.clone()],
                    agents: vec![a1.clone(), a2.clone()],
                    permissions: Vec::new(),
                },
            );
            Self {
                state,
                project,
                workspace,
                a1,
                a2,
            }
        }

        /// Snapshot with the same tree plus `permissions`.
        fn snapshot_with(&mut self, permissions: Vec<PendingPermission>) -> Vec<Effect> {
            self.state
                .permission_details
                .extend(permissions.iter().map(|p| (p.id.clone(), p.clone())));
            let permissions = permissions.iter().map(Into::into).collect();
            update(
                &mut self.state,
                AppEvent::Snapshot {
                    projects: vec![self.project.clone()],
                    workspaces: vec![self.workspace.clone()],
                    agents: vec![self.a1.clone(), self.a2.clone()],
                    permissions,
                },
            )
        }

        /// Move the cursor onto the first agent; returns the effects of the move.
        fn select_a1(&mut self) -> Vec<Effect> {
            let mut fx = press_key(&mut self.state, Key::Down);
            fx.extend(press_key(&mut self.state, Key::Down));
            fx
        }

        /// The empty last page of a history load.
        fn finish_history(&mut self, agent: &AgentId) {
            let generation = self.state.stream.generation();
            update(&mut self.state, last_page(agent, generation));
        }

        fn history(&mut self, agent: &AgentId, seqs: std::ops::RangeInclusive<u64>, done: bool) {
            let generation = self.state.stream.generation();
            update(&mut self.state, page(agent, seqs, done, generation));
        }
    }

    #[test]
    fn m26_excerpt_pins_agent_and_does_not_send() {
        use crate::tui::files::{Page, ReadRequest};
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'i');
        type_text(&mut f.state, "note");
        press_key(&mut f.state, Key::Esc);
        let fx = press(&mut f.state, 'f');
        let Effect::ReadFiles(token, root, ReadRequest::List) = &fx[0] else {
            panic!("list")
        };
        assert_eq!(root, &f.workspace.path);
        update(
            &mut f.state,
            AppEvent::Files(
                token.clone(),
                Ok(Page::Paths(vec!["a".into(), "file.rs".into()])),
            ),
        );
        type_text(&mut f.state, "rs");
        let fx = press_key(&mut f.state, Key::Enter);
        let Effect::ReadFiles(token, _, ReadRequest::File(path, 1)) = &fx[0] else {
            panic!("read")
        };
        assert_eq!(path, "file.rs");
        let page = Page::Code {
            path: path.clone(),
            line: 1,
            lines: vec!["first".into(), "next".into(), "".into()],
        };
        update(
            &mut f.state,
            AppEvent::Files(token.clone(), Ok(page.clone())),
        );
        type_text(&mut f.state, "next");
        press_key(&mut f.state, Key::Tab);
        press_key(&mut f.state, Key::Down);
        for _ in 0..3 {
            assert!(press_key(&mut f.state, Key::Enter).is_empty());
            assert_eq!(f.state.focus, Focus::Dialog);
        }
        assert!(key(&mut f.state, KeyInput::ctrl('g')).is_empty());
        assert_eq!(f.state.focus, Focus::Input);
        assert_eq!(
            f.state.input.text(),
            "note\nExcerpt from file.rs:2-3\n> next\n> "
        );
        press_key(&mut f.state, Key::Esc);
        let fx = press(&mut f.state, 'f');
        let Effect::ReadFiles(new, _, _) = &fx[0] else {
            panic!("files")
        };
        update(
            &mut f.state,
            AppEvent::Files(token.clone(), Ok(page.clone())),
        );
        assert!(
            matches!(&f.state.dialog,Some(Dialog::Desk(form)) if form.pending.as_ref()==Some(new))
        );
        update(&mut f.state, AppEvent::Files(new.clone(), Ok(page)));
        f.state.tree.set_cursor(NodeId::Agent(f.a2.id.clone()));
        let fx = key(&mut f.state, KeyInput::ctrl('e'));
        assert!(!fx.iter().any(|e| matches!(e, Effect::ReadFiles(..))));
        key(&mut f.state, KeyInput::ctrl('g'));
        assert!(f.state.draft_is_empty(&f.a2.id));
        assert!(matches!(&f.state.dialog, Some(Dialog::Desk(_))));
    }

    #[test]
    fn m26_script_output_opens_local_file() {
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'l');
        type_text(&mut f.state, "check");
        let fx = press_key(&mut f.state, Key::Enter);
        let Effect::Call { request, .. } = &fx[0] else {
            panic!("logs")
        };
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Ok(json!({"data":"error\n12:34:56 --> src/lib.rs:91:4\n"})),
            },
        );
        let fx = press_key(&mut f.state, Key::Enter);
        assert!(
            matches!(&fx[0],Effect::ReadFiles(_,root,crate::tui::files::ReadRequest::File(p,91)) if p=="src/lib.rs" && root==&f.workspace.path)
        );
    }

    #[test]
    fn m24_palette_never_retargets() {
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, '?');
        press_key(&mut f.state, Key::Down);
        update(&mut f.state, AppEvent::Paste("Resume agent".into()));
        f.state.tree.set_cursor(NodeId::Agent(f.a2.id));
        let effects = press_key(&mut f.state, Key::Enter);
        assert!(
            effects
                .iter()
                .all(|effect| matches!(effect, Effect::LoadHistory { .. }))
        );
        assert!(matches!(f.state.dialog, Some(Dialog::Desk(_))));
    }

    #[test]
    fn m24_start_and_search() {
        let mut f = Fixture::new();
        press(&mut f.state, 'N');
        assert!(update(&mut f.state, AppEvent::Paste("build".into())).is_empty());
        let fx = press_key(&mut f.state, Key::Enter);
        let Effect::Call { method, params, .. } = &fx[0] else {
            panic!("missing call")
        };
        assert_eq!(*method, dgc_protocol::methods::RUN_START);
        assert_eq!(params["tasks"], serde_json::json!(["build"]));
        assert_eq!(params["development"]["checks"][0], "check");
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        press_key(&mut f.state, Key::Esc);
        press(&mut f.state, '/');
        type_text(&mut f.state, "second");
        press_key(&mut f.state, Key::Enter);
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id));
    }

    #[test]
    fn m24_recover_during_followup() {
        let mut f = Fixture::new();
        f.a1.stop_when_idle = true;
        f.a1.state = AgentState::Stopped;
        f.snapshot_with(vec![]);
        f.select_a1();
        press(&mut f.state, 'i');
        type_text(&mut f.state, "first");
        let fx = press_key(&mut f.state, Key::Enter);
        let Effect::Call { request, .. } = &fx[0] else {
            panic!("missing")
        };
        type_text(&mut f.state, "second");
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Err("offline".into()),
            },
        );
        assert_eq!(f.state.input.text(), "second");
        key(&mut f.state, KeyInput::ctrl('y'));
        assert_eq!(f.state.input.text(), "first");
        key(&mut f.state, KeyInput::ctrl('y'));
        assert_eq!(f.state.input.text(), "second");
    }

    #[test]
    fn m24_followup_pins_turn_and_keeps_failed_draft() {
        let mut f = Fixture::new();
        f.a1.stop_when_idle = true;
        f.a1.state = AgentState::Stopped;
        f.snapshot_with(vec![]);
        f.select_a1();
        press(&mut f.state, 'i');
        type_text(&mut f.state, "more");
        let fx = press_key(&mut f.state, Key::Enter);
        let Effect::Call {
            request, method, ..
        } = &fx[0]
        else {
            panic!("missing call")
        };
        assert_eq!(*method, dgc_protocol::methods::REVIEW_STATUS);
        let turn = dgc_protocol::ids::TurnId::generate();
        let fx = update(
            &mut f.state,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Ok(
                    serde_json::json!({"agent_id":f.a1.id,"latest_turn":turn,"snapshot":"first"}),
                ),
            },
        );
        let Effect::Call {
            request,
            method,
            params,
        } = &fx[0]
        else {
            panic!("missing call")
        };
        assert_eq!(*method, dgc_protocol::methods::REVIEW_SEND);
        assert_eq!(params["expected_turn"], serde_json::json!(turn));
        assert_eq!(params["snapshot"], "first");
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Err("changed".into()),
            },
        );
        assert_eq!(f.state.input.text(), "more");
    }

    fn tick(state: &mut AppState, times: usize) {
        for _ in 0..times {
            update(state, AppEvent::Tick);
        }
    }

    /// Tick until a newly opened permission dialog accepts its keys.
    fn arm(state: &mut AppState) {
        tick(state, usize::from(PERMISSION_ARM_TICKS));
    }

    fn requested(agent: &AgentId, seq: u64, permission: &PendingPermission) -> AppEvent {
        AppEvent::AgentEvent(event(
            agent,
            seq,
            EventKind::PermissionRequested {
                permission: permission.clone(),
            },
        ))
    }

    fn resolved(agent: &AgentId, seq: u64, permission: &PendingPermission) -> AppEvent {
        AppEvent::AgentEvent(event(
            agent,
            seq,
            EventKind::PermissionResolved {
                id: permission.id.clone(),
                resolution: Resolution::Cancelled,
            },
        ))
    }

    fn open_permission_id(state: &AppState) -> Option<PermissionId> {
        match &state.dialog {
            Some(Dialog::Permission { permission, .. }) => Some(permission.id.clone()),
            _ => None,
        }
    }

    fn lines(state: &AppState) -> Vec<String> {
        state.stream.lines().iter().cloned().collect()
    }

    /// The effect for the load that is current in `state`.
    fn load_history(state: &AppState, agent: &Agent, since_seq: u64) -> Effect {
        Effect::LoadHistory {
            agent_id: agent.id.clone(),
            since_seq,
            tail: (since_seq == 0 && state.stream.initial_tail()).then_some(2000),
            generation: state.stream.generation(),
        }
    }

    /// The generation of the single `LoadHistory` in `fx`.
    fn generation_of(fx: &[Effect]) -> u64 {
        let generations: Vec<u64> = fx
            .iter()
            .filter_map(|e| match e {
                Effect::LoadHistory { generation, .. } => Some(*generation),
                _ => None,
            })
            .collect();
        assert_eq!(generations.len(), 1, "{fx:?}");
        generations[0]
    }

    /// The empty page that ends a history load.
    fn last_page(agent: &AgentId, generation: u64) -> AppEvent {
        AppEvent::History {
            agent_id: agent.clone(),
            events: Vec::new(),
            done: true,
            generation,
        }
    }

    fn page(
        agent: &AgentId,
        seqs: std::ops::RangeInclusive<u64>,
        done: bool,
        generation: u64,
    ) -> AppEvent {
        AppEvent::History {
            agent_id: agent.clone(),
            events: seqs
                .map(|seq| text(agent, seq, &format!("t{seq}")))
                .collect(),
            done,
            generation,
        }
    }

    #[test]
    fn changing_agent_clears_the_stream() {
        let mut f = Fixture::new();
        assert_eq!(f.state.stream.agent_id(), None);
        assert_eq!(press_key(&mut f.state, Key::Down), vec![], "workspace row");
        assert_eq!(
            press(&mut f.state, 'j'),
            vec![load_history(&f.state, &f.a1, 0)]
        );
        assert_eq!(f.state.stream.agent_id(), Some(&f.a1.id));
        assert!(f.state.stream.is_loading());
        // Moving to the next agent starts over for it.
        f.history(&f.a1.id.clone(), 1..=2, false);
        assert_eq!(
            press(&mut f.state, 'j'),
            vec![load_history(&f.state, &f.a2, 0)]
        );
        assert!(f.state.stream.lines().is_empty());
        assert_eq!(f.state.stream.last_seq(), 0);
    }

    #[test]
    fn tui_selection_loads_tail_then_live() {
        let mut f = Fixture::new();
        let effects = f.select_a1();
        let generation = generation_of(&effects);
        assert_eq!(
            effects,
            vec![Effect::LoadHistory {
                agent_id: f.a1.id.clone(),
                since_seq: 0,
                tail: Some(2000),
                generation,
            }]
        );
        let id = f.a1.id.clone();
        for seq in [5002, 5001] {
            update(
                &mut f.state,
                AppEvent::AgentEvent(text(&id, seq, &format!("t{seq}"))),
            );
        }
        assert!(lines(&f.state).is_empty(), "live events stay buffered");
        assert_eq!(
            update(&mut f.state, page(&id, 5000..=5001, true, generation)),
            vec![]
        );
        assert!(!f.state.stream.is_loading());
        update(
            &mut f.state,
            AppEvent::AgentEvent(text(&id, 5002, "duplicate")),
        );
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 5003, "t5003")));
        assert_eq!(
            lines(&f.state),
            (5000..=5003)
                .map(|seq| format!("[{seq}] assistant: t{seq}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn tail_load_catches_up_if_the_live_buffer_overflows() {
        let mut f = Fixture::new();
        let generation = generation_of(&f.select_a1());
        let id = f.a1.id.clone();
        let tail_end = 10;
        let live_end = tail_end + STREAM_CAP as u64 + 1;
        for seq in tail_end + 1..=live_end {
            update(
                &mut f.state,
                AppEvent::AgentEvent(text(&id, seq, &format!("t{seq}"))),
            );
        }
        let fx = update(&mut f.state, page(&id, 8..=tail_end, true, generation));
        assert_eq!(fx, vec![load_history(&f.state, &f.a1, tail_end)]);
        assert!(f.state.stream.is_loading());
        assert_ne!(f.state.stream.generation(), generation);
        f.history(&id, tail_end + 1..=live_end, false);
        f.finish_history(&id);
        assert_eq!(
            lines(&f.state),
            (tail_end + 2..=live_end)
                .map(|seq| format!("[{seq}] assistant: t{seq}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn history_pages_until_done_without_duplicates() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        let generation = f.state.stream.generation();
        assert_eq!(
            update(&mut f.state, page(&id, 1..=3, false, generation)),
            vec![load_history(&f.state, &f.a1, 3)]
        );
        // The next page repeats seq 3.
        assert_eq!(
            update(&mut f.state, page(&id, 3..=5, false, generation)),
            vec![load_history(&f.state, &f.a1, 5)]
        );
        let last = AppEvent::History {
            agent_id: id.clone(),
            events: Vec::new(),
            done: true,
            generation,
        };
        assert_eq!(update(&mut f.state, last), vec![]);
        assert!(!f.state.stream.is_loading());
        assert_eq!(
            lines(&f.state),
            (1..=5)
                .map(|s| format!("[{s}] assistant: t{s}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn history_that_shows_nothing_new_ends_paging() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        f.history(&id, 1..=2, false);
        // A misbehaving backend repeating the page must not loop forever.
        let generation = f.state.stream.generation();
        let fx = update(&mut f.state, page(&id, 2..=2, false, generation));
        assert_eq!(fx, vec![]);
        assert!(!f.state.stream.is_loading());
    }

    #[test]
    fn history_for_an_unselected_agent_is_ignored() {
        let mut f = Fixture::new();
        f.select_a1();
        let other = f.a2.id.clone();
        let generation = f.state.stream.generation();
        let fx = update(&mut f.state, page(&other, 1..=1, false, generation));
        assert_eq!(fx, vec![]);
        assert!(f.state.stream.lines().is_empty());
        assert!(f.state.stream.is_loading());
    }

    #[test]
    fn live_events_after_history_are_deduplicated_by_seq() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        f.history(&id, 1..=2, false);
        // seq 3 arrives live while history is still loading: held back.
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 3, "t3")));
        assert_eq!(f.state.stream.lines().len(), 2);
        f.finish_history(&id);
        assert_eq!(f.state.stream.lines().len(), 3);
        assert_eq!(f.state.stream.last_seq(), 3);
        // Replays and duplicates change nothing; newer events append.
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 2, "t2")));
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 3, "t3")));
        assert_eq!(f.state.stream.lines().len(), 3);
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 4, "t4")));
        assert_eq!(
            lines(&f.state).last().map(String::as_str),
            Some("[4] assistant: t4")
        );
        // Another agent's events never reach the stream.
        let other = f.a2.id.clone();
        update(&mut f.state, AppEvent::AgentEvent(text(&other, 1, "no")));
        assert_eq!(f.state.stream.lines().len(), 4);
    }

    #[test]
    fn stream_buffer_keeps_last_2000_lines() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        f.history(&id, 1..=2500, true);
        assert_eq!(f.state.stream.lines().len(), STREAM_CAP);
        assert_eq!(
            f.state.stream.lines().front().unwrap(),
            "[501] assistant: t501"
        );
        assert_eq!(
            f.state.stream.lines().back().unwrap(),
            "[2500] assistant: t2500"
        );
        assert_eq!(f.state.stream.last_seq(), 2500);
    }

    #[test]
    fn multi_line_and_control_text_becomes_escaped_lines() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        f.finish_history(&id);
        update(
            &mut f.state,
            AppEvent::AgentEvent(text(&id, 1, "a\x1b[2J\nb\u{202e}")),
        );
        assert_eq!(
            lines(&f.state),
            vec!["[1] assistant: a\\x1b[2J", "    b\\u{202e}"]
        );
    }

    #[test]
    fn page_keys_scroll_the_stream_and_new_lines_keep_the_view() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        f.history(&id, 1..=100, true);
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 80,
                height: 25,
            },
        );
        assert_eq!(f.state.page_lines(), 20);
        press_key(&mut f.state, Key::PageUp);
        assert_eq!(f.state.stream.scroll(), 20);
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 101, "new")));
        assert_eq!(
            f.state.stream.scroll(),
            21,
            "the view stays on the same lines"
        );
        press_key(&mut f.state, Key::PageDown);
        press_key(&mut f.state, Key::PageDown);
        assert_eq!(f.state.stream.scroll(), 0, "0 follows the tail");
    }

    #[test]
    fn enter_in_input_sends_with_current_mode() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        assert_eq!(f.state.focus, Focus::Input);
        type_text(&mut f.state, "hi there");
        press_key(&mut f.state, Key::Tab);
        assert_eq!(f.state.send_mode, SendBehavior::Steer);
        let fx = press_key(&mut f.state, Key::Enter);
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::Send {
                    agent_id: f.a1.id.clone(),
                    behavior: SendBehavior::Steer,
                },
                method: "agent.send",
                params: json!({"agent_id": f.a1.id, "text": "hi there", "behavior": "steer"}),
            }]
        );
        assert!(f.state.input.is_empty());
        assert_eq!(f.state.focus, Focus::Input, "stay in the conversation");
        // An empty or blank message sends nothing.
        type_text(&mut f.state, "  ");
        assert_eq!(press_key(&mut f.state, Key::Enter), vec![]);
    }

    #[test]
    fn m18_multiline_requires_explicit_send() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        type_text(&mut f.state, "one");
        assert!(key(&mut f.state, KeyInput::ctrl('n')).is_empty());
        type_text(&mut f.state, "two");
        let fx = press_key(&mut f.state, Key::Enter);
        let [Effect::Call { params, .. }] = fx.as_slice() else {
            panic!("send")
        };
        assert_eq!(params["text"], "one\ntwo");
        assert_eq!(params["agent_id"], json!(f.a1.id));
    }

    #[test]
    fn failed_send_restores_the_message() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        type_text(&mut f.state, "hello");
        press_key(&mut f.state, Key::Enter);
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Send {
                    agent_id: f.a1.id.clone(),
                    behavior: SendBehavior::Queue,
                },
                result: Err("daemon said no".to_owned()),
            },
        );
        assert_eq!(f.state.input.text(), "hello");
        assert_eq!(f.state.status.error.as_deref(), Some("daemon said no"));
    }

    #[test]
    fn steer_or_interrupt_send_resets_mode_to_queue() {
        for mode in [SendBehavior::Steer, SendBehavior::Interrupt] {
            let mut f = Fixture::new();
            f.select_a1();
            press(&mut f.state, 'i');
            f.state.send_mode = mode;
            type_text(&mut f.state, "hello");
            let effects = press_key(&mut f.state, Key::Enter);
            let [Effect::Call { request, .. }] = effects.as_slice() else {
                panic!("expected a send call")
            };
            update(
                &mut f.state,
                AppEvent::RpcDone {
                    request: request.clone(),
                    result: Err("daemon said no".to_owned()),
                },
            );
            assert_eq!(f.state.send_mode, mode, "a failed send keeps the mode");
            press_key(&mut f.state, Key::Enter);
            update(
                &mut f.state,
                AppEvent::RpcDone {
                    request: request.clone(),
                    // Even a steer or interrupt send to an idle agent returns "sent".
                    result: Ok(json!({"outcome": "sent"})),
                },
            );
            assert_eq!(f.state.send_mode, SendBehavior::Queue);
            assert_eq!(f.state.status.notice.as_deref(), Some("sent"));
        }
    }

    #[test]
    fn tab_cycles_send_mode() {
        let mut state = AppState::default();
        assert_eq!(state.send_mode, SendBehavior::Queue);
        press_key(&mut state, Key::Tab);
        assert_eq!(state.send_mode, SendBehavior::Steer);
        press_key(&mut state, Key::Tab);
        assert_eq!(state.send_mode, SendBehavior::Interrupt);
        press_key(&mut state, Key::Tab);
        assert_eq!(state.send_mode, SendBehavior::Queue);
        press_key(&mut state, Key::BackTab);
        assert_eq!(state.send_mode, SendBehavior::Interrupt);
    }

    #[test]
    fn permission_summary_and_failed_or_mismatched_detail_never_enable_reply() {
        for result in [
            Err("read failed".to_owned()),
            Ok(serde_json::json!({})),
            Ok(serde_json::json!(permission(&AgentId::generate()))),
        ] {
            let mut f = Fixture::new();
            let p = permission(&f.a1.id);
            f.snapshot_with(vec![p]);
            f.state.permission_details.clear();
            let fx = f.select_a1();
            let request = fx
                .into_iter()
                .find_map(|effect| match effect {
                    Effect::Call {
                        request: tag @ RequestTag::PermissionDetail { .. },
                        ..
                    } => Some(tag),
                    _ => None,
                })
                .expect("detail lookup");
            for loaded in [false, true] {
                if loaded {
                    update(
                        &mut f.state,
                        AppEvent::RpcDone {
                            request: request.clone(),
                            result: result.clone(),
                        },
                    );
                    assert!(matches!(
                        f.state.dialog,
                        Some(Dialog::PermissionNotice(PermissionNotice::LoadFailed))
                    ));
                }
                tick(&mut f.state, usize::from(PERMISSION_ARM_TICKS));
                for key in ['a', 's', 'd'] {
                    assert!(press(&mut f.state, key).is_empty());
                }
                assert!(press_key(&mut f.state, Key::Enter).is_empty());
                assert_eq!(f.state.permission_count(), 1);
            }
        }
    }

    #[test]
    fn permission_requires_fresh_snapshot_and_rearming_after_reconnect() {
        let mut f = Fixture::new();
        let p = permission(&f.a1.id);
        f.snapshot_with(vec![p.clone()]);
        f.select_a1();
        arm(&mut f.state);
        for connection in [
            ConnectionState::Disconnected {
                reason: "lost".into(),
            },
            ConnectionState::Connected,
        ] {
            update(&mut f.state, AppEvent::Connection(connection));
            assert!(press(&mut f.state, 'a').is_empty());
        }
        f.snapshot_with(vec![p]);
        assert!(press(&mut f.state, 'a').is_empty());
        arm(&mut f.state);
        assert!(matches!(
            press(&mut f.state, 'a').as_slice(),
            [Effect::Call {
                method: PERMISSION_RESPOND,
                ..
            }]
        ));
    }

    #[test]
    fn permission_dialog_opens_for_selected_waiting_agent_and_responds() {
        let mut f = Fixture::new();
        let perm = permission(&f.a1.id);
        f.snapshot_with(vec![perm.clone()]);
        assert!(f.state.dialog.is_none(), "nothing selected yet");
        assert!(
            f.state.rows().iter().any(|r| r.waiting_permission),
            "the tree marks the waiting agent"
        );
        f.select_a1();
        assert_eq!(f.state.focus, Focus::Dialog);
        assert!(matches!(f.state.dialog, Some(Dialog::Permission { .. })));
        arm(&mut f.state);

        let fx = press(&mut f.state, 'a');
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::Respond {
                    permission_id: perm.id.clone()
                },
                method: "permission.respond",
                params: json!({"id": perm.id, "decision": "allow"}),
            }]
        );
        // Still open until the daemon confirms; keys do not answer twice.
        assert!(f.state.dialog.is_some());
        assert_eq!(press(&mut f.state, 'd'), vec![]);

        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: perm.id.clone(),
                },
                result: Ok(json!({})),
            },
        );
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
        assert_eq!(f.state.permission_count(), 0);
    }

    #[test]
    fn permission_without_session_scope_ignores_s() {
        let mut f = Fixture::new();
        f.snapshot_with(vec![permission(&f.a1.id)]);
        f.select_a1();
        arm(&mut f.state);
        assert!(press(&mut f.state, 's').is_empty());
        assert!(!press(&mut f.state, 'a').is_empty());
    }

    #[test]
    fn permission_keys_map_to_decisions() {
        for (c, decision) in [('s', "allow_for_session"), ('d', "deny")] {
            let mut f = Fixture::new();
            let mut perm = permission(&f.a1.id);
            perm.session_scope = true;
            f.snapshot_with(vec![perm.clone()]);
            f.select_a1();
            arm(&mut f.state);
            let fx = press(&mut f.state, c);
            assert_eq!(
                fx,
                vec![Effect::Call {
                    request: RequestTag::Respond {
                        permission_id: perm.id.clone()
                    },
                    method: "permission.respond",
                    params: json!({"id": perm.id, "decision": decision}),
                }]
            );
        }
    }

    fn wp3_permission(kind: PermissionKind) -> (Fixture, PendingPermission) {
        use dgc_protocol::model::{PermissionQuestion, QuestionOption};

        let mut f = Fixture::new();
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 124,
                height: 40,
            },
        );
        let mut request = permission(&f.a1.id);
        request.kind = kind;
        if kind == PermissionKind::Question {
            request.questions = Some(
                [false, true]
                    .into_iter()
                    .enumerate()
                    .map(|(i, multi_select)| PermissionQuestion {
                        question: format!("Which color for row {i}?"),
                        header: "Colors".into(),
                        options: ["blue", "red", "yellow"]
                            .into_iter()
                            .map(|label| QuestionOption {
                                label: label.into(),
                                description: format!("Choose {label} as a color."),
                            })
                            .collect(),
                        multi_select,
                    })
                    .collect(),
            );
        }
        (f, request)
    }

    fn show_wp3_permission(f: &mut Fixture, request: &PendingPermission) {
        f.snapshot_with(vec![request.clone()]);
        f.select_a1();
    }

    #[test]
    fn permission_resolution_keeps_other_editor_keys_away_from_next_request() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        let next = permission(&f.a1.id);
        f.snapshot_with(vec![request.clone(), next.clone()]);
        f.select_a1();
        arm(&mut f.state);
        press(&mut f.state, 'o');
        update(&mut f.state, resolved(&f.a1.id, 1, &request));
        arm(&mut f.state);
        for key in "add a test".chars() {
            assert!(
                press(&mut f.state, key).is_empty(),
                "editor key {key} escaped"
            );
        }
        assert_eq!(open_permission_id(&f.state), None);
        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(next.id));
        assert!(
            press(&mut f.state, 'a').is_empty(),
            "next request still arms"
        );
    }

    #[test]
    fn permission_resolution_swallows_reason_keys_and_paste_until_escape() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        type_text(&mut f.state, "unfinished reason");
        f.snapshot_with(vec![]);
        for key in [
            Key::Char('x'),
            Key::Char('i'),
            Key::Enter,
            Key::Char('r'),
            Key::Char('q'),
        ] {
            assert!(
                press_key(&mut f.state, key).is_empty(),
                "editor key {key:?} escaped"
            );
        }
        assert!(key(&mut f.state, KeyInput::ctrl('c')).is_empty());
        assert!(paste(&mut f.state, "x\ni\nq").is_empty());
        assert!(f.state.input.text().is_empty());
        assert_eq!(f.state.focus, Focus::Dialog);
        press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.focus, Focus::Tree);
        assert!(f.state.dialog.is_none());
    }

    #[test]
    fn reason_denial_success_holds_keys_until_escape() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        type_text(&mut f.state, "No");
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["message"],
            "No"
        );
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: request.id.clone(),
                },
                result: Ok(json!({})),
            },
        );
        for c in "xisting fixture".chars() {
            assert!(press(&mut f.state, c).is_empty(), "editor key {c} escaped");
        }
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        assert!(key(&mut f.state, KeyInput::ctrl('c')).is_empty());
        assert!(paste(&mut f.state, "add a test").is_empty());
        assert!(f.state.input.text().is_empty());
        assert!(handoff_screen(&f.state).contains("Denial sent — press Esc"));
        press_key(&mut f.state, Key::Esc);
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
    }

    #[test]
    fn reason_denial_broadcast_cannot_open_the_next_request_before_rpc_success() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        let next = permission(&f.a1.id);
        f.snapshot_with(vec![request.clone(), next.clone()]);
        f.select_a1();
        arm(&mut f.state);
        press(&mut f.state, 'm');
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["decision"],
            "deny"
        );
        update(
            &mut f.state,
            AppEvent::AgentEvent(event(
                &f.a1.id,
                1,
                EventKind::PermissionResolved {
                    id: request.id.clone(),
                    resolution: Resolution::Decided(Decision::Deny),
                },
            )),
        );
        assert_eq!(open_permission_id(&f.state), Some(request.id.clone()));
        assert!(press(&mut f.state, 'd').is_empty());
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: request.id,
                },
                result: Ok(json!({})),
            },
        );
        arm(&mut f.state);
        assert!(press(&mut f.state, 'd').is_empty());
        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(next.id));
        assert!(press(&mut f.state, 'a').is_empty());
    }

    #[test]
    fn reason_denial_failure_keeps_the_editor_and_reports_error() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        type_text(&mut f.state, "retry this");
        press_key(&mut f.state, Key::Enter);
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: request.id,
                },
                result: Err("provider did not answer".into()),
            },
        );
        assert_eq!(
            f.state.status.error.as_deref(),
            Some("provider did not answer")
        );
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["message"],
            "retry this"
        );
    }

    fn send_reason_denial(state: &mut AppState) {
        arm(state);
        press(state, 'm');
        type_text(state, "No");
        assert_eq!(wp3_response(press_key(state, Key::Enter))["message"], "No");
    }

    fn externally_approve_plan(f: &mut Fixture, request: &PendingPermission) {
        update(
            &mut f.state,
            AppEvent::AgentEvent(event(
                &f.a1.id,
                1,
                EventKind::PermissionResolved {
                    id: request.id.clone(),
                    resolution: Resolution::Decided(Decision::Allow),
                },
            )),
        );
        assert_eq!(
            f.state
                .dialog
                .as_ref()
                .and_then(Dialog::pending_reason_denial),
            Some(&request.id)
        );
    }

    fn assert_reply_failure_swallows_text(state: &mut AppState, text: &str) {
        let mut effects = Vec::new();
        for c in text.chars() {
            effects.extend(press(state, c));
        }
        effects.extend(press_key(state, Key::Enter));
        assert!(effects.is_empty(), "editor keys escaped: {effects:?}");
        assert!(state.input.text().is_empty());
        assert_eq!(state.focus, Focus::Dialog);
        assert!(matches!(
            state.dialog,
            Some(Dialog::PermissionNotice(
                PermissionNotice::ResolvedElsewhere
            ))
        ));
    }

    #[test]
    fn failed_permission_reply_not_found_does_not_answer_next_request() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        let next = permission(&f.a1.id);
        f.snapshot_with(vec![request.clone(), next.clone()]);
        f.select_a1();
        send_reason_denial(&mut f.state);
        externally_approve_plan(&mut f, &request);
        update(
            &mut f.state,
            AppEvent::PermissionUnavailable { id: request.id },
        );
        arm(&mut f.state);
        assert_reply_failure_swallows_text(&mut f.state, ", use the fixture again");

        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(next.id));
        assert!(
            press(&mut f.state, 's').is_empty(),
            "next request still arms"
        );
    }

    #[test]
    fn failed_permission_reply_not_found_does_not_run_tree_keys() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        send_reason_denial(&mut f.state);
        externally_approve_plan(&mut f, &request);
        update(
            &mut f.state,
            AppEvent::PermissionUnavailable { id: request.id },
        );
        assert_reply_failure_swallows_text(&mut f.state, "xisting fixture");

        press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.focus, Focus::Tree);
    }

    #[test]
    fn failed_permission_reply_after_reconnect_does_not_run_tree_keys() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        send_reason_denial(&mut f.state);
        update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Disconnected {
                reason: "connection closed".into(),
            }),
        );
        update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Connected),
        );
        f.snapshot_with(vec![]);
        assert_eq!(
            f.state
                .dialog
                .as_ref()
                .and_then(Dialog::pending_reason_denial),
            Some(&request.id)
        );
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: request.id,
                },
                result: Err("connection closed".into()),
            },
        );
        assert_reply_failure_swallows_text(&mut f.state, "xisting fixture");
        assert_eq!(f.state.status.error.as_deref(), Some("connection closed"));

        press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.focus, Focus::Tree);
    }

    #[test]
    fn failed_permission_reply_not_found_finishes_sending_without_a_broadcast() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        send_reason_denial(&mut f.state);
        assert_eq!(
            f.state
                .dialog
                .as_ref()
                .and_then(Dialog::pending_reason_denial),
            Some(&request.id)
        );
        update(
            &mut f.state,
            AppEvent::PermissionUnavailable { id: request.id },
        );
        assert_eq!(f.state.permission_count(), 0);
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::PermissionNotice(
                PermissionNotice::ResolvedElsewhere
            ))
        ));
        press_key(&mut f.state, Key::Esc);
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
    }

    #[test]
    fn permission_resolution_of_own_in_flight_reply_opens_next_request() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        let next = permission(&f.a1.id);
        f.snapshot_with(vec![request.clone(), next.clone()]);
        f.select_a1();
        arm(&mut f.state);
        assert_eq!(wp3_response(press(&mut f.state, 'd'))["decision"], "deny");
        update(&mut f.state, resolved(&f.a1.id, 1, &request));
        assert_eq!(open_permission_id(&f.state), Some(next.id));
        assert!(press(&mut f.state, 'd').is_empty());
    }

    fn wp3_response(effects: Vec<Effect>) -> serde_json::Value {
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Call {
                    method: PERMISSION_RESPOND,
                    params,
                    ..
                } => Some(params),
                _ => None,
            })
            .expect("a permission response")
    }

    #[test]
    fn question_enter_requires_all_answers_armed_and_seen_end() {
        let (mut f, mut request) = wp3_permission(PermissionKind::Question);
        request.questions.as_mut().expect("questions")[1].options[0].description =
            "This long choice needs reading. ".repeat(250);
        show_wp3_permission(&mut f, &request);
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "still arming"
        );
        arm(&mut f.state);
        press(&mut f.state, '1');
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "one answer is missing"
        );
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '2');
        press(&mut f.state, ' ');
        press_key(&mut f.state, Key::End);
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "End skips unread rows"
        );
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 125,
                height: 40,
            },
        );
        for _ in 0..20 {
            press_key(&mut f.state, Key::PageDown);
        }
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "complete and read, but resized"
        );
        arm(&mut f.state);
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter)),
            json!({
                "id": request.id, "decision": "allow", "answers": [
                    {"labels": ["blue"]}, {"labels": ["red"]}
                ]
            })
        );
    }

    #[test]
    fn question_digits_select_and_space_toggles_multi() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, '1');
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '2');
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "cursor is not a selection"
        );
        press(&mut f.state, ' ');
        press(&mut f.state, '1');
        press(&mut f.state, ' ');
        press(&mut f.state, '2');
        press(&mut f.state, ' ');
        press(&mut f.state, 'o');
        type_text(&mut f.state, "aqua");
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        arm(&mut f.state);
        press_key(&mut f.state, Key::BackTab);
        press(&mut f.state, '3');
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["answers"],
            json!([
                {"labels": ["yellow"]}, {"labels": ["blue"], "other": "aqua"}
            ])
        );
    }

    #[test]
    fn question_a_and_s_are_ignored() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        assert!(press(&mut f.state, 'a').is_empty());
        assert!(press(&mut f.state, 's').is_empty());
        assert_eq!(wp3_response(press(&mut f.state, 'd'))["decision"], "deny");
    }

    #[test]
    fn other_field_swallows_keys() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'o');
        for c in ['a', 's', 'd', '3'] {
            assert!(press(&mut f.state, c).is_empty(), "{c} is editor text");
        }
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "only confirms the field"
        );
        assert_eq!(open_permission_id(&f.state), Some(request.id.clone()));
        arm(&mut f.state);
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '2');
        press(&mut f.state, ' ');
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["answers"],
            json!([
                {"labels": [], "other": "asd3"}, {"labels": ["red"]}
            ])
        );
    }

    #[test]
    fn closing_other_field_rearms() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, '1');
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '2');
        press(&mut f.state, ' ');
        press(&mut f.state, 'o');
        type_text(&mut f.state, "discard this edit");
        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(request.id));
        assert!(press(&mut f.state, 'd').is_empty());
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        arm(&mut f.state);
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["answers"],
            json!([
                {"labels": ["blue"]}, {"labels": ["red"]}
            ])
        );
    }

    #[test]
    fn paste_goes_into_open_field_only() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        assert!(paste(&mut f.state, "2\na\nd\n").is_empty());
        press(&mut f.state, 'o');
        assert!(paste(&mut f.state, "a\nd\r\n2\ts").is_empty());
        press_key(&mut f.state, Key::Enter);
        arm(&mut f.state);
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '2');
        press(&mut f.state, ' ');
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["answers"],
            json!([
                {"labels": [], "other": "a d 2 s"}, {"labels": ["red"]}
            ])
        );
    }

    #[test]
    fn deny_message_field_sends_deny_with_message() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        for c in ['a', 's', 'd', '3'] {
            assert!(press(&mut f.state, c).is_empty(), "{c} is reason text");
        }
        assert!(paste(&mut f.state, "\nmore").is_empty());
        assert!(
            key(
                &mut f.state,
                KeyInput {
                    key: Key::Enter,
                    ctrl: true,
                    alt: false
                }
            )
            .is_empty()
        );
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter)),
            json!({
                "id": request.id, "decision": "deny", "message": "asd3 more"
            })
        );

        let (mut f, mut request) = wp3_permission(PermissionKind::Command);
        request.agent_id = f.a2.id.clone();
        f.snapshot_with(vec![request.clone()]);
        press(&mut f.state, 'p');
        arm(&mut f.state);
        assert!(press(&mut f.state, 'm').is_empty());
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        assert_eq!(
            wp3_response(press(&mut f.state, 'd')),
            json!({
                "id": request.id, "decision": "deny"
            })
        );
    }

    #[test]
    fn permission_editor_enter_requires_arming_after_resize() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        type_text(&mut f.state, "review again");
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 125,
                height: 40,
            },
        );
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        arm(&mut f.state);
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["message"],
            "review again"
        );
    }

    #[test]
    fn permission_editor_enter_requires_visible_editor() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        type_text(&mut f.state, "review again");
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 32,
                height: 7,
            },
        );
        arm(&mut f.state);
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 124,
                height: 40,
            },
        );
        arm(&mut f.state);
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["message"],
            "review again"
        );
    }

    #[test]
    fn permission_editor_paste_is_ignored_with_response_in_flight() {
        let (mut f, request) = wp3_permission(PermissionKind::Plan);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'm');
        paste(&mut f.state, "review again");
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["message"],
            "review again"
        );
        assert!(paste(&mut f.state, " more").is_empty());
        let Some(Dialog::Permission {
            input: Some(input),
            sending: true,
            ..
        }) = &f.state.dialog
        else {
            panic!("expected in-flight denial");
        };
        assert_eq!(input.editor.text(), "review again");
    }

    #[test]
    fn single_select_digit_clears_other() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'o');
        type_text(&mut f.state, "lavender");
        press_key(&mut f.state, Key::Enter);
        arm(&mut f.state);
        press(&mut f.state, '1');
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '1');
        press(&mut f.state, ' ');
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["answers"][0],
            json!({"labels":["blue"]})
        );
    }

    #[test]
    fn single_select_other_clears_digit() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, '1');
        press(&mut f.state, 'o');
        type_text(&mut f.state, "lavender");
        press_key(&mut f.state, Key::Enter);
        arm(&mut f.state);
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '1');
        press(&mut f.state, ' ');
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["answers"][0],
            json!({"labels":[], "other":"lavender"})
        );
    }

    #[test]
    fn saved_other_adds_rows_that_must_be_read() {
        let (mut f, request) = wp3_permission(PermissionKind::Question);
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 124,
                height: 20,
            },
        );
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'o');
        paste(&mut f.state, &"saved value is visible ".repeat(151));
        press_key(&mut f.state, Key::Enter);
        arm(&mut f.state);
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '1');
        press(&mut f.state, ' ');
        assert!(
            press_key(&mut f.state, Key::Enter).is_empty(),
            "unread saved text gates submission"
        );
        press_key(&mut f.state, Key::Home);
        for _ in 0..20 {
            press_key(&mut f.state, Key::PageDown);
        }
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["decision"],
            "allow"
        );
    }

    fn question_with_read_long_other() -> Fixture {
        let (mut f, mut request) = wp3_permission(PermissionKind::Question);
        request.questions.as_mut().expect("questions")[1].options[0].description =
            "read this option ".repeat(130);
        update(
            &mut f.state,
            AppEvent::Resize {
                width: 124,
                height: 30,
            },
        );
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        press(&mut f.state, 'o');
        paste(&mut f.state, &"long saved answer ".repeat(195));
        press_key(&mut f.state, Key::Enter);
        arm(&mut f.state);
        press_key(&mut f.state, Key::Tab);
        press(&mut f.state, '1');
        press(&mut f.state, ' ');
        press_key(&mut f.state, Key::BackTab);
        read_question_to_end(&mut f.state);
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::Permission { seen_end: true, .. })
        ));
        f
    }

    fn read_question_to_end(state: &mut AppState) {
        press_key(state, Key::Home);
        for _ in 0..20 {
            press_key(state, Key::PageDown);
        }
    }

    fn assert_shorter_question_needs_reading(f: &mut Fixture, old_rows: usize) {
        let layout = f
            .state
            .permission_layout(f.state.size)
            .expect("permission layout");
        assert!(layout.rows.len() < old_rows && layout.rows.len() > layout.visible_rows);
        assert!(!layout.too_small);
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::Permission {
                seen_end: false,
                ..
            })
        ));
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        read_question_to_end(&mut f.state);
        assert_eq!(
            wp3_response(press_key(&mut f.state, Key::Enter))["decision"],
            "allow"
        );
    }

    #[test]
    fn shorter_other_cleared_by_digit_requires_rereading() {
        let mut f = question_with_read_long_other();
        let rows = f
            .state
            .permission_layout(f.state.size)
            .expect("permission layout")
            .rows
            .len();
        press(&mut f.state, '1');
        assert_shorter_question_needs_reading(&mut f, rows);
    }

    #[test]
    fn shorter_other_replaced_in_editor_requires_rereading() {
        let mut f = question_with_read_long_other();
        let rows = f
            .state
            .permission_layout(f.state.size)
            .expect("permission layout")
            .rows
            .len();
        press(&mut f.state, 'o');
        key(&mut f.state, KeyInput::ctrl('u'));
        type_text(&mut f.state, "lavender");
        press_key(&mut f.state, Key::Enter);
        arm(&mut f.state);
        assert_shorter_question_needs_reading(&mut f, rows);
    }

    #[test]
    fn plan_body_needs_seen_end_for_a() {
        let (mut f, mut request) = wp3_permission(PermissionKind::Plan);
        request.body = Some("plan step\n".repeat(125));
        request.body_truncated = true;
        show_wp3_permission(&mut f, &request);
        arm(&mut f.state);
        assert!(
            press(&mut f.state, 'a').is_empty(),
            "the short summary is not enough"
        );
        press_key(&mut f.state, Key::End);
        assert!(press(&mut f.state, 'a').is_empty(), "End skips the middle");
        press_key(&mut f.state, Key::Home);
        for _ in 0..10 {
            press_key(&mut f.state, Key::PageDown);
        }
        assert_eq!(wp3_response(press(&mut f.state, 'a'))["decision"], "allow");
    }

    #[test]
    fn failed_respond_keeps_the_dialog_usable() {
        let mut f = Fixture::new();
        let perm = permission(&f.a1.id);
        f.snapshot_with(vec![perm.clone()]);
        f.select_a1();
        arm(&mut f.state);
        press(&mut f.state, 'a');
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: perm.id.clone(),
                },
                result: Err("already resolved\x1b".to_owned()),
            },
        );
        assert_eq!(
            f.state.status.error.as_deref(),
            Some("already resolved\\x1b")
        );
        assert_eq!(press(&mut f.state, 'd').len(), 1, "can answer again");
    }

    #[test]
    fn closing_the_permission_dialog_leaves_it_pending() {
        let mut f = Fixture::new();
        let perm = permission(&f.a1.id);
        f.snapshot_with(vec![perm.clone()]);
        f.select_a1();
        assert_eq!(press_key(&mut f.state, Key::Esc), vec![]);
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
        assert_eq!(f.state.permission_count(), 1);
        // Neither ticks nor snapshots reopen it...
        update(&mut f.state, AppEvent::Tick);
        f.snapshot_with(vec![perm.clone()]);
        assert!(f.state.dialog.is_none());
        assert!(f.state.rows().iter().any(|r| r.waiting_permission));
        // ...but `p` brings it back.
        press(&mut f.state, 'p');
        assert!(matches!(f.state.dialog, Some(Dialog::Permission { .. })));
    }

    #[test]
    fn monitor_attention_refresh_ignores_closed_dialog_and_shows_schedule() {
        let mut f = Fixture::new();
        let open = |state: &mut AppState| {
            let effects = press(state, '!');
            effects
                .into_iter()
                .find_map(|e| match e {
                    Effect::LoadAttention(id) => Some(id),
                    _ => None,
                })
                .unwrap()
        };
        let old = open(&mut f.state);
        press_key(&mut f.state, Key::Esc);
        let current = open(&mut f.state);
        update(&mut f.state, AppEvent::Attention(old, Err("late".into())));
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::Attention {
                loading: Some(_),
                ..
            })
        ));
        update(
            &mut f.state,
            AppEvent::Attention(
                current,
                Ok(vec![
                    serde_json::json!({"kind":"schedule_issue","consecutive":2,"schedule_id":"sched"}),
                    serde_json::json!({"kind":"needs_review","agent_id":f.a2.id}),
                ]),
            ),
        );
        let Some(Dialog::Attention { rows, .. }) = &f.state.dialog else {
            panic!("missing attention")
        };
        assert!(rows[0].1.contains("x2"));
        assert_eq!(rows[1].0, Some(f.a2.id.clone()));
        press_key(&mut f.state, Key::Down);
        press_key(&mut f.state, Key::Enter);
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id));
    }

    #[test]
    fn monitor_attention_only_navigates_and_keeps_permission_arming() {
        let mut f = Fixture::new();
        let p = permission(&f.a2.id);
        f.snapshot_with(vec![p]);
        press(&mut f.state, '!');
        assert!(matches!(f.state.dialog, Some(Dialog::Attention { .. })));
        assert!(press(&mut f.state, 'a').is_empty());
        assert!(update(&mut f.state, AppEvent::Paste("s".into())).is_empty());
        assert_eq!(
            press_key(&mut f.state, Key::Enter),
            vec![load_history(&f.state, &f.a2, 0)]
        );
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id));
        assert!(!f.state.dialog.as_ref().unwrap().permission_armed());
        assert!(press(&mut f.state, 'a').is_empty());
    }

    #[test]
    fn p_jumps_to_the_next_waiting_agent() {
        let mut f = Fixture::new();
        let perm = permission(&f.a2.id);
        f.snapshot_with(vec![perm.clone()]);
        assert_eq!(
            press(&mut f.state, 'p'),
            vec![load_history(&f.state, &f.a2, 0)]
        );
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id.clone()));
        assert!(matches!(
            &f.state.dialog,
            Some(Dialog::Permission { permission, .. }) if permission.id == perm.id
        ));
        // Nothing pending: say so.
        let mut f = Fixture::new();
        press(&mut f.state, 'p');
        assert!(f.state.status.error.is_some());
    }

    #[test]
    fn permission_events_open_and_close_the_dialog() {
        let mut f = Fixture::new();
        f.select_a1();
        f.finish_history(&f.a1.id.clone());
        let perm = permission(&f.a1.id);
        update(
            &mut f.state,
            AppEvent::AgentEvent(event(
                &f.a1.id,
                1,
                EventKind::PermissionRequested {
                    permission: perm.clone(),
                },
            )),
        );
        assert!(matches!(f.state.dialog, Some(Dialog::Permission { .. })));
        assert_eq!(f.state.permission_count(), 1);
        update(
            &mut f.state,
            AppEvent::AgentEvent(event(
                &f.a1.id,
                2,
                EventKind::PermissionResolved {
                    id: perm.id.clone(),
                    resolution: Resolution::Cancelled,
                },
            )),
        );
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::PermissionNotice(
                PermissionNotice::ResolvedElsewhere
            ))
        ));
        press_key(&mut f.state, Key::Esc);
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
        assert_eq!(f.state.permission_count(), 0);
    }

    #[test]
    fn ctrl_u_then_a_does_not_answer_a_permission() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        type_text(&mut f.state, "add");
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert!(f.state.dialog.is_none(), "no dialog while typing");
        assert_eq!(f.state.input.text(), "add");
        // Emptying the input does not open it either...
        key(&mut f.state, KeyInput::ctrl('u'));
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Input);
        // ...so the next typed `a` is text, not an answer.
        assert_eq!(press(&mut f.state, 'a'), vec![]);
        assert_eq!(f.state.input.text(), "a");
        assert_eq!(f.state.permission_count(), 1);
    }

    #[test]
    fn backspacing_the_input_empty_does_not_open_a_permission() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        type_text(&mut f.state, "a");
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        press_key(&mut f.state, Key::Backspace);
        assert!(f.state.dialog.is_none());
        assert_eq!(press(&mut f.state, 'd'), vec![]);
        assert_eq!(f.state.input.text(), "d");
    }

    #[test]
    fn typing_after_sending_does_not_answer_a_permission() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        type_text(&mut f.state, "run it");
        assert_eq!(press_key(&mut f.state, Key::Enter).len(), 1);
        assert!(f.state.input.is_empty());
        // The agent asks for permission right after the message is sent.
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert!(f.state.dialog.is_none());
        assert_eq!(press(&mut f.state, 'a'), vec![]);
        assert_eq!(f.state.input.text(), "a");
        assert_eq!(f.state.permission_count(), 1);
    }

    #[test]
    fn esc_to_tree_opens_pending_permission_but_keys_wait_three_ticks() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert!(f.state.dialog.is_none(), "never opens in the input");
        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(perm.id.clone()));
        // A key typed right after Esc must not answer.
        assert_eq!(press(&mut f.state, 'a'), vec![]);
        tick(&mut f.state, 1);
        assert_eq!(press(&mut f.state, 'a'), vec![]);
        tick(&mut f.state, 1);
        assert_eq!(press(&mut f.state, 'a'), vec![]);
        tick(&mut f.state, 1);
        assert_eq!(press(&mut f.state, 'a').len(), 1);
    }

    #[test]
    fn permission_dialog_rules_unchanged_with_children() {
        let mut f = Fixture::new();
        let mut child = agent(
            &f.workspace.id,
            "child",
            ProviderKind::Claude,
            "2026-01-01T00:00:04Z",
        );
        child.parent_id = Some(f.a1.id.clone());
        child.depth = 1;
        let child_permission = PendingPermission::new(
            PermissionId::generate(),
            child.id.clone(),
            PermissionKind::Command,
            (0..50)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            serde_json::Value::Null,
            String::new(),
        );
        let other = permission(&f.a2.id);
        f.state
            .permission_details
            .insert(child_permission.id.clone(), child_permission.clone());
        update(
            &mut f.state,
            AppEvent::Snapshot {
                projects: vec![f.project.clone()],
                workspaces: vec![f.workspace.clone()],
                agents: vec![f.a1.clone(), f.a2.clone(), child.clone()],
                permissions: vec![(&other).into(), (&child_permission).into()],
            },
        );
        f.select_a1();
        press(&mut f.state, 'j');
        assert_eq!(f.state.selected_agent_id(), Some(child.id.clone()));
        assert_eq!(
            open_permission_id(&f.state),
            Some(child_permission.id.clone())
        );
        for _ in 1..PERMISSION_ARM_TICKS {
            for key in ['a', 's', 'd'] {
                assert_eq!(press(&mut f.state, key), vec![]);
            }
            tick(&mut f.state, 1);
        }
        assert_eq!(press(&mut f.state, 'd'), vec![]);
        tick(&mut f.state, 1);
        assert!(
            f.state
                .dialog
                .as_ref()
                .is_some_and(Dialog::permission_armed)
        );
        press_key(&mut f.state, Key::End);
        for key in ['a', 's'] {
            assert_eq!(press(&mut f.state, key), vec![], "End skips unread rows");
        }
        press_key(&mut f.state, Key::Home);
        for _ in 0..50 {
            press_key(&mut f.state, Key::Down);
        }
        let fx = press(&mut f.state, 'a');
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::Respond {
                    permission_id: child_permission.id.clone(),
                },
                method: "permission.respond",
                params: json!({"id": child_permission.id, "decision": "allow"}),
            }]
        );
    }

    #[test]
    fn decision_keys_are_ignored_for_three_ticks_after_a_dialog_opens() {
        let mut f = Fixture::new();
        let mut request = permission(&f.a1.id);
        request.session_scope = true;
        f.snapshot_with(vec![request]);
        f.select_a1();
        assert!(f.state.dialog.is_some());
        for c in ['a', 's', 'd'] {
            assert_eq!(press(&mut f.state, c), vec![], "{c} right after opening");
        }
        tick(&mut f.state, 1);
        assert_eq!(press(&mut f.state, 's'), vec![], "one tick is not enough");
        tick(&mut f.state, 1);
        assert_eq!(press(&mut f.state, 's'), vec![], "two ticks may be 250 ms");
        tick(&mut f.state, 1);
        assert_eq!(press(&mut f.state, 's').len(), 1);

        // Esc is not delayed.
        let mut f = Fixture::new();
        f.snapshot_with(vec![permission(&f.a1.id)]);
        f.select_a1();
        press_key(&mut f.state, Key::Esc);
        assert!(f.state.dialog.is_none());
    }

    #[test]
    fn resolve_then_next_permission_opens_and_an_immediate_key_is_ignored() {
        let mut f = Fixture::new();
        let p1 = permission(&f.a1.id);
        let p2 = permission(&f.a1.id);
        f.snapshot_with(vec![p1.clone(), p2.clone()]);
        f.select_a1();
        arm(&mut f.state);
        assert_eq!(open_permission_id(&f.state), Some(p1.id.clone()));
        // Acknowledge the resolution before P2 can open.
        update(&mut f.state, resolved(&f.a1.id, 1, &p1));
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::PermissionNotice(
                PermissionNotice::ResolvedElsewhere
            ))
        ));
        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(p2.id.clone()));
        assert_eq!(
            press(&mut f.state, 'a'),
            vec![],
            "meant for P1, must not answer P2"
        );
        arm(&mut f.state);
        let fx = press(&mut f.state, 'a');
        assert!(matches!(
            fx.as_slice(),
            [Effect::Call { request: RequestTag::Respond { permission_id }, .. }]
                if *permission_id == p2.id
        ));
    }

    #[test]
    fn our_own_answer_then_the_next_permission_is_guarded_too() {
        let mut f = Fixture::new();
        let p1 = permission(&f.a1.id);
        let p2 = permission(&f.a1.id);
        f.snapshot_with(vec![p1.clone(), p2.clone()]);
        f.select_a1();
        arm(&mut f.state);
        press(&mut f.state, 'a');
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: p1.id.clone(),
                },
                result: Ok(json!({})),
            },
        );
        assert_eq!(open_permission_id(&f.state), Some(p2.id.clone()));
        assert_eq!(press(&mut f.state, 'a'), vec![]);
    }

    #[test]
    fn a_draft_in_the_tree_blocks_auto_open_but_p_opens_explicitly() {
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        type_text(&mut f.state, "draft");
        press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.focus, Focus::Tree);
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert!(f.state.dialog.is_none(), "the draft is not empty");
        press(&mut f.state, 'p');
        assert_eq!(open_permission_id(&f.state), Some(perm.id.clone()));
        assert_eq!(f.state.input.text(), "draft");
    }

    /// Which agent a `Send` effect addresses and with what text.
    fn sent(fx: &[Effect]) -> Vec<(String, String)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Call { params, .. } => Some((
                    params.get("agent_id")?.as_str()?.to_owned(),
                    params.get("text")?.as_str()?.to_owned(),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_draft_stays_with_its_agent() {
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'i');
        type_text(&mut f.state, "for a1");
        press_key(&mut f.state, Key::Esc);
        // Select the other agent, open the input and send.
        press(&mut f.state, 'j');
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id.clone()));
        press(&mut f.state, 'i');
        assert_eq!(f.state.focus, Focus::Input);
        assert!(f.state.input.is_empty(), "a1's text is not a2's draft");
        let fx = press_key(&mut f.state, Key::Enter);
        assert_eq!(sent(&fx), vec![], "nothing to send to a2");
        type_text(&mut f.state, "for a2");
        press_key(&mut f.state, Key::Esc);
        // Back at a1: its own draft is restored, and it goes to a1 only.
        press(&mut f.state, 'k');
        assert_eq!(f.state.selected_agent_id(), Some(f.a1.id.clone()));
        press(&mut f.state, 'i');
        assert_eq!(f.state.input.text(), "for a1");
        let fx = press_key(&mut f.state, Key::Enter);
        assert_eq!(sent(&fx), vec![(f.a1.id.to_string(), "for a1".to_owned())]);
        // a2 kept its draft.
        press_key(&mut f.state, Key::Esc);
        press(&mut f.state, 'j');
        press(&mut f.state, 'i');
        assert_eq!(f.state.input.text(), "for a2");
    }

    #[test]
    fn another_agents_draft_does_not_block_the_permission_dialog() {
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'i');
        type_text(&mut f.state, "for a1");
        press_key(&mut f.state, Key::Esc);
        press(&mut f.state, 'j');
        let perm = permission(&f.a2.id);
        update(&mut f.state, requested(&f.a2.id, 1, &perm));
        assert_eq!(
            open_permission_id(&f.state),
            Some(perm.id.clone()),
            "a2 has no draft, so its request opens"
        );
    }

    #[test]
    fn a_permission_of_an_unselected_agent_opens_no_dialog() {
        let mut f = Fixture::new();
        f.select_a1();
        let other = permission(&f.a2.id);
        update(&mut f.state, requested(&f.a2.id, 1, &other));
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
        assert_eq!(f.state.permission_count(), 1);
        // Neither does a snapshot that carries it.
        f.snapshot_with(vec![other]);
        assert!(f.state.dialog.is_none());
    }

    #[test]
    fn a_new_permission_does_not_replace_an_open_dialog() {
        let mut f = Fixture::new();
        let p1 = permission(&f.a1.id);
        f.snapshot_with(vec![p1.clone()]);
        f.select_a1();
        assert_eq!(f.state.focus, Focus::Dialog);
        let p2 = permission(&f.a1.id);
        let p3 = permission(&f.a2.id);
        update(&mut f.state, requested(&f.a1.id, 1, &p2));
        update(&mut f.state, requested(&f.a2.id, 1, &p3));
        assert_eq!(open_permission_id(&f.state), Some(p1.id.clone()));
        assert_eq!(f.state.permission_count(), 3);
        // A snapshot does not replace it either.
        f.snapshot_with(vec![p2, p1.clone(), p3]);
        assert_eq!(open_permission_id(&f.state), Some(p1.id));
    }

    #[test]
    fn unknown_agent_event_triggers_snapshot() {
        let mut f = connected_fixture();
        let stranger = AgentId::generate();
        let fx = update(
            &mut f.state,
            AppEvent::AgentEvent(text(&stranger, 1, "hello")),
        );
        assert_eq!(fx, vec![Effect::LoadSnapshot]);
        // A burst does not request a snapshot per event.
        let fx = update(
            &mut f.state,
            AppEvent::AgentEvent(text(&stranger, 2, "again")),
        );
        assert_eq!(fx, vec![]);
        // Once the snapshot is answered, a new one may follow.
        f.snapshot_with(vec![]);
        let fx = update(
            &mut f.state,
            AppEvent::AgentEvent(text(&stranger, 3, "still unknown")),
        );
        assert_eq!(fx, vec![Effect::LoadSnapshot]);
        tick(&mut f.state, 80);
        let fx = update(
            &mut f.state,
            AppEvent::AgentEvent(text(&stranger, 4, "unanswered")),
        );
        assert_eq!(fx, vec![], "the slow request is still pending");
    }

    #[test]
    fn state_changes_update_the_tree_and_archived_agents_disappear() {
        let mut f = Fixture::new();
        f.select_a1();
        let state_changed = |agent: &Agent, seq, state| {
            AppEvent::AgentEvent(event(&agent.id, seq, EventKind::StateChanged { state }))
        };
        update(&mut f.state, state_changed(&f.a2, 1, AgentState::Running));
        let rows = f.state.rows();
        assert_eq!(rows[3].agent_state, Some(AgentState::Running));

        // The agent being typed at is archived: the cursor falls back to the
        // sibling but the input keeps focus and has no target.
        press_key(&mut f.state, Key::Enter);
        assert_eq!(f.state.focus, Focus::Input);
        type_text(&mut f.state, "q");
        let fx = update(&mut f.state, state_changed(&f.a1, 1, AgentState::Archived));
        assert_eq!(f.state.rows().len(), 3);
        assert_eq!(fx, vec![]);
        assert_eq!(
            f.state.focus,
            Focus::Input,
            "typing must not become commands"
        );
        assert_eq!(f.state.stream.agent_id(), None);
        assert_eq!(f.state.input.text(), "q");
        assert_eq!(press(&mut f.state, 'x'), vec![], "`x` is text here");
        assert_eq!(f.state.input.text(), "qx");
        // Sending says there is nowhere to send to, and keeps the text.
        assert_eq!(press_key(&mut f.state, Key::Enter), vec![]);
        assert_eq!(
            f.state.status.error.as_deref(),
            Some("select an agent first")
        );
        assert_eq!(f.state.input.text(), "qx");
        assert_eq!(f.state.agent_count(), 1);
        // Back in the tree the sibling is shown.
        let fx = press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id.clone()));
        assert_eq!(fx, vec![load_history(&f.state, &f.a2, 0)]);
    }

    #[test]
    fn a_sibling_permission_cannot_be_answered_after_the_target_is_lost() {
        let mut f = Fixture::new();
        f.snapshot_with(vec![permission(&f.a2.id)]);
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        // a1 disappears from a snapshot; the cursor falls back to a2.
        update(
            &mut f.state,
            AppEvent::Snapshot {
                projects: vec![f.project.clone()],
                workspaces: vec![f.workspace.clone()],
                agents: vec![f.a2.clone()],
                permissions: vec![(&permission(&f.a2.id)).into()],
            },
        );
        assert_eq!(f.state.focus, Focus::Input);
        assert!(f.state.dialog.is_none());
        for c in ['a', 's', 'd'] {
            assert_eq!(press(&mut f.state, c), vec![]);
        }
        assert_eq!(f.state.input.text(), "asd");
        assert_eq!(f.state.permission_count(), 1);
    }

    #[test]
    fn tree_orders_siblings_and_hides_archived() {
        let zeta = project("zeta");
        let alpha = project("alpha");
        let ws_late = workspace(&alpha.id, "2026-02-01T00:00:00Z");
        let ws_early = workspace(&alpha.id, "2026-01-01T00:00:00Z");
        let mut ws_archived = workspace(&alpha.id, "2026-01-15T00:00:00Z");
        ws_archived.state = WorkspaceState::Archived;
        let late = agent(
            &ws_early.id,
            "late",
            ProviderKind::Claude,
            "2026-03-01T00:00:00Z",
        );
        let early = agent(
            &ws_early.id,
            "early",
            ProviderKind::Codex,
            "2026-02-01T00:00:00Z",
        );
        let mut gone = agent(
            &ws_early.id,
            "gone",
            ProviderKind::Claude,
            "2026-02-15T00:00:00Z",
        );
        gone.state = AgentState::Archived;
        let mut tree = Tree::default();
        tree.replace(
            vec![zeta, alpha],
            vec![ws_late, ws_archived, ws_early],
            vec![late, gone, early],
        );
        let labels: Vec<_> = tree
            .rows(&[])
            .into_iter()
            .map(|r| (r.depth, r.label))
            .collect();
        assert_eq!(
            labels,
            vec![
                (0, "alpha".to_owned()),
                (1, "ws local".to_owned()),
                (2, "early".to_owned()),
                (2, "late".to_owned()),
                (1, "ws local".to_owned()),
                (0, "zeta".to_owned()),
            ]
        );
    }

    #[test]
    fn selection_survives_snapshots_by_id_and_falls_back_to_a_sibling() {
        let mut f = Fixture::new();
        f.select_a1();
        // A snapshot with the agents in the other order keeps the selection.
        let mut newer = f.a1.clone();
        newer.created_at = "2026-12-01T00:00:00Z".to_owned();
        let fx = update(
            &mut f.state,
            AppEvent::Snapshot {
                projects: vec![f.project.clone()],
                workspaces: vec![f.workspace.clone()],
                agents: vec![newer, f.a2.clone()],
                permissions: vec![],
            },
        );
        assert_eq!(fx, vec![]);
        assert_eq!(f.state.selected_agent_id(), Some(f.a1.id.clone()));
        assert_eq!(f.state.cursor_index(), Some(3));
        // The selected agent disappears: the neighbour is selected.
        let fx = update(
            &mut f.state,
            AppEvent::Snapshot {
                projects: vec![f.project.clone()],
                workspaces: vec![f.workspace.clone()],
                agents: vec![f.a2.clone()],
                permissions: vec![],
            },
        );
        assert_eq!(f.state.selected_agent_id(), Some(f.a2.id.clone()));
        assert_eq!(fx, vec![load_history(&f.state, &f.a2, 0)]);
        // The whole project goes away: nothing is selected.
        let fx = update(
            &mut f.state,
            AppEvent::Snapshot {
                projects: vec![],
                workspaces: vec![],
                agents: vec![],
                permissions: vec![],
            },
        );
        assert_eq!(fx, vec![]);
        assert!(f.state.tree.cursor().is_none());
        assert!(f.state.stream.agent_id().is_none());
    }

    #[test]
    fn tree_navigation_folds_and_unfolds() {
        let mut f = Fixture::new();
        assert_eq!(f.state.rows().len(), 4);
        press_key(&mut f.state, Key::Down); // workspace
        press_key(&mut f.state, Key::Left); // fold it
        assert_eq!(f.state.rows().len(), 2);
        press_key(&mut f.state, Key::Right); // unfold
        assert_eq!(f.state.rows().len(), 4);
        press_key(&mut f.state, Key::Right); // into the first agent
        assert_eq!(f.state.selected_agent_id(), Some(f.a1.id.clone()));
        press_key(&mut f.state, Key::Left); // back to the workspace
        assert!(f.state.selected_agent().is_none());
        press_key(&mut f.state, Key::Enter); // toggles
        assert_eq!(f.state.rows().len(), 2);
        press_key(&mut f.state, Key::Enter);
        assert_eq!(f.state.rows().len(), 4);
        // The cursor stops at the ends.
        for _ in 0..10 {
            press(&mut f.state, 'j');
        }
        assert_eq!(f.state.cursor_index(), Some(3));
        for _ in 0..10 {
            press(&mut f.state, 'k');
        }
        assert_eq!(f.state.cursor_index(), Some(0));
    }

    #[test]
    fn i_and_enter_focus_the_input_only_on_an_agent() {
        let mut f = Fixture::new();
        press(&mut f.state, 'i');
        assert_eq!(f.state.focus, Focus::Tree);
        assert!(f.state.status.error.is_some());
        f.select_a1();
        press(&mut f.state, 'i');
        assert_eq!(f.state.focus, Focus::Input);
        press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.focus, Focus::Tree);
        // In the input, letters are text and not commands.
        press(&mut f.state, 'i');
        assert_eq!(press(&mut f.state, 'q'), vec![]);
        assert_eq!(f.state.input.text(), "q");
    }

    #[test]
    fn interrupt_and_resume_act_on_the_selected_agent() {
        let mut f = Fixture::new();
        assert_eq!(press(&mut f.state, 'x'), vec![], "no agent selected");
        assert!(f.state.status.error.is_some());
        f.select_a1();
        let params = json!({"id": f.a1.id});
        assert_eq!(
            press(&mut f.state, 'x'),
            vec![Effect::Call {
                request: RequestTag::Interrupt {
                    agent_id: f.a1.id.clone()
                },
                method: "agent.interrupt",
                params: params.clone(),
            }]
        );
        assert_eq!(
            press(&mut f.state, 'r'),
            vec![Effect::Call {
                request: RequestTag::Resume {
                    agent_id: f.a1.id.clone()
                },
                method: "agent.resume",
                params,
            }]
        );
    }

    #[test]
    fn lagged_resubscribes_and_reloads() {
        let mut f = connected_fixture();
        f.select_a1();
        let id = f.a1.id.clone();
        f.history(&id, 1..=3, true);
        let fx = update(&mut f.state, AppEvent::Lagged);
        assert_eq!(
            fx,
            vec![
                Effect::Resubscribe,
                Effect::LoadSnapshot,
                load_history(&f.state, &f.a1, 3)
            ]
        );
        assert_eq!(f.state.stream.lines().len(), 3, "the lines stay");
        // Events that arrive while catching up are applied after it.
        update(&mut f.state, AppEvent::AgentEvent(text(&id, 6, "t6")));
        f.history(&id, 4..=5, false);
        f.finish_history(&id);
        assert_eq!(
            lines(&f.state)
                .iter()
                .map(|l| l.split(' ').next().unwrap().to_owned())
                .collect::<Vec<_>>(),
            ["[1]", "[2]", "[3]", "[4]", "[5]", "[6]"]
        );
    }

    #[test]
    fn connection_changes_update_the_status_and_reload_on_connect() {
        let mut f = Fixture::new();
        f.select_a1();
        let id = f.a1.id.clone();
        f.history(&id, 1..=4, true);
        let fx = update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Disconnected {
                reason: "eof\x1b".to_owned(),
            }),
        );
        assert_eq!(fx, vec![]);
        assert_eq!(
            f.state.status.connection,
            ConnectionState::Disconnected {
                reason: "eof\\x1b".to_owned()
            }
        );
        let fx = update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Reconnecting),
        );
        assert_eq!(fx, vec![]);
        let fx = update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Connected),
        );
        assert_eq!(
            fx,
            vec![Effect::LoadSnapshot, load_history(&f.state, &f.a1, 4)]
        );
        assert_eq!(f.state.status.connection, ConnectionState::Connected);
    }

    #[test]
    fn rpc_errors_show_until_success_or_ten_ticks() {
        let mut state = AppState::default();
        let fail = |state: &mut AppState| {
            update(
                state,
                AppEvent::RpcDone {
                    request: RequestTag::CreateAgent,
                    result: Err("boom\n\x1b[31m".to_owned()),
                },
            )
        };
        fail(&mut state);
        assert_eq!(state.status.error.as_deref(), Some("boom\\n\\x1b[31m"));
        for _ in 0..9 {
            update(&mut state, AppEvent::Tick);
        }
        assert!(state.status.error.is_some());
        update(&mut state, AppEvent::Tick);
        assert!(state.status.error.is_none());

        fail(&mut state);
        update(
            &mut state,
            AppEvent::RpcDone {
                request: RequestTag::Interrupt {
                    agent_id: AgentId::generate(),
                },
                result: Ok(json!({})),
            },
        );
        assert!(state.status.error.is_none());
    }

    #[test]
    fn new_agent_dialog_requires_prompt_and_warns_on_auto_approve_mode() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down); // workspace row
        press(&mut f.state, 'n');
        assert_eq!(f.state.focus, Focus::Dialog);

        // The prompt is required.
        assert_eq!(press_key(&mut f.state, Key::Enter), vec![]);
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.error.as_deref(), Some("prompt is required"));
        assert!(!form.auto_approve_mode());

        // Mode field: Prompt -> Title -> Mode.
        press_key(&mut f.state, Key::Up);
        press_key(&mut f.state, Key::Up);
        type_text(&mut f.state, "bypassPermissions");
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert!(form.auto_approve_mode(), "claude bypassPermissions warns");
        // The same text means nothing to codex; its own auto mode does.
        press_key(&mut f.state, Key::Tab);
        let Some(Dialog::NewAgent(form)) = &mut f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.provider, ProviderKind::Codex);
        assert!(!form.auto_approve_mode());
        form.mode = LineEditor::default();
        type_text(&mut f.state, "full-access");
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert!(form.auto_approve_mode(), "codex full-access warns");

        // Fill the prompt and the model, then create.
        press_key(&mut f.state, Key::Down);
        press_key(&mut f.state, Key::Down);
        type_text(&mut f.state, "fix the test\nplease");
        press_key(&mut f.state, Key::Up);
        press_key(&mut f.state, Key::Up);
        press_key(&mut f.state, Key::Up);
        type_text(&mut f.state, " gpt-5 ");
        let fx = press_key(&mut f.state, Key::Enter);
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::CreateAgent,
                method: "agent.create",
                params: json!({
                    "workspace_id": f.workspace.id,
                    "title": "fix the testplease",
                    "provider": "codex",
                    "model": "gpt-5",
                    "mode": "full-access",
                    "initial_prompt": "fix the testplease",
                    "labels": {},
                    "parent_id": null,
                    "mcp": false,
                }),
            }]
        );
        // Enter again while the call is in flight does nothing.
        assert_eq!(press_key(&mut f.state, Key::Enter), vec![]);
    }

    #[test]
    fn create_agent_failure_shows_in_dialog_and_success_selects_the_agent() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down);
        press(&mut f.state, 'n');
        type_text(&mut f.state, "go");
        press_key(&mut f.state, Key::Enter);
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::CreateAgent,
                result: Err("workspace is archived".to_owned()),
            },
        );
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.error.as_deref(), Some("workspace is archived"));
        assert!(!form.submitting);

        assert_eq!(press_key(&mut f.state, Key::Enter).len(), 1, "retry");
        let created = agent(
            &f.workspace.id,
            "go",
            ProviderKind::Claude,
            "2026-06-01T00:00:00Z",
        );
        let fx = update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::CreateAgent,
                result: Ok(serde_json::to_value(&created).expect("agent json")),
            },
        );
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
        assert_eq!(f.state.selected_agent_id(), Some(created.id.clone()));
        assert_eq!(fx, vec![load_history(&f.state, &created, 0)]);
        assert!(f.state.status.error.is_none());
    }

    #[test]
    fn esc_cancels_dialogs() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down);
        press(&mut f.state, 'n');
        press_key(&mut f.state, Key::Esc);
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
        press(&mut f.state, 'w');
        press_key(&mut f.state, Key::Esc);
        assert!(f.state.dialog.is_none());
        // `n` needs a workspace under the cursor.
        key(&mut f.state, KeyInput::new(Key::Up));
        press(&mut f.state, 'n');
        assert!(f.state.dialog.is_none());
        assert!(f.state.status.error.is_some());
    }

    #[test]
    fn new_worktree_workspace_requires_branch() {
        let mut f = Fixture::new();
        press(&mut f.state, 'w');
        let Some(Dialog::NewWorkspace(form)) = &f.state.dialog else {
            panic!("no dialog");
        };
        assert_eq!(form.isolation, Isolation::Local);

        press_key(&mut f.state, Key::Tab);
        assert_eq!(press_key(&mut f.state, Key::Enter), vec![]);
        let Some(Dialog::NewWorkspace(form)) = &f.state.dialog else {
            panic!("no dialog");
        };
        assert_eq!(form.isolation, Isolation::Worktree);
        assert_eq!(
            form.error.as_deref(),
            Some("branch is required for a worktree")
        );

        type_text(&mut f.state, "feat/x");
        press_key(&mut f.state, Key::Down);
        type_text(&mut f.state, "main");
        let fx = press_key(&mut f.state, Key::Enter);
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::CreateWorkspace,
                method: "workspace.create",
                params: json!({
                    "project_id": f.project.id,
                    "isolation": "worktree",
                    "branch": "feat/x",
                    "base_ref": "main",
                    "slug": null,
                }),
            }]
        );

        let mut created = workspace(&f.project.id, "2026-06-01T00:00:00Z");
        created.isolation = Isolation::Worktree;
        created.branch = Some("feat/x".to_owned());
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::CreateWorkspace,
                result: Ok(serde_json::to_value(&created).expect("workspace json")),
            },
        );
        assert!(f.state.dialog.is_none());
        assert_eq!(
            f.state.tree.cursor(),
            Some(&NodeId::Workspace(created.id.clone()))
        );
        assert!(
            f.state.rows().iter().any(|r| r.label == "ws feat/x (wt)"),
            "{:?}",
            f.state.rows()
        );
    }

    #[test]
    fn new_local_workspace_needs_no_branch() {
        let mut f = Fixture::new();
        press(&mut f.state, 'w');
        // Typing does nothing for a local workspace.
        type_text(&mut f.state, "junk");
        let fx = press_key(&mut f.state, Key::Enter);
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::CreateWorkspace,
                method: "workspace.create",
                params: json!({
                    "project_id": f.project.id,
                    "isolation": "local",
                    "branch": null,
                    "base_ref": null,
                    "slug": null,
                }),
            }]
        );
    }

    #[test]
    fn archive_requires_confirmation() {
        let mut f = Fixture::new();
        f.select_a1();
        assert_eq!(press(&mut f.state, 'A'), vec![], "only opens a dialog");
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::ConfirmArchive { .. })
        ));
        assert_eq!(f.state.focus, Focus::Dialog);
        // Anything but confirming cancels or is ignored.
        assert_eq!(press(&mut f.state, 'x'), vec![]);
        assert!(f.state.dialog.is_some());
        assert_eq!(press(&mut f.state, 'n'), vec![]);
        assert!(f.state.dialog.is_none());

        press(&mut f.state, 'A');
        let fx = press(&mut f.state, 'y');
        assert_eq!(
            fx,
            vec![Effect::Call {
                request: RequestTag::Archive {
                    agent_id: f.a1.id.clone()
                },
                method: "agent.archive",
                params: json!({"id": f.a1.id}),
            }]
        );
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.focus, Focus::Tree);
    }

    #[test]
    fn archive_dialog_needs_an_agent() {
        let mut f = Fixture::new();
        assert_eq!(press(&mut f.state, 'A'), vec![]);
        assert!(f.state.dialog.is_none());
        assert!(f.state.status.error.is_some());
    }

    #[test]
    fn q_quits() {
        let mut state = AppState::default();
        assert_eq!(press(&mut state, 'q'), vec![Effect::Quit]);
        // Ctrl-C quits from anywhere, including the input.
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'i');
        assert_eq!(key(&mut f.state, KeyInput::ctrl('c')), vec![Effect::Quit]);
        // Other control chords are not commands.
        let mut state = AppState::default();
        assert_eq!(key(&mut state, KeyInput::ctrl('q')), vec![]);
    }

    #[test]
    fn resize_updates_the_size() {
        let mut state = AppState::default();
        update(
            &mut state,
            AppEvent::Resize {
                width: 60,
                height: 15,
            },
        );
        assert_eq!(state.size, (60, 15));
    }

    #[test]
    fn snapshot_keeps_a_permission_requested_after_it_was_asked_for() {
        let mut f = connected_fixture();
        let stranger = AgentId::generate();
        let fx = update(
            &mut f.state,
            AppEvent::AgentEvent(text(&stranger, 1, "hello")),
        );
        assert_eq!(fx, vec![Effect::LoadSnapshot]);
        // The permission arrives live; the snapshot (taken earlier) lacks it.
        let perm = permission(&stranger);
        update(&mut f.state, requested(&stranger, 2, &perm));
        assert_eq!(f.state.permission_count(), 1);
        f.snapshot_with(vec![]);
        assert_eq!(f.state.permission_count(), 1);
        // The next snapshot, requested after it, is authoritative again.
        f.snapshot_with(vec![]);
        assert_eq!(f.state.permission_count(), 0);
    }

    #[test]
    fn snapshot_does_not_resurrect_a_permission_resolved_after_it_was_asked_for() {
        let mut f = connected_fixture();
        let perm = permission(&f.a1.id);
        f.snapshot_with(vec![perm.clone()]);
        let stranger = AgentId::generate();
        update(
            &mut f.state,
            AppEvent::AgentEvent(text(&stranger, 1, "hello")),
        );
        update(&mut f.state, resolved(&f.a1.id, 1, &perm));
        assert_eq!(f.state.permission_count(), 0);
        // The stale snapshot still lists it.
        f.snapshot_with(vec![perm]);
        assert_eq!(f.state.permission_count(), 0);
        assert!(!f.state.rows().iter().any(|r| r.waiting_permission));
    }

    #[test]
    fn our_own_answer_during_a_snapshot_request_is_not_resurrected() {
        let mut f = Fixture::new();
        let perm = permission(&f.a1.id);
        f.snapshot_with(vec![perm.clone()]);
        f.select_a1();
        arm(&mut f.state);
        press(&mut f.state, 'a');
        let fx = update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Connected),
        );
        assert!(fx.contains(&Effect::LoadSnapshot));
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::Respond {
                    permission_id: perm.id.clone(),
                },
                result: Ok(json!({})),
            },
        );
        f.snapshot_with(vec![perm]);
        assert_eq!(f.state.permission_count(), 0);
    }

    #[test]
    fn snapshot_without_a_request_in_flight_is_authoritative() {
        let mut f = Fixture::new();
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert_eq!(f.state.permission_count(), 1);
        f.snapshot_with(vec![]);
        assert_eq!(f.state.permission_count(), 0);
    }

    #[test]
    fn auto_approve_modes_warn_per_provider() {
        let warns = |provider, mode: &str| {
            let mut form = NewAgentForm::new(WorkspaceId::generate());
            form.provider = provider;
            form.mode.set_text(mode);
            form.auto_approve_mode()
        };
        for mode in ["bypassPermissions", "auto", "acceptEdits", " auto "] {
            assert!(warns(ProviderKind::Claude, mode), "claude {mode}");
        }
        for mode in ["", "default", "plan", "full-access", "Auto"] {
            assert!(!warns(ProviderKind::Claude, mode), "claude {mode:?}");
        }
        assert!(warns(ProviderKind::Codex, "full-access"));
        for mode in [
            "",
            "read-only",
            "workspace-write",
            "untrusted",
            "auto",
            "acceptEdits",
        ] {
            assert!(!warns(ProviderKind::Codex, mode), "codex {mode:?}");
        }
    }

    #[test]
    fn daemon_text_in_labels_and_titles_is_escaped() {
        let mut p = project("p\x1b[2J\u{202e}x");
        p.name = "p\x1b[2J\u{202e}x".to_owned();
        let mut ws = workspace(&p.id, "2026-01-01T00:00:01Z");
        ws.isolation = Isolation::Worktree;
        ws.branch = Some("b\nfake\r".to_owned());
        let mut a = agent(
            &ws.id,
            "t\x07\u{9b}\u{202e}\nrow",
            ProviderKind::Claude,
            "2026-01-01T00:00:02Z",
        );
        a.title = "t\x07\u{9b}\u{202e}\nrow".to_owned();
        let mut state = AppState::default();
        update(
            &mut state,
            AppEvent::Snapshot {
                projects: vec![p],
                workspaces: vec![ws],
                agents: vec![a.clone()],
                permissions: vec![],
            },
        );
        let labels: Vec<String> = state.rows().into_iter().map(|r| r.label).collect();
        assert_eq!(
            labels,
            vec![
                "p\\x1b[2J\\u{202e}x".to_owned(),
                "ws b\\nfake\\r (wt)".to_owned(),
                "t\\x07\\u{9b}\\u{202e}\\nrow".to_owned(),
            ]
        );
        for label in &labels {
            assert!(!label.chars().any(char::is_control), "{label:?}");
            assert!(!label.contains('\u{202e}'), "{label:?}");
        }
        press(&mut state, 'j');
        press(&mut state, 'j');
        press(&mut state, 'j');
        press(&mut state, 'A');
        match &state.dialog {
            Some(Dialog::ConfirmArchive { title, .. }) => {
                assert_eq!(title, "t\\x07\\u{9b}\\u{202e}\\nrow");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn each_new_history_load_has_its_own_generation() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down);
        let g1 = generation_of(&press_key(&mut f.state, Key::Down));
        let g2 = generation_of(&press_key(&mut f.state, Key::Down));
        let g3 = generation_of(&press_key(&mut f.state, Key::Up));
        let g4 = generation_of(&update(&mut f.state, AppEvent::Lagged));
        let g5 = generation_of(&update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Connected),
        ));
        let all = [g1, g2, g3, g4, g5];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a, b, "{all:?}");
            }
        }
        assert_eq!(f.state.stream.generation(), g5);
    }

    #[test]
    fn late_pages_from_an_old_load_chain_cause_no_gap_and_no_duplicate() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down);
        let a1 = f.a1.id.clone();
        let g1 = generation_of(&press_key(&mut f.state, Key::Down));
        // The first chain gets its first page and asks for the next.
        let fx = update(&mut f.state, page(&a1, 1..=3, false, g1));
        assert_eq!(generation_of(&fx), g1);
        // The user moves A -> B -> A quickly: A gets a fresh tail request.
        press_key(&mut f.state, Key::Down);
        let g3 = generation_of(&press_key(&mut f.state, Key::Up));
        assert_ne!(g1, g3);
        assert_eq!(f.state.stream.last_seq(), 0);

        // The old chain's next page arrives late: it must not move last_seq.
        let fx = update(&mut f.state, page(&a1, 10..=12, false, g1));
        assert_eq!(fx, vec![]);
        assert_eq!(f.state.stream.last_seq(), 0);
        // Nor may its end marker stop the new chain's loading.
        update(&mut f.state, last_page(&a1, g1));
        assert!(f.state.stream.is_loading());

        // The new chain delivers everything.
        let fx = update(&mut f.state, page(&a1, 1..=3, false, g3));
        assert_eq!(fx, vec![load_history(&f.state, &f.a1, 3)]);
        // Another stale page between the new pages is ignored too.
        update(&mut f.state, page(&a1, 10..=12, false, g1));
        let fx = update(&mut f.state, page(&a1, 4..=9, false, g3));
        assert_eq!(fx, vec![load_history(&f.state, &f.a1, 9)]);
        update(&mut f.state, last_page(&a1, g3));
        assert!(!f.state.stream.is_loading());
        // And once it is finished, so is any straggler.
        assert_eq!(update(&mut f.state, page(&a1, 1..=5, false, g1)), vec![]);
        assert_eq!(
            lines(&f.state)
                .iter()
                .map(|l| l.split(' ').next().unwrap().to_owned())
                .collect::<Vec<_>>(),
            (1..=9).map(|s| format!("[{s}]")).collect::<Vec<_>>()
        );
    }

    #[test]
    fn lagged_during_a_load_starts_a_new_chain() {
        let mut f = connected_fixture();
        f.select_a1();
        let a1 = f.a1.id.clone();
        let g1 = f.state.stream.generation();
        update(&mut f.state, page(&a1, 1..=3, false, g1));
        let fx = update(&mut f.state, AppEvent::Lagged);
        let g2 = f.state.stream.generation();
        assert_ne!(g1, g2);
        assert_eq!(
            fx,
            vec![
                Effect::Resubscribe,
                Effect::LoadSnapshot,
                load_history(&f.state, &f.a1, 3)
            ]
        );
        // The old chain's continuation arrives late and is dropped.
        assert_eq!(update(&mut f.state, page(&a1, 4..=5, false, g1)), vec![]);
        assert_eq!(f.state.stream.last_seq(), 3);
        // A live event meanwhile is held until the new chain is complete.
        update(&mut f.state, AppEvent::AgentEvent(text(&a1, 8, "t8")));
        update(&mut f.state, page(&a1, 4..=7, false, g2));
        update(&mut f.state, last_page(&a1, g2));
        assert_eq!(
            lines(&f.state)
                .iter()
                .map(|l| l.split(' ').next().unwrap().to_owned())
                .collect::<Vec<_>>(),
            (1..=8).map(|s| format!("[{s}]")).collect::<Vec<_>>()
        );
    }

    #[test]
    fn failed_history_load_ends_loading_and_shows_the_error() {
        let mut f = Fixture::new();
        f.select_a1();
        let a1 = f.a1.id.clone();
        let generation = f.state.stream.generation();
        // The backend reports a failed load as an empty final page plus the error.
        update(&mut f.state, last_page(&a1, generation));
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::LoadHistory {
                    agent_id: a1.clone(),
                },
                result: Err("agent.events: boom\x1b".to_owned()),
            },
        );
        assert!(!f.state.stream.is_loading());
        assert_eq!(
            f.state.status.error.as_deref(),
            Some("agent.events: boom\\x1b")
        );
        // Live events show again instead of being held forever.
        update(&mut f.state, AppEvent::AgentEvent(text(&a1, 1, "t1")));
        assert_eq!(f.state.stream.lines().len(), 1);
    }

    #[test]
    fn permission_hint_and_missing_target_are_exposed_to_the_renderer() {
        let mut f = Fixture::new();
        f.select_a1();
        assert_eq!(f.state.permission_hint(), None);
        press_key(&mut f.state, Key::Enter);
        assert!(!f.state.input_target_missing());
        assert_eq!(f.state.permission_hint(), None);
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        let hint = f.state.permission_hint().expect("hint while typing");
        assert!(hint.contains("Esc") && hint.contains('p'), "{hint}");
        press_key(&mut f.state, Key::Esc);
        assert_eq!(f.state.permission_hint(), None, "the dialog shows it now");

        // Losing the target is visible too.
        let mut f = Fixture::new();
        f.select_a1();
        press_key(&mut f.state, Key::Enter);
        update(
            &mut f.state,
            AppEvent::AgentEvent(event(
                &f.a1.id,
                1,
                EventKind::StateChanged {
                    state: AgentState::Archived,
                },
            )),
        );
        assert!(f.state.input_target_missing());
    }

    #[test]
    fn permission_dialog_reports_when_its_keys_are_enabled() {
        let mut f = Fixture::new();
        f.snapshot_with(vec![permission(&f.a1.id)]);
        f.select_a1();
        let armed = |state: &AppState| state.dialog.as_ref().is_some_and(Dialog::permission_armed);
        assert!(!armed(&f.state));
        tick(&mut f.state, 1);
        assert!(!armed(&f.state));
        tick(&mut f.state, 1);
        assert!(!armed(&f.state), "two ticks can be as short as 250 ms");
        tick(&mut f.state, 1);
        assert!(armed(&f.state));
        tick(&mut f.state, 5);
        assert!(armed(&f.state));
    }

    // ---- paste ----

    fn paste(state: &mut AppState, text: &str) -> Vec<Effect> {
        update(state, AppEvent::Paste(text.to_owned()))
    }

    #[test]
    fn a_paste_in_the_input_is_one_line_and_sends_nothing() {
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'i');
        type_text(&mut f.state, "> ");
        // Tab-indented Go and several lines: no line may be sent, and no tab
        // may change the send mode.
        let fx = paste(&mut f.state, "func main() {\n\tfmt.Println(1)\r\n}\rend");
        assert_eq!(fx, vec![]);
        assert_eq!(
            f.state.input.text(),
            "> func main() {  fmt.Println(1) } end"
        );
        assert_eq!(f.state.send_mode, SendBehavior::Queue);
        assert_eq!(f.state.focus, Focus::Input);
        // Control characters other than line breaks and tabs are dropped.
        paste(&mut f.state, "\x1b[2J!");
        assert_eq!(
            f.state.input.text(),
            "> func main() {  fmt.Println(1) } end[2J!"
        );
        // Sending is still one deliberate Enter.
        assert_eq!(sent(&press_key(&mut f.state, Key::Enter)).len(), 1);
    }

    #[test]
    fn a_paste_in_the_tree_runs_no_command() {
        let mut f = Fixture::new();
        f.select_a1();
        let cursor = f.state.tree.cursor().cloned();
        let fx = paste(&mut f.state, "x\nr\nq\nAy\nn\nw\ni\n\t");
        assert_eq!(fx, vec![]);
        assert_eq!(f.state.focus, Focus::Tree);
        assert!(f.state.dialog.is_none());
        assert_eq!(f.state.tree.cursor().cloned(), cursor);
        assert_eq!(f.state.send_mode, SendBehavior::Queue);
        assert!(f.state.input.is_empty());
        assert!(f.state.drafts.is_empty());
    }

    #[test]
    fn a_paste_never_answers_a_permission() {
        let mut f = Fixture::new();
        let perm = permission(&f.a1.id);
        f.snapshot_with(vec![perm.clone()]);
        f.select_a1();
        arm(&mut f.state);
        let Some(Dialog::Permission { seen_end, .. }) = &f.state.dialog else {
            panic!("no permission dialog");
        };
        assert!(*seen_end, "a short summary is read at once");
        for text in ["a", "s", "d", "a\n", "\x1b", "y"] {
            assert_eq!(paste(&mut f.state, text), vec![], "{text:?}");
            let Some(Dialog::Permission {
                permission,
                sending,
                ..
            }) = &f.state.dialog
            else {
                panic!("the dialog closed on {text:?}");
            };
            assert_eq!(permission.id, perm.id);
            assert!(!sending);
        }
        assert_eq!(f.state.focus, Focus::Dialog);
        assert_eq!(f.state.permission_count(), 1);
        assert!(f.state.input.is_empty(), "nothing lands in the input");
    }

    #[test]
    fn a_paste_does_not_confirm_an_archive() {
        let mut f = Fixture::new();
        f.select_a1();
        press(&mut f.state, 'A');
        assert_eq!(paste(&mut f.state, "y\n"), vec![]);
        assert!(matches!(
            f.state.dialog,
            Some(Dialog::ConfirmArchive { .. })
        ));
    }

    #[test]
    fn a_paste_fills_only_the_focused_form_field() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down); // workspace row
        press(&mut f.state, 'n');
        let fx = paste(&mut f.state, "fix it\n\tnow\n");
        assert_eq!(fx, vec![], "a newline does not submit");
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.prompt.text(), "fix it  now ");
        assert_eq!(
            form.provider,
            ProviderKind::Claude,
            "a tab does not flip it"
        );
        assert!(!form.submitting);
        // The provider choice (after the profile selector) has no text field.
        press_key(&mut f.state, Key::Down);
        press_key(&mut f.state, Key::Down);
        paste(&mut f.state, "codex");
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.field, AgentField::Provider);
        assert_eq!(form.provider, ProviderKind::Claude);
        assert_eq!(form.model.text(), "");
        press_key(&mut f.state, Key::Esc);

        // A local workspace has no text field; a worktree's branch takes it.
        press(&mut f.state, 'w');
        paste(&mut f.state, "feat/x\n");
        let Some(Dialog::NewWorkspace(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.branch.text(), "");
        press_key(&mut f.state, Key::Tab);
        assert_eq!(paste(&mut f.state, "feat/x\n"), vec![]);
        let Some(Dialog::NewWorkspace(form)) = &f.state.dialog else {
            panic!("dialog closed");
        };
        assert_eq!(form.isolation, Isolation::Worktree);
        assert_eq!(form.branch.text(), "feat/x ");
        assert!(!form.submitting);
    }

    // ---- send outcome ----

    #[test]
    fn a_send_reports_its_outcome_in_the_status_line() {
        for (outcome, notice) in [
            ("queued", "queued \u{2014} delivered when the turn ends"),
            ("sent", "sent"),
            ("steered", "steered"),
            ("interrupted_and_sent", "interrupted and sent"),
        ] {
            let mut f = Fixture::new();
            f.select_a1();
            press(&mut f.state, 'i');
            type_text(&mut f.state, "hello");
            press_key(&mut f.state, Key::Enter);
            assert_eq!(f.state.status.notice, None, "nothing before the answer");
            update(
                &mut f.state,
                AppEvent::RpcDone {
                    request: RequestTag::Send {
                        agent_id: f.a1.id.clone(),
                        behavior: SendBehavior::Queue,
                    },
                    result: Ok(json!({ "outcome": outcome })),
                },
            );
            assert_eq!(f.state.status.notice.as_deref(), Some(notice), "{outcome}");
            assert_eq!(f.state.status.error, None);
            // Cleared like the other status messages.
            tick(&mut f.state, ERROR_TICKS as usize - 1);
            assert_eq!(f.state.status.notice.as_deref(), Some(notice), "{outcome}");
            tick(&mut f.state, 1);
            assert_eq!(f.state.status.notice, None, "{outcome}");
        }
    }

    #[test]
    fn an_error_replaces_the_send_notice_and_an_unknown_outcome_shows_none() {
        let mut f = Fixture::new();
        let done = |result| AppEvent::RpcDone {
            request: RequestTag::Send {
                agent_id: f.a1.id.clone(),
                behavior: SendBehavior::Queue,
            },
            result,
        };
        update(&mut f.state, done(Ok(json!({"outcome": "queued"}))));
        assert!(f.state.status.notice.is_some());
        update(&mut f.state, done(Err("daemon said no".to_owned())));
        assert_eq!(f.state.status.notice, None);
        assert_eq!(f.state.status.error.as_deref(), Some("daemon said no"));
        update(&mut f.state, done(Ok(json!({"outcome": "teleported"}))));
        assert_eq!(f.state.status.notice, None);
        assert_eq!(f.state.status.error, None);
    }

    // ---- periodic snapshot and refresh ----

    /// Tick `times` times, collecting the effects.
    fn tick_fx(state: &mut AppState, times: usize) -> Vec<Effect> {
        (0..times)
            .flat_map(|_| update(state, AppEvent::Tick))
            .collect()
    }

    /// Connected, with the reload it asks for answered.
    fn connected_fixture() -> Fixture {
        let mut f = Fixture::new();
        let fx = update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Connected),
        );
        assert!(fx.contains(&Effect::LoadSnapshot));
        f.snapshot_with(vec![]);
        f
    }

    #[test]
    fn parallel_runs_tui_lost_submit_reuses_request_and_stale_page_cannot_redirect_stop() {
        use dgc_protocol::ids::{AttemptId, RunId, TaskId, TurnId};
        use dgc_protocol::methods::{RUN_START, RUN_STOP};
        let mut f = connected_fixture();
        let s = &mut f.state;
        let open = press(s, 'B');
        let [Effect::Call { request: read, .. }] = open.as_slice() else {
            panic!("list")
        };
        update(
            s,
            AppEvent::RpcDone {
                request: read.clone(),
                result: Ok(json!({"run":null})),
            },
        );
        press(s, 'n');
        type_text(s, "main");
        press_key(s, Key::Tab);
        update(s, AppEvent::Paste("first".into()));
        press_key(s, Key::Tab);
        type_text(s, "second");
        press_key(s, Key::Tab);
        let submit = press_key(s, Key::Enter);
        let [
            Effect::Call {
                request,
                method: RUN_START,
                params,
            },
        ] = submit.as_slice()
        else {
            panic!("start")
        };
        assert_eq!(params["tasks"], json!(["first", "second"]));
        assert_eq!(params["project_id"], json!(f.project.id));
        assert!(press_key(s, Key::Enter).is_empty());
        update(
            s,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Err("lost response".into()),
            },
        );
        let retry = press_key(s, Key::Enter);
        let [
            Effect::Call {
                request,
                method: RUN_START,
                params: again,
            },
        ] = retry.as_slice()
        else {
            panic!("resubmit")
        };
        assert_eq!(params, again);
        let id = RunId::generate();
        let load = update(
            s,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Ok(json!({"id":id})),
            },
        );
        let [Effect::Call { request, .. }] = load.as_slice() else {
            panic!("load result")
        };
        let attempt = AttemptId::generate();
        let page = json!({"run":{"id":id,"project_id":f.project.id,"base":"main","base_commit":"abc",
            "tasks":[{"id":TaskId::generate(),"title":"first","workspace_id":f.workspace.id,
            "attempts":[{"id":attempt,"agent_id":f.a1.id,"turn_id":TurnId::generate(),"state":{"phase":"running"},"status":"waiting_permission","stop_confirmed":false,"stop_requested":false}]}]}});
        update(
            s,
            AppEvent::RpcDone {
                request: request.clone(),
                result: Ok(page),
            },
        );
        assert!(press(s, 'r').is_empty());
        assert!(press(s, 'x').is_empty());
        update(
            s,
            AppEvent::RpcDone {
                request: read.clone(),
                result: Ok(json!({"run":null})),
            },
        );
        assert!(update(s, AppEvent::Paste("Enter".into())).is_empty());
        let stop = press_key(s, Key::Enter);
        assert!(
            matches!(stop.as_slice(),[Effect::Call{method:RUN_STOP,params,..}] if *params==json!({"id":id,"attempt":attempt}))
        );
    }

    #[test]
    fn a_snapshot_is_requested_every_five_seconds_while_connected() {
        let mut f = connected_fixture();
        assert_eq!(tick_fx(&mut f.state, 19), vec![]);
        assert_eq!(tick_fx(&mut f.state, 1), vec![Effect::LoadSnapshot]);
        // None while one is pending...
        assert_eq!(tick_fx(&mut f.state, 10), vec![]);
        // ...and the count starts over once it is answered.
        f.snapshot_with(vec![]);
        assert_eq!(tick_fx(&mut f.state, 19), vec![]);
        assert_eq!(tick_fx(&mut f.state, 1), vec![Effect::LoadSnapshot]);
    }

    #[test]
    fn periodic_snapshots_do_not_pile_up_behind_a_slow_daemon() {
        let mut f = connected_fixture();
        f.select_a1();
        assert_eq!(tick_fx(&mut f.state, 20), vec![Effect::LoadSnapshot]);
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert!(
            tick_fx(&mut f.state, 80).is_empty(),
            "the snapshot is still pending"
        );
        f.snapshot_with(vec![]);
        assert_eq!(
            f.state.permission_count(),
            1,
            "reconcile the live permission"
        );
        assert!(tick_fx(&mut f.state, 19).is_empty());
        assert_eq!(tick_fx(&mut f.state, 1), vec![Effect::LoadSnapshot]);
    }

    #[test]
    fn no_periodic_snapshot_while_disconnected() {
        let mut f = Fixture::new();
        assert_eq!(
            tick_fx(&mut f.state, 60),
            vec![],
            "not connected yet (reconnecting)"
        );
        let mut f = connected_fixture();
        tick_fx(&mut f.state, 15);
        update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Disconnected {
                reason: "gone".to_owned(),
            }),
        );
        assert_eq!(tick_fx(&mut f.state, 60), vec![]);
    }

    #[test]
    fn shift_r_refreshes_the_tree() {
        let mut f = connected_fixture();
        assert_eq!(press(&mut f.state, 'R'), vec![Effect::LoadSnapshot]);
        assert_eq!(press(&mut f.state, 'R'), vec![], "one is already pending");
        f.snapshot_with(vec![]);
        assert_eq!(press(&mut f.state, 'R'), vec![Effect::LoadSnapshot]);
        // Lowercase r is still resume, and needs an agent.
        f.snapshot_with(vec![]);
        assert_eq!(press(&mut f.state, 'r'), vec![]);

        let mut f = Fixture::new();
        assert_eq!(press(&mut f.state, 'R'), vec![], "not connected");
        assert!(f.state.status.error.is_some());
    }

    #[test]
    fn lagged_refresh_waits_for_the_pending_snapshot_and_reconciles_permissions() {
        let mut f = Fixture::new();
        f.select_a1();
        update(
            &mut f.state,
            AppEvent::Connection(ConnectionState::Connected),
        );
        for _ in 0..2 {
            let effects = update(&mut f.state, AppEvent::Lagged);
            assert!(effects.contains(&Effect::Resubscribe));
            assert!(!effects.contains(&Effect::LoadSnapshot), "one is pending");
        }
        assert_eq!(f.snapshot_with(vec![]), vec![Effect::LoadSnapshot]);
        let perm = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &perm));
        assert!(tick_fx(&mut f.state, 80).is_empty());
        assert_eq!(f.snapshot_with(vec![]), vec![], "refresh satisfied");
        assert_eq!(
            f.state.permission_count(),
            1,
            "live permission was reconciled"
        );
        assert_eq!(open_permission_id(&f.state), Some(perm.id));
    }

    #[test]
    fn a_periodic_snapshot_leaves_an_open_dialog_as_it_was() {
        let mut f = connected_fixture();
        let summary: Vec<String> = (0..200).map(|i| format!("line {i}")).collect();
        let perm = PendingPermission::new(
            PermissionId::generate(),
            f.a1.id.clone(),
            PermissionKind::Command,
            summary.join("\n"),
            serde_json::Value::Null,
            String::new(),
        );
        f.snapshot_with(vec![perm.clone()]);
        f.select_a1();
        press_key(&mut f.state, Key::PageDown);
        press_key(&mut f.state, Key::Down);
        let view = |state: &AppState| match &state.dialog {
            Some(Dialog::Permission {
                permission,
                sending,
                ticks_until_armed,
                scroll,
                seen_rows,
                seen_end,
                ..
            }) => (
                permission.id.clone(),
                *sending,
                *ticks_until_armed,
                *scroll,
                *seen_rows,
                *seen_end,
            ),
            _ => panic!("no permission dialog"),
        };
        // The periodic request comes while the dialog is open.
        let fx = tick_fx(&mut f.state, 20);
        assert_eq!(fx, vec![Effect::LoadSnapshot]);
        let before = view(&f.state);
        assert!(before.3 > 0, "scrolled");
        assert!(!before.5, "not read to the end");
        f.snapshot_with(vec![perm]);
        assert_eq!(view(&f.state), before);
        assert_eq!(f.state.focus, Focus::Dialog);
    }

    // ---- create after the form was closed ----

    #[test]
    fn a_created_agent_is_selected_only_while_its_form_is_open() {
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down); // workspace row
        press(&mut f.state, 'n');
        type_text(&mut f.state, "go");
        assert_eq!(press_key(&mut f.state, Key::Enter).len(), 1);
        // The user gives up waiting and moves on to a1.
        press_key(&mut f.state, Key::Esc);
        press_key(&mut f.state, Key::Down);
        assert_eq!(f.state.selected_agent_id(), Some(f.a1.id.clone()));
        let created = agent(
            &f.workspace.id,
            "go",
            ProviderKind::Claude,
            "2026-06-01T00:00:00Z",
        );
        let done = AppEvent::RpcDone {
            request: RequestTag::CreateAgent,
            result: Ok(serde_json::to_value(&created).expect("agent json")),
        };
        let fx = update(&mut f.state, done.clone());
        assert!(f.state.tree.agent(&created.id).is_some(), "in the tree");
        assert_eq!(
            f.state.selected_agent_id(),
            Some(f.a1.id.clone()),
            "x, r and A must still act on a1"
        );
        assert_eq!(fx, vec![]);

        // A new form the user opened meanwhile is not the one that
        // submitted: it stays open and keeps the cursor where it is.
        let mut f = Fixture::new();
        press_key(&mut f.state, Key::Down);
        press(&mut f.state, 'n');
        type_text(&mut f.state, "go");
        press_key(&mut f.state, Key::Enter);
        press_key(&mut f.state, Key::Esc);
        press(&mut f.state, 'n');
        type_text(&mut f.state, "draft");
        let cursor = f.state.tree.cursor().cloned();
        update(&mut f.state, done);
        let Some(Dialog::NewAgent(form)) = &f.state.dialog else {
            panic!("the new form closed");
        };
        assert_eq!(form.prompt.text(), "draft");
        assert_eq!(f.state.tree.cursor().cloned(), cursor);
    }

    #[test]
    fn a_created_workspace_is_selected_only_while_its_form_is_open() {
        let mut f = Fixture::new();
        press(&mut f.state, 'w');
        assert_eq!(press_key(&mut f.state, Key::Enter).len(), 1);
        press_key(&mut f.state, Key::Esc);
        f.select_a1();
        let created = workspace(&f.project.id, "2026-06-01T00:00:00Z");
        let fx = update(
            &mut f.state,
            AppEvent::RpcDone {
                request: RequestTag::CreateWorkspace,
                result: Ok(serde_json::to_value(&created).expect("workspace json")),
            },
        );
        assert!(f.state.tree.workspace(&created.id).is_some(), "in the tree");
        assert_eq!(f.state.selected_agent_id(), Some(f.a1.id.clone()));
        assert_eq!(fx, vec![]);
    }
    fn handoff_screen(state: &AppState) -> String {
        let (width, height) = state.size;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("terminal");
        terminal
            .draw(|frame| super::super::render::render(state, frame))
            .expect("draw");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn limit(id: &AgentId, seq: u64) -> AppEvent {
        AppEvent::AgentEvent(event(
            id,
            seq,
            EventKind::RateLimited {
                detail: json!({"provider": "claude", "reason": "http_429"}),
            },
        ))
    }

    #[test]
    fn rate_limited_agent_shows_marker_and_suggestion() {
        let mut f = Fixture::new();
        f.select_a1();
        f.state.size = (105, 30);
        update(&mut f.state, limit(&f.a1.id, 1));
        let screen = handoff_screen(&f.state);
        assert!(screen.contains("⇄"), "{screen}");
        assert!(
            screen.contains("rate limited (http_429) — H: hand off to codex"),
            "{screen}"
        );
    }

    fn sample_handoff_preview() -> String {
        format!(
            "preview↪\u{1b} {}\n{}END OF PREVIEW",
            "long ".repeat(20),
            "line\n".repeat(24)
        )
    }

    fn finish_handoff_preview(state: &mut AppState, effects: Vec<Effect>) {
        let (request, params) = effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Call {
                    request,
                    method: "agent.handoff",
                    params,
                } => Some((request, params)),
                _ => None,
            })
            .expect("request dry-run preview");
        assert_eq!(params["dry_run"], true);
        update(
            state,
            AppEvent::RpcDone {
                request,
                result: Ok(json!({"prompt": sample_handoff_preview(), "agent": null})),
            },
        );
    }

    #[test]
    fn h_opens_confirmation_with_preview_and_enter_creates() {
        let mut f = Fixture::new();
        f.select_a1();
        f.state.size = (95, 30);
        let effects = press(&mut f.state, 'H');
        assert_eq!(f.state.focus, Focus::Dialog);
        assert!(handoff_screen(&f.state).contains("loading preview"));
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        finish_handoff_preview(&mut f.state, effects);
        let screen = handoff_screen(&f.state);
        assert!(screen.contains("preview"), "{screen}");
        assert!(screen.contains(r"\u{21aa}"), "{screen}");
        assert!(screen.contains("↪"), "{screen}");
        assert!(!screen.contains("END OF PREVIEW"), "{screen}");
        assert!(press_key(&mut f.state, Key::PageDown).is_empty());
        assert!(handoff_screen(&f.state).contains("END OF PREVIEW"));
        tick(&mut f.state, usize::from(PERMISSION_ARM_TICKS));
        let effects = press_key(&mut f.state, Key::Enter);
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Call { method: "agent.handoff", params, .. }
                    if params["agent_id"] == f.a1.id.as_str()
                        && params["dry_run"] == false
                        && params["provider"] == "codex"
                        && params["expected_prompt"] == sample_handoff_preview()
            )),
            "{effects:?}"
        );
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
    }

    #[test]
    fn handoff_changed_requires_review_of_a_fresh_preview() {
        let mut f = Fixture::new();
        f.select_a1();
        f.state.size = (95, 30);
        let effects = press(&mut f.state, 'H');
        finish_handoff_preview(&mut f.state, effects);
        arm(&mut f.state);
        press_key(&mut f.state, Key::PageDown);
        let generation = press_key(&mut f.state, Key::Enter)
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Call {
                    request:
                        RequestTag::Handoff {
                            generation,
                            preview: false,
                        },
                    ..
                } => Some(generation),
                _ => None,
            })
            .expect("start attempt");
        let retry = update(&mut f.state, AppEvent::HandoffChanged { generation });
        let screen = handoff_screen(&f.state);
        assert!(screen.contains("loading preview…"), "{screen}");
        assert!(
            screen.contains("the state changed — review the new preview"),
            "{screen}"
        );
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        let request = retry
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Call {
                    request,
                    method: "agent.handoff",
                    params,
                } if params["dry_run"] == true && params["expected_prompt"].is_null() => {
                    Some(request)
                }
                _ => None,
            })
            .expect("request a new preview");
        update(
            &mut f.state,
            AppEvent::RpcDone {
                request,
                result: Ok(json!({"prompt": "replacement preview", "agent": null})),
            },
        );
        let screen = handoff_screen(&f.state);
        assert!(
            screen.contains("the state changed — review the new preview"),
            "{screen}"
        );
        assert!(screen.contains("replacement preview"), "{screen}");
        assert!(press_key(&mut f.state, Key::Enter).is_empty());
        arm(&mut f.state);
        assert!(press_key(&mut f.state, Key::Enter).iter().any(|effect| matches!(
            effect, Effect::Call { params, .. } if params["expected_prompt"] == "replacement preview"
        )));
    }

    #[test]
    fn suggestion_clears_after_a_completed_turn() {
        let mut f = Fixture::new();
        f.select_a1();
        f.state.size = (105, 30);
        update(&mut f.state, limit(&f.a1.id, 1));
        let complete = |seq| {
            AppEvent::AgentEvent(event(
                &f.a1.id,
                seq,
                EventKind::TurnCompleted {
                    usage: None,
                    outcome: dgc_protocol::event::TurnOutcome::Succeeded,
                },
            ))
        };
        update(&mut f.state, complete(2));
        assert!(handoff_screen(&f.state).contains("⇄"));
        update(
            &mut f.state,
            AppEvent::AgentEvent(event(&f.a1.id, 3, EventKind::TurnStarted)),
        );
        assert!(handoff_screen(&f.state).contains("⇄"));
        update(&mut f.state, complete(4));
        let screen = handoff_screen(&f.state);
        assert!(!screen.contains("⇄"), "{screen}");
        assert!(!screen.contains("H: hand off to"), "{screen}");
    }

    #[test]
    fn paste_and_tree_keys_do_not_confirm_handoff() {
        let mut f = Fixture::new();
        f.select_a1();
        f.state.size = (95, 30);
        let effects = press(&mut f.state, 'H');
        finish_handoff_preview(&mut f.state, effects);
        arm(&mut f.state);
        assert!(update(&mut f.state, AppEvent::Paste("a\nH\n".to_owned())).is_empty());
        assert!(press(&mut f.state, 'H').is_empty());
        assert!(press(&mut f.state, 'a').is_empty());
        let permission = permission(&f.a1.id);
        update(&mut f.state, requested(&f.a1.id, 1, &permission));
        assert!(handoff_screen(&f.state).contains("Handoff"));
        assert!(open_permission_id(&f.state).is_none());
        press_key(&mut f.state, Key::Esc);
        assert_eq!(open_permission_id(&f.state), Some(permission.id));
    }
}
