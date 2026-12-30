//! `dgc workspace {create|ls|archive}`.

use std::process::ExitCode;

use clap::Subcommand;
use dgc_protocol::ids::{ProjectId, WorkspaceId};
use dgc_protocol::methods::{
    WORKSPACE_ARCHIVE, WORKSPACE_CREATE, WorkspaceArchiveParams, WorkspaceArchiveResult,
    WorkspaceCreateParams, WorkspaceListParams,
};
use dgc_protocol::model::{Isolation, Workspace};

use super::stdout::write_line;
use super::{CliResult, connect};
use crate::output;

#[derive(Subcommand)]
pub enum WorkspaceCommand {
    /// Open an existing local file with VISUAL, EDITOR or vi.
    Edit {
        id: WorkspaceId,
        file: String,
        #[arg(long)]
        editor: Option<std::path::PathBuf>,
    },
    /// Start a local interactive shell or a new tmux window.
    Terminal {
        id: WorkspaceId,
        #[arg(long)]
        tmux: bool,
    },
    /// Create a workspace: the project directory, or a new git worktree.
    Create {
        /// Project to create the workspace in.
        #[arg(long)]
        project: ProjectId,
        /// Create a dgc-owned git worktree on a new branch instead of using
        /// the project directory.
        #[arg(long, requires = "branch")]
        worktree: bool,
        /// New branch name for the worktree.
        #[arg(long, requires = "worktree")]
        branch: Option<String>,
        /// Commit-ish to branch from (default: HEAD).
        #[arg(long, requires = "worktree")]
        base: Option<String>,
        /// Directory name of the worktree (default: derived from the branch).
        #[arg(long, requires = "worktree")]
        slug: Option<String>,
    },
    /// Print the checkout path.
    Path { id: WorkspaceId },
    /// List active workspaces.
    Ls {
        /// Only workspaces of this project.
        #[arg(long)]
        project: Option<ProjectId>,
    },
    /// Archive a workspace (and its agents). An owned worktree is deleted
    /// and its branch safely deleted (`git branch -d`); refused while the
    /// worktree has uncommitted changes or commits not in its base.
    Archive {
        id: WorkspaceId,
        /// Delete the worktree and its branch even if that discards
        /// uncommitted changes or commits.
        #[arg(long)]
        force: bool,
        /// Show archive checks without stopping scripts or agents.
        #[arg(long, conflicts_with = "force")]
        dry_run: bool,
        /// Additionally check reachability from REF without changing the archive base.
        #[arg(long, requires = "dry_run")]
        into: Option<String>,
    },
}

pub async fn run(command: WorkspaceCommand, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    match command {
        WorkspaceCommand::Edit { ref id, .. } | WorkspaceCommand::Terminal { ref id, .. } => {
            use crate::tui::files;
            use std::io::IsTerminal;
            if json || crate::endpoint::remote() {
                return Err("use a local client without --json".into());
            }
            let ws = lookup(&mut client, id)
                .await?
                .filter(|w| {
                    w.id == *id
                        && w.state == dgc_protocol::model::WorkspaceState::Active
                        && w.path.is_absolute()
                        && !w.path.is_symlink()
                        && w.path.is_dir()
                })
                .ok_or("active local workspace required")?;
            let mut cmd = match command {
                WorkspaceCommand::Edit { file, editor, .. } => {
                    files::regular(&ws.path, &file).map_err(|_| "need a regular workspace file")?;
                    let exe = match editor {
                        Some(p) => files::executable(p.as_os_str())?,
                        None => files::editor()?,
                    };
                    let mut cmd = tokio::process::Command::new(exe);
                    cmd.arg(ws.path.join(file));
                    cmd
                }
                WorkspaceCommand::Terminal { tmux: true, .. } => {
                    files::tmux(&ws.path, None).await?;
                    return Ok(ExitCode::SUCCESS);
                }
                _ => {
                    if !std::io::stdin().is_terminal() {
                        return Err("need an interactive terminal".into());
                    }
                    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
                    let mut cmd = tokio::process::Command::new(files::executable(&shell)?);
                    cmd.arg("-i");
                    cmd
                }
            };
            for (k, _) in std::env::vars_os() {
                if dgc_protocol::is_git_repository_env(k.as_encoded_bytes()) {
                    cmd.env_remove(k);
                }
            }
            if !cmd.current_dir(&ws.path).status().await?.success() {
                return Err("workspace program failed".into());
            }
        }
        WorkspaceCommand::Create {
            project,
            worktree,
            branch,
            base,
            slug,
        } => {
            let params = WorkspaceCreateParams {
                project_id: project,
                isolation: if worktree {
                    Isolation::Worktree
                } else {
                    Isolation::Local
                },
                branch,
                base_ref: base,
                slug,
            };
            let workspace: Workspace = client.call(WORKSPACE_CREATE, &params).await?;
            print_workspace(&workspace, json)?;
        }
        WorkspaceCommand::Path { id } => {
            let ws = lookup(&mut client, &id)
                .await?
                .ok_or("active workspace not found")?;
            if json {
                write_line!(
                    "{}",
                    output::escape_json_line(&serde_json::json!({"path":ws.path}).to_string())
                )?;
            } else {
                write_line!("{}", output::escape_line(&ws.path.to_string_lossy()))?;
            }
        }
        WorkspaceCommand::Ls { project } => {
            let workspaces = dgc_client::list_workspaces(
                &mut client,
                WorkspaceListParams {
                    project_id: project,
                    ..Default::default()
                },
            )
            .await?;
            if json {
                write_line!(
                    "{}",
                    output::escape_json_line(
                        &serde_json::json!({"workspaces":workspaces}).to_string()
                    )
                )?;
            } else {
                for workspace in &workspaces {
                    write_line!("{}", output::workspace_line(workspace))?;
                }
            }
        }
        WorkspaceCommand::Archive {
            id,
            dry_run: true,
            into,
            ..
        } => {
            use dgc_protocol::methods::{ArchivePreviewParams, WORKSPACE_ARCHIVE_PREVIEW};
            let p: serde_json::Value = client
                .call(
                    WORKSPACE_ARCHIVE_PREVIEW,
                    &ArchivePreviewParams { id, into },
                )
                .await?;
            if json {
                write_line!("{}", output::escape_json_line(&p.to_string()))?;
            } else {
                let field = |v: &serde_json::Value| output::escape_line(v.as_str().unwrap_or("-"));
                write_line!("Dry run  {}  {}", field(&p["id"]), field(&p["path"]))?;
                write_line!(
                    "Recorded base {}  allowed {}  worktree {}  branch {} ({})",
                    field(&p["base"]),
                    p["allowed"] == true,
                    field(&p["worktree"]),
                    field(&p["branch"]),
                    field(&p["branch_action"])
                )?;
                if p["reason"].is_string() {
                    write_line!("{}", field(&p["reason"]))?;
                }
                let comparison = &p["comparison"];
                if !comparison.is_null() {
                    write_line!(
                        "Comparison only  {} @ {}  clean and reachable {}  {}",
                        field(&comparison["into"]),
                        field(&comparison["commit"]),
                        comparison["clean_and_reachable"] == true,
                        field(&comparison["reason"])
                    )?;
                }
            }
        }
        WorkspaceCommand::Archive { id, force, .. } => {
            let result: WorkspaceArchiveResult = client
                .call(WORKSPACE_ARCHIVE, &WorkspaceArchiveParams { id, force })
                .await?;
            if json {
                write_line!("{}", serde_json::to_string(&result)?)?;
            } else {
                write_line!("{}", output::archive_text(&result))?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) async fn lookup(
    client: &mut dgc_client::Client,
    id: &WorkspaceId,
) -> CliResult<Option<Workspace>> {
    Ok(dgc_client::list_workspaces(
        client,
        WorkspaceListParams {
            id: Some(id.clone()),
            ..Default::default()
        },
    )
    .await?
    .pop())
}

fn print_workspace(workspace: &Workspace, json: bool) -> CliResult<()> {
    if json {
        write_line!("{}", serde_json::to_string(workspace)?)?;
    } else {
        write_line!("{}", output::workspace_line(workspace))?;
    }
    Ok(())
}
