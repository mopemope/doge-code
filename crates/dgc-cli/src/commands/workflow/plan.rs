//! A generated plan is data. Approval binds the entire workflow and role selection.
use super::super::dev;
use super::*;
use crate::workflow_input::{Definition, Step};
use dgc_client::Client;
use dgc_protocol::{
    event::{AgentEvent, EventKind, TurnOutcome},
    ids::RunId,
    methods::{AGENT_EVENTS, AgentEventsParams, MAX_EVENTS_LIMIT, REVIEW_DIFF, RUN_LIST},
    review::Review,
    run::{AttemptStatus, RunPage},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Generate a proposed DAG with a planning-only development run.
    Propose(dev::Dev),
    /// Inspect tasks and the approval digest.
    Show { run: RunId },
    /// Advance the reviewed plan without retrying failed steps.
    Apply {
        run: RunId,
        #[arg(long)]
        approve: String,
        /// Continue while work is running, up to this deadline.
        #[arg(long,value_parser=super::super::monitor::duration)]
        until_blocked: Option<std::time::Duration>,
    },
    /// Aggregate execution, changes and model reports.
    Status { run: RunId },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    tasks: Vec<Task>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    name: String,
    role: String,
    files: Vec<String>,
    prompt: String,
    depends_on: Vec<String>,
}

fn step_prompt(task: &Task, commit: bool) -> CliResult<String> {
    let instruction = if commit {
        " Commit your changes for dependent tasks."
    } else {
        ""
    };
    Ok(format!(
        "Role {}. Limit edits to {}.{instruction} Do not push.\n{}",
        task.role,
        serde_json::to_string(&task.files)?,
        task.prompt
    ))
}

fn compile(p: &Proposal) -> CliResult<Definition> {
    let mut plan = Definition {
        cycle_check: None,
        description: None,
        steps: vec![],
    };
    for t in &p.tasks {
        if t.prompt.trim().is_empty()
            || !(1..=64).contains(&t.files.len())
            || t.files.iter().any(|f| {
                f.trim().is_empty()
                    || f.contains(['\\', '*', '?', '[', ']'])
                    || f.chars().any(char::is_control)
                    || f.split('/')
                        .any(|s| matches!(s, "" | "." | "..") || s.eq_ignore_ascii_case(".git"))
            })
        {
            return Err("expected a prompt and literal relative paths".into());
        }
        let prerequisite = p
            .tasks
            .iter()
            .any(|other| other.depends_on.contains(&t.name));
        plan.steps.push(Step {
            name: t.name.clone(),
            profile: Some(t.role.clone()),
            prompt: Some(step_prompt(t, prerequisite)?),
            depends_on: t.depends_on.clone(),
            script: None,
            require_user: false,
            require_review: false,
            require_integration: false,
            required_checks: vec![],
        });
    }
    let mut ancestors: HashMap<&str, HashSet<&str>> = HashMap::new();
    for step in order(&plan, None)? {
        let mut deps = HashSet::new();
        for parent in &step.depends_on {
            deps.insert(parent.as_str());
            deps.extend(ancestors[parent.as_str()].iter().copied());
        }
        let task = p
            .tasks
            .iter()
            .find(|t| t.name == step.name)
            .ok_or("missing task")?;
        for other in &p.tasks {
            if ancestors.contains_key(other.name.as_str())
                && !deps.contains(other.name.as_str())
                && other.files.iter().any(|a| {
                    task.files
                        .iter()
                        .any(|b| Path::new(a).starts_with(b) || Path::new(b).starts_with(a))
                })
            {
                return Err("parallel task paths overlap".into());
            }
        }
        ancestors.insert(&step.name, deps);
    }
    Ok(plan)
}

async fn proposal(c: &mut Client, run: &RunId) -> CliResult<(ProjectId, String, Proposal)> {
    let page: RunPage = c.call(RUN_LIST, &json!({"id":run})).await?;
    let r = page
        .run
        .filter(|r| r.id == *run && r.origin.development.as_ref().is_some_and(|d| d.plan))
        .ok_or("expected a plan run")?;
    let a = r
        .tasks
        .first()
        .filter(|t| t.slot.is_none())
        .and_then(|t| t.attempts.last())
        .filter(|a| {
            a.status == AttemptStatus::Succeeded
                && a.attempt.stop_confirmed
                && !a.attempt.stop_requested
        })
        .ok_or("plan not successfully stopped")?;
    let mut result: Value = c
        .call(
            AGENT_EVENTS,
            &AgentEventsParams {
                agent_id: a.attempt.agent_id.clone(),
                since_seq: 0,
                limit: MAX_EVENTS_LIMIT,
                tail: Some(MAX_EVENTS_LIMIT),
            },
        )
        .await?;
    let events: Vec<AgentEvent> = serde_json::from_value(result["events"].take())?;
    let turn = &a.attempt.turn_id;
    if dgc_daemon::answer::latest_turn(&events)
        != Some((turn.clone(), Some(TurnOutcome::Succeeded)))
        || events.iter().any(|e| {
            e.turn_id.as_ref() == Some(turn)
                && matches!(e.kind, EventKind::AssistantText { final_: false, .. })
        })
    {
        return Err("incomplete or superseded plan".into());
    }
    let (_, answer) = dgc_daemon::answer::completed_with_id(&events, 16 * 1024 + 4)
        .filter(|(id, s)| id == turn && s.len() <= 16 * 1024)
        .ok_or("missing or oversized plan")?;
    let p = serde_json::from_str(&answer).map_err(|_| "expected a JSON plan")?;
    Ok((r.origin.project_id, r.origin.base_commit, p))
}

async fn aggregate(c: &mut Client, mut result: Value, p: &Proposal) -> CliResult<Value> {
    for row in result["steps"]
        .as_array_mut()
        .ok_or("missing workflow steps")?
    {
        let t = p
            .tasks
            .iter()
            .find(|t| row["name"] == t.name)
            .ok_or("unexpected step")?;
        row["role"] = json!(t.role);
        row["files"] = json!(t.files);
        let mut pinned = Value::Null;
        if let Some(run_id) = row.get("run_id").filter(|x| x.is_string()) {
            let page: RunPage = c.call(RUN_LIST, &json!({"id":run_id})).await?;
            if let Some(run) = page.run
                && let Some(task) = run.tasks.first()
                && task
                    .attempts
                    .last()
                    .is_some_and(|a| row["agent_id"] == json!(a.attempt.agent_id))
            {
                row["task_id"] = json!(task.id);
                row["development"] = dev::inspect(c, &run, task)
                    .await
                    .ok()
                    .map(|v| {
                        pinned = v.0["snapshot"].clone();
                        v.0["state"].clone()
                    })
                    .unwrap_or(json!("unavailable"));
            }
        }
        if let Some(id) = row["agent_id"].as_str() {
            let review: Result<Review, _> = c
                .call(
                    REVIEW_DIFF,
                    &json!({"target":id,"files":true,"snapshot":pinned}),
                )
                .await;
            row["scope_checked"] = json!(false);
            if let Ok(r) = review {
                row["report"] = json!(r.model_report);
                let d = r.diff;
                row["workspace_id"] = json!(d.workspace_id);
                if d.snapshot.is_some() && !d.truncated && d.pages <= 1 {
                    let outside: Vec<_> = d
                        .committed
                        .lines()
                        .chain(d.staged.lines())
                        .chain(d.unstaged.lines())
                        .chain(d.untracked.iter().map(String::as_str))
                        .filter(|file| !t.files.iter().any(|f| Path::new(file).starts_with(f)))
                        .collect();
                    row["outside_scope"] = json!(outside);
                    row["scope_checked"] = json!(true);
                }
            }
        }
    }
    result["execution_complete"] = result["complete"].clone();
    result["complete"] = json!(
        result["execution_complete"] == true
            && result["steps"]
                .as_array()
                .is_some_and(|steps| !steps.is_empty()
                    && steps.iter().all(|s| s["development"] == "complete"
                        && s["scope_checked"] == true
                        && s["outside_scope"] == json!([])))
    );
    if result["execution_complete"] == true && result["complete"] != true {
        result["reason"] = json!("needs_verification_or_scope_review");
    }
    Ok(result)
}

fn bind_prompts(
    request: &mut Value,
    legacy: Vec<String>,
    saved: Option<&Value>,
    hash: impl Fn(&Value) -> CliResult<String>,
) -> CliResult<String> {
    let current = hash(request)?;
    let Some(state) = saved else {
        return Ok(current);
    };
    if state["digest"] == current {
        return Ok(current);
    }
    request["prompts"] = json!(legacy);
    let previous = hash(request)?;
    if state["digest"] != previous {
        return Err("workflow or roles changed, use workflow show to inspect".into());
    }
    Ok(previous)
}

pub async fn run(cmd: Command, json: bool) -> CliResult<ExitCode> {
    let mut c = connect().await?;
    let deadline = match &cmd {
        Command::Apply { until_blocked, .. } => *until_blocked,
        _ => None,
    };
    let status = matches!(&cmd, Command::Status { .. });
    let (run, approve) = match cmd {
        Command::Status { run } | Command::Show { run } => (run, None),
        Command::Propose(mut args) => {
            let profiles: ProfileListResult = c.call(PROFILE_LIST, &json!({})).await?;
            args.planning(
                &profiles
                    .profiles
                    .iter()
                    .filter(|p| !p.auto_approve && !p.mcp)
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>(),
            )?;
            return dev::start(args, None, json).await;
        }
        Command::Apply { run, approve, .. } => (run, Some(approve)),
    };
    let (project, base, p) = proposal(&mut c, &run).await?;
    let plan = compile(&p)?;
    let profiles: ProfileListResult = c.call(PROFILE_LIST, &json!({})).await?;
    let mut spec = vec![];
    let mut prompts = vec![];
    let mut legacy_prompts = vec![];
    let mut roles = BTreeMap::new();
    for step in order(&plan, None)? {
        let role = profiles
            .profiles
            .iter()
            .find(|r| Some(&r.name) == step.profile.as_ref() && !r.auto_approve && !r.mcp)
            .ok_or("profile unavailable for plan")?;
        roles.insert(
            &role.name,
            json!({"provider":role.provider,"model":role.model,"mode":role.mode}),
        );
        spec.push(json!({"name":step.name,"profile":role.name,"provider":role.provider,"depends_on":step.depends_on,"script":null,"require_user":false,"require_review":false,"require_integration":false}));
        prompts.push(&step.prompt);
        let task = p
            .tasks
            .iter()
            .find(|t| t.name == step.name)
            .ok_or("missing task")?;
        legacy_prompts.push(step_prompt(task, true)?);
    }
    let mut request = json!({"action":"advance","id":format!("plan.{run}"),"project":project,"base":base,"steps":spec,"prompts":prompts,"confirm":[],"start_checks":false});
    let hash_request = |v: &Value| -> CliResult<String> {
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(v, &roles, &p))?)
        ))
    };
    // Already-started workflows retain the exact approved prompts. A
    // pre-upgrade preview alone cannot authorize a different request.
    let saved: Option<Value> = match c
        .call(WORKFLOW, &json!({"action":"show","id":request["id"]}))
        .await
    {
        Ok(v) => Some(v),
        Err(dgc_client::ClientError::Rpc(e))
            if e.code == dgc_protocol::rpc::INVALID_STATE
                && e.message == "workflow missing"
                && !status =>
        {
            None
        }
        Err(e) => return Err(e.into()),
    };
    let digest = bind_prompts(&mut request, legacy_prompts, saved.as_ref(), hash_request)?;
    let result = if status {
        let state = saved.ok_or("workflow missing")?;
        aggregate(&mut c, state, &p).await?
    } else if let Some(hash) = approve {
        if hash != digest {
            return Err("plan changed or incorrect approval digest".into());
        }
        request["digest"] = json!(digest);
        if let Some(limit) = deadline {
            super::guarded(&mut c).await?;
            request["continuous"] = json!(true);
            let wait = async {
                let mut state: Value = c.call(WORKFLOW, &request).await?;
                while state["reason"] == "running" {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    state = c
                        .call(WORKFLOW, &json!({"action":"show","id":request["id"]}))
                        .await?;
                    if state["digest"] != digest {
                        return Err("workflow changed".into());
                    }
                    if state["reason"] == "action_required"
                        && state["steps"]
                            .as_array()
                            .is_some_and(|rows| rows.iter().any(|v| v["status"] == "ready"))
                    {
                        state = c.call(WORKFLOW, &request).await?;
                    }
                }
                let state = aggregate(&mut c, state, &p).await?;
                dev::display(&state, json)?;
                Ok(ExitCode::from(if state["execution_complete"] == true {
                    0
                } else {
                    5
                }))
            };
            return tokio::time::timeout(limit, wait)
                .await
                .unwrap_or(Ok(ExitCode::from(124)));
        }
        let state = c.call(WORKFLOW, &request).await?;
        aggregate(&mut c, state, &p).await?
    } else {
        json!({"id":request["id"],"project":project,"base":base,"roles":roles,"tasks":p.tasks,"prompts":request["prompts"],"digest":digest})
    };
    dev::display(&result, json)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn m19_prior_prompts_require_a_matching_saved_workflow() {
        let hash = |v: &Value| -> CliResult<String> {
            Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(v)?)))
        };
        let mut request = json!({"prompts":["new"]});
        let old = json!({"prompts":["old"]});
        let previous = hash(&old).unwrap();
        let current = hash(&request).unwrap();
        let legacy = || vec!["old".to_owned()];
        assert_ne!(
            bind_prompts(&mut request, legacy(), None, hash).unwrap(),
            previous
        );
        assert_eq!(
            bind_prompts(
                &mut request,
                legacy(),
                Some(&json!({"digest":current})),
                hash
            )
            .unwrap(),
            current
        );
        let saved = json!({"digest":previous});
        assert_eq!(
            bind_prompts(&mut request, legacy(), Some(&saved), hash).unwrap(),
            previous
        );
        assert_eq!(request, old);
        request["project"] = json!("changed");
        assert!(bind_prompts(&mut request, legacy(), Some(&saved), hash).is_err());
    }
    #[test]
    fn m19_scope_and_graph() {
        let mut p:Proposal=serde_json::from_value(json!({"tasks":[{"name":"a","role":"dev","files":["src"],"prompt":"a","depends_on":[]},{"name":"b","role":"dev","files":["src/x"],"prompt":"b","depends_on":[]}]})).unwrap();
        assert!(compile(&p).is_err());
        p.tasks[1].depends_on.push("a".into());
        let plan = compile(&p).unwrap();
        assert!(
            plan.steps[0]
                .prompt
                .as_deref()
                .unwrap()
                .contains("Commit your changes")
        );
        assert!(
            !plan.steps[1]
                .prompt
                .as_deref()
                .unwrap()
                .contains("Commit your changes")
        );
        p.tasks[0].depends_on.push("b".into());
        assert!(compile(&p).is_err());
        p.tasks[0].depends_on.clear();
        p.tasks[0].files = vec!["../x".into()];
        assert!(compile(&p).is_err());
    }
}
