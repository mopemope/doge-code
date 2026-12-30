//! Explicit project configuration. No discovery or auto-execution in checkouts.
use super::{CliResult, connect, dev::display, health};
use dgc_client::Client;
use dgc_protocol::{
    ids::{ProjectId, RunId, TaskId},
    methods::{RUN_LIST, RUN_RETENTION, RUN_START},
    model::ProviderKind,
    run::{AttemptStatus, RunPage, RunView},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    process::ExitCode,
};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Search task titles, IDs and workflow names.
    Search {
        file: PathBuf,
        text: String,
        #[arg(long)]
        history: bool,
    },
    /// Goal progress, token budget and outstanding attention.
    Board { file: PathBuf },
    /// Exit 5 if there is anything to investigate.
    Notify { file: PathBuf },
    /// Inspect a template or start it at a fixed commit.
    Start {
        file: PathBuf,
        name: String,
        #[arg(long)]
        base: String,
        #[arg(long)]
        request_id: String,
        #[arg(long)]
        approve: Option<String>,
    },
    /// Preview or compact up to 100 old archived runs and their checks.
    Retain {
        file: PathBuf,
        #[arg(long)]
        approve: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    project: ProjectId,
    output_budget: Option<u64>,
    retention_days: Option<u32>,
    #[serde(default)]
    goals: BTreeMap<String, Vec<TaskId>>,
    #[serde(default)]
    templates: BTreeMap<String, Template>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Template {
    provider: ProviderKind,
    prompt: String,
    checks: Vec<String>,
}

async fn runs(c: &mut Client, project: &ProjectId) -> CliResult<Vec<RunView>> {
    let mut cursor = None::<RunId>;
    let mut rows = vec![];
    loop {
        let page: RunPage = c.call(RUN_LIST, &json!({"id":cursor,"batch":true})).await?;
        rows.extend(
            page.run
                .into_iter()
                .chain(page.more)
                .filter(|r| r.origin.project_id == *project),
        );
        if page
            .older
            .as_ref()
            .zip(cursor.as_ref())
            .is_some_and(|(next, prev)| next >= prev)
        {
            return Err("unexpected run cursor".into());
        }
        cursor = page.older;
        if cursor.is_none() {
            return Ok(rows);
        }
    }
}

fn matches_query(title: &str, id: &str, run: &str, flow: Option<&str>, query: &str) -> bool {
    [title, id, run, flow.unwrap_or_default()]
        .iter()
        .any(|s| s.to_lowercase().contains(query))
}

fn expects_agent(status: AttemptStatus) -> bool {
    !matches!(status, AttemptStatus::Queued | AttemptStatus::Starting)
}
fn task_state(
    status: AttemptStatus,
    slot: Option<dgc_protocol::run::Slot>,
    outcome: Option<dgc_protocol::event::TurnOutcome>,
    search: bool,
) -> &'static str {
    use dgc_protocol::{event::TurnOutcome, run::Slot};
    match (status, slot, outcome) {
        (_, Some(Slot::StopUnconfirmed), _) => "stop_unconfirmed",
        (AttemptStatus::Succeeded, Some(_), _) => "follow_up",
        (AttemptStatus::Succeeded, None, Some(TurnOutcome::Failed)) => "failed",
        (AttemptStatus::Succeeded, None, Some(TurnOutcome::Interrupted)) => "interrupted",
        (AttemptStatus::Succeeded, None, Some(TurnOutcome::Succeeded)) => "succeeded",
        (AttemptStatus::Succeeded, None, _) if search => "attempt_succeeded",
        (AttemptStatus::Succeeded, None, _) => "unknown",
        _ => status.label(),
    }
}

async fn report(c: &mut Client, settings: &Settings, cmd: &Command) -> CliResult<Value> {
    let mut cold = BTreeMap::<String, usize>::new();
    let mut after = None::<RunId>;
    loop {
        let mut index: Value = c
            .call(
                RUN_RETENTION,
                &json!({"project":settings.project,"after":after}),
            )
            .await?;
        cold.extend(serde_json::from_value::<BTreeMap<String, usize>>(
            index["archived"].take(),
        )?);
        let Some(next) = serde_json::from_value::<Option<RunId>>(index["next"].take())? else {
            break;
        };
        if after.as_ref().is_some_and(|prev| prev >= &next) {
            return Err("archive cursor did not advance".into());
        }
        after = Some(next);
    }
    let rows = runs(c, &settings.project).await?;
    let mut tasks = vec![];
    let mut issues = vec![];
    let mut states = BTreeMap::new();
    let mut verified = HashSet::new();
    let mut workspaces = HashSet::new();
    let mut attempts = HashSet::new();
    let search = if let Command::Search { text, history, .. } = cmd {
        Some((text.to_lowercase(), *history))
    } else {
        None
    };
    let (usage, outcomes) = if search.is_none() {
        for task in rows.iter().flat_map(|r| &r.tasks) {
            workspaces.insert(task.workspace_id.clone());
            attempts.extend(
                task.attempts
                    .iter()
                    .filter(|a| expects_agent(a.status))
                    .map(|a| a.attempt.agent_id.clone()),
            );
        }
        health::dashboard(c, &workspaces, &attempts).await?
    } else {
        Default::default()
    };
    for run in &rows {
        let archived = cold.contains_key(run.id.as_str());
        for task in &run.tasks {
            let a = task.attempts.last().ok_or("missing attempt")?;
            let state = task_state(
                a.status,
                task.slot,
                outcomes.get(&a.attempt.agent_id).copied(),
                search.is_some(),
            );
            states.insert(task.id.as_str(), state);
            if search.is_none() && !archived && state == "succeeded" && super::dev::development(run)
            {
                let status = super::dev::inspect(c, run, task)
                    .await
                    .ok()
                    .map(|s| s.0)
                    .unwrap_or_default();
                if status["complete"] == true {
                    verified.insert(task.id.as_str());
                } else if status["state"] != "running" {
                    issues.push(json!({"task":task.id,"agent":a.attempt.agent_id,"reason":status["state"].as_str().unwrap_or("unavailable")}));
                }
            }
            if let Some((text, history)) = &search {
                if (!archived || *history)
                    && matches_query(
                        &task.title,
                        task.id.as_str(),
                        run.id.as_str(),
                        run.workflow.as_deref(),
                        text,
                    )
                {
                    tasks.push(json!({"run":run.id,"task":task.id,"title":task.title,"workflow":run.workflow,"state":state,"agent":a.attempt.agent_id,"archived":archived,"archived_checks":cold.get(run.id.as_str())}));
                }
                continue;
            }
            if !archived
                && (matches!(
                    state,
                    "failed" | "interrupted" | "unknown" | "stop_unconfirmed"
                ) || matches!(
                    a.status,
                    AttemptStatus::WaitingPermission | AttemptStatus::NeedsReview
                ))
            {
                issues.push(json!({"task":task.id,"agent":a.attempt.agent_id,"reason":state}))
            }
        }
    }
    if search.is_some() {
        return Ok(json!({"project":settings.project,"tasks":tasks}));
    }
    let mut goals = vec![];
    for (name, items) in &settings.goals {
        let mut succeeded = 0;
        let mut members = vec![];
        for id in items {
            let state = states.get(id.as_str()).copied().unwrap_or("missing");
            if state == "succeeded" {
                succeeded += 1
            }
            if state == "missing" {
                issues.push(json!({"task":id,"goal":name,"reason":"missing"}))
            }
            members.push(json!({"task":id,"state":state}));
        }
        goals
            .push(json!({"name":name,"succeeded":succeeded,"verified":items.iter().filter(|id|verified.contains(id.as_str())).count(),"total":members.len(),"tasks":members}));
    }

    for id in usage["waiting_permission"].as_array().into_iter().flatten() {
        if !issues.iter().any(|v| v["agent"] == *id) {
            issues.push(json!({"agent":id,"reason":"waiting_permission"}))
        }
    }
    let missing = usage["agents_with_incomplete_history"] != 0
        || usage["missing_attempts"] != 0
        || usage["output_tokens"]["unknown_turns"] != 0;
    let budget = match (
        settings.output_budget,
        usage["output_tokens"]["observed"].as_u64(),
    ) {
        (None, _) => "unset",
        (Some(limit), Some(used)) if used >= limit => "exhausted",
        _ if missing => "unknown",
        (_, None) if !attempts.is_empty() => "unknown",
        _ => "within_budget",
    };
    if matches!(budget, "exhausted" | "unknown") {
        issues.push(json!({"reason":format!("budget_{budget}")}))
    }
    if matches!(cmd, Command::Notify { .. }) {
        return Ok(json!({"project":settings.project,"attention":issues}));
    }
    Ok(
        json!({"project":settings.project,"runs":rows.len(),"archived":cold.len(),"goals":goals,"usage":usage,"output_budget":settings.output_budget,"budget":budget,"attention":issues}),
    )
}

pub async fn run(cmd: Command, json: bool) -> CliResult<ExitCode> {
    let path = match &cmd {
        Command::Search { file, .. }
        | Command::Board { file }
        | Command::Notify { file }
        | Command::Start { file, .. }
        | Command::Retain { file, .. } => file,
    };
    let settings: Settings =
        toml::from_str(&std::fs::read_to_string(path)?).map_err(|_| "invalid project settings")?;
    if settings
        .goals
        .values()
        .any(|ids| ids.is_empty() || ids.iter().collect::<HashSet<_>>().len() != ids.len())
    {
        return Err("goals need distinct task IDs".into());
    }
    let mut c = connect().await?;
    let result = match &cmd {
        Command::Start {
            name,
            base,
            request_id,
            approve,
            ..
        } => {
            let t = settings.templates.get(name).ok_or("unknown template")?;
            if !matches!(base.len(), 40 | 64)
                || !base.bytes().all(|b| b.is_ascii_hexdigit())
                || t.prompt.trim().is_empty()
                || t.checks.is_empty()
            {
                return Err("need a commit SHA, prompt and checks".into());
            }
            let request = json!({"project_id":settings.project,"base":base,"provider":t.provider,"tasks":[t.prompt],"request_id":request_id,"development":{"checks":t.checks,"plan":false}});
            let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&request)?));
            match approve {
                Some(hash) if hash == &digest => c.call(RUN_START, &request).await?,
                Some(_) => return Err("template preview changed".into()),
                None => json!({"request":request,"digest":digest}),
            }
        }
        Command::Retain { approve, .. } => {
            let days = settings.retention_days.ok_or("set retention_days first")?;
            let keep: Vec<_> = settings.goals.values().flatten().collect();
            c.call(
                RUN_RETENTION,
                &json!({"project":settings.project,"days":days,"keep":keep,"approve":approve}),
            )
            .await?
        }
        _ => report(&mut c, &settings, &cmd).await?,
    };
    display(&result, json)?;
    Ok(ExitCode::from(
        if matches!(cmd, Command::Notify { .. })
            && result["attention"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        {
            5
        } else {
            0
        },
    ))
}

#[test]
fn m22_accounting_distinguishes_reservations_from_unknown_stop() {
    use dgc_protocol::run::Slot;
    assert!(!expects_agent(AttemptStatus::Queued));
    assert!(expects_agent(AttemptStatus::Running));
    assert_eq!(
        task_state(
            AttemptStatus::Stopping,
            Some(Slot::StopUnconfirmed),
            None,
            false
        ),
        "stop_unconfirmed"
    );
    assert_eq!(
        task_state(
            AttemptStatus::Succeeded,
            None,
            Some(dgc_protocol::event::TurnOutcome::Failed),
            false
        ),
        "failed"
    );
}
