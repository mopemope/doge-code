//! Integration history is separate from the task worktrees and their turns.
use super::{ledger::unavailable, review, runs::Runs};
use crate::store::CheckKey;
use dgc_protocol::{
    ids::{AttemptId, RunId, TurnId, WorkspaceId},
    methods::ScriptTrustState,
    model::Workspace,
    review::Verdict,
    rpc::{INVALID_STATE, RpcError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize)]
pub(crate) struct Integration {
    pub(crate) workspace_id: WorkspaceId,
    run: RunId,
    base: String,
    head: String,
    heads: Vec<(AttemptId, String)>,
    snapshot: Option<String>,
    scripts: Vec<String>,
    history: Vec<(String, TurnId)>,
    finding_refs: Vec<(dgc_protocol::ids::AgentId, usize)>,
    created_at: String,
}
#[derive(Deserialize)]
pub(super) struct Query {
    pub(super) run: RunId,
    pub(super) workspace: Option<WorkspaceId>,
    pub(super) after: Option<WorkspaceId>,
}
#[derive(Deserialize)]
pub(super) struct Start {
    workspace: WorkspaceId,
    script: String,
}
fn invalid(message: &str) -> RpcError {
    RpcError::new(INVALID_STATE, message)
}
pub(super) fn validate(names: &[String]) -> Result<(), RpcError> {
    if names.len() > 32
        || names
            .iter()
            .enumerate()
            .any(|(i, n)| !crate::script::file::valid_name(n) || names[..i].contains(n))
    {
        return Err(invalid("expected at most 32 distinct script names"));
    }
    Ok(())
}
impl Runs {
    pub(super) async fn record_integration(
        &self,
        run: RunId,
        base: String,
        heads: Vec<(AttemptId, String)>,
        ws: &Workspace,
        head: String,
        scripts: Vec<String>,
    ) -> Result<(), RpcError> {
        let mut row = Integration {
            workspace_id: ws.id.clone(),
            run,
            base,
            head,
            heads,
            scripts,
            snapshot: None,
            history: Vec::new(),
            finding_refs: Vec::new(),
            created_at: crate::time::now_rfc3339(),
        };
        let store = &self.agents.shared.store;
        store.save_integration(&row).map_err(unavailable)?;
        for a in self
            .agents
            .run_record(&row.run)?
            .tasks
            .iter()
            .flat_map(|t| &t.attempts)
            .filter(|a| row.heads.iter().any(|(id, _)| *id == a.id))
        {
            if let Ok(entries) = store.findings(&a.agent_id) {
                row.finding_refs.extend(
                    entries
                        .iter()
                        .filter(|e| e.turn_id == a.turn_id)
                        .map(|e| (a.agent_id.clone(), e.number)),
                );
            }
        }
        if let Ok(diff) = review::capture(ws, &row.head, false).await
            && diff.head == row.head
            && diff.staged.is_empty()
            && diff.unstaged.is_empty()
            && diff.untracked.is_empty()
        {
            row.snapshot = diff.snapshot;
        }
        store.save_integration(&row).map_err(unavailable)?;
        Ok(())
    }
    pub(super) async fn integration_check(
        &self,
        Start { workspace, script }: Start,
    ) -> Result<Value, RpcError> {
        let _admission = self.admission.lock().await;
        let gate = self.agents.workspace_start_gate(&workspace);
        let _starts = gate.write().await;
        let store = &self.agents.shared.store;
        let mut r = store
            .integrations()
            .map_err(unavailable)?
            .into_iter()
            .find(|r| r.workspace_id == workspace)
            .ok_or_else(|| invalid("integration not found"))?;
        let ws = self.agents.active_workspace(&workspace)?;
        let snapshot = r
            .snapshot
            .clone()
            .ok_or_else(|| invalid("integration snapshot unavailable"))?;
        self.workspaces.check_review_checkout(&ws).await?;
        if self.agents.has_live_agent(&workspace)
            || self.scripts.has_running(&workspace)
            || !review::unchanged(&ws, &snapshot).await
        {
            return Err(invalid("integration busy or changed"));
        }
        if !r.scripts.contains(&script) {
            r.scripts.push(script.clone());
            validate(&r.scripts)?;
        }
        if r.history.len() >= 128 {
            return Err(invalid(
                "verification history full; create a new integration",
            ));
        }
        let id = TurnId::generate();
        r.history.push((script.clone(), id.clone()));
        store.save_integration(&r).map_err(unavailable)?;
        self.scripts
            .start_with_check(
                &workspace,
                &script,
                Some((CheckKey::Verification(id.clone()), id.clone(), snapshot)),
            )
            .await?;
        Ok(json!({"id":id,"run":r.run}))
    }

    pub(super) async fn integrations(
        &self,
        Query {
            run,
            workspace,
            after,
        }: Query,
    ) -> Result<Value, RpcError> {
        let store = &self.agents.shared.store;
        let source = self.agents.run_record(&run)?;
        let mut rows = Vec::new();
        let mut entries = store.integrations().map_err(unavailable)?;
        entries.retain(|r| {
            r.run == run
                && workspace.as_ref().is_none_or(|w| w == &r.workspace_id)
                && after.as_ref().is_none_or(|w| w < &r.workspace_id)
        });
        entries.sort_by(|a, b| a.workspace_id.cmp(&b.workspace_id));
        let next = if entries.len() > 1 {
            Some(entries[0].workspace_id.clone())
        } else {
            None
        };
        for r in entries.into_iter().take(1) {
            // A transition during observation requires one more poll. Read
            // completion before evidence so an old pending record never settles.
            let running = self.scripts.has_running(&r.workspace_id);
            let ws = self.agents.active_workspace(&r.workspace_id).ok();
            let diff = if let Some(ws) = &ws {
                review::capture(ws, &r.head, false).await.ok()
            } else {
                None
            };
            let config = self
                .scripts
                .list(&r.workspace_id)
                .await
                .ok()
                .filter(|s| s.trust == ScriptTrustState::Trusted)
                .and_then(|s| s.content)
                .map(|s| format!("{:x}", Sha256::digest(s.as_bytes())));
            let mut checks = Vec::new();
            let mut latest = std::collections::HashMap::new();
            for (script, id) in &r.history {
                let all = store
                    .get_checks(&CheckKey::Verification(id.clone()))
                    .map_err(unavailable)?;
                let e = all.first().filter(|e| {
                    e.turn_id == *id
                        && e.script == *script
                        && Some(&e.snapshot) == r.snapshot.as_ref()
                });
                let verdict = match (e, &diff) {
                    (Some(e), Some(d)) if config.is_some() && e.config_hash == config => {
                        review::verdict(Some(e), d)
                    }
                    (Some(_), Some(_)) => Verdict::Stale,
                    _ => Verdict::Unknown,
                };
                latest.insert(script, verdict);
                checks.push(json!({"script":script,"id":id,"verdict":verdict,"exit_code":e.and_then(|e|e.exit_code),"signal":e.and_then(|e|e.signal),"stopped":e.map(|e|e.stopped),"started_at":e.map(|e|e.started_at),"ended_at":e.and_then(|e|e.ended_at),"config_hash":e.and_then(|e|e.config_hash.as_ref()),"finished_snapshot":e.and_then(|e|e.finished_snapshot.as_ref())}));
            }
            let mut findings = vec![];
            let mut unavailable_sources = vec![];
            for a in source
                .tasks
                .iter()
                .flat_map(|t| &t.attempts)
                .filter(|a| r.heads.iter().any(|(id, _)| *id == a.id))
            {
                let Ok(entries) = store.findings(&a.agent_id) else {
                    unavailable_sources.push(&a.agent_id);
                    for (agent, number) in r.finding_refs.iter().filter(|(id, _)| id == &a.agent_id)
                    {
                        findings.push(json!({"agent":agent,"number":number,"resolved":null}));
                    }
                    continue;
                };
                for (agent, number) in r.finding_refs.iter().filter(|(id, _)| id == &a.agent_id) {
                    if !entries
                        .iter()
                        .any(|f| f.number == *number && f.turn_id == a.turn_id)
                    {
                        if !unavailable_sources.contains(&agent) {
                            unavailable_sources.push(agent);
                        }
                        findings.push(json!({"agent":agent,"number":number,"resolved":null}));
                    }
                }
                for f in entries.into_iter().filter(|f| f.turn_id == a.turn_id) {
                    findings.push(json!({"agent":a.agent_id,"number":f.number,"resolved":f.resolved,"snapshot":f.snapshot}));
                }
            }
            let running = running || self.scripts.has_running(&r.workspace_id);
            let current = diff.as_ref().is_some_and(|d| {
                d.snapshot.is_some() && d.snapshot == r.snapshot && d.head == r.head
            });
            let passed = current
                && !running
                && !r.scripts.is_empty()
                && r.scripts
                    .iter()
                    .all(|n| latest.get(n) == Some(&Verdict::Passed));
            let mut item = json!(r);
            item["unavailable_sources"] = json!(unavailable_sources);
            item["checks"] = json!(checks);
            item["findings"] = json!(findings);
            item["current"] = json!(current);
            item["running"] = json!(running);
            item["passed"] = json!(passed);
            rows.push(item);
        }
        Ok(json!({"integrations":rows,"next":next}))
    }
}
