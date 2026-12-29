//! Explicit, restartable workflow advancement. No background replay.
use super::{CliResult, connect, stdout::write_line};
use crate::output::escape_json_line;
use dgc_protocol::{
    ids::{AgentId, ProjectId, RunId},
    methods::{PROFILE_LIST, ProfileListResult, REVIEW_DIFF, RUN_LIST, RUN_START},
    review::{Review, Verdict},
    run::{AttemptStatus, RunPage, StartRun},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    process::ExitCode,
};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Launch ready steps once. Repeat with the same request ID to advance.
    Run {
        name: String,
        #[arg(long)]
        project: ProjectId,
        #[arg(long)]
        base: String,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        file: PathBuf,
        /// Default task prompt when a profile step has no prompt.
        #[arg(long)]
        prompt: Option<String>,
        /// Acknowledge a named manual checkpoint for this invocation only.
        #[arg(long)]
        confirm: Vec<String>,
        /// Start missing checks from a previously trusted dgc.json.
        #[arg(long, conflicts_with = "dry_run")]
        start_checks: bool,
        /// Show ordered steps without contacting the daemon.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    workflows: BTreeMap<String, Definition>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    description: Option<String>,
    steps: Vec<Step>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Step {
    name: String,
    profile: Option<String>,
    prompt: Option<String>,
    script: Option<String>,
    #[serde(default)]
    require_user: bool,
    #[serde(default)]
    depends_on: Vec<String>,
}

fn valid(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn order<'a>(plan: &'a Definition, prompt: Option<&str>) -> CliResult<Vec<&'a Step>> {
    if !(1..=32).contains(&plan.steps.len()) {
        return Err("expected 1..32 workflow steps".into());
    }
    let mut names = HashSet::new();
    for s in &plan.steps {
        if !valid(&s.name)
            || !names.insert(&s.name)
            || [s.profile.is_some(), s.script.is_some(), s.require_user]
                .into_iter()
                .filter(|v| *v)
                .count()
                != 1
            || (s.profile.is_some()
                && s.prompt
                    .as_deref()
                    .or(prompt)
                    .is_none_or(|p| p.trim().is_empty()))
            || (s.profile.is_none() && (s.prompt.is_some() || s.depends_on.is_empty()))
            || s.depends_on.len() > 32
            || s.depends_on.iter().collect::<HashSet<_>>().len() != s.depends_on.len()
            || (s.script.is_some()
                && (s.depends_on.len() != 1
                    || !plan
                        .steps
                        .iter()
                        .any(|p| p.name == s.depends_on[0] && p.profile.is_some())))
        {
            return Err("invalid or duplicate workflow step, prompt or prerequisite".into());
        }
    }
    let mut result = Vec::new();
    let mut done = HashSet::new();
    while result.len() < plan.steps.len() {
        let next = plan
            .steps
            .iter()
            .find(|s| !done.contains(&s.name) && s.depends_on.iter().all(|n| done.contains(n)))
            .ok_or("unknown or cyclic workflow dependency")?;
        result.push(next);
        done.insert(&next.name);
    }
    Ok(result)
}

struct Finished {
    runs: Vec<RunId>,
    agent: Option<AgentId>,
}

pub async fn run(command: Command, json: bool) -> CliResult<ExitCode> {
    let Command::Run {
        name,
        project,
        base,
        request_id,
        file,
        prompt,
        confirm,
        start_checks,
        dry_run,
    } = command;
    if !valid(&name) || !valid(&request_id) {
        return Err("use 1..64 letters, digits, _ or - for workflow and request names".into());
    }
    let mut file: File =
        toml::from_str(&std::fs::read_to_string(file)?).map_err(|_| "invalid workflow TOML")?;
    let plan = file.workflows.remove(&name).ok_or("unknown workflow")?;
    let steps = order(&plan, prompt.as_deref())?;
    if confirm
        .iter()
        .any(|c| !steps.iter().any(|s| s.require_user && &s.name == c))
    {
        return Err("unknown confirmation step".into());
    }
    if dry_run {
        let names: Vec<_> = steps.iter().map(|s| s.name.as_str()).collect();
        if json {
            write_line!("{}", json!({"dry_run":true,"steps":names}))?;
        } else {
            write_line!("{}", names.join(" -> "))?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let mut client = connect().await?;
    let profiles: ProfileListResult = client.call(PROFILE_LIST, &json!({})).await?;
    let mut providers = HashMap::new();
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(&plan, &prompt, &base, &project))?);
    for step in &steps {
        if let Some(role) = &step.profile {
            let p = profiles
                .profiles
                .iter()
                .find(|p| p.name == *role && !p.mcp && !p.auto_approve)
                .ok_or("unknown, auto-approve or MCP workflow profile")?;
            hash.update(serde_json::to_vec(&(p.provider, &p.model, &p.mode))?);
            providers.insert(&step.name, p.provider);
        }
    }
    let digest = format!("{:x}", hash.finalize());
    let mut ready = HashMap::<&String, Finished>::new();
    let mut rows = Vec::new();
    let mut pinned = base;
    for (index, s) in steps.into_iter().enumerate() {
        let mut row = json!({"name":s.name,"status":"blocked"});
        if s.depends_on.iter().all(|dep| ready.contains_key(dep)) {
            let mut dependencies = Vec::new();
            for dep in &s.depends_on {
                for run in &ready[dep].runs {
                    if !dependencies.contains(run) {
                        dependencies.push(run.clone());
                    }
                }
            }
            if s.require_user {
                if confirm.contains(&s.name) {
                    ready.insert(
                        &s.name,
                        Finished {
                            runs: dependencies,
                            agent: None,
                        },
                    );
                    row["status"] = json!("confirmed");
                } else {
                    row["status"] = json!("needs_confirmation");
                }
            } else if let Some(script) = &s.script {
                let agent = ready[&s.depends_on[0]]
                    .agent
                    .as_ref()
                    .ok_or("missing verification agent")?;
                let report: Review = client.call(REVIEW_DIFF, &json!({"target":agent})).await?;
                row["agent_id"] = json!(agent);
                row["snapshot"] = json!(report.diff.snapshot);
                let check = report.checks.iter().find(|c| {
                    c.script == *script && Some(&c.snapshot) == report.diff.snapshot.as_ref()
                });
                if check.is_some_and(|c| matches!(c.verdict, Verdict::Passed)) {
                    ready.insert(
                        &s.name,
                        Finished {
                            runs: dependencies,
                            agent: None,
                        },
                    );
                    row["status"] = json!("passed");
                } else if start_checks && check.is_none() {
                    let snapshot = report
                        .diff
                        .snapshot
                        .ok_or("incomplete verification snapshot")?;
                    let _: Value = client
                        .call(
                            dgc_protocol::methods::REVIEW_VERIFY,
                            &json!({"agent_id":agent,"script":script,"snapshot":snapshot}),
                        )
                        .await?;
                    row["status"] = json!("verification_started");
                } else {
                    row["status"] = json!("needs_verification");
                }
            } else {
                let params = StartRun {
                    request_id: format!("workflow.{name}.{request_id}.{index}"),
                    workflow_digest: Some(digest.clone()),
                    project_id: project.clone(),
                    base: pinned.clone(),
                    provider: providers[&s.name],
                    profile: s.profile.clone(),
                    depends_on: dependencies,
                    tasks: vec![
                        s.prompt
                            .as_ref()
                            .or(prompt.as_ref())
                            .ok_or("prompt required")?
                            .clone(),
                    ],
                };
                let result: Value = client.call(RUN_START, &params).await?;
                let id: RunId = serde_json::from_value(result["id"].clone())?;
                let page: RunPage = client.call(RUN_LIST, &json!({"id":id})).await?;
                let run = page.run.ok_or("workflow run missing")?;
                if index == 0 {
                    pinned = run.origin.base_commit;
                }
                let task = run.tasks.first().ok_or("workflow task missing")?;
                let a = task.attempts.last().ok_or("workflow attempt missing")?;
                row["run_id"] = json!(id);
                row["agent_id"] = json!(a.attempt.agent_id);
                row["status"] = json!(a.status);
                if a.status == AttemptStatus::Succeeded
                    && a.attempt.stop_confirmed
                    && !a.attempt.stop_requested
                    && task.slot.is_none()
                {
                    ready.insert(
                        &s.name,
                        Finished {
                            runs: vec![id],
                            agent: Some(a.attempt.agent_id.clone()),
                        },
                    );
                } else if a.status == AttemptStatus::Succeeded {
                    row["status"] = json!("awaiting_stop");
                }
            }
        }
        if !json {
            write_line!(
                "{}  {}  {}  {}",
                s.name,
                row["status"].as_str().unwrap_or("-"),
                row["run_id"].as_str().unwrap_or("-"),
                row["agent_id"].as_str().unwrap_or("-")
            )?;
        }
        rows.push(row);
    }
    let complete = ready.len() == rows.len();
    if json {
        write_line!(
            "{}",
            escape_json_line(&json!({"steps":rows,"complete":complete}).to_string())
        )?;
    }
    Ok(ExitCode::SUCCESS)
}
