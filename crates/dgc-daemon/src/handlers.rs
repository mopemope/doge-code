//! JSON-RPC handlers: parameter parsing and error mapping around
//! [`WorkspaceManager`] and [`AgentManager`]. Results are always JSON objects.

use std::collections::HashMap;
use std::sync::Arc;

use dgc_protocol::ids::AgentId;
use dgc_protocol::methods::{
    AgentCreateParams, AgentEventsQuery, AgentHandoffParams, AgentIdParams, AgentListParams,
    AgentListResult, AgentPurgeParams, AgentSendParams, PermissionGetParams, PermissionListParams,
    PermissionListResult, PermissionRespondParams, ProfileListResult, ProjectAddParams,
    ProjectRemoveParams, ScheduleCreateParams, ScheduleIdParams, ScheduleListParams,
    ScheduleListResult, ScriptListParams, ScriptLogsParams, ScriptNameParams, ScriptTrustParams,
    SubscribeParams, UnsubscribeParams, WorkspaceArchiveParams, WorkspaceCreateParams,
    WorkspaceListParams,
};
use dgc_protocol::model::{Agent, AgentState, PermissionSummary};
use dgc_protocol::rpc::{INTERNAL, INVALID_PARAMS, NOT_FOUND, RpcError};
use dgc_protocol::{
    AGENT_LIST_PAGE_BYTES, DEFAULT_AGENT_LIST_LIMIT, MAX_AGENT_DEPTH, MAX_AGENT_LIST_LIMIT,
    truncate_title,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::agent::{AgentError, AgentManager};
use crate::config::DaemonConfig;
use crate::schedule::{ScheduleError, ScheduleManager};
use crate::script::{ScriptError, ScriptManager};
use crate::server::ConnCtx;
use crate::workspace::WorkspaceManager;

/// Decode request params. A missing (`null`) params value counts as `{}`.
pub(crate) fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    let params = if params.is_null() { json!({}) } else { params };
    serde_json::from_value(params).map_err(|err| {
        let detail = crate::clip_error_detail(&err.to_string());
        RpcError::new(INVALID_PARAMS, format!("invalid params: {detail}"))
    })
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Value, RpcError> {
    serde_json::to_value(value)
        .map_err(|err| RpcError::new(INTERNAL, format!("cannot encode result: {err}")))
}

pub async fn project_add(manager: &WorkspaceManager, params: Value) -> Result<Value, RpcError> {
    let params: ProjectAddParams = parse(params)?;
    encode(&manager.add_project(&params.path).await?)
}

pub async fn project_list(manager: &WorkspaceManager) -> Result<Value, RpcError> {
    Ok(json!({ "projects": manager.list_projects().await? }))
}

pub async fn project_remove(manager: &WorkspaceManager, params: Value) -> Result<Value, RpcError> {
    let params: ProjectRemoveParams = parse(params)?;
    manager.remove_project(&params.id).await?;
    Ok(json!({}))
}

pub async fn workspace_create(
    manager: &WorkspaceManager,
    params: Value,
) -> Result<Value, RpcError> {
    let params: WorkspaceCreateParams = parse(params)?;
    encode(&manager.create_workspace(params).await?)
}

pub async fn workspace_list(manager: &WorkspaceManager, params: Value) -> Result<Value, RpcError> {
    let params: WorkspaceListParams = parse(params)?;
    use dgc_protocol::{
        methods::WorkspaceListResult,
        model::{Workspace, WorkspaceState},
    };
    let rows = if let Some(id) = params.id {
        match manager.get_workspace(&id) {
            Ok(w)
                if w.id == id
                    && w.state == WorkspaceState::Active
                    && params
                        .project_id
                        .as_ref()
                        .is_none_or(|p| p == &w.project_id) =>
            {
                vec![w]
            }
            Ok(_) | Err(crate::workspace::WorkspaceError::NotFound(_)) => Vec::new(),
            Err(e) => return Err(e.into()),
        }
    } else {
        manager.list_workspaces(params.project_id.as_ref()).await?
    };
    let mut workspaces: Vec<Workspace> = Vec::new();
    let mut bytes = 128;
    let mut next = None;
    for w in rows
        .into_iter()
        .filter(|w| params.after.as_ref().is_none_or(|a| a < &w.id))
    {
        bytes += serde_json::to_vec(&w)
            .map_err(|_| RpcError::new(INTERNAL, "cannot encode workspace"))?
            .len()
            + 1;
        if bytes > 768 * 1024 {
            let last = workspaces
                .last()
                .ok_or_else(|| RpcError::new(INTERNAL, "workspace too large"))?;
            next = Some(last.id.clone());
            break;
        }
        workspaces.push(w);
    }
    encode(&WorkspaceListResult { workspaces, next })
}

impl From<AgentError> for RpcError {
    fn from(err: AgentError) -> Self {
        RpcError::new(err.code(), err.to_string())
    }
}

/// Stop scripts, then archive the workspace's agents and the workspace itself.
pub async fn workspace_archive(
    manager: &WorkspaceManager,
    agents: &AgentManager,
    scripts: &ScriptManager,
    params: Value,
) -> Result<Value, RpcError> {
    let params: WorkspaceArchiveParams = parse(params)?;
    // Lock order: schedule runs (held by the dispatcher), workspace agent
    // starts, then script starts. The schedule gate keeps scheduled launches
    // out of this path; the workspace gate also protects direct agent starts.
    let starts = agents.workspace_start_gate(&params.id);
    let _agent_starts = starts.write().await;
    let _script_starts = scripts.exclude_starts().await;
    scripts.stop_workspace(&params.id).await;
    manager.check_archive(&params.id, params.force).await?;
    for id in agents.workspace_archive_targets(&params.id)? {
        if let Err(err) = agents.archive_matching(&id, Some(&params.id)).await {
            // Only a concurrent successful archive can satisfy this request.
            if !matches!(err, AgentError::InvalidState { .. })
                || agents.get(&id)?.state != AgentState::Archived
            {
                return Err(err.into());
            }
        }
    }
    if agents.has_live_agent(&params.id) {
        return Err(AgentError::InvalidState {
            state: "workspace still has a live agent".into(),
        }
        .into());
    }
    encode(&manager.archive_workspace(&params.id, params.force).await?)
}

impl From<ScheduleError> for RpcError {
    fn from(err: ScheduleError) -> Self {
        RpcError::new(err.code(), err.to_string())
    }
}

pub async fn schedule_create(
    schedules: &ScheduleManager,
    params: Value,
) -> Result<Value, RpcError> {
    let params: ScheduleCreateParams = parse(params)?;
    encode(&schedules.create(params).await?)
}

pub fn schedule_list(schedules: &ScheduleManager, params: Value) -> Result<Value, RpcError> {
    let params: ScheduleListParams = parse(params)?;
    encode(&ScheduleListResult {
        schedules: schedules.list(params.kind)?,
    })
}

pub fn schedule_get(schedules: &ScheduleManager, params: Value) -> Result<Value, RpcError> {
    let params: ScheduleIdParams = parse(params)?;
    encode(&schedules.get(&params.id)?)
}

pub async fn schedule_pause(schedules: &ScheduleManager, params: Value) -> Result<Value, RpcError> {
    let params: ScheduleIdParams = parse(params)?;
    encode(&schedules.pause(&params.id).await?)
}

pub async fn schedule_resume(
    schedules: &ScheduleManager,
    params: Value,
) -> Result<Value, RpcError> {
    let params: ScheduleIdParams = parse(params)?;
    encode(&schedules.resume(&params.id).await?)
}

pub async fn schedule_run(
    schedules: &ScheduleManager,
    params: Value,
    shutdown: watch::Receiver<bool>,
) -> Result<Value, RpcError> {
    let params: ScheduleIdParams = parse(params)?;
    encode(&schedules.run(params.id, shutdown).await?)
}

pub async fn schedule_remove(
    schedules: &ScheduleManager,
    params: Value,
) -> Result<Value, RpcError> {
    let params: ScheduleIdParams = parse(params)?;
    schedules.remove(&params.id).await?;
    Ok(json!({}))
}

impl From<ScriptError> for RpcError {
    fn from(err: ScriptError) -> Self {
        RpcError::new(err.code(), err.to_string())
    }
}

// Script parameter errors must not echo malformed command or content values.
fn parse_script<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|_| RpcError::new(INVALID_PARAMS, "invalid script params"))
}

pub async fn script_list(scripts: &ScriptManager, params: Value) -> Result<Value, RpcError> {
    let params: ScriptListParams = parse_script(params)?;
    encode(&scripts.list(&params.workspace_id).await?)
}

pub async fn script_trust(scripts: &ScriptManager, params: Value) -> Result<Value, RpcError> {
    let params: ScriptTrustParams = parse_script(params)?;
    scripts
        .trust(&params.workspace_id, &params.expected_content)
        .await?;
    Ok(json!({}))
}

pub async fn script_start(scripts: &ScriptManager, params: Value) -> Result<Value, RpcError> {
    let params: ScriptNameParams = parse_script(params)?;
    scripts.start(&params.workspace_id, &params.name).await?;
    Ok(json!({}))
}

pub async fn script_stop(scripts: &ScriptManager, params: Value) -> Result<Value, RpcError> {
    let params: ScriptNameParams = parse_script(params)?;
    scripts.stop(&params.workspace_id, &params.name).await?;
    Ok(json!({}))
}

pub async fn script_logs(scripts: &ScriptManager, params: Value) -> Result<Value, RpcError> {
    let params: ScriptLogsParams = parse_script(params)?;
    encode(
        &scripts
            .logs(
                &params.workspace_id,
                &params.name,
                params.offset,
                params.max_bytes,
            )
            .await?,
    )
}

pub fn profile_list(config: &DaemonConfig) -> Result<Value, RpcError> {
    let profiles = config
        .profile_infos()
        .map_err(|err| RpcError::new(INTERNAL, err.to_string()))?;
    encode(&ProfileListResult { profiles })
}

pub(crate) fn agent_for_response(mut agent: Agent) -> Agent {
    agent.title = truncate_title(&agent.title);
    agent
}

pub async fn agent_create(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentCreateParams = parse(params)?;
    encode(&agent_for_response(agents.create(params).await?))
}

pub async fn agent_handoff(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentHandoffParams = parse(params)?;
    let mut result = agents.handoff(params).await?;
    result.agent = result.agent.map(agent_for_response);
    encode(&result)
}

pub fn agent_list(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentListParams = parse(params)?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_AGENT_LIST_LIMIT)
        .min(MAX_AGENT_LIST_LIMIT);
    if limit == 0 {
        return Err(RpcError::new(INVALID_PARAMS, "limit must be positive"));
    }
    if let Some(root) = &params.descendants_of
        && agents.get(root).is_err()
    {
        return Err(RpcError::new(NOT_FOUND, "ancestor agent not found"));
    }
    let mut parents = HashMap::new();
    let mut matching = agents
        .list_after(params.after.as_ref())?
        .filter(|agent| {
            (params.include_archived || agent.state != AgentState::Archived)
                && params
                    .workspace_id
                    .as_ref()
                    .is_none_or(|id| *id == agent.workspace_id)
                && params.descendants_of.as_ref().is_none_or(|root| {
                    parents.insert(agent.id.clone(), agent.parent_id.clone());
                    agent.id != *root && listed_descendant(agents, &mut parents, root, agent)
                })
        })
        .peekable();
    let mut page = AgentListResult::default();
    let mut bytes = b"{\"agents\":[],\"next\":null}".len();
    let mut has_more = false;
    while let Some(agent) = matching.next() {
        let agent = agent_for_response(agent);
        let agent_bytes = serde_json::to_vec(&agent)
            .map_err(|err| RpcError::new(INTERNAL, format!("cannot encode result: {err}")))?
            .len();
        let added = agent_bytes + usize::from(!page.agents.is_empty());
        // Account for the cursor replacing `null` when this is not the last row.
        let cursor_bytes = if matching.peek().is_some() {
            agent.id.as_str().len() + 2 - b"null".len()
        } else {
            0
        };
        if page.agents.len() == limit as usize
            || (!page.agents.is_empty() && bytes + added + cursor_bytes > AGENT_LIST_PAGE_BYTES)
        {
            has_more = true;
            break;
        }
        bytes += added;
        page.agents.push(agent);
    }
    if has_more {
        page.next = page.agents.last().map(|agent| agent.id.clone());
    }
    encode(&page)
}

fn listed_descendant(
    agents: &AgentManager,
    parents: &mut HashMap<AgentId, Option<AgentId>>,
    root: &AgentId,
    agent: &Agent,
) -> bool {
    let mut parent = agent.parent_id.clone();
    for _ in 0..MAX_AGENT_DEPTH {
        let Some(id) = parent else { break };
        if &id == root {
            return true;
        }
        parent = parents
            .entry(id)
            .or_insert_with_key(|id| agents.list_parent(id))
            .clone();
    }
    false
}

pub fn agent_get(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentIdParams = parse(params)?;
    encode(&agent_for_response(agents.get(&params.id)?))
}

pub async fn agent_send(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentSendParams = parse(params)?;
    Ok(json!({ "outcome": agents.send(params).await? }))
}

pub async fn agent_interrupt(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentIdParams = parse(params)?;
    agents.interrupt(&params.id).await?;
    Ok(json!({}))
}

pub async fn agent_archive(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentIdParams = parse(params)?;
    encode(&agent_for_response(agents.archive(&params.id).await?))
}

pub async fn agent_purge(agents: &Arc<AgentManager>, params: Value) -> Result<Value, RpcError> {
    let params: AgentPurgeParams = parse(params)?;
    let agents = Arc::clone(agents);
    let result = tokio::task::spawn_blocking(move || agents.purge(params))
        .await
        .map_err(|_| RpcError::new(INTERNAL, "agent purge worker failed"))??;
    encode(&result)
}

pub async fn agent_resume(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: AgentIdParams = parse(params)?;
    encode(&agent_for_response(agents.resume(&params.id).await?))
}

/// One page of stored events. `tail` replaces forward paging when supplied.
pub fn agent_events(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let query: AgentEventsQuery = parse(params)?;
    let events = if query.reverse {
        if query.page.tail.is_some() {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "reverse cannot be combined with tail",
            ));
        }
        agents.events_before(&query.page)?
    } else {
        agents.events_page(&query.page)?
    };
    Ok(json!({ "events": events }))
}

const PERMISSION_PAGE_BYTES: usize = 256 * 1024;
const PERMISSION_PAGE_LIMIT: u32 = 128;

fn permission_page(rows: Vec<PermissionSummary>, limit: usize) -> Result<Value, RpcError> {
    // Reserve space for the result object and fixed-length next ID.
    let mut bytes = 128;
    let mut permissions: Vec<PermissionSummary> = Vec::new();
    let mut next = None;
    for row in rows {
        bytes += serde_json::to_vec(&row)
            .map_err(|_| RpcError::new(INTERNAL, "cannot encode permission"))?
            .len()
            + 1;
        if permissions.len() == limit || bytes > PERMISSION_PAGE_BYTES {
            let last = permissions
                .last()
                .ok_or_else(|| RpcError::new(INTERNAL, "permission summary too large"))?;
            next = Some(last.id.clone());
            break;
        }
        permissions.push(row);
    }
    encode(&PermissionListResult { permissions, next })
}

pub fn permission_get(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: PermissionGetParams = parse(params)?;
    encode(
        &agents
            .pending_permission(&params.id)
            .ok_or_else(|| RpcError::new(NOT_FOUND, "permission not found"))?,
    )
}

pub fn permission_list(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: PermissionListParams = parse(params)?;
    let limit = params
        .limit
        .unwrap_or(PERMISSION_PAGE_LIMIT)
        .min(PERMISSION_PAGE_LIMIT) as usize;
    if limit == 0 {
        return Err(RpcError::new(INVALID_PARAMS, "limit must be positive"));
    }
    permission_page(agents.permission_summaries(&params, limit + 1), limit)
}

pub async fn permission_respond(agents: &AgentManager, params: Value) -> Result<Value, RpcError> {
    let params: PermissionRespondParams = serde_json::from_value(params)
        .map_err(|_| RpcError::new(INVALID_PARAMS, "invalid permission response"))?;
    agents.respond_permission(params).await?;
    Ok(json!({}))
}

/// Start (or replace) a subscription of this connection. `since_seq`
/// requires `agent_id`; the agent must exist.
pub fn subscribe(
    agents: &Arc<AgentManager>,
    conn: &ConnCtx,
    params: Value,
) -> Result<Value, RpcError> {
    let params: SubscribeParams = parse(params)?;
    if params.since_seq.is_some() && params.agent_id.is_none() {
        return Err(RpcError::new(INVALID_PARAMS, "since_seq requires agent_id"));
    }
    conn.subscriptions().start(
        Arc::clone(agents),
        conn.clone(),
        params.agent_id,
        params.since_seq,
    )?;
    Ok(json!({}))
}

pub fn unsubscribe(conn: &ConnCtx, params: Value) -> Result<Value, RpcError> {
    let params: UnsubscribeParams = parse(params)?;
    conn.subscriptions().stop(params.agent_id.as_ref());
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dgc_protocol::ids::WorkspaceId;
    use tempfile::tempdir;

    use super::*;
    use crate::store::Store;

    fn manager(root: &std::path::Path) -> WorkspaceManager {
        let store = Arc::new(Store::open(&root.join("state")).expect("store"));
        WorkspaceManager::new(store, root.join("worktrees"))
    }

    #[tokio::test]
    async fn malformed_params_are_invalid_params() {
        let tmp = tempdir().expect("tempdir");
        let m = Arc::new(manager(tmp.path()));
        let scripts =
            ScriptManager::new(&tmp.path().join("state"), Arc::clone(&m)).expect("scripts");
        for result in [
            project_add(&m, json!({})).await,
            project_add(&m, json!({"path": 5})).await,
            project_add(&m, Value::Null).await,
            project_remove(&m, json!({"id": "not-an-id"})).await,
            workspace_create(&m, json!({"project_id": "x"})).await,
            workspace_list(&m, json!({"project_id": 3})).await,
            workspace_archive(&m, &agents(tmp.path()), &scripts, json!([])).await,
        ] {
            assert_eq!(result.expect_err("must fail").code, INVALID_PARAMS);
        }
    }

    fn agents(root: &std::path::Path) -> AgentManager {
        let paths = crate::paths::DaemonPaths::under(root);
        let store = Arc::new(Store::open(&paths.state_dir).expect("store"));
        AgentManager::new(
            store,
            paths,
            crate::config::DaemonConfig::default(),
            std::collections::HashMap::new(),
        )
    }

    fn stored_agent(
        store: &Store,
        workspace: &WorkspaceId,
        parent: Option<&AgentId>,
        archived: bool,
    ) -> AgentId {
        let agent: dgc_protocol::model::Agent = serde_json::from_value(json!({
            "id": dgc_protocol::ids::AgentId::generate(),
            "workspace_id": workspace, "parent_id": parent,
            "title": "t".repeat(256), "provider": "codex", "auto_approve": false,
            "state": if archived { "archived" } else { "stopped" },
            "labels": {"first": "\"".repeat(256), "second": "\\".repeat(256), "third": "\u{1}".repeat(256)},
            "created_at": "2026-12-12T00:00:00Z"
        }))
        .expect("fixture agent");
        store.put_agent(&agent).expect("store agent");
        agent.id
    }

    #[test]
    fn permission_list_counts_escaped_bytes_and_cursor() {
        let rows = (0..100)
            .map(|_| PermissionSummary {
                id: dgc_protocol::ids::PermissionId::generate(),
                agent_id: AgentId::generate(),
                kind: dgc_protocol::model::PermissionKind::Command,
                summary: "\u{1}".repeat(4096),
                created_at: String::new(),
            })
            .collect();
        let page = permission_page(rows, 128).unwrap();
        let entries = page["permissions"].as_array().unwrap();
        assert!(!entries.is_empty() && entries.len() < 12);
        assert_eq!(page["next"], entries.last().unwrap()["id"]);
        assert!(serde_json::to_vec(&page).unwrap().len() <= PERMISSION_PAGE_BYTES);
    }

    #[test]
    fn agent_list_exact_budget_includes_next_cursor() {
        let root = tempdir().expect("tempdir");
        let paths = crate::paths::DaemonPaths::under(root.path());
        let store = Store::open(&paths.state_dir).expect("store");
        let manager = agents(root.path());
        let ws = WorkspaceId::generate();
        let mut ids = [
            stored_agent(&store, &ws, None, false),
            stored_agent(&store, &ws, None, false),
            stored_agent(&store, &ws, None, false),
        ];
        ids.sort();
        let first = store.get_agent(&ids[0]).expect("read").expect("first");
        let mut second = store.get_agent(&ids[1]).expect("read").expect("second");
        second.provider_session_id = Some(String::new());
        let sample = AgentListResult {
            agents: vec![first, second.clone()],
            next: Some(ids[1].clone()),
        };
        let base_bytes = serde_json::to_vec(&sample).expect("JSON").len();
        for extra in [0, 1] {
            second.provider_session_id =
                Some("x".repeat(AGENT_LIST_PAGE_BYTES - base_bytes + extra));
            store.put_agent(&second).expect("second record");
            let response = agent_list(&manager, json!({})).expect("list");
            let bytes = serde_json::to_vec(&response).expect("JSON").len();
            let agent_count = response["agents"].as_array().expect("agents").len();
            if extra == 0 {
                assert_eq!(bytes, AGENT_LIST_PAGE_BYTES);
                assert_eq!(agent_count, 2);
                assert_eq!(response["next"], json!(ids[1]));
            } else {
                assert!(
                    bytes <= AGENT_LIST_PAGE_BYTES,
                    "the cursor makes the page too large"
                );
                assert_eq!(agent_count, 1);
                assert_eq!(response["next"], json!(ids[0]));
            }
        }
    }

    #[test]
    fn agent_list_pages_stay_under_the_budget() {
        let tmp = tempdir().expect("tempdir");
        let paths = crate::paths::DaemonPaths::under(tmp.path());
        let store = Store::open(&paths.state_dir).expect("store");
        let a = agents(tmp.path());
        let ws = WorkspaceId::generate();
        let mut expected: Vec<_> = (0..3000)
            .map(|_| stored_agent(&store, &ws, None, true))
            .collect();
        expected.sort();
        let mut actual = Vec::new();
        let mut after = Value::Null;
        loop {
            let page = agent_list(&a, json!({"include_archived": true, "after": after}))
                .expect("list page");
            assert!(serde_json::to_vec(&page).expect("page JSON").len() <= 786_432);
            let entries = page["agents"].as_array().expect("agents");
            assert!(entries.len() < 500, "the byte limit must win");
            actual.extend(entries.iter().map(|agent| {
                serde_json::from_value::<AgentId>(agent["id"].clone()).expect("agent ID")
            }));
            let next = page.get("next").expect("next cursor");
            if next.is_null() {
                break;
            }
            assert_ne!(*next, after);
            assert_eq!(*next, json!(actual.last().expect("last ID")));
            assert!(actual.len() < expected.len());
            after = next.clone();
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn agent_list_limit_and_after() {
        let tmp = tempdir().expect("tempdir");
        let paths = crate::paths::DaemonPaths::under(tmp.path());
        let store = Store::open(&paths.state_dir).expect("store");
        let a = agents(tmp.path());
        let ws = WorkspaceId::generate();
        let mut ids = (0..4)
            .map(|_| stored_agent(&store, &ws, None, false))
            .collect::<Vec<_>>();
        ids.sort();
        let first = agent_list(&a, json!({"limit": 2})).expect("first page");
        assert_eq!(first["agents"].as_array().expect("agents").len(), 2);
        assert_eq!(first["next"], json!(ids[1]));
        std::fs::remove_file(
            paths
                .state_dir
                .join("agents")
                .join(format!("{}.json", ids[1])),
        )
        .expect("remove fixture cursor record");
        let last = agent_list(&a, json!({"limit": 2, "after": ids[1]})).expect("last page");
        assert_eq!(last["agents"].as_array().expect("agents").len(), 2);
        assert_eq!(last["agents"][0]["id"], json!(ids[2]));
        assert_eq!(last["agents"][1]["id"], json!(ids[3]));
        assert_eq!(last.get("next"), Some(&Value::Null));
        assert_eq!(
            agent_list(&a, json!({"limit": 0}))
                .expect_err("zero limit")
                .code,
            INVALID_PARAMS
        );
    }

    #[test]
    fn agent_list_filters_descendants_and_workspace() {
        let tmp = tempdir().expect("tempdir");
        let paths = crate::paths::DaemonPaths::under(tmp.path());
        let store = Store::open(&paths.state_dir).expect("store");
        let a = agents(tmp.path());
        let ws = WorkspaceId::generate();
        let other_ws = WorkspaceId::generate();
        let root = stored_agent(&store, &ws, None, false);
        let child = stored_agent(&store, &ws, Some(&root), true);
        let grandchild = stored_agent(&store, &ws, Some(&child), false);
        let unrelated = stored_agent(&store, &ws, None, false);
        stored_agent(&store, &other_ws, None, false);
        let listed_ids = |params| {
            let page = agent_list(&a, params).expect("list");
            page["agents"]
                .as_array()
                .expect("agents")
                .iter()
                .map(|agent| agent["id"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            listed_ids(json!({"descendants_of": root})),
            [json!(grandchild)]
        );
        let mut expected = [root, child, grandchild, unrelated];
        expected.sort();
        assert_eq!(
            listed_ids(json!({"workspace_id": ws, "include_archived": true})),
            expected.map(|id| json!(id))
        );
    }

    #[tokio::test]
    async fn agent_handlers_reject_malformed_params() {
        let tmp = tempdir().expect("tempdir");
        let a = agents(tmp.path());
        for result in [
            agent_create(&a, json!({"title": "t"})).await,
            agent_list(&a, json!({"include_archived": "yes"})),
            agent_get(&a, json!({"id": "agt_nope"})),
            agent_send(&a, json!({"agent_id": 1, "text": "x"})).await,
            agent_interrupt(&a, Value::Null).await,
            agent_archive(&a, json!([])).await,
            agent_resume(&a, json!({})).await,
            agent_events(&a, json!({"since_seq": 1})),
            permission_list(&a, json!({"agent_id": false})),
            permission_respond(&a, json!({"id": "perm_x", "decision": "maybe"})).await,
        ] {
            assert_eq!(result.expect_err("must fail").code, INVALID_PARAMS);
        }
    }

    #[tokio::test]
    async fn agent_lists_are_objects_and_errors_keep_their_codes() {
        let tmp = tempdir().expect("tempdir");
        let a = agents(tmp.path());
        assert_eq!(
            agent_list(&a, Value::Null).expect("ok"),
            json!({"agents": [], "next": null})
        );
        assert_eq!(
            permission_list(&a, Value::Null).expect("ok"),
            json!({"permissions": []})
        );
        let id = dgc_protocol::ids::AgentId::generate();
        let err = agent_get(&a, json!({"id": id})).expect_err("unknown");
        assert_eq!(err.code, NOT_FOUND);
        let err = agent_events(&a, json!({"agent_id": id})).expect_err("unknown");
        assert_eq!(err.code, NOT_FOUND);
    }

    #[tokio::test]
    async fn echoed_parse_errors_are_cut_to_the_echo_limit() {
        let tmp = tempdir().expect("tempdir");
        let a = agents(tmp.path());
        let long = "x".repeat(500);
        let err = agent_get(&a, json!({"id": long})).expect_err("invalid id");
        let detail = err
            .message
            .strip_prefix("invalid params: ")
            .expect("prefix");
        assert!(
            detail.chars().count() <= crate::ECHO_LIMIT,
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn list_results_are_objects_and_missing_params_mean_all() {
        let tmp = tempdir().expect("tempdir");
        let m = manager(tmp.path());
        assert_eq!(project_list(&m).await.expect("ok"), json!({"projects": []}));
        assert_eq!(
            workspace_list(&m, Value::Null).await.expect("ok"),
            json!({"workspaces": []})
        );
    }

    #[tokio::test]
    async fn manager_errors_keep_their_codes() {
        let tmp = tempdir().expect("tempdir");
        let m = manager(tmp.path());
        let unknown = dgc_protocol::ids::ProjectId::generate();
        let err = project_remove(&m, json!({"id": unknown}))
            .await
            .expect_err("unknown project");
        assert_eq!(err.code, NOT_FOUND);
    }

    #[tokio::test]
    async fn project_add_returns_the_project_and_remove_returns_an_object() {
        let tmp = tempdir().expect("tempdir");
        let m = manager(tmp.path());
        let dir = std::fs::canonicalize(tmp.path()).expect("canon").join("p");
        std::fs::create_dir(&dir).expect("mkdir");
        let added = project_add(&m, json!({"path": dir})).await.expect("add");
        assert_eq!(added["name"], "p");
        let removed = project_remove(&m, json!({"id": added["id"]}))
            .await
            .expect("remove");
        assert_eq!(removed, json!({}));
    }
}
