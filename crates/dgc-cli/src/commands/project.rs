//! `dgc project {add|ls|rm}`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Subcommand;
use dgc_protocol::ids::ProjectId;
use dgc_protocol::methods::{
    PROJECT_ADD, PROJECT_LIST, PROJECT_REMOVE, ProjectAddParams, ProjectRemoveParams,
};
use dgc_protocol::model::Project;

use super::stdout::write_line;
use super::{CliResult, connect};
use crate::output;

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// Register a directory as a project (default: the current directory).
    Add {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List registered projects.
    Ls,
    /// Unregister a project that has no active workspaces.
    Rm { id: ProjectId },
}

pub async fn run(command: ProjectCommand, json: bool) -> CliResult<ExitCode> {
    let mut client = connect().await?;
    match command {
        ProjectCommand::Add { path } => {
            // The daemon's working directory is not ours, so send an absolute path.
            let path = std::path::absolute(&path)?;
            let project: Project = client.call(PROJECT_ADD, &ProjectAddParams { path }).await?;
            if json {
                write_line!("{}", serde_json::to_string(&project)?)?;
            } else {
                write_line!("{}", output::project_line(&project))?;
            }
        }
        ProjectCommand::Ls => {
            let result: serde_json::Value =
                client.call(PROJECT_LIST, &serde_json::json!({})).await?;
            if json {
                write_line!("{result}")?;
            } else {
                let projects: Vec<Project> = serde_json::from_value(result["projects"].clone())?;
                for project in &projects {
                    write_line!("{}", output::project_line(project))?;
                }
            }
        }
        ProjectCommand::Rm { id } => {
            let _: serde_json::Value = client
                .call(PROJECT_REMOVE, &ProjectRemoveParams { id: id.clone() })
                .await?;
            if json {
                write_line!("{}", serde_json::json!({ "removed": id }))?;
            } else {
                write_line!("removed {id}")?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
