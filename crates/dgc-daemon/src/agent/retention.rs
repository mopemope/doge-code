//! Keep receipts and verification evidence reachable even after archival.
use super::{ledger::unavailable, runs::Runs};
use crate::store::CheckKey;
use dgc_protocol::{
    ids::{ProjectId, TaskId},
    model::{AgentState, WorkspaceState},
    rpc::{INVALID_STATE, RpcError},
    run::{AttemptState, Run},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Query {
    project: ProjectId,
    days: Option<u32>,
    after: Option<dgc_protocol::ids::RunId>,
    #[serde(default)]
    keep: HashSet<TaskId>,
    approve: Option<String>,
}

fn invalid() -> RpcError {
    RpcError::new(INVALID_STATE, "invalid retention policy or changed preview")
}

impl Runs {
    fn eligible(
        &self,
        run: &Run,
        cutoff: i64,
        keep: &HashSet<TaskId>,
    ) -> Result<Option<usize>, RpcError> {
        let store = &self.agents.shared.store;
        if run.tasks.is_empty() || store.delivery(&run.id).map_err(unavailable)?.is_some() {
            return Ok(None);
        }
        let mut count = 0;
        for t in &run.tasks {
            if keep.contains(&t.id)
                || t.attempts.is_empty()
                || self.check_quiet(t).is_err()
                || store
                    .get_workspace(&t.input.workspace_id)
                    .map_err(unavailable)?
                    .is_none_or(|w| w.state != WorkspaceState::Archived)
            {
                return Ok(None);
            }
            for a in &t.attempts {
                if !a.stop_confirmed || !matches!(a.state, AttemptState::Finished { .. }) {
                    return Ok(None);
                }
                let Some(agent) = store.get_agent(&a.agent_id).map_err(unavailable)? else {
                    return Ok(None);
                };
                let time = agent
                    .archived_at
                    .as_deref()
                    .and_then(crate::time::parse_rfc3339);
                if agent.state != AgentState::Archived
                    || !matches!(time,Some((s,false,_)) if s<=cutoff)
                {
                    return Ok(None);
                }
                let checks = store
                    .get_checks(&CheckKey::Agent(a.agent_id.clone()))
                    .map_err(unavailable)?;
                if checks.iter().any(|c| {
                    c.ended_at
                        .is_none_or(|end| end > cutoff || end < c.started_at)
                }) {
                    return Ok(None);
                }
                count += checks.len();
            }
        }
        Ok(Some(count))
    }

    pub(super) async fn retention(&self, q: Query) -> Result<Value, RpcError> {
        let _admission = self.admission.lock().await;
        let store = &self.agents.shared.store;
        if store
            .get_project(&q.project)
            .map_err(unavailable)?
            .is_none()
        {
            return Err(invalid());
        }
        let mut archive = store.retained(&q.project).map_err(unavailable)?;
        let Some(days) = q.days else {
            if q.approve.is_some() {
                return Err(invalid());
            }
            return Ok(archive_page(&archive, q.after.as_ref().map(|v| v.as_str())));
        };
        if q.after.is_some() {
            return Err(invalid());
        }
        let now = crate::time::parse_rfc3339(&crate::time::now_rfc3339())
            .ok_or_else(invalid)?
            .0;
        let cutoff = now - i64::from(days) * 86400;
        let records = self.records()?;
        let parents: HashSet<_> = records
            .iter()
            .filter_map(|r| r.origin.as_ref())
            .flat_map(|o| &o.depends_on)
            .collect();
        let sources: HashSet<_> = records
            .iter()
            .filter_map(|r| r.origin.as_ref()?.development.as_ref()?.from_agent.as_ref())
            .collect();
        let integrations: HashSet<_> = store
            .integrations()
            .map_err(unavailable)?
            .into_iter()
            .map(|r| r.run)
            .collect();
        let mut selected = Vec::new();
        let mut rows = BTreeMap::new();
        for run in &records {
            if run
                .origin
                .as_ref()
                .is_none_or(|o| o.project_id != q.project || o.workflow_digest.is_some())
                || parents.contains(&run.id)
                || archive.contains_key(run.id.as_str())
                || run
                    .tasks
                    .iter()
                    .flat_map(|t| &t.attempts)
                    .any(|a| sources.contains(&a.agent_id))
                || integrations.contains(&run.id)
            {
                continue;
            }
            if let Some(count) = self.eligible(run, cutoff, &q.keep)? {
                selected.push(run);
                rows.insert(run.id.to_string(), count);
                if rows.len() == 100 {
                    break;
                }
            }
        }
        let digest = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(&q.project, days, &rows)).map_err(|_| invalid())?)
        );
        if let Some(ref hash) = q.approve {
            if hash != &digest {
                return Err(invalid());
            }
            archive.extend(rows.clone());
            store
                .archive_history(&q.project, &selected, &archive)
                .map_err(unavailable)?;
        }
        Ok(
            json!({"project":q.project,"days":days,"run_check_counts":rows,"digest":digest,"applied":q.approve.is_some()}),
        )
    }
}

fn archive_page(archive: &BTreeMap<String, usize>, after: Option<&str>) -> Value {
    use std::ops::Bound::{Excluded, Unbounded};
    let mut items = archive.range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded));
    // A run ID, JSON delimiters and a u64 count need at most 60 bytes.
    // Leave half the frame free while amortizing disk reads across pages.
    const PAGE: usize = dgc_protocol::MAX_MESSAGE_BYTES / 128;
    let entries: BTreeMap<_, _> = items.by_ref().take(PAGE).collect();
    let next = items.next().and_then(|_| entries.keys().last());
    json!({"archived":entries,"next":next})
}

#[test]
fn m22_archive_pages_are_bounded() {
    let entries = (0..30000)
        .map(|i| (format!("run_{i:032x}"), 1usize))
        .collect();
    let mut after = None::<String>;
    let mut total = 0;
    loop {
        let page = archive_page(&entries, after.as_deref());
        assert!(page.to_string().len() < dgc_protocol::MAX_MESSAGE_BYTES / 2);
        total += page["archived"].as_object().unwrap().len();
        after = page["next"].as_str().map(str::to_owned);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(total, 30000);
}
