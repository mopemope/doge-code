//! Single advances and explicitly authorized daemon workflows.
pub mod plan;
use super::{CliResult, connect, stdout::write_line};
use crate::output::escape_json_line;
use crate::workflow_input::{File, order, valid};
use dgc_protocol::{
    ids::{AttemptId, ProjectId},
    methods::{PROFILE_LIST, ProfileListResult, WORKFLOW},
};
use serde_json::{Value, json};

use std::{
    io::Read,
    path::{Path, PathBuf},
    process::ExitCode,
};

// The daemon enforces the same limit.
const MAX_PR_BODY: u64 = 8192;

fn read_pr_body(path: &Path) -> CliResult<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_PR_BODY + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PR_BODY {
        return Err("PR body exceeds 8192 bytes".into());
    }
    String::from_utf8(bytes).map_err(|_| "PR body is not UTF-8 text".into())
}

#[derive(clap::Args)]
pub struct Publication {
    /// Publish the tested integration to this exact GitHub OWNER/REPO.
    #[arg(long,requires_all=["background","pr_title","ci_workflow","require_job","merge"])]
    publish: Option<String>,
    /// Explicitly authorize a merge after two green CI observations.
    #[arg(long, requires = "publish")]
    merge: bool,
    #[arg(long, requires = "publish")]
    pr_title: Option<String>,
    #[arg(long, requires = "publish")]
    pr_body_file: Option<PathBuf>,
    #[arg(long, requires = "publish")]
    ci_workflow: Option<String>,
    /// Required pull_request job, repeat for every job that must pass.
    #[arg(long, requires = "publish")]
    require_job: Vec<String>,
}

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
    /// Disable automatic advancement. Submitted runs continue.
    StopAuto {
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
        /// Save prompts and advance agent steps in the daemon across restarts.
        #[arg(long, conflicts_with_all=["dry_run","start_checks","resolve","confirm"])]
        background: bool,
        #[command(flatten)]
        delivery: Box<Publication>,
        /// Show ordered steps without contacting the daemon.
        #[arg(long)]
        dry_run: bool,
    },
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
        Command::StopAuto { id } => (json!({"action":"stop_auto","id":id}), false, None),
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
                Some("running" | "action_required")
                    if wait && (r["reason"] == "running" || r["auto_advance"] == true) =>
                {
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
                    "{}  {}  {}{}",
                    field(item, "id"),
                    field(item, "phase"),
                    field(item, "project"),
                    if item["auto_advance"] == true {
                        "  daemon-auto"
                    } else {
                        ""
                    }
                )?;
            }
        } else {
            write_line!(
                "{}  {}  {}",
                field(r, "id"),
                field(r, "phase"),
                field(r, "reason")
            )?;
            if r["auto_advance"] == true {
                write_line!("daemon-auto  {}", field(r, "phase"))?;
            } else if r["auto_stop"].is_string() {
                write_line!("auto-advance stopped  {}", field(r, "auto_stop"))?;
            }
            let d = &r["delivery"];
            if d.is_object() {
                write_line!(
                    "github  {}  {}  {}  {}  repairs {}  {}",
                    field(d, "repo"),
                    field(d, "status"),
                    field(d, "branch"),
                    field(d, "head"),
                    d["repairs"],
                    field(d, "detail")
                )?;
                if let Some(pr) = d["pr"].as_u64() {
                    write_line!(
                        "  https://github.com/{}/pull/{}  merge {}",
                        field(d, "repo"),
                        pr,
                        field(d, "merge")
                    )?;
                }
            }
            if let Some(check) = r["cycle_check"].as_str() {
                write_line!(
                    "cycle  {}  {}  {}",
                    crate::output::escape_line(check),
                    field(&r["integration"], "status"),
                    field(&r["integration"], "workspace_id")
                )?;
            }
            for s in r["steps"].as_array().into_iter().flatten() {
                write_line!(
                    "{}  {}  {}  {}  {}",
                    field(s, "name"),
                    field(s, "status"),
                    field(s, "run_id"),
                    field(s, "agent_id"),
                    field(s, "attempt_id")
                )?;
                if s["fixes"].is_number() {
                    write_line!("  fixes {}  reviewer {}", s["fixes"], field(s, "reviewer"))?;
                }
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
        background,
        delivery,
        dry_run,
    } = command
    else {
        return control(command, json).await;
    };
    let Publication {
        publish,
        merge,
        pr_title,
        pr_body_file,
        ci_workflow,
        require_job,
    } = *delivery;
    if !valid(&name) || !valid(&request_id) {
        return Err("use 1..64 letters, digits, _ or - for workflow and request names".into());
    }
    let mut file: File =
        toml::from_str(&std::fs::read_to_string(file)?).map_err(|_| "invalid workflow TOML")?;
    let plan = file.workflows.remove(&name).ok_or("unknown workflow")?;
    let steps = order(&plan, prompt.as_deref())?;
    if publish.is_some() && plan.cycle_check.is_none() {
        return Err("--publish requires cycle_check".into());
    }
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
    let mut request = crate::workflow_input::request(
        &format!("{name}.{request_id}"),
        &plan,
        &prompt,
        &base,
        &project,
        &profiles,
    )?;
    request["confirm"] = json!(confirm);
    request["start_checks"] = json!(start_checks);
    if plan.cycle_check.is_some() {
        if !background {
            return Err("cycle_check requires --background".into());
        }
        if let Some(repo) = publish {
            let body = match pr_body_file {
                Some(file) => read_pr_body(&file)?,
                None => format!(
                    "Development cycle {name}.{request_id}. Local verification and independent review completed. CI repairs may follow on this branch."
                ),
            };
            request["action"] = json!("ship");
            request["publish"] = json!({"repo":repo,"title":pr_title,"body":body,"workflow":ci_workflow,"jobs":require_job,"merge":merge});
        } else {
            request["action"] = json!("cycle");
        }
    } else if background {
        request["action"] = json!("drive");
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_pr_body_read_is_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("body");
        std::fs::write(&file, "x".repeat(8192)).expect("body");
        assert_eq!(read_pr_body(&file).expect("at the limit").len(), 8192);
        std::fs::write(&file, "\u{3042}".repeat(2731)).expect("body");
        let error = read_pr_body(&file).expect_err("over the limit");
        assert!(error.to_string().contains("8192"));
        // An endless source must fail instead of filling memory.
        assert!(read_pr_body(Path::new("/dev/zero")).is_err());
    }
}
