//! Durable authority for one explicitly reviewed, agent-only workflow.
//! Never persist permission answers, manual confirmations or resolver commands.
use super::*;
use crate::agent::AgentManager;
use dgc_protocol::run::AttemptState;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Serialize, Deserialize)]
pub(super) struct Driver {
    pub(super) prompts: Vec<Option<String>>,
    pub(super) binding: String,
    pub(super) receipts: Vec<Option<(RunId, AttemptId)>>,
}

impl Flow {
    pub(super) fn binding(
        &self,
        agents: &AgentManager,
        prompts: &[Option<String>],
    ) -> Result<String, RpcError> {
        if self.cycle.is_some() {
            Runs::enabled(agents)?;
        }
        let mut settings = Vec::new();
        for step in &self.steps {
            let profile = step
                .profile
                .as_ref()
                .and_then(|n| agents.profiles.get(n))
                .ok_or_else(|| invalid("daemon drive requires agent steps with launch profiles"))?;
            if self.cycle.is_some() {
                agents.adapter(cycle::other(profile.provider))?;
            }
            if Some(profile.provider) != step.provider
                || profile.mcp.unwrap_or_default()
                || agents
                    .adapter(profile.provider)?
                    .validate_mode(profile.mode.as_deref())
                    .map_err(|_| invalid("invalid workflow profile"))?
            {
                return Err(invalid("workflow profile changed or unsafe"));
            }
            settings.push((&profile.model, &profile.mode));
        }
        let bytes = serde_json::to_vec(&(
            &self.id,
            &self.project,
            &self.base,
            &self.digest,
            &self.steps,
            prompts,
            settings,
        ))
        .map_err(|_| invalid("cannot identify workflow configuration"))?;
        let mut hash = Sha256::new();
        hash.update(bytes);
        if let Some(cycle) = &self.cycle {
            hash.update(cycle.check.as_bytes());
        }
        if let Some(d) = &self.delivery {
            hash.update(
                serde_json::to_vec(&(&d.target, &d.repairs))
                    .map_err(|_| invalid("invalid delivery settings"))?,
            );
        }
        Ok(format!("{:x}", hash.finalize()))
    }

    pub(super) fn enable(&mut self, agents: &AgentManager, input: &Input) -> Result<(), RpcError> {
        self.driver = Some(Driver {
            binding: self.binding(agents, &input.prompts)?,
            prompts: input.prompts.clone(),
            receipts: vec![None; self.steps.len()],
        });
        Ok(())
    }

    // A failed read or write takes the ID out of the live set. An old
    // file becoming readable again must not advertise a running driver.
    pub(super) fn reconcile_view(&mut self, active: &BTreeSet<String>) {
        if self.phase == "active" && !active.contains(&self.id) {
            self.disable("driver_unavailable");
        }
    }

    pub(super) fn disable(&mut self, reason: &str) {
        if self.driver.take().is_some() {
            self.auto_stop = Some(reason.to_owned());
        }
    }

    fn checked_input(&self, agents: &AgentManager) -> Result<Input, RpcError> {
        let d = self
            .driver
            .as_ref()
            .ok_or_else(|| invalid("automation not active"))?;
        let input = Input {
            prompts: d.prompts.clone(),
            resolve: None,
            confirm: vec![],
            start_checks: false,
        };
        self.validate(&input)?;
        if self.binding(agents, &input.prompts)? != d.binding
            || d.receipts.len() != self.steps.len()
        {
            return Err(invalid("workflow configuration changed"));
        }
        Ok(input)
    }
}

// Stored in the same atomic write as the Run. The hash covers all
// reservation fields, including the original Reserved attempt and input.
pub(in crate::agent) fn bind_ticket(run: &mut Run, binding: &str) -> Result<(), RpcError> {
    let data = serde_json::to_vec(&(binding, &*run))
        .map_err(|_| invalid("cannot encode workflow ticket"))?;
    let origin = run
        .origin
        .as_mut()
        .ok_or_else(|| invalid("missing run origin"))?;
    origin.workflow_ticket = Some(format!("{:x}", Sha256::digest(data)));
    Ok(())
}

fn matches_ticket(run: &Run, binding: &str) -> bool {
    let mut unsigned = run.clone();
    let Some(ticket) = unsigned
        .origin
        .as_mut()
        .and_then(|o| o.workflow_ticket.take())
    else {
        return false;
    };
    bind_ticket(&mut unsigned, binding).is_ok()
        && unsigned
            .origin
            .is_some_and(|o| o.workflow_ticket == Some(ticket))
}

#[derive(Default)]
pub(crate) struct Recovery {
    pub(in crate::agent) active: BTreeSet<String>,
    pub(in crate::agent) tickets: Vec<(RunId, AttemptId, bool)>,
}

impl Recovery {
    pub(crate) fn load(agents: &AgentManager) -> Self {
        let store = &agents.shared.store;
        let mut recovery = Self::default();
        let Ok(flows) = store.workflows() else {
            tracing::warn!("cannot restore workflow drivers");
            return recovery;
        };
        let mut runs = None;
        for f in flows {
            if !valid_id(&f.id) || !matches!(f.phase.as_str(), "active" | "paused") {
                continue;
            }
            let Some(d) = &f.driver else { continue };
            if f.phase == "active" {
                recovery.active.insert(f.id.clone());
            }
            if f.checked_input(agents).is_err() {
                continue;
            }
            let Some(records) = runs.get_or_insert_with(|| store.list_runs().ok()) else {
                continue;
            };
            for (i, receipt) in d.receipts.iter().enumerate() {
                let key = f.key(i);
                let Some(run) = records.iter().find(|r| r.request_id == key) else {
                    continue;
                };
                let [task] = run.tasks.as_slice() else {
                    continue;
                };
                let Some(a) = task.attempts.last() else {
                    continue;
                };
                // The ledger commit can precede the workflow receipt update.
                // In that window require the exact never-launched reservation
                // bound to this plan, including the resolved profile and heads.
                let Some(profile) = f.steps[i]
                    .profile
                    .as_ref()
                    .and_then(|name| agents.profiles.get(name))
                else {
                    continue;
                };
                let mode = profile
                    .mode
                    .as_deref()
                    .unwrap_or_else(|| crate::provider::non_auto_default_mode(profile.provider));
                let owned = match receipt {
                    Some((id, attempt)) => run.id == *id && a.id == *attempt,
                    None => matches_ticket(run, &d.binding),
                };
                if a.state != AttemptState::Reserved
                    || !owned
                    || a.stop_requested
                    || a.stop_confirmed
                    || task.resume_id.is_some()
                    || task.input.provider != f.steps[i].provider
                    || task.input.model != profile.model
                    || task.input.mode.as_deref() != Some(mode)
                    || task.input.profile.is_some()
                    || task.input.mcp
                    || Some(&task.input.initial_prompt) != d.prompts[i].as_ref()
                    || !run.origin.as_ref().is_some_and(|o| {
                        o.project_id == f.project
                            && o.profile == f.steps[i].profile
                            && o.workflow_digest.is_some()
                    })
                {
                    continue;
                }
                if let Ok(ws) = store.get_workspace(&task.input.workspace_id) {
                    recovery
                        .tickets
                        .push((run.id.clone(), a.id.clone(), ws.is_some()));
                }
            }
        }
        recovery
    }
    pub(in crate::agent) fn contains(&self, id: &RunId, attempt: &AttemptId) -> bool {
        self.tickets.iter().any(|(r, a, _)| r == id && a == attempt)
    }
}

impl Runs {
    pub(crate) async fn active_workflows(&self) -> Vec<String> {
        self.flows.lock().await.iter().cloned().collect()
    }
    pub(crate) fn has_active_workflows(&self) -> bool {
        self.flows
            .try_lock()
            .map_or(true, |active| !active.is_empty())
    }

    pub(super) fn persist(&self, f: &Flow, active: &mut BTreeSet<String>) -> Result<(), RpcError> {
        self.agents
            .shared
            .store
            .save_workflow(f)
            .map_err(unavailable)?;
        if f.phase == "active" && f.driver.is_some() {
            active.insert(f.id.clone());
        } else {
            active.remove(&f.id);
        }
        Ok(())
    }

    pub(crate) async fn drive_workflow(&self, id: &str) -> Result<(), RpcError> {
        let mut active = self.flows.lock().await;
        if !active.contains(id) {
            return Ok(());
        }
        let result = async {
            let mut f = self
                .agents
                .shared
                .store
                .workflow(id)
                .map_err(unavailable)?
                .filter(|f| f.id == id && f.phase == "active" && f.driver.is_some())
                .ok_or_else(|| invalid("workflow state unavailable"))?;
            let state = self.drive_once(&mut f, &mut active).await?;
            Ok((f, state))
        }
        .await;
        let (mut f, state) = match result {
            Err(e) => {
                active.remove(id);
                return Err(e);
            }
            Ok(pair) => pair,
        };
        drop(active);
        if f.delivery.is_some()
            && state["integration"]["status"] == "passed"
            && state["reason"] == "running"
        {
            // Any remaining error is not a counted GitHub read failure. Stop
            // here too instead of retrying it on every daemon turn.
            if let Err(e) = self.ship_tick(&mut f, &state).await {
                let mut active = self.flows.lock().await;
                match self.current_delivery(&f, &active) {
                    Ok(true) => {
                        f.disable("driver_unavailable");
                        active.remove(id);
                        self.persist(&f, &mut active)?;
                    }
                    Err(_) => {
                        active.remove(id);
                    }
                    Ok(false) => (),
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// Release the driver of a turn that panicked. Its effects are unknown,
    /// so only a new request may continue the workflow.
    pub(crate) async fn abandon_workflow(&self, id: &str) {
        let mut active = self.flows.lock().await;
        // A pause or stop recorded in the meantime already released it.
        if !active.remove(id) {
            return;
        }
        let store = &self.agents.shared.store;
        let saved = match store.workflow(id) {
            Ok(Some(mut f)) if f.id == id => {
                f.disable("driver_unavailable");
                self.persist(&f, &mut active).is_ok()
            }
            _ => false,
        };
        if !saved {
            tracing::warn!("cannot record a stopped workflow driver");
        }
    }

    pub(super) async fn drive_once(
        &self,
        f: &mut Flow,
        active: &mut BTreeSet<String>,
    ) -> Result<Value, RpcError> {
        let input = match f.checked_input(&self.agents) {
            Ok(v) => v,
            Err(e) => {
                f.disable("configuration_changed");
                self.persist(f, active)?;
                return Err(e);
            }
        };
        let mut state = match self.guarded_turn(f, input).await {
            Ok(state) => state,
            Err(e) => {
                f.disable("advance_failed");
                self.persist(f, active)?;
                return Err(e);
            }
        };
        let mut changed = !active.contains(&f.id);
        if !matches!(
            state["reason"].as_str(),
            Some("running" | "waiting_permission")
        ) && !can_advance(&state)
        {
            f.disable(state["reason"].as_str().unwrap_or("blocked"));
            changed = true;
        } else if let Some(d) = &mut f.driver {
            for (i, receipt) in d.receipts.iter_mut().enumerate() {
                let row = &state["steps"][i];
                if receipt.is_none() && row["run_id"].is_string() {
                    *receipt = Some(
                        serde_json::from_value(json!([row["run_id"], row["attempt_id"]]))
                            .map_err(|_| invalid("missing workflow receipt"))?,
                    );
                    changed = true;
                }
            }
        }
        if changed {
            self.persist(f, active)?;
        }
        state["auto_advance"] = json!(f.driver.is_some());
        state["auto_stop"] = json!(f.auto_stop);
        Ok(state)
    }

    async fn guarded_turn(&self, f: &mut Flow, input: Input) -> Result<Value, RpcError> {
        let state = self.evaluate(f, None, &[], None).await?;
        if let Some(d) = &f.driver {
            for (i, receipt) in d.receipts.iter().enumerate() {
                if let Some((id, attempt)) = receipt {
                    let row = &state["steps"][i];
                    if row["run_id"] != json!(id) || row["attempt_id"] != json!(attempt) {
                        return Err(invalid("workflow receipt missing or changed"));
                    }
                }
            }
        }
        if f.cycle.is_some() && state["reason"] == "running" && self.cycle_tick(f, &state).await? {
            return self.evaluate(f, None, &[], None).await;
        }
        if can_advance(&state) {
            self.evaluate(f, Some(input), &[], None).await
        } else {
            Ok(state)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DaemonConfig;
    use crate::paths::DaemonPaths;
    use crate::script::ScriptManager;
    use crate::store::Store;
    use crate::workspace::WorkspaceManager;
    use std::sync::Arc;

    #[tokio::test]
    async fn workflow_abandon_persists_the_released_driver() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = DaemonPaths::under(tmp.path());
        let store = Arc::new(Store::open(&paths.state_dir).unwrap());
        let workspaces = Arc::new(WorkspaceManager::new(
            store.clone(),
            paths.worktrees_dir.clone(),
        ));
        let agents = Arc::new(AgentManager::new(
            store.clone(),
            paths.clone(),
            DaemonConfig::default(),
            Default::default(),
        ));
        let scripts = Arc::new(ScriptManager::new(&paths.state_dir, workspaces.clone()).unwrap());
        for (id, phase) in [("build.x", "active"), ("build.y", "paused")] {
            let f: Flow = serde_json::from_value(json!({
                "id":id, "project":ProjectId::generate(), "base":"main", "digest":"d",
                "steps":[], "phase":phase,
                "driver":{"prompts":[],"binding":"b","receipts":[]},
            }))
            .unwrap();
            store.save_workflow(&f).unwrap();
        }
        let (runs, _) = Runs::start(
            agents,
            workspaces,
            scripts,
            1,
            tokio::sync::watch::channel(false).1,
            Recovery {
                active: BTreeSet::from(["build.x".to_owned()]),
                tickets: vec![],
            },
        );
        for id in ["build.x", "build.y"] {
            runs.abandon_workflow(id).await;
        }
        assert!(runs.active_workflows().await.is_empty());
        let stopped = store.workflow("build.x").unwrap().unwrap();
        assert!(stopped.driver.is_none());
        assert_eq!(stopped.auto_stop.as_deref(), Some("driver_unavailable"));
        // The paused workflow keeps its approved driver.
        assert!(store.workflow("build.y").unwrap().unwrap().driver.is_some());
    }
}
