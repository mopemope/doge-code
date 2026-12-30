//! Explicit, restartable workflow advancement. No background replay.
pub mod plan;
use super::{CliResult, connect, stdout::write_line};
use crate::output::escape_json_line;
use dgc_protocol::{
    ids::{AttemptId, ProjectId},
    methods::{PROFILE_LIST, ProfileListResult, WORKFLOW},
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
    Ls,
    Show {
        id: String,
    },
    Wait {
        id: String,
        #[arg(long,value_parser=super::monitor::duration)]
        timeout: Option<std::time::Duration>,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Cancel {
        id: String,
    },
    Retry {
        id: String,
        step: String,
        attempt: AttemptId,
        #[arg(long)]
        confirm: Vec<String>,
    },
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
        /// Resolve conflicts for a dependent step, verify and submit it.
        #[arg(long, requires="provider", conflicts_with_all=["dry_run","start_checks"])]
        resolve: Option<String>,
        /// One-shot conflict resolver in a dedicated worktree.
        #[arg(long, value_enum, requires = "resolve")]
        provider: Option<super::agent::Provider>,
        /// Trusted script for the resolved checkout (default: check).
        #[arg(long, requires = "resolve")]
        check: Option<String>,
        /// Bound foreground resolution (default: 15m).
        #[arg(long,requires="resolve",value_parser=super::monitor::duration)]
        timeout: Option<std::time::Duration>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    require_review: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    require_integration: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    required_checks: Vec<String>,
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
        if (!s.required_checks.is_empty() && !s.require_integration)
            || s.required_checks.len() > 32
            || s.required_checks
                .iter()
                .enumerate()
                .any(|(i, c)| c.len() > 32 || !valid(c) || s.required_checks[..i].contains(c))
            || !valid(&s.name)
            || !names.insert(&s.name)
            || [
                s.profile.is_some(),
                s.script.is_some(),
                s.require_user,
                s.require_review,
                s.require_integration,
            ]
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
            || ((s.script.is_some() || s.require_review || s.require_integration)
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

pub(super) async fn guarded(c: &mut dgc_client::Client) -> CliResult<()> {
    let v: Value = c.call(WORKFLOW, &json!({"action":"capabilities"})).await?;
    if v["guarded_turns"] != true {
        return Err("restart the daemon to enable guarded execution".into());
    }
    Ok(())
}
async fn control(command: Command, json: bool) -> CliResult<ExitCode> {
    let (query, wait, timeout) = match command {
        Command::Ls => (json!({"action":"list"}), false, None),
        Command::Show { id } => (json!({"action":"show","id":id}), false, None),
        Command::Wait { id, timeout } => (json!({"action":"show","id":id}), true, timeout),
        Command::Pause { id } => (json!({"action":"pause","id":id}), false, None),
        Command::Resume { id } => (json!({"action":"resume","id":id}), false, None),
        Command::Cancel { id } => (json!({"action":"cancel","id":id}), false, None),
        Command::Retry {
            id,
            step,
            attempt,
            confirm,
        } => (
            json!({"action":"retry","id":id,"step":step,"attempt":attempt,"confirm":confirm}),
            false,
            None,
        ),
        Command::Run { .. } => return Err("invalid workflow action".into()),
    };
    let poll = async {
        let mut client = connect().await?;
        loop {
            let r: Value = client.call(WORKFLOW, &query).await?;
            let code = match r["reason"].as_str() {
                Some("running") if wait => {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
                Some("complete") => 0,
                Some("failed") => 3,
                Some("waiting_permission") => 4,
                Some("needs_review" | "conflict") => 5,
                Some("interrupted" | "cancelled") => 6,
                _ => 1,
            };
            display(&r, json)?;
            return Ok(ExitCode::from(if wait { code } else { 0 }));
        }
    };
    match timeout {
        Some(d) => tokio::time::timeout(d, poll)
            .await
            .unwrap_or(Ok(ExitCode::from(124))),
        None => poll.await,
    }
}
fn display(r: &Value, json: bool) -> CliResult<()> {
    if json {
        write_line!("{}", escape_json_line(&r.to_string()))?;
    } else {
        let field =
            |row: &Value, key: &str| crate::output::escape_line(row[key].as_str().unwrap_or("-"));
        if let Some(list) = r["workflows"].as_array() {
            for item in list {
                write_line!(
                    "{}  {}  {}",
                    field(item, "id"),
                    field(item, "phase"),
                    field(item, "project")
                )?;
            }
        } else {
            write_line!(
                "{}  {}  {}",
                field(r, "id"),
                field(r, "phase"),
                field(r, "reason")
            )?;
            for s in r["steps"].as_array().into_iter().flatten() {
                write_line!(
                    "{}  {}  {}  {}  {}",
                    field(s, "name"),
                    field(s, "status"),
                    field(s, "run_id"),
                    field(s, "agent_id"),
                    field(s, "attempt_id")
                )?;
                for path in s["conflicts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    write_line!("  conflict  {}", crate::output::escape_line(path))?;
                }
                if s["resolved_by"].is_string() {
                    write_line!("  resolved by  {}", field(s, "resolved_by"))?;
                }
                if s["resolver"].is_object() {
                    let a = &s["resolver"];
                    write_line!(
                        "  resolver  {}  {}  {}  {}  {}  check {}",
                        field(a, "provider"),
                        field(a, "run_id"),
                        field(a, "agent_id"),
                        field(a, "workspace_id"),
                        field(a, "attempt_id"),
                        field(a, "check")
                    )?;
                }
            }
        }
    }
    Ok(())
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
        resolve,
        provider,
        check,
        timeout,
        dry_run,
    } = command
    else {
        return control(command, json).await;
    };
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
    let spec:Vec<_>=steps.iter().map(|s|json!({"name":s.name,"depends_on":s.depends_on,"script":s.script,"require_user":s.require_user,"require_review":s.require_review,"require_integration":s.require_integration,"required_checks":s.required_checks,"profile":s.profile,"provider":providers.get(&s.name)})).collect();
    let prompts: Vec<_> = steps
        .iter()
        .map(|s| s.prompt.as_ref().or(prompt.as_ref()))
        .collect();
    let mut request = json!({"action":"advance","id":format!("{name}.{request_id}"),"digest":digest,"project":project,"base":base,"steps":spec,"prompts":prompts,"confirm":confirm,"start_checks":start_checks});
    let Some(step) = resolve else {
        let r: Value = client.call(WORKFLOW, &request).await?;
        display(&r, json)?;
        let blocked = r["steps"].as_array().is_some_and(|rows| {
            rows.iter().any(|s| {
                s["conflicts"].is_array()
                    || s["status"] == "prerequisite_unavailable"
                    || s["status"] == "merge_unavailable"
            })
        });
        return Ok(ExitCode::from(if blocked { 5 } else { 0 }));
    };
    let capabilities: Value = client
        .call(WORKFLOW, &json!({"action":"capabilities"}))
        .await?;
    if capabilities["resolution"] != true {
        return Err("restart the daemon for conflict resolution".into());
    }
    let provider =
        dgc_protocol::model::ProviderKind::from(provider.ok_or("missing resolver provider")?);
    request["resolve"] =
        json!({"step":step,"provider":provider,"check":check.unwrap_or_else(||"check".to_owned())});
    let poll = async {
        loop {
            let r: Value = client.call(WORKFLOW, &request).await?;
            let target = r["steps"]
                .as_array()
                .and_then(|rows| rows.iter().find(|s| s["name"] == step))
                .ok_or("workflow step missing")?;
            let code = match target["status"].as_str() {
                Some("resolving" | "verifying") => {
                    if target["resolver"]["snapshot"].is_string() {
                        request["resolve"]["expected_snapshot"] =
                            target["resolver"]["snapshot"].clone();
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
                Some("waiting_permission") => 4,
                _ if target["run_id"].is_string() && target["eligible"] != false => 0,
                _ => 5,
            };
            display(&r, json)?;
            return Ok(ExitCode::from(code));
        }
    };
    tokio::time::timeout(timeout.unwrap_or(std::time::Duration::from_secs(900)), poll)
        .await
        .unwrap_or(Ok(ExitCode::from(124)))
}
