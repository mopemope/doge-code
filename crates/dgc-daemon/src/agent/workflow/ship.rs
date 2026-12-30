//! Explicit GitHub publication for a tested integration. Only the driver performs
//! remote I/O. Each mutating call has a durable intent and a read-back phase.
mod github;
use super::*;
use github::{Checks, Remote};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_REPAIRS: usize = 2;
const POLL: u64 = 30;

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
    pub(super) fn rearm(&mut self) {
        if matches!(self.stage, Stage::Blocked | Stage::Unknown)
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
    fn save_delivery(&self, f: &mut Flow, d: &Delivery) -> Result<(), RpcError> {
        f.delivery = Some(d.clone());
        self.agents
            .shared
            .store
            .save_workflow(f)
            .map_err(unavailable)?;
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
        let repo = self.workspaces.get_project(&f.project)?;
        let remote = Remote {
            path: &repo.path,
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
        // recording any new intent. Only the daemon loop calls this method.
        let url = if matches!(d.stage, Local | Repairing) {
            remote
                .preflight(d.head.as_deref().unwrap_or(base), head)
                .await
        } else {
            None
        };
        let snapshot = remote.read().await;
        let active = self.flows.lock().await;
        if !active.contains(&f.id) {
            return Ok(());
        }
        let Some(current) = self
            .agents
            .shared
            .store
            .workflow(&f.id)
            .map_err(unavailable)?
        else {
            return Ok(());
        };
        let encode = |value: &Flow| {
            serde_json::to_vec(value).map_err(|_| invalid("invalid delivery record"))
        };
        if encode(&current)? != encode(f)? {
            return Ok(());
        }
        let fresh = self.evaluate(f, None, &[], None).await?;
        if fresh["integration"] != state["integration"] || fresh["reason"] != "running" {
            return Ok(());
        }
        d.branch = Some(branch);
        let Ok(snapshot) = snapshot else {
            d.observe_error();
            return self.save_delivery(f, &d);
        };
        d.errors = 0;
        d.detail = None;
        d.next = 0;
        let observed = snapshot.current(&remote, base, d.pr);
        let Ok((ref_head, pr)) = observed else {
            d.stop(Blocked, "remote_changed");
            return self.save_delivery(f, &d);
        };
        if let Some(p) = pr
            && p["state"] == "MERGED"
            && d.pr.is_some()
            && p["headRefOid"] == head
        {
            d.merge = Some(github::sha(&p["mergeCommit"]["oid"])?.to_string());
            d.stage = Merged;
            return self.save_delivery(f, &d);
        }
        if !snapshot.same_base(base) {
            d.stop(Blocked, "base_changed");
            return self.save_delivery(f, &d);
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
                    self.save_delivery(f, &d)?;
                    // Never resend a push after an ambiguous result.
                    if !remote.push(head, &url).await {
                        d.detail = Some("verify_push".into());
                    }
                } else {
                    d.stop(Blocked, "push_preflight_failed");
                }
            }
            Pushing if ref_head == Some(head) && d.pr.is_none() && pr.is_none() => d.stage = Pushed,
            Pushed if ref_head == Some(head) && pr.is_none() => {
                d.stage = Creating;
                self.save_delivery(f, &d)?;
                if let Ok(number) = remote.create(&d.target).await {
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
                d.polls += 1;
                d.next = now() + POLL;
                match github::checks(pr, &d.target, head) {
                    Checks::Wait if d.polls < 120 => d.stage = Watching,
                    Checks::Wait => d.stop(Blocked, "ci_timeout"),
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
                    Checks::Pass => {
                        d.stage = Merging;
                        d.next = 0;
                        self.save_delivery(f, &d)?;
                        if !remote.merge(n, head).await {
                            d.detail = Some("verify_merge".into());
                        }
                    }
                }
            }
            Pushing | Creating | Merging => d.stop(Unknown, "check_remote_state"),
            _ => d.stop(Blocked, "remote_changed"),
        }
        self.save_delivery(f, &d)
    }
}
