//! Explicit GitHub publication for a tested integration. Only the driver performs
//! remote I/O. Each mutating call has a durable intent and a read-back phase.
mod github;
use super::*;
use github::{Checks, Remote};
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_REPAIRS: usize = 2;
const POLL: u64 = 30;
const MAX_POLLS: u16 = 120;

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    repo: String,
    title: String,
    body: String,
    workflow: String,
    jobs: Vec<String>,
    merge: bool,
}
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Repair {
    base: String,
    job: String,
}
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Local,
    Pushing,
    Pushed,
    Creating,
    Watching,
    Passing,
    Repairing,
    Merging,
    Merged,
    Blocked,
    Failed,
    Unknown,
}
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Delivery {
    pub(super) target: Target,
    pub(super) repairs: Vec<Repair>,
    stage: Stage,
    resume: Option<Stage>,
    branch: Option<String>,
    head: Option<String>,
    pr: Option<u64>,
    merge: Option<String>,
    next: u64,
    polls: u16,
    errors: u8,
    #[serde(default)]
    generation: u64,
    detail: Option<String>,
}
fn label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 160 && !s.chars().any(char::is_control)
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
// Whether the tested integration and every approval behind it still hold.
fn unchanged(fresh: &Value, state: &Value) -> bool {
    fresh["integration"] == state["integration"] && fresh["reason"] == "running"
}
impl Delivery {
    pub(super) fn new(target: Target, base: &str, steps: &[Step]) -> Result<Self, RpcError> {
        let parts: Vec<_> = target.repo.split('/').collect();
        if !target.merge
            || parts.len() != 2
            || parts.iter().any(|p| {
                !p.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                    || p.len() > 100
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            || base.len() > 160
            || !base.split('/').all(|s| {
                !s.is_empty()
                    && !s.starts_with(['.', '-'])
                    && !s.ends_with(".lock")
                    && !s.ends_with('.')
                    && !s.contains("..")
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            || !label(&target.title)
            || target.body.len() > 8192
            || target.body.contains('\0')
            || !label(&target.workflow)
            || !(1..=32).contains(&target.jobs.len())
            || target
                .jobs
                .iter()
                .enumerate()
                .any(|(i, j)| !label(j) || target.jobs[..i].contains(j))
            || !(1..=32 - MAX_REPAIRS).contains(&steps.len())
            || steps.iter().any(|s| s.name.starts_with("dgc-ci-"))
        {
            return Err(invalid(
                "expected GitHub repository, base branch, PR title, CI workflow, required jobs, explicit merge and 1..30 agent steps",
            ));
        }
        Ok(Self {
            target,
            repairs: vec![],
            stage: Stage::Local,
            resume: None,
            branch: None,
            head: None,
            pr: None,
            merge: None,
            next: 0,
            polls: 0,
            errors: 0,
            generation: 0,
            detail: None,
        })
    }
    pub(super) fn merged(&self) -> bool {
        self.stage == Stage::Merged
    }
    pub(super) fn reason(&self, armed: bool) -> &'static str {
        match self.stage {
            Stage::Blocked | Stage::Unknown => "needs_review",
            Stage::Failed => "failed",
            _ if !armed => "action_required",
            _ => "running",
        }
    }
    pub(super) fn view(&self) -> Value {
        json!({"status":self.stage,"repo":self.target.repo,"branch":self.branch,"head":self.head,"pr":self.pr,"merge":self.merge,"repairs":self.repairs.len(),"detail":self.detail,"workflow":self.target.workflow,"jobs":self.target.jobs})
    }
    fn stop(&mut self, stage: Stage, reason: &str) {
        self.resume = Some(self.stage);
        self.stage = stage;
        self.detail = Some(reason.into());
    }
    // current_delivery compares the persisted record after every external
    // call. Even a byte-for-byte identical request must invalidate old reads.
    pub(super) fn invalidate_reads(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.stage == Stage::Passing {
            self.stage = Stage::Watching;
        }
    }

    pub(super) fn rearm(&mut self) {
        self.invalidate_reads();
        // After the repair limit this only observes GitHub again, for example
        // a rerun of the same commit. It grants no further repair.
        if matches!(self.stage, Stage::Blocked | Stage::Unknown | Stage::Failed)
            && let Some(stage) = self.resume.take()
        {
            self.stage = if stage == Stage::Passing {
                Stage::Watching
            } else {
                stage
            };
            self.errors = 0;
            self.polls = 0;
            self.next = 0;
        }
    }
    fn observe_error(&mut self) {
        self.errors += 1;
        self.next = now() + POLL;
        self.detail = Some("github_unavailable".into());
        if self.errors >= 3 {
            self.stop(Stage::Unknown, "check_remote_state");
        }
    }
    // The last read before a merge. Return whether the merge may proceed. A
    // failed read counts toward the same limit as any other observation.
    fn confirm(&mut self, last: Result<Result<Checks, &'static str>, ()>) -> bool {
        if last.is_ok() {
            self.errors = 0;
        }
        match last {
            Ok(Ok(Checks::Pass)) => return true,
            Ok(Ok(Checks::Blocked)) => self.stop(Stage::Blocked, "check_ci_or_reviews"),
            Ok(Ok(_)) => self.stage = Stage::Watching,
            Ok(Err(reason)) => self.stop(Stage::Blocked, reason),
            Err(()) => self.observe_error(),
        }
        false
    }
    // A failed read uses up a poll too.
    fn count_poll(&mut self) {
        if matches!(self.stage, Stage::Watching | Stage::Passing) {
            self.polls += 1;
        }
    }
    fn unread(&mut self) {
        self.observe_error();
        self.limit_polls();
    }
    // A first green result on the last poll leaves no poll to confirm it.
    fn limit_polls(&mut self) {
        if matches!(self.stage, Stage::Watching | Stage::Passing) && self.polls >= MAX_POLLS {
            self.stop(Stage::Blocked, "ci_timeout");
        }
    }
    // A merged PR without a usable merge commit is an incomplete observation.
    // Count it like a failed read so that it cannot be retried forever.
    fn receipt(&mut self, pr: &Value) {
        // The create response may have been lost before the PR number
        // was stored. Snapshot::current already validated its identity.
        self.pr = self.pr.or_else(|| pr["number"].as_u64());
        match github::sha(&pr["mergeCommit"]["oid"]) {
            Ok(oid) => {
                self.merge = Some(oid.to_owned());
                self.stage = Stage::Merged;
                self.errors = 0;
                self.detail = None;
            }
            Err(_) => self.unread(),
        }
    }

    // A passing observation requiring a final read is only a partial
    // result. Count success once the whole observation is available.
    fn checked_poll(&mut self, check: Checks) -> Checks {
        if self.stage != Stage::Passing || check != Checks::Pass {
            self.errors = 0;
        }
        check
    }
    fn settled(&self) -> Option<&'static str> {
        match self.stage {
            Stage::Merged => Some("complete"),
            Stage::Blocked | Stage::Unknown | Stage::Failed => Some(self.reason(true)),
            _ => None,
        }
    }
}

impl Flow {
    pub(super) fn repair_base(&self, i: usize) -> Option<&str> {
        let repairs = &self.delivery.as_ref()?.repairs;
        let start = self.steps.len().checked_sub(repairs.len())?;
        Some(&repairs.get(i.checked_sub(start)?)?.base)
    }
    fn repair_step(&mut self, i: usize, repair: &Repair) -> Result<String, RpcError> {
        let mut step = self
            .steps
            .first()
            .ok_or_else(|| invalid("missing lead profile"))?
            .clone();
        step.name = format!("dgc-ci-{}", i + 1);
        step.depends_on.clear();
        self.steps.push(step);
        self.cycle
            .as_mut()
            .ok_or_else(|| invalid("missing cycle"))?
            .add_repair();
        let check = &self
            .cycle
            .as_ref()
            .ok_or_else(|| invalid("missing check"))?
            .check;
        Ok(format!(
            "Fix failing CI on commit {}. Required job (quoted data): {:?}. Inspect the workflow and reproduce locally. Keep the change minimal. Do not change CI definitions, weaken tests, publish or access credentials. Commit the fix in this worktree. The daemon will run {check} and independent review.",
            repair.base, repair.job
        ))
    }
    pub(super) fn restore_repairs(&mut self, input: &mut Input) -> Result<(), RpcError> {
        if let Some(d) = self.delivery.clone() {
            for (i, repair) in d.repairs.iter().enumerate() {
                input.prompts.push(Some(self.repair_step(i, repair)?));
            }
        }
        Ok(())
    }
}

impl Runs {
    pub(super) fn current_delivery(
        &self,
        f: &Flow,
        active: &BTreeSet<String>,
    ) -> Result<bool, RpcError> {
        if !active.contains(&f.id) {
            return Ok(false);
        }
        let Some(current) = self
            .agents
            .shared
            .store
            .workflow(&f.id)
            .map_err(unavailable)?
        else {
            return Ok(false);
        };
        let encode = |value: &Flow| {
            serde_json::to_vec(value).map_err(|_| invalid("invalid delivery record"))
        };
        if encode(&current)? != encode(f)? {
            return Ok(false);
        }
        Ok(true)
    }

    // Release the driver in the same write as a final or stopped stage. Once
    // a client can observe the stop, repeating its request must re-arm.
    fn save_delivery(
        &self,
        f: &mut Flow,
        d: &Delivery,
        active: &mut BTreeSet<String>,
    ) -> Result<(), RpcError> {
        f.delivery = Some(d.clone());
        if let Some(reason) = d.settled() {
            f.disable(reason);
        }
        if let Err(error) = self.persist(f, active) {
            // Still holding the workflow lock. An unsuccessful intent write
            // must not let the previous state retry on the next pass. Retain
            // the newest receipt (or uncertain intent) if storage recovers.
            active.remove(&f.id);
            f.disable("driver_unavailable");
            let _ = self.agents.shared.store.save_workflow(f);
            return Err(error);
        }
        Ok(())
    }

    // Polls never launch work on observation RPCs. A lost mutation response
    // can only advance via the exact remote ref / PR / merge receipt.
    pub(super) async fn ship_tick(&self, f: &mut Flow, state: &Value) -> Result<(), RpcError> {
        use Stage::*;
        let mut d = f
            .delivery
            .clone()
            .ok_or_else(|| invalid("missing delivery"))?;
        if d.next > now() {
            return Ok(());
        }
        let head = github::sha(&state["integration"]["head"])?;
        let base = github::sha(&state["base"])?;
        let run: RunId = serde_json::from_value(state["steps"][0]["run_id"].clone())
            .map_err(|_| invalid("missing lead run"))?;
        let branch = format!("dgc/integration-{run}");
        // Run Git in the tested worktree. A pre-push hook must neither judge
        // nor change the user's own checkout.
        let ws: WorkspaceId = serde_json::from_value(state["integration"]["workspace_id"].clone())
            .map_err(|_| invalid("missing integration workspace"))?;
        let checkout = self.agents.active_workspace(&ws)?;
        let remote = Remote {
            path: &checkout.path,
            repo: d.target.repo.clone(),
            base: f.base.clone(),
            branch: branch.clone(),
        };
        if f.base == branch
            || d.branch.as_ref().is_some_and(|b| *b != branch)
            || (d.head.as_deref() != Some(head) && !matches!(d.stage, Local | Repairing))
        {
            return Err(invalid("delivery changed"));
        }
        // Stop, pause and other workflows must remain accessible while gh
        // reads the remote. Recheck both the grant and local evidence before
        // recording any new intent. The daemon loop runs at most one turn per
        // workflow, so this method never overlaps itself for one record.
        let url = if matches!(d.stage, Local | Repairing) {
            remote
                .preflight(d.head.as_deref().unwrap_or(base), head)
                .await
        } else {
            None
        };
        let snapshot = remote.read(base, head, &d).await;
        let mut active = self.flows.lock().await;
        if !self.current_delivery(f, &active)? {
            return Ok(());
        }
        // A review note cannot invalidate an earlier step while we
        // evaluate later steps and record the push or PR intent.
        let admission = if matches!(d.stage, Local | Repairing | Pushed) {
            Some(self.admission.lock().await)
        } else {
            None
        };
        let fresh = self.evaluate(f, None, &[], None).await?;
        if !unchanged(&fresh, state) {
            return Ok(());
        }
        d.branch = Some(branch);
        d.count_poll();
        let Ok(snapshot) = snapshot else {
            d.unread();
            return self.save_delivery(f, &d, &mut active);
        };
        let observed = snapshot.current(&remote, base, d.pr);
        let Ok((ref_head, pr)) = observed else {
            d.stop(Blocked, "remote_changed");
            return self.save_delivery(f, &d, &mut active);
        };
        if let Some(p) = pr
            && p["state"] == "MERGED"
            && (d.pr.is_some() || d.stage == Creating)
            && p["headRefOid"] == head
        {
            d.receipt(p);
            return self.save_delivery(f, &d, &mut active);
        }
        if d.stage != Passing {
            d.errors = 0;
        }
        d.detail = None;
        d.next = 0;
        if !snapshot.same_base(base) {
            d.stop(Blocked, "base_changed");
            return self.save_delivery(f, &d, &mut active);
        }
        match d.stage {
            Local | Repairing => {
                let expected = d.head.as_deref();
                if ref_head != expected
                    || pr.is_some() != d.pr.is_some()
                    || pr
                        .is_some_and(|p| p["headRefOid"] != json!(expected) || p["state"] != "OPEN")
                {
                    d.stop(Blocked, "remote_changed");
                } else if head != expected.unwrap_or(base)
                    && let Some(url) = url
                {
                    d.head = Some(head.to_owned());
                    d.stage = Pushing;
                    self.save_delivery(f, &d, &mut active)?;
                    drop(admission);
                    drop(active);
                    let pushed = remote.push(head, &url, ref_head).await;
                    active = self.flows.lock().await;
                    if !self.current_delivery(f, &active)? {
                        return Ok(());
                    }
                    if !pushed {
                        d.detail = Some("verify_push".into());
                    }
                } else {
                    d.stop(Blocked, "push_preflight_failed");
                }
            }
            Pushing if ref_head == Some(head) && d.pr.is_none() && pr.is_none() => d.stage = Pushed,
            Pushed if ref_head == Some(head) && pr.is_none() => {
                d.stage = Creating;
                self.save_delivery(f, &d, &mut active)?;
                drop(admission);
                drop(active);
                let created = remote.create(&d.target).await;
                active = self.flows.lock().await;
                if !self.current_delivery(f, &active)? {
                    return Ok(());
                }
                if let Ok(number) = created {
                    d.pr = Some(number);
                }
            }
            Pushing | Creating
                if (d.stage == Creating || d.pr.is_some())
                    && ref_head == Some(head)
                    && pr.is_some_and(|p| p["headRefOid"] == head && p["state"] == "OPEN") =>
            {
                d.pr = pr.and_then(|p| p["number"].as_u64());
                d.stage = Watching;
                d.polls = 0;
            }
            Watching | Passing
                if ref_head == Some(head)
                    && pr.is_some_and(|p| p["headRefOid"] == head && p["state"] == "OPEN") =>
            {
                let pr = pr.ok_or_else(|| invalid("missing pull request"))?;
                let n = d.pr.ok_or_else(|| invalid("missing PR number"))?;
                d.next = now() + POLL;
                match d.checked_poll(snapshot.checked(pr, &d.target, head)) {
                    Checks::Wait => d.stage = Watching,
                    Checks::Blocked => d.stop(Blocked, "check_ci_or_reviews"),
                    Checks::Failed(job) if d.repairs.len() < MAX_REPAIRS => {
                        let repair = Repair {
                            base: head.into(),
                            job,
                        };
                        let prompt = f.repair_step(d.repairs.len(), &repair)?;
                        d.repairs.push(repair);
                        d.stage = Repairing;
                        d.next = 0;
                        f.delivery = Some(d.clone());
                        let mut driver =
                            f.driver.take().ok_or_else(|| invalid("driver stopped"))?;
                        driver.prompts.push(Some(prompt));
                        driver.receipts.push(None);
                        driver.binding = f.binding(&self.agents, &driver.prompts)?;
                        f.driver = Some(driver);
                    }
                    Checks::Failed(_) => d.stop(Failed, "ci_repair_limit"),
                    Checks::Pass if d.stage != Passing => d.stage = Passing,
                    // The merge API compares only the head, so read the target
                    // once more. Stops stay possible during the read.
                    Checks::Pass => {
                        drop(active);
                        let last = remote.read(base, head, &d).await;
                        active = self.flows.lock().await;
                        if !self.current_delivery(f, &active)? {
                            return Ok(());
                        }
                        let last = last.map(|v| v.recheck(&remote, base, n, head, &d.target));
                        if d.confirm(last) {
                            // Findings, reviews and feedback live outside
                            // the workflow record and are written under
                            // admission. Hold it from this evaluation to
                            // the durable intent so that an objection
                            // either stops the merge or follows it.
                            let admission = self.admission.lock().await;
                            let fresh = self.evaluate(f, None, &[], None).await?;
                            if !unchanged(&fresh, state) {
                                return Ok(());
                            }
                            d.stage = Merging;
                            d.next = 0;
                            self.save_delivery(f, &d, &mut active)?;
                            drop(admission);
                            drop(active);
                            let merged = remote.merge(n, head).await;
                            active = self.flows.lock().await;
                            if !self.current_delivery(f, &active)? {
                                return Ok(());
                            }
                            if !merged {
                                d.detail = Some("verify_merge".into());
                            }
                        }
                    }
                }
                d.limit_polls();
            }
            Pushing | Creating | Merging => d.stop(Unknown, "check_remote_state"),
            _ => d.stop(Blocked, "remote_changed"),
        }
        self.save_delivery(f, &d, &mut active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivery(stage: Stage) -> Delivery {
        Delivery {
            target: Target {
                repo: "a/b".into(),
                title: "PR".into(),
                body: String::new(),
                workflow: "CI".into(),
                jobs: vec!["Test".into()],
                merge: true,
            },
            repairs: vec![],
            stage,
            resume: None,
            branch: None,
            head: None,
            pr: Some(3),
            merge: None,
            next: 0,
            polls: 0,
            errors: 0,
            generation: 0,
            detail: None,
        }
    }

    #[test]
    fn workflow_ship_restores_lost_create_receipt_after_merge() {
        let mut d = delivery(Stage::Creating);
        d.pr = None;
        d.receipt(&json!({"number":7,"mergeCommit":{"oid":"a".repeat(40)}}));
        assert_eq!(d.pr, Some(7));
        assert!(d.merged());
    }

    #[test]
    fn workflow_ship_bounds_missing_merge_receipts() {
        let mut d = delivery(Stage::Merging);
        let missing = json!({"mergeCommit":null});
        for _ in 0..2 {
            d.receipt(&missing);
            assert_eq!(d.stage, Stage::Merging);
            assert!(d.settled().is_none() && d.next > 0);
        }
        d.receipt(&missing);
        assert_eq!(d.stage, Stage::Unknown);
        assert_eq!(d.settled(), Some("needs_review"));
        // A later request resumes the read-back and accepts the receipt.
        d.rearm();
        assert_eq!(d.stage, Stage::Merging);
        d.receipt(&json!({"mergeCommit":{"oid":"a".repeat(40)}}));
        assert!(d.merged());
        assert_eq!(d.settled(), Some("complete"));
    }

    #[test]
    fn workflow_ship_rearms_observation_after_the_repair_limit() {
        let mut d = delivery(Stage::Watching);
        d.repairs = (0..MAX_REPAIRS)
            .map(|_| Repair {
                base: "a".repeat(40),
                job: "Test".into(),
            })
            .collect();
        d.polls = 7;
        d.stop(Stage::Failed, "ci_repair_limit");
        assert_eq!(d.settled(), Some("failed"));
        d.rearm();
        assert_eq!(d.stage, Stage::Watching);
        assert!(d.settled().is_none());
        assert_eq!((d.polls, d.next, d.repairs.len()), (0, 0, MAX_REPAIRS));
    }

    #[test]
    fn workflow_ship_resume_rejects_pre_stop_snapshot() {
        let mut d = delivery(Stage::Pushed);
        let before = serde_json::to_vec(&d).unwrap();
        d.rearm();
        assert_eq!(d.stage, Stage::Pushed);
        assert_ne!(before, serde_json::to_vec(&d).unwrap());
        let mut passing = delivery(Stage::Passing);
        passing.invalidate_reads();
        assert_eq!(passing.stage, Stage::Watching);
    }

    #[test]
    fn workflow_ship_bounds_unconfirmed_polls() {
        let mut d = delivery(Stage::Passing);
        for n in 1..=3 {
            d.count_poll();
            assert_eq!(d.checked_poll(Checks::Pass), Checks::Pass);
            assert!(!d.confirm(Err(())));
            assert_eq!(d.errors, n);
        }
        assert_eq!(d.stage, Stage::Unknown);
        let mut d = delivery(Stage::Watching);
        d.polls = MAX_POLLS - 1;
        d.count_poll();
        d.receipt(&json!({"mergeCommit":null}));
        assert_eq!(d.detail.as_deref(), Some("ci_timeout"));
    }

    #[test]
    fn workflow_ship_counts_a_failed_last_read() {
        let mut d = delivery(Stage::Passing);
        d.polls = 2;
        assert!(!d.confirm(Err(())));
        d.limit_polls();
        assert_eq!((d.errors, d.settled()), (1, None));
        assert_eq!(d.detail.as_deref(), Some("github_unavailable"));
        d.observe_error();
        assert!(d.settled().is_none());
        d.observe_error();
        assert_eq!(d.stage, Stage::Unknown);
        assert_eq!(d.settled(), Some("needs_review"));
    }

    #[test]
    fn workflow_ship_last_read_allows_only_a_pass() {
        for (last, stage) in [
            (Ok(Checks::Wait), Stage::Watching),
            (Ok(Checks::Failed("Test".into())), Stage::Watching),
            (Ok(Checks::Blocked), Stage::Blocked),
            (Err("base_changed"), Stage::Blocked),
        ] {
            let mut d = delivery(Stage::Passing);
            assert!(!d.confirm(Ok(last)));
            assert_eq!(d.stage, stage);
        }
        assert!(delivery(Stage::Passing).confirm(Ok(Ok(Checks::Pass))));
    }

    #[test]
    fn workflow_ship_counts_failed_reads_as_polls() {
        let mut d = delivery(Stage::Watching);
        d.polls = MAX_POLLS - 2;
        d.count_poll();
        d.unread();
        assert_eq!((d.polls, d.settled()), (MAX_POLLS - 1, None));
        // The next read is the last one. A first success cannot be confirmed.
        d.count_poll();
        d.stage = Stage::Passing;
        d.limit_polls();
        assert_eq!(d.stage, Stage::Blocked);

        let mut d = delivery(Stage::Passing);
        d.polls = MAX_POLLS - 1;
        d.count_poll();
        d.unread();
        assert_eq!(d.detail.as_deref(), Some("ci_timeout"));

        let mut d = delivery(Stage::Merging);
        d.count_poll();
        assert_eq!(d.polls, 0);
    }

    #[test]
    fn workflow_ship_never_polls_past_the_limit() {
        for stage in [Stage::Watching, Stage::Passing] {
            let mut d = delivery(stage);
            d.polls = MAX_POLLS - 1;
            d.limit_polls();
            assert_eq!(d.stage, stage);
            d.polls = MAX_POLLS;
            d.limit_polls();
            assert_eq!(d.stage, Stage::Blocked);
            assert_eq!(d.detail.as_deref(), Some("ci_timeout"));
            d.rearm();
            assert_eq!((d.stage, d.polls), (Stage::Watching, 0));
        }
        // The second green result on the last poll may still merge.
        let mut d = delivery(Stage::Merging);
        d.polls = MAX_POLLS;
        d.limit_polls();
        assert_eq!(d.stage, Stage::Merging);
    }
}
