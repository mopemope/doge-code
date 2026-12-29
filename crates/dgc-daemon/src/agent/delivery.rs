//! Only local user RPCs can link runs. No GitHub credentials or review text.
use super::{ledger::unavailable, runs::Runs};
use dgc_protocol::{
    ids::RunId,
    rpc::{INVALID_STATE, RpcError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Link {
    repo: String,
    pr: u64,
    base: String,
}
#[derive(Deserialize)]
pub(super) struct Query {
    checkout: Option<(dgc_protocol::ids::AgentId, String)>,
    run: Option<RunId>,
    link: Option<Link>,
    merge: Option<String>,
    head: Option<String>,
}

impl Runs {
    pub(super) async fn delivery(
        &self,
        Query {
            run,
            checkout,
            link,
            merge,
            head,
        }: Query,
    ) -> Result<Value, RpcError> {
        let Some(id) = run else { return Ok(json!({})) };
        // Keep follow-ups and retries out of the interval between observing
        // the task heads and recording the immutable PR association.
        let admission = self.admission.lock().await;
        let record = self.agents.run_record(&id)?;
        if record.origin.is_none() {
            return Err(RpcError::new(INVALID_STATE, "expected a parallel run"));
        }
        let store = &self.agents.shared.store;
        if let Some((agent, snapshot)) = checkout {
            let gate = self
                .agents
                .workspace_start_gate(&self.agents.get(&agent)?.workspace_id);
            let _starts = gate.write().await;
            let (_, (actual, _), _) = self.checked(&agent, &snapshot).await?;
            if actual != id || link.is_some() || merge.is_some() || head.is_some() {
                return Err(RpcError::new(INVALID_STATE, "checkout does not match run"));
            }
            return Ok(json!({"checked":true,"link":store.delivery(&id).map_err(unavailable)?}));
        }
        if link.is_some() {
            let head = head.ok_or_else(|| RpcError::new(INVALID_STATE, "missing PR head"))?;
            let project = &record
                .origin
                .as_ref()
                .ok_or_else(|| RpcError::new(INVALID_STATE, "missing origin"))?
                .project_id;
            let heads = self
                .prerequisites(project, std::slice::from_ref(&id))
                .await?;
            let mut matched = heads.len() == 1 && heads[0].1 == head;
            if !matched {
                let mut after = None;
                loop {
                    let page = self
                        .integrations(super::integration::Query {
                            run: id.clone(),
                            workspace: None,
                            after,
                        })
                        .await?;
                    let r = &page["integrations"][0];
                    if r["heads"] == json!(heads) && r["head"] == head && r["passed"] == true {
                        matched = true;
                        break;
                    }
                    after = serde_json::from_value(page["next"].clone())
                        .map_err(|_| RpcError::new(INVALID_STATE, "invalid cursor"))?;
                    if after.is_none() {
                        break;
                    }
                }
            }
            if !matched {
                return Ok(json!({"matched":false}));
            }
        }
        let saved = {
            let old = store.delivery(&id).map_err(unavailable)?;
            if let Some(new) = link {
                if new.pr == 0
                    || new.repo.len() > 256
                    || new.base.len() > 256
                    || new.base.is_empty()
                    || new.repo.is_empty()
                    || old.as_ref().is_some_and(|o| o != &new)
                {
                    return Err(RpcError::new(
                        INVALID_STATE,
                        "invalid or conflicting PR link",
                    ));
                }
                if old.is_none() {
                    store.link(&id, &new).map_err(unavailable)?;
                }
                Some(new)
            } else {
                old
            }
        };
        drop(admission);
        let mut candidates = vec![];
        if let Some(sha) =
            merge.filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            for t in record.tasks {
                if self.check_quiet(&t).is_err()
                    || !t.attempts.last().is_some_and(|a| a.stop_confirmed)
                {
                    continue;
                }
                if let Ok(v) = self
                    .workspaces
                    .preview_archive(&t.input.workspace_id, Some(&sha))
                    .await
                    && v["comparison"]["clean_and_reachable"] == true
                    && v["comparison"]["commit"] == sha
                {
                    candidates.push(json!({"workspace":t.input.workspace_id,"branch":v["branch"],"archive_allowed":v["allowed"]}));
                }
            }
        }
        Ok(json!({"run":id,"link":saved,"candidates":candidates}))
    }
}
