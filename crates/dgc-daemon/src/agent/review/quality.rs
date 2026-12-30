//! Read-only evidence from the existing review boundaries. Findings are private
//! annotations. They never start a session, send feedback or change a verdict.
use super::*;
use dgc_protocol::model::Agent;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

fn paths(diff: &Diff) -> BTreeSet<&str> {
    Section::ALL
        .into_iter()
        .flat_map(|section| diff.lines(section))
        .collect()
}

/// Best effort, independent of provider success. Never retain patch text.
/// Limit checkout work on the actor path, including file selection.
pub(in crate::agent) async fn turn_snapshot(ws: &Workspace, enabled: bool) -> Option<TurnSnapshot> {
    tokio::time::timeout(Duration::from_millis(750), async {
        if !ws.path.join(".git").exists() {
            return None;
        }
        let mut diff = diff::capture(ws, ws.base_ref.as_deref().unwrap_or("HEAD"), false)
            .await
            .ok()?;
        let mut incomplete = diff.snapshot.is_none();
        let mut files = Vec::new();
        if diff::select_files(ws, &mut diff, None).await.is_err() {
            incomplete = true;
        } else {
            // Escaping can expand control characters six-fold on the wire.
            let mut remaining = 12 * 1024usize;
            for path in paths(&diff) {
                let bytes = serde_json::to_vec(path).ok()?.len() + 1;
                let Some(room) = remaining.checked_sub(bytes) else {
                    incomplete = true;
                    break;
                };
                remaining = room;
                files.push(path.to_owned());
            }
        }
        let checkpoint = if incomplete {
            None
        } else if diff.staged.is_empty() && diff.unstaged.is_empty() && diff.untracked.is_empty() {
            Some(diff.head.clone())
        } else if enabled {
            tokio::time::timeout(Duration::from_millis(400), checkpoint(ws, &diff, None))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        Some(TurnSnapshot {
            checkpoint,
            base: diff.base,
            head: diff.head,
            snapshot: diff.snapshot,
            files,
            incomplete,
        })
    })
    .await
    .ok()
    .flatten()
}

// No checkout, branch, stash or real index updates. Capture only when explicitly
// requested on a managed development run. An absent checkpoint is never HEAD.
pub(in crate::agent) async fn checkpoint(
    ws: &Workspace,
    diff: &Diff,
    resolution: Option<(&[String], &[&str])>,
) -> Option<String> {
    use crate::handoff::{capture_git, capture_index};
    use std::os::unix::fs::PermissionsExt;
    let root = &ws.path;
    // Start empty, so a staged removal followed by an ignore rule cannot
    // make a private local copy tracked again. Decline ambiguous checkouts.
    let flags = capture_git(root, "ls-files", &["-v", "--stage", "-z"], 1024 * 1024 + 1)
        .await
        .ok()?;
    if flags.len() > 1024 * 1024
        || flags.split(|b| *b == 0).any(|entry| {
            !entry.is_empty() && (!entry.starts_with(b"H ") || entry.starts_with(b"H 160000 "))
        })
    {
        return None;
    }
    if !capture_git(
        root,
        "ls-files",
        &["--cached", "--ignored", "--exclude-standard", "-z"],
        1,
    )
    .await
    .ok()?
    .is_empty()
    {
        return None;
    }
    let tmp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .ok()?;
    let index = tmp.path().join("index");
    let idx = Some(index.as_path());
    if let Some((files, _)) = resolution {
        // Never stage unrelated content, even in the temporary index.
        capture_index(root, idx, "read-tree", &[&diff.head], 1)
            .await
            .ok()?;
        let paths: Vec<_> = files.iter().map(|f| format!(":(literal){f}")).collect();
        let mut args = vec!["--update", "--"];
        args.extend(paths.iter().map(String::as_str));
        capture_index(root, idx, "add", &args, 1).await.ok()?;
    } else {
        capture_index(root, idx, "read-tree", &["--empty"], 1)
            .await
            .ok()?;
        capture_index(root, idx, "add", &["--all", "--", "."], 1)
            .await
            .ok()?;
    }
    let modes = capture_index(
        root,
        idx,
        "ls-files",
        &["--stage", "-z"],
        2 * 1024 * 1024 + 1,
    )
    .await
    .ok()?;
    if modes.len() > 2 * 1024 * 1024
        || modes
            .split(|b| *b == 0)
            .any(|entry| entry.starts_with(b"160000 "))
    {
        return None;
    }
    let oid = |bytes: Vec<u8>| {
        let id = String::from_utf8(bytes).ok()?.trim().to_owned();
        (id.len() == diff.head.len() && id.bytes().all(|c| c.is_ascii_hexdigit())).then_some(id)
    };
    let tree = oid(capture_index(root, idx, "write-tree", &[], 128)
        .await
        .ok()?)?;
    let mut args = vec![tree.as_str()];
    if let Some((_, parents)) = resolution {
        // Keep the scratch commit containing markers out of the final history.
        for parent in parents {
            args.extend(["-p", *parent]);
        }
        args.extend(["-m", "dgc workflow resolution"]);
    } else {
        args.extend(["-p", &diff.head, "-m", "dgc development checkpoint"]);
    }
    let commit = oid(capture_index(root, idx, "commit-tree", &args, 128)
        .await
        .ok()?)?;
    capture_index(
        root,
        idx,
        "diff",
        &["--quiet", "--no-ext-diff", "--no-textconv", &commit, "--"],
        1,
    )
    .await
    .ok()?;
    let current = diff::capture(ws, &diff.base, false).await.ok()?;
    (current.snapshot == diff.snapshot).then_some(commit)
}

impl Runs {
    pub(in crate::agent) fn turn_list(
        &self,
        p: AgentIdParams,
    ) -> Result<Vec<TurnChange>, RpcError> {
        self.agents.get(&p.id)?;
        self.agents
            .shared
            .store
            .turn_changes(&p.id)
            .map_err(|_| invalid("turn history unavailable"))
    }

    pub(in crate::agent) async fn review_note(&self, p: ReviewNote) -> Result<Finding, RpcError> {
        // Serialize read-modify-write with other annotations and run mutations.
        let _admission = self.admission.lock().await;
        let id = match &p {
            ReviewNote::Add { agent_id, .. } | ReviewNote::Resolve { agent_id, .. } => {
                agent_id.clone()
            }
        };
        let gate = self
            .agents
            .workspace_start_gate(&self.agents.get(&id)?.workspace_id);
        let _starts = gate.write().await;
        let store = &self.agents.shared.store;
        let mut entries = store
            .findings(&id)
            .map_err(|_| invalid("findings unavailable"))?;
        let finding = match p {
            ReviewNote::Add { snapshot, text, .. } => {
                if text.trim().is_empty() || text.len() > 1024 || entries.len() >= 64 {
                    return Err(invalid(
                        "expected nonempty text up to 1024 bytes and at most 64 findings",
                    ));
                }
                let (_, (_, attempt), _) = self.checked(&id, &snapshot).await?;
                let finding = Finding {
                    number: entries.len() + 1,
                    turn_id: attempt.turn_id,
                    snapshot,
                    text,
                    resolved: false,
                };
                entries.push(finding.clone());
                finding
            }
            ReviewNote::Resolve {
                number, resolved, ..
            } => {
                let finding = entries
                    .iter_mut()
                    .find(|entry| entry.number == number)
                    .ok_or_else(|| invalid("finding not found"))?;
                finding.resolved = resolved;
                finding.clone()
            }
        };
        store
            .put_findings(&id, &entries)
            .map_err(|_| invalid("could not save findings"))?;
        Ok(finding)
    }

    fn review_candidates(&self) -> Result<Vec<Agent>, RpcError> {
        let mut agents = self
            .agents
            .shared
            .store
            .list_agents()
            .map_err(|_| invalid("review list unavailable"))?;
        agents.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(agents)
    }

    pub(in crate::agent) async fn review_status(
        &self,
        p: AgentIdParams,
    ) -> Result<ReviewStatus, RpcError> {
        let agents = self.review_candidates()?;
        self.quality(&p.id, &agents, false)
            .await
            .map(|(status, _)| status)
    }

    async fn quality(
        &self,
        id: &AgentId,
        agents: &[Agent],
        compact: bool,
    ) -> Result<(ReviewStatus, Option<Vec<String>>), RpcError> {
        let review = self
            .review(DiffQuery {
                target: id.to_string(),
                base: None,
                stat: false,
                files: compact,
                file: None,
                page: 1,
                snapshot: None,
            })
            .await?;
        let turn_id = review.turn_id.ok_or_else(|| invalid("not a run agent"))?;
        let store = &self.agents.shared.store;
        let findings = store
            .findings(id)
            .map_err(|_| invalid("findings unavailable"))?;
        let (latest_turn, latest_outcome) = self
            .latest_result(id)
            .map_or((None, None), |(id, o)| (Some(id), o));
        let mut reviews = Vec::new();
        let mut reviews_incomplete = false;
        let mut reviews_truncated = false;
        // Workspaces can contain unrelated agents. Only an explicit persisted
        // link to this exact attempt identifies an independent reviewer.
        for agent in agents
            .iter()
            .filter(|a| a.workspace_id == review.diff.workspace_id)
        {
            let link = match store.review_link(&agent.id) {
                Ok(Some(link)) if link.target_id == *id && link.target_turn_id == turn_id => link,
                Ok(_) => continue,
                Err(_) => {
                    reviews_incomplete = true;
                    continue;
                }
            };
            if reviews.len() >= if compact { 1 } else { 16 } {
                reviews_truncated = true;
                break;
            }
            let matches = review.diff.snapshot.as_ref() == Some(&link.snapshot)
                && latest_turn.as_ref() == Some(link.reviewed_turn.as_ref().unwrap_or(&turn_id));
            match self.independent(agent, &link, matches, if compact { 512 } else { 4096 }) {
                Ok(row) => reviews.push(row),
                Err(_) => reviews_incomplete = true,
            }
        }
        let pinned = store
            .latest_review(id)
            .map_err(|_| invalid("latest review unavailable"))?;
        match (pinned, reviews.first()) {
            (None, None) => {}
            (Some((reviewer, turn)), Some(row))
                if row.agent_id == reviewer && row.reviewer_turn_id == turn => {}
            _ => reviews_incomplete = true,
        }
        let paths = (compact && review.diff.snapshot.is_some() && review.diff.pages == 1)
            .then(|| paths(&review.diff).into_iter().map(str::to_owned).collect());
        let mut report = review.model_report;
        if compact && let Some(text) = &mut report {
            text.truncate(text.floor_char_boundary(512));
        }
        Ok((
            ReviewStatus {
                latest_turn,
                latest_outcome,
                agent_id: id.clone(),
                turn_id,
                snapshot: review.diff.snapshot,
                outcome: review.outcome,
                model_report: report,
                reviews,
                reviews_incomplete,
                reviews_truncated,
                open_findings: findings.iter().filter(|entry| !entry.resolved).count(),
                findings: (!compact).then_some(findings),
                checks: review.checks,
            },
            paths,
        ))
    }

    pub(in crate::agent) async fn compare(&self, id: RunId) -> Result<RunComparison, RpcError> {
        let run = self
            .page(Some(id.clone()), false)?
            .run
            .ok_or_else(|| invalid("run not found"))?;
        let agents = self.review_candidates()?;
        let mut overlaps = BTreeMap::<String, Vec<_>>::new();
        let mut tasks = Vec::new();
        let mut incomplete = false;
        for task in run.tasks {
            let attempt = task
                .attempts
                .last()
                .ok_or_else(|| invalid("missing attempt"))?;
            let agent_id = attempt.attempt.agent_id.clone();
            let (report, files) = match self.quality(&agent_id, &agents, true).await {
                Ok((result, files)) => (Some(result), files),
                Err(_) => (None, None),
            };
            let files_available = files.is_some();
            if let Some(paths) = files {
                for path in paths {
                    overlaps.entry(path).or_default().push(task.id.clone());
                }
            } else {
                incomplete = true;
            }
            tasks.push(ComparisonRow {
                task_id: task.id,
                agent_id,
                status: attempt.status,
                report,
                files_available,
            });
        }
        let mut room = 128 * 1024usize;
        overlaps.retain(|path, tasks| {
            if tasks.len() < 2 {
                return false;
            }
            let size = serde_json::to_vec(&(path, &*tasks)).map_or(usize::MAX, |v| v.len());
            if let Some(left) = room.checked_sub(size) {
                room = left;
                true
            } else {
                incomplete = true;
                false
            }
        });
        Ok(RunComparison {
            id,
            tasks,
            overlaps,
            incomplete,
        })
    }
}
