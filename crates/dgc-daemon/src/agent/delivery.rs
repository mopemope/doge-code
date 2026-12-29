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
    run: Option<RunId>,
    link: Option<Link>,
    merge: Option<String>,
}

impl Runs {
    pub(super) async fn delivery(
        &self,
        Query { run, link, merge }: Query,
    ) -> Result<Value, RpcError> {
        let Some(id) = run else { return Ok(json!({})) };
        let record = self.agents.run_record(&id)?;
        if record.origin.is_none() {
            return Err(RpcError::new(INVALID_STATE, "expected a parallel run"));
        }
        let store = &self.agents.shared.store;
        let saved = {
            let _lock = self.admission.lock().await;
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
