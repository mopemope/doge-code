//! Local, explicit Git operations on the managed task branch.
use super::{Watch, api};
use crate::commands::{CliResult, connect, dev, workspace};
use dgc_protocol::{ids::TaskId, methods::*, review::Review, run::AttemptStatus};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    process::{ExitCode, Stdio},
    time::Duration,
};
use tokio::io::AsyncReadExt;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Inspect staged paths and the exact checkout revision.
    Status { task: TaskId },
    Stage {
        task: TaskId,
        #[arg(long)]
        snapshot: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Commit the entire reviewed index.
    Commit {
        task: TaskId,
        #[arg(long)]
        snapshot: String,
        #[arg(short, long)]
        message: String,
    },
    /// Push only this task's managed branch.
    Push {
        task: TaskId,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        repo: String,
    },
    /// Inspect PR findings or create a repair task.
    Fix {
        task: TaskId,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        pr: u64,
        #[arg(long, value_enum)]
        provider: crate::commands::agent::Provider,
        #[arg(long)]
        approve: Option<String>,
    },
    /// Inspect or safely archive the merged workspace at a verified push SHA.
    Cleanup {
        task: TaskId,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        pr: u64,
        #[arg(long)]
        workflow: String,
        #[arg(long)]
        archive: Option<String>,
    },
    /// Preview a pull request. Repeat with --approve DIGEST to create it.
    Pr {
        task: TaskId,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        approve: Option<String>,
    },
}

pub(crate) async fn git(dir: &Path, args: &[&str]) -> CliResult<String> {
    let mut command = tokio::process::Command::new("git");
    for (key, _) in std::env::vars_os() {
        if dgc_protocol::is_git_repository_env(key.as_encoded_bytes()) {
            command.env_remove(key);
        }
    }
    let exec = async {
        let mut child = command
            .current_dir(dir)
            .args(["--literal-pathspecs", "--no-replace-objects"])
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .ok_or("missing git output")?
            .take(65537)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > 65536 || !child.wait().await?.success() {
            return Err(
                "Git operation failed or output too large, inspect the checkout before retrying"
                    .into(),
            );
        }
        Ok(String::from_utf8(bytes)?.trim_end_matches('\n').to_owned())
    };
    tokio::time::timeout(Duration::from_secs(60), exec)
        .await
        .map_err(|_| "Git timed out, inspect before retrying")?
}

fn valid_repo(repo: &str) -> bool {
    let parts = repo.split('/').collect::<Vec<_>>();
    parts.len() == 2
        && repo.len() <= 200
        && parts.iter().all(|s| {
            !matches!(*s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
}

async fn check_origin(path: &Path, repo: &str) -> CliResult<()> {
    if !valid_repo(repo) {
        return Err("expected GitHub OWNER/REPO".into());
    }
    let url = git(path, &["remote", "get-url", "--push", "--all", "origin"]).await?;
    if ![
        "https://github.com/",
        "git@github.com:",
        "ssh://git@github.com/",
    ]
    .iter()
    .any(|prefix| url == format!("{prefix}{repo}") || url == format!("{prefix}{repo}.git"))
    {
        return Err("expected exactly one matching GitHub origin push URL".into());
    }
    Ok(())
}

pub async fn run(cmd: Command, json: bool) -> CliResult<ExitCode> {
    let (id, expected) = match &cmd {
        Command::Status { task }
        | Command::Fix { task, .. }
        | Command::Cleanup { task, .. }
        | Command::Pr { task, .. } => (task, None),
        Command::Commit { task, snapshot, .. }
        | Command::Push { task, snapshot, .. }
        | Command::Stage { task, snapshot, .. } => (task, Some(snapshot)),
    };
    let mut c = connect().await?;
    let (r, t) = dev::find(&mut c, id, None).await?;
    let a = t
        .attempts
        .last()
        .filter(|a| {
            a.status == AttemptStatus::Succeeded
                && a.attempt.stop_confirmed
                && !a.attempt.stop_requested
                && t.slot.is_none()
        })
        .ok_or("expected a successfully stopped task")?;
    let agent = &a.attempt.agent_id;
    let ws = workspace::lookup(&mut c, &t.workspace_id)
        .await?
        .filter(|w| w.owned && w.project_id == r.origin.project_id)
        .ok_or("managed workspace unavailable")?;
    let path = &ws.path;
    let branch = format!("dgc/{id}");
    if ws.branch.as_ref() != Some(&branch)
        || git(path, &["symbolic-ref", "HEAD"]).await? != format!("refs/heads/{branch}")
    {
        return Err("task branch changed".into());
    }
    let report: Review = c
        .call(REVIEW_DIFF, &json!({"target":agent,"files":true}))
        .await?;
    let diff = report.diff;
    let snapshot = diff
        .snapshot
        .as_ref()
        .filter(|_| !diff.truncated && diff.pages <= 1 && diff.workspace_id == ws.id)
        .ok_or("incomplete checkout")?;
    if expected.is_some_and(|v| v != snapshot) {
        return Err("stale checkout".into());
    }
    let guard: Value = c
        .call(DELIVERY, &json!({"run":r.id,"checkout":[agent,snapshot]}))
        .await?;
    if guard["checked"] != true {
        return Err("restart the daemon before publishing".into());
    }
    let clean = diff.staged.is_empty() && diff.unstaged.is_empty() && diff.untracked.is_empty();
    let head = &diff.head;
    let result = match &cmd {
        Command::Status { .. } => {
            json!({"run":r.id,"task":id,"branch":branch,"head":head,"snapshot":snapshot,"staged":diff.staged,"unstaged":diff.unstaged,"untracked":diff.untracked})
        }
        Command::Stage { paths, .. } => {
            if paths.iter().any(|p| {
                p.split('/').any(|part| {
                    matches!(part, "" | "." | "..") || part.eq_ignore_ascii_case(".git")
                }) || (!diff.unstaged.lines().any(|s| s == p) && !diff.untracked.contains(p))
            }) {
                return Err("select literal changed files from publish status".into());
            }
            // Literal pathspecs still recurse into directories. A file/directory
            // replacement can also implicitly remove parent or child index entries.
            for p in paths {
                match std::fs::symlink_metadata(path.join(p)) {
                    Ok(m) if !m.is_dir() => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    _ => return Err("cannot stage a directory or inaccessible path".into()),
                }
                if diff.unstaged.lines().any(|other| {
                    other != p
                        && (Path::new(p).starts_with(other) || Path::new(other).starts_with(p))
                }) {
                    return Err("inspect file/directory replacement in Git".into());
                }
            }
            let mut args = vec!["add", "--"];
            args.extend(paths.iter().map(String::as_str));
            git(path, &args).await?;
            json!({"staged":paths})
        }
        Command::Commit { message, .. } => {
            if message.trim().is_empty() || diff.staged.is_empty() {
                return Err("need a message and staged changes".into());
            }
            git(path, &["commit", "-m", message]).await?;
            json!({"head":git(path,&["rev-parse","HEAD"]).await?})
        }
        Command::Push { repo, .. } => {
            if !clean {
                return Err("commit all changes before push".into());
            }
            check_origin(path, repo).await?;
            let reference = format!("refs/heads/{branch}");
            git(
                path,
                &[
                    "-c",
                    "remote.origin.mirror=false",
                    "push",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                    "origin",
                    &format!("{head}:{reference}"),
                ],
            )
            .await?;
            remote_head(repo, &branch, head).await?;
            json!({"pushed":head,"branch":branch})
        }

        Command::Pr {
            repo,
            base,
            title,
            approve,
            ..
        } => {
            if !clean
                || r.tasks.len() != 1
                || base.len() > 256
                || title.trim().is_empty()
                || title.chars().any(char::is_control)
                || title.len() > 240
                || base == &branch
                || base.starts_with('-')
            {
                return Err("need a clean checkout, title and different base".into());
            }
            check_origin(path, repo).await?;
            git(path, &["check-ref-format", &format!("refs/heads/{base}")]).await?;
            if !guard["link"].is_null() {
                return Err("run already linked, use delivery show".into());
            }
            let (state, _) = dev::inspect(&mut c, &r, &t)
                .await
                .map_err(|e| e.to_string())?;
            if state["snapshot"] != *snapshot {
                return Err("checkout changed".into());
            }
            let body = format!(
                "## Summary\n{title}\n\n## Development\n- Task `{id}`\n- Head `{head}`\n- {}",
                if state["complete"] == true {
                    "Checks passed and an independent reviewer approved this snapshot."
                } else {
                    "Verification or independent approval is pending."
                }
            );
            let data = json!({"repo":repo,"base":base,"branch":branch,"head":head,"title":title,"body":body,"snapshot":snapshot});
            if approved(data, approve, json)? {
                remote_head(repo, &branch, head).await?;
                let created = api(&[
                    &format!("repos/{repo}/pulls"),
                    "-X",
                    "POST",
                    "-f",
                    &format!("title={title}"),
                    "-f",
                    &format!("head={branch}"),
                    "-f",
                    &format!("base={base}"),
                    "-f",
                    &format!("body={body}"),
                ])
                .await
                .map_err(|_| "PR creation outcome unknown, inspect GitHub before retrying")?;
                let pr = created["number"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or("missing PR number, inspect GitHub")?;
                if created["head"]["sha"] != *head
                    || created["head"]["ref"] != branch
                    || created["base"]["ref"] != *base
                    || created["base"]["repo"]["full_name"] != *repo
                    || created["head"]["repo"]["full_name"] != *repo
                {
                    return Err("created PR differs from preview, inspect GitHub".into());
                }
                let linked: Value = c
                    .call(
                        DELIVERY,
                        &json!({"run":r.id,"link":{"repo":repo,"base":base,"pr":pr},"head":head}),
                    )
                    .await?;
                if linked["link"]["pr"] != pr {
                    return Err("PR created but could not link, inspect GitHub".into());
                }
                json!({"pr":pr,"head":head,"url":format!("https://github.com/{repo}/pull/{pr}")})
            } else {
                return Ok(ExitCode::SUCCESS);
            }
        }
        Command::Fix { repo, base, pr, .. } | Command::Cleanup { repo, base, pr, .. } => {
            if !clean
                || r.tasks.len() != 1
                || guard["link"] != json!({"repo":repo,"base":base,"pr":pr})
            {
                return Err("expected a clean single-task run linked to this PR".into());
            }
            let workflow = match &cmd {
                Command::Cleanup { workflow, .. } => vec![workflow.clone()],
                _ => vec![],
            };
            let state = Watch {
                repo: repo.clone(),
                base: base.clone(),
                pr: *pr,
                workflow,
                run: Some(r.id.clone()),
                draft: true,
                once: true,
                through_merge: true,
                timeout: None,
            }
            .observe()
            .await?;
            if state["head"] != *head || state["head_branch"] != branch {
                return Err("PR branch or head changed".into());
            }
            match &cmd {
                Command::Fix {
                    provider, approve, ..
                } => {
                    if state["event"] != "pull_request"
                        || !(state["state"] == "failed"
                            || (matches!(state["state"].as_str(), Some("review" | "pending"))
                                && state["threads"].as_array().is_some_and(|v| !v.is_empty())))
                    {
                        return Err("no confirmed CI failure or review request".into());
                    }
                    let provider = dgc_protocol::model::ProviderKind::from(*provider);
                    let draft = state["draft"].as_str().ok_or("missing draft")?;
                    let preview = json!({"task":id,"head":head,"provider":provider,"draft":draft});
                    let digest = hash(&preview)?;
                    if !approved(preview, approve, json)? {
                        return Ok(ExitCode::SUCCESS);
                    }
                    let checks = r
                        .origin
                        .development
                        .as_ref()
                        .map(|d| d.checks.clone())
                        .unwrap_or_else(|| vec!["check".to_owned()]);
                    c.call(RUN_START,&json!({"project_id":ws.project_id,"base":head,"provider":provider,"request_id":format!("repair-{digest}"),"tasks":[format!("Fix confirmed problems within scope. Do not push or post.\n{draft}")],"development":{"plan":false,"checks":checks,"from_agent":agent}})).await?
                }
                Command::Cleanup { archive, .. } => {
                    if state["event"] != "push" || state["state"] != "passed" {
                        return Err("merged PR with successful push CI required".into());
                    }
                    if let Some(sha) = archive {
                        if state["sha"] != *sha
                            || !state["candidates"].as_array().is_some_and(|rows| {
                                rows.iter().any(|v| {
                                    v["workspace"] == json!(ws.id)
                                        && v["branch"] == branch
                                        && v["archive_allowed"] == true
                                })
                            })
                        {
                            return Err("merge changed or archive unsafe, keep workspace".into());
                        }
                        c.call(
                            WORKSPACE_ARCHIVE,
                            &WorkspaceArchiveParams {
                                id: ws.id,
                                force: false,
                            },
                        )
                        .await?
                    } else {
                        json!({"merge":state["sha"],"candidates":state["candidates"]})
                    }
                }
                _ => return Err("invalid delivery operation".into()),
            }
        }
    };
    dev::display(&result, json)?;
    Ok(ExitCode::SUCCESS)
}

async fn remote_head(repo: &str, branch: &str, head: &str) -> CliResult<()> {
    let observed = api(&[&format!("repos/{repo}/git/ref/heads/{branch}")]).await?;
    if observed["ref"] != format!("refs/heads/{branch}") || observed["object"]["sha"] != head {
        return Err("GitHub branch differs from reviewed HEAD".into());
    }
    Ok(())
}
fn hash(v: &Value) -> CliResult<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(v)?)))
}
fn approved(mut data: Value, approval: &Option<String>, json: bool) -> CliResult<bool> {
    let digest = hash(&data)?;
    if let Some(value) = approval {
        if value != &digest {
            return Err("preview changed or wrong digest".into());
        }
        return Ok(true);
    }
    data["digest"] = json!(digest);
    dev::display(&data, json)?;
    Ok(false)
}

pub(crate) async fn finalize(
    c: &mut dgc_client::Client,
    r: &dgc_protocol::run::RunView,
    t: &dgc_protocol::run::TaskView,
    agent: &dgc_protocol::ids::AgentId,
    expected: &str,
    message: Option<String>,
) -> CliResult<String> {
    let id = &t.id;
    let ws = workspace::lookup(c, &t.workspace_id)
        .await?
        .filter(|w| w.owned && w.project_id == r.origin.project_id)
        .ok_or("managed workspace unavailable")?;
    let path = &ws.path;
    let branch = format!("dgc/{id}");
    if ws.branch.as_ref() != Some(&branch)
        || git(path, &["symbolic-ref", "HEAD"]).await? != format!("refs/heads/{branch}")
    {
        return Err("task branch changed".into());
    }
    let report: Review = c
        .call(REVIEW_DIFF, &json!({"target":agent,"files":true}))
        .await?;
    let diff = report.diff;
    let snapshot = diff
        .snapshot
        .as_ref()
        .filter(|_| !diff.truncated && diff.pages <= 1 && diff.workspace_id == ws.id)
        .ok_or("incomplete checkout")?;
    if expected != snapshot {
        return Err("stale checkout".into());
    }
    let guard: Value = c
        .call(DELIVERY, &json!({"run":r.id,"checkout":[agent,snapshot]}))
        .await?;
    if guard["checked"] != true {
        return Err("restart the daemon before publishing".into());
    }

    if !diff.unstaged.is_empty() || !diff.untracked.is_empty() {
        return Err("inspect and stage all changes before finalizing".into());
    }
    if let Some(msg) = message {
        if msg.trim().is_empty() || diff.staged.is_empty() {
            return Err("need a message and staged changes".into());
        }
        git(path, &["commit", "-m", &msg]).await?;
    } else if !diff.staged.is_empty() {
        return Err("review staged files and confirm with -m MESSAGE".into());
    }
    let after: Review = c
        .call(REVIEW_DIFF, &json!({"target":agent,"files":true}))
        .await?;
    let d = after.diff;
    if d.workspace_id != ws.id
        || d.truncated
        || d.pages > 1
        || !d.staged.is_empty()
        || !d.unstaged.is_empty()
        || !d.untracked.is_empty()
        || git(path, &["symbolic-ref", "HEAD"]).await? != format!("refs/heads/{branch}")
    {
        return Err("inspect final checkout".into());
    }
    Ok(d.snapshot.ok_or("incomplete final checkout")?)
}
