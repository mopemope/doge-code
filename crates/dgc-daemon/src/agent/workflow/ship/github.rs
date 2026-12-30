//! Bounded local CLI calls. gh owns authentication. Never persist process
//! output or forward logs, remote comments or commands to the provider.
use super::*;
use crate::process::ChildProcess;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;

const QUERY: &str = r#"query($owner:String!,$name:String!,$branch:String!,$source:String!,$base:String!) {
 repository(owner:$owner,name:$name) {
 nameWithOwner
 head:ref(qualifiedName:$source){target{oid}}
 base:ref(qualifiedName:$base){target{oid}}
 pullRequests(headRefName:$branch,first:2,states:[OPEN,CLOSED,MERGED]) {
 nodes {number state headRefName headRefOid headRepository{nameWithOwner} baseRefName baseRefOid reviewDecision isDraft mergeStateStatus mergeCommit{oid}
 reviewThreads(first:50){pageInfo{hasNextPage} nodes{isResolved}}
 commits(last:1){nodes{commit{oid statusCheckRollup{state contexts(first:100){pageInfo{hasNextPage} nodes{__typename ... on CheckRun {name status conclusion checkSuite {branch{name} matchingPullRequests(first:20){nodes{number}} app{slug} workflowRun {event databaseId workflow{name}}}} ... on StatusContext {context state}}}}}}}
 }
 }
 }
}"#;
pub(super) struct Remote<'a> {
    pub path: &'a Path,
    pub repo: String,
    pub base: String,
    pub branch: String,
}
// `runs` and `jobs` stay null unless the rollup is ready to act on. `jobs`
// belong to the latest attempt of the required run.
pub(super) struct Snapshot {
    repo: Value,
    runs: Value,
    jobs: Value,
}
// Keep only the fields used here. Full rows can exceed the output limit.
const RUNS: &str = "{total_count,workflow_runs:[.workflow_runs[]|{id,workflow_id,run_attempt,name,event,status,conclusion,head_branch,head_sha,head_repository:{full_name:.head_repository.full_name}}]}";
const JOBS: &str = "{total_count,jobs:[.jobs[]|{run_id,head_sha,name,status,conclusion}]}";
pub(super) fn sha(v: &Value) -> Result<&str, RpcError> {
    v.as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("invalid delivery SHA"))
}

async fn exec(program: &str, path: &Path, args: &[&str]) -> Result<String, ()> {
    exec_within(program, path, args, Duration::from_secs(20)).await
}

async fn exec_within(
    program: &str,
    path: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<String, ()> {
    let command = crate::workspace::local_command(program, path).configure(|cmd| {
        cmd.args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
    });
    let mut child = ChildProcess::spawn_command(command).map_err(|_| ())?;
    let stdout = child.take_stdout().ok_or(())?;
    let result = tokio::time::timeout(limit, async {
        let mut out = String::new();
        const LIMIT: u64 = 512 * 1024;
        stdout
            .take(LIMIT + 1)
            .read_to_string(&mut out)
            .await
            .map_err(|_| ())?;
        if out.len() as u64 > LIMIT || !child.wait().await.map_err(|_| ())?.success() {
            return Err(());
        }
        Ok::<String, ()>(out)
    })
    .await
    .unwrap_or(Err(()));
    if result.is_err() {
        // Stop the group, not only git or gh. A pre-push hook or a transport
        // must not keep running after the delivery has given up on it.
        let _ = child.terminate(Duration::from_secs(2)).await;
    }
    result
}

impl Remote<'_> {
    async fn api(&self, args: &[&str]) -> Result<Value, ()> {
        let mut argv = vec!["api", "--hostname", "github.com"];
        argv.extend_from_slice(args);
        let raw = exec("gh", Path::new("/"), &argv).await?;
        let reply: Value = serde_json::from_str(&raw).map_err(|_| ())?;
        if !reply["errors"].is_null() {
            return Err(());
        }
        Ok(reply)
    }

    pub(super) async fn read(
        &self,
        base: &str,
        head: &str,
        delivery: &Delivery,
    ) -> Result<Snapshot, ()> {
        let (owner, name) = self.repo.split_once('/').ok_or(())?;
        let mut v = self
            .api(&[
                "graphql",
                "-f",
                &format!("query={QUERY}"),
                "-f",
                &format!("owner={owner}"),
                "-f",
                &format!("name={name}"),
                "-f",
                &format!("branch={}", self.branch),
                "-f",
                &format!("source=refs/heads/{}", self.branch),
                "-f",
                &format!("base=refs/heads/{}", self.base),
            ])
            .await?;
        let data = v.pointer_mut("/data/repository").ok_or(())?.take();
        let mut snapshot = Snapshot {
            repo: data,
            runs: Value::Null,
            jobs: Value::Null,
        };
        // A failed supplementary request must never discard an observed
        // change of repository, PR or refs. Return that evidence directly.
        if !matches!(delivery.stage, Stage::Watching | Stage::Passing) || !snapshot.same_base(base)
        {
            return Ok(snapshot);
        }
        let Ok((Some(branch), Some(pr))) = snapshot.current(self, base, delivery.pr) else {
            return Ok(snapshot);
        };
        // The rollup can still show an earlier run while a new one has
        // no jobs yet. Check the run list separately before acting on it.
        if branch == head
            && pr["state"] == "OPEN"
            && pr["headRefOid"] == head
            && matches!(
                checks(pr, &delivery.target, head),
                Checks::Pass | Checks::Failed(_)
            )
        {
            let runs = self
                .api(&[
                    &format!(
                        "repos/{}/actions/runs?head_sha={head}&per_page=100",
                        self.repo
                    ),
                    "--jq",
                    RUNS,
                ])
                .await?;
            let pr = pr.clone();
            snapshot.runs = runs;
            let required = snapshot
                .required_run(&pr, &delivery.target, head)
                .map(|run| (run.id, run.attempt));
            if let Ok((id, attempt)) = required {
                snapshot.jobs = self
                    .api(&[
                        &format!(
                            "repos/{}/actions/runs/{id}/attempts/{attempt}/jobs?per_page=100",
                            self.repo
                        ),
                        "--jq",
                        JOBS,
                    ])
                    .await?;
            }
        }
        Ok(snapshot)
    }

    async fn direct_transport(&self) -> bool {
        // A named remote with an explicit pushurl can ignore pushInsteadOf
        // even though passing that same URL to git push would rewrite it.
        // The sentinel distinguishes zero rewrite keys from config errors.
        exec(
            "git",
            self.path,
            &[
                "-c",
                "dgc.sentinel=true",
                "config",
                "--name-only",
                "--get-regexp",
                r"^(dgc\.sentinel|url\..*\.(insteadof|pushinsteadof))$",
            ],
        )
        .await
        .is_ok_and(|s| s == "dgc.sentinel\n")
    }

    pub(super) async fn preflight(&self, parent: &str, head: &str) -> Option<String> {
        if !self.direct_transport().await {
            return None;
        }
        let Ok(url) = exec(
            "git",
            self.path,
            &["remote", "get-url", "--push", "--all", "origin"],
        )
        .await
        else {
            return None;
        };
        let url = url.strip_suffix('\n').unwrap_or(&url);
        if ![
            "https://github.com/",
            "git@github.com:",
            "ssh://git@github.com/",
        ]
        .iter()
        .any(|prefix| {
            url == format!("{prefix}{}", self.repo) || url == format!("{prefix}{}.git", self.repo)
        }) {
            return None;
        }
        self.publishable(parent, head).await.then(|| url.to_owned())
    }

    // Require a real descendant and keep the CI configuration outside the
    // automated publication and repair scope. A push publishes every commit,
    // so an edit that a later commit reverts counts too. Full history also
    // follows merged sides whose final tree matches the other parent.
    async fn publishable(&self, parent: &str, head: &str) -> bool {
        exec(
            "git",
            self.path,
            &["merge-base", "--is-ancestor", parent, head],
        )
        .await
        .is_ok()
            && exec(
                "git",
                self.path,
                &[
                    "diff",
                    "--quiet",
                    "--no-ext-diff",
                    parent,
                    head,
                    "--",
                    ".github/workflows",
                    ".github/actions",
                ],
            )
            .await
            .is_ok()
            && exec(
                "git",
                self.path,
                &[
                    "rev-list",
                    "--full-history",
                    "--max-count=1",
                    &format!("{parent}..{head}"),
                    "--",
                    ".github/workflows",
                    ".github/actions",
                ],
            )
            .await
            .is_ok_and(|commits| commits.is_empty())
    }

    pub(super) async fn push(&self, head: &str, url: &str, expected: Option<&str>) -> bool {
        self.direct_transport().await && self.push_ref(head, url, expected).await
    }

    // The lease makes the remote compare against the observed SHA, or against
    // absence for a new branch. Preflight already required `head` to descend
    // from that SHA, so a matching lease never rewrites history.
    async fn push_ref(&self, head: &str, url: &str, expected: Option<&str>) -> bool {
        exec(
            "git",
            self.path,
            &[
                "-c",
                "remote.origin.mirror=false",
                "push",
                "--no-follow-tags",
                "--recurse-submodules=no",
                &format!(
                    "--force-with-lease=refs/heads/{}:{}",
                    self.branch,
                    expected.unwrap_or_default()
                ),
                url,
                &format!("{head}:refs/heads/{}", self.branch),
            ],
        )
        .await
        .is_ok()
    }
    pub(super) async fn create(&self, t: &Target) -> Result<u64, ()> {
        self.api(&[
            &format!("repos/{}/pulls", self.repo),
            "--method",
            "POST",
            "-f",
            &format!("head={}", self.branch),
            "-f",
            &format!("base={}", self.base),
            "-f",
            &format!("title={}", t.title),
            "-f",
            &format!("body={}", t.body),
        ])
        .await?["number"]
            .as_u64()
            .ok_or(())
    }
    pub(super) async fn merge(&self, pr: u64, head: &str) -> bool {
        self.api(&[
            &format!("repos/{}/pulls/{pr}/merge", self.repo),
            "--method",
            "PUT",
            "-f",
            "merge_method=merge",
            "-f",
            &format!("sha={head}"),
        ])
        .await
        .is_ok_and(|v| v["merged"] == true)
    }
}
struct RequiredRun<'a> {
    id: u64,
    attempt: u64,
    conclusion: &'a Value,
    others_passed: bool,
}
impl Snapshot {
    pub(super) fn same_base(&self, base: &str) -> bool {
        self.repo["base"]["target"]["oid"] == base
    }
    pub(super) fn current(
        &self,
        r: &Remote<'_>,
        base: &str,
        number: Option<u64>,
    ) -> Result<(Option<&str>, Option<&Value>), ()> {
        let repo = &self.repo;
        if repo["nameWithOwner"] != r.repo {
            return Err(());
        }
        let head = match repo.get("head").ok_or(())? {
            Value::Null => None,
            v => Some(sha(&v["target"]["oid"]).map_err(|_| ())?),
        };
        let rows = repo["pullRequests"]["nodes"].as_array().ok_or(())?;
        match &rows[..] {
            [] if number.is_none() => Ok((head, None)),
            [p] if p["headRepository"]["nameWithOwner"] == r.repo
                && p["headRefName"] == r.branch
                && p["baseRefName"] == r.base
                && p["baseRefOid"] == base
                && p["number"]
                    .as_u64()
                    .is_some_and(|n| n > 0 && number.is_none_or(|expected| n == expected)) =>
            {
                Ok((head, Some(p)))
            }
            _ => Err(()),
        }
    }
    /// The last read before a merge. An observed change of the target is an
    /// error that needs a new request, unlike checks that are still running.
    pub(super) fn recheck(
        &self,
        r: &Remote<'_>,
        base: &str,
        number: u64,
        head: &str,
        target: &Target,
    ) -> Result<Checks, &'static str> {
        let Ok((ref_head, Some(p))) = self.current(r, base, Some(number)) else {
            return Err("remote_changed");
        };
        if p["state"] == "MERGED" && p["headRefOid"] == head {
            // Merged by someone else. The next poll records the receipt.
            return Ok(Checks::Wait);
        }
        if !self.same_base(base) {
            return Err("base_changed");
        }
        if ref_head != Some(head) || p["headRefOid"] != head || p["state"] != "OPEN" {
            return Err("remote_changed");
        }
        Ok(self.checked(p, target, head))
    }

    // The latest completed run of the required workflow. Every other workflow
    // on this branch and SHA must have finished too, because a queued run can
    // still be absent from the check rollup.
    fn required_run(
        &self,
        p: &Value,
        target: &Target,
        head: &str,
    ) -> Result<RequiredRun<'_>, Checks> {
        let runs = complete(&self.runs, "workflow_runs").ok_or(Checks::Blocked)?;
        let mut latest = std::collections::BTreeMap::new();
        for run in runs {
            if run["head_branch"] != p["headRefName"] {
                continue;
            }
            if run["head_sha"] != head || run["head_repository"]["full_name"] != target.repo {
                return Err(Checks::Blocked);
            }
            let (Some(id), Some(workflow), Some(event)) = (
                run["id"].as_u64(),
                run["workflow_id"].as_u64(),
                run["event"].as_str(),
            ) else {
                return Err(Checks::Blocked);
            };
            if run["status"] != "completed" {
                return Err(Checks::Wait);
            }
            let entry = latest.entry((workflow, event)).or_insert((id, run));
            if id > entry.0 {
                *entry = (id, run);
            }
        }
        let (id, run) = latest
            .iter()
            .filter(|((_, event), (_, run))| {
                *event == "pull_request" && run["name"] == target.workflow
            })
            .map(|(_, found)| *found)
            .max_by_key(|(id, _)| *id)
            .ok_or(Checks::Wait)?;
        Ok(RequiredRun {
            id,
            attempt: run["run_attempt"].as_u64().ok_or(Checks::Blocked)?,
            conclusion: &run["conclusion"],
            others_passed: latest.values().all(|(other, run)| {
                *other == id || matches!(run["conclusion"].as_str(), Some("success" | "skipped"))
            }),
        })
    }

    pub(super) fn checked(&self, p: &Value, target: &Target, head: &str) -> Checks {
        let result = checks(p, target, head);
        let expected = match &result {
            Checks::Pass => "success",
            Checks::Failed(_) => "failure",
            _ => return result,
        };
        let run = match self.required_run(p, target, head) {
            Ok(found) => found,
            Err(other) => return other,
        };
        // Another failed workflow stops a merge, but not the repair of a
        // required job.
        if *run.conclusion != expected || (result == Checks::Pass && !run.others_passed) {
            return Checks::Wait;
        }
        // A rerun keeps the run ID, so the rollup can still describe an
        // earlier attempt. Only the jobs of the latest attempt count.
        let Some(jobs) = complete(&self.jobs, "jobs") else {
            return Checks::Blocked;
        };
        if jobs
            .iter()
            .any(|j| j["run_id"] != run.id || j["head_sha"] != head)
        {
            return Checks::Blocked;
        }
        let concluded = |name: &str, conclusion: &str| {
            let mut found = jobs.iter().filter(|j| j["name"] == name);
            found
                .next()
                .is_some_and(|j| j["status"] == "completed" && j["conclusion"] == conclusion)
                && found.next().is_none()
        };
        let current = match &result {
            Checks::Failed(job) => concluded(job, "failure"),
            _ => target.jobs.iter().all(|job| concluded(job, "success")),
        };
        // checks() already required every mandatory job to have the
        // same run id and to belong to this PR.
        let rows = &p["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"];
        if current
            && rows.as_array().is_some_and(|jobs| {
                jobs.iter().any(|j| {
                    let suite = &j["checkSuite"];
                    suite["workflowRun"]["databaseId"] == run.id
                        && suite["app"]["slug"] == "github-actions"
                        && suite["workflowRun"]["event"] == "pull_request"
                        && suite["workflowRun"]["workflow"]["name"] == target.workflow
                        && target.jobs.iter().any(|n| j["name"] == *n)
                })
            })
        {
            result
        } else {
            Checks::Wait
        }
    }
}

// A page that omits rows cannot certify anything.
fn complete<'a>(reply: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    let rows = reply[key].as_array()?;
    (reply["total_count"].as_u64() == Some(rows.len() as u64)).then_some(rows)
}

#[derive(Debug, PartialEq)]
pub(super) enum Checks {
    Pass,
    Wait,
    Failed(String),
    Blocked,
}

pub(super) fn checks(p: &Value, target: &Target, head: &str) -> Checks {
    use Checks::*;
    let threads = &p["reviewThreads"];
    if p["reviewDecision"] == "REVIEW_REQUIRED"
        || p["reviewDecision"] == "CHANGES_REQUESTED"
        || threads["nodes"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r["isResolved"] == false))
    {
        // A required job that failed needs a repair whether or not a human
        // has reviewed this commit. Reviews still gate the merge.
        return match ci(p, target, head) {
            Failed(job) if p["isDraft"] == false => Failed(job),
            _ => Wait,
        };
    }
    if p["isDraft"] != false
        || !matches!(p.get("reviewDecision"), Some(Value::Null))
            && p["reviewDecision"] != "APPROVED"
        || threads["pageInfo"]["hasNextPage"] != false
        || !threads["nodes"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["isResolved"] == true))
    {
        return Blocked;
    }
    ci(p, target, head)
}

fn ci(p: &Value, target: &Target, head: &str) -> Checks {
    use Checks::*;
    let commit = &p["commits"]["nodes"][0]["commit"];
    if commit["oid"] != head {
        return Blocked;
    }
    let rollup = &commit["statusCheckRollup"];
    if rollup.is_null() {
        return Wait;
    }
    let contexts = &rollup["contexts"];
    let Some(rows) = contexts["nodes"].as_array() else {
        return Blocked;
    };
    if contexts["pageInfo"]["hasNextPage"] != false {
        return Blocked;
    }
    let mut found = std::collections::HashSet::new();
    let mut failed = None;
    let mut run_id = None;
    let mut pending = false;
    // An unsuccessful result that is no repairable failure of a required job.
    let mut unresolved = false;
    for row in rows {
        match row["__typename"].as_str() {
            Some("StatusContext") => match row["state"].as_str() {
                Some("SUCCESS") => (),
                Some("PENDING" | "EXPECTED") => pending = true,
                Some("FAILURE" | "ERROR") => unresolved = true,
                _ => return Blocked,
            },
            Some("CheckRun") => {
                let suite = &row["checkSuite"];
                let run = &suite["workflowRun"];
                let Some(name) = row["name"].as_str() else {
                    return Blocked;
                };
                let required = target.jobs.iter().any(|job| job == name)
                    && suite["app"]["slug"] == "github-actions"
                    && run["event"] == "pull_request"
                    && run["workflow"]["name"] == target.workflow;
                if required {
                    if suite["branch"]["name"] != p["headRefName"]
                        || !suite["matchingPullRequests"]["nodes"]
                            .as_array()
                            .is_some_and(|prs| prs.iter().any(|item| item["number"] == p["number"]))
                    {
                        return Wait;
                    }
                    let Some(id) = run["databaseId"].as_u64() else {
                        return Blocked;
                    };
                    if !found.insert(name) || run_id.replace(id).is_some_and(|other| other != id) {
                        return Blocked;
                    }
                }
                if row["status"] != "COMPLETED" {
                    pending = true;
                    continue;
                }
                match row["conclusion"].as_str() {
                    Some("SUCCESS") => (),
                    Some("SKIPPED") => unresolved |= required,
                    Some("FAILURE") if required => failed = Some(name.to_owned()),
                    Some(_) => unresolved = true,
                    None => return Blocked,
                }
            }
            _ => return Blocked,
        }
    }
    if pending || found.len() != target.jobs.len() {
        return Wait;
    }
    if let Some(job) = failed {
        return Failed(job);
    }
    if unresolved {
        return Blocked;
    }
    if rollup["state"] != "SUCCESS" {
        return Wait;
    }
    match p["mergeStateStatus"].as_str() {
        Some("CLEAN") => Pass,
        Some("UNKNOWN" | "UNSTABLE" | "BLOCKED") => Wait,
        _ => Blocked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn workflow_ship_rejects_rewritten_push_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = Remote {
            path: tmp.path(),
            repo: "a/b".into(),
            base: "main".into(),
            branch: "topic".into(),
        };
        exec("git", tmp.path(), &["init", "-q"]).await.unwrap();
        exec(
            "git",
            tmp.path(),
            &["config", "remote.origin.pushurl", "git@github.com:a/b.git"],
        )
        .await
        .unwrap();
        exec(
            "git",
            tmp.path(),
            &[
                "config",
                "url.file:///nonexistent.pushInsteadOf",
                "git@github.com:",
            ],
        )
        .await
        .unwrap();
        assert!(!remote.direct_transport().await);
    }

    fn target() -> Target {
        Target {
            repo: "a/b".into(),
            title: "PR".into(),
            body: String::new(),
            workflow: "CI".into(),
            jobs: vec!["Build".into(), "Test".into()],
            merge: true,
        }
    }
    fn pull() -> Value {
        let jobs=["Build","Test"].map(|name|json!({"__typename":"CheckRun","name":name,"status":"COMPLETED","conclusion":"SUCCESS","checkSuite":{"app":{"slug":"github-actions"},"branch":{"name":"topic"},"matchingPullRequests":{"nodes":[{"number":3}]},"workflowRun":{"event":"pull_request","databaseId":1,"workflow":{"name":"CI"}}}}));
        let status =
            json!({"state":"SUCCESS","contexts":{"pageInfo":{"hasNextPage":false},"nodes":jobs}});
        json!({"number":3,"headRefName":"topic","reviewDecision":null,"isDraft":false,"mergeStateStatus":"CLEAN","reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]},"commits":{"nodes":[{"commit":{"oid":"sha","statusCheckRollup":status}}]}})
    }
    fn jobs(p: &mut Value) -> &mut Value {
        &mut p["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"]
    }
    #[test]
    fn workflow_ship_requires_current_complete_ci() {
        use Checks::*;
        assert_eq!(checks(&pull(), &target(), "sha"), Pass);
        assert_eq!(checks(&pull(), &target(), "old"), Blocked);
        for (pointer, value) in [
            ("/branch/name", json!("other")),
            ("/matchingPullRequests/nodes/0/number", json!(2)),
            ("/workflowRun/event", json!("push")),
            ("/workflowRun/databaseId", json!(2)),
            ("/app/slug", json!("other")),
        ] {
            let mut p = pull();
            *jobs(&mut p)[0]["checkSuite"].pointer_mut(pointer).unwrap() = value;
            assert_ne!(checks(&p, &target(), "sha"), Pass);
        }
        let mut p = pull();
        p["reviewDecision"] = json!("REVIEW_REQUIRED");
        assert_eq!(checks(&p, &target(), "sha"), Wait);
        p["reviewDecision"] = json!("APPROVED");
        p["reviewThreads"]["nodes"] = json!([{"isResolved":false}]);
        assert_eq!(checks(&p, &target(), "sha"), Wait);
        p["reviewThreads"]["nodes"][0]["isResolved"] = json!(true);
        assert_eq!(checks(&p, &target(), "sha"), Pass);
        p["reviewThreads"]["pageInfo"]["hasNextPage"] = json!(true);
        assert_eq!(checks(&p, &target(), "sha"), Blocked);
    }
    #[test]
    fn workflow_ship_repairs_failed_prerequisite_but_never_accepts_required_skip() {
        let mut p = pull();
        jobs(&mut p)[1]["conclusion"] = json!("SKIPPED");
        assert_eq!(checks(&p, &target(), "sha"), Checks::Blocked);
        jobs(&mut p)[0]["conclusion"] = json!("FAILURE");
        assert_eq!(checks(&p, &target(), "sha"), Checks::Failed("Build".into()));
    }
    #[test]
    fn workflow_ship_repairs_required_failure_beside_other_failures() {
        let failed = Checks::Failed("Build".into());
        let mut push = jobs(&mut pull())[0].clone();
        push["conclusion"] = json!("FAILURE");
        push["checkSuite"]["workflowRun"]["event"] = json!("push");
        push["checkSuite"]["workflowRun"]["databaseId"] = json!(2);
        let status = json!({"__typename":"StatusContext","context":"external","state":"FAILURE"});
        for other in [push.clone(), status] {
            // Alone it cannot be repaired and never merges.
            let mut p = pull();
            jobs(&mut p).as_array_mut().unwrap().insert(0, other);
            assert_eq!(checks(&p, &target(), "sha"), Checks::Blocked);
            jobs(&mut p)[1]["conclusion"] = json!("FAILURE");
            assert_eq!(checks(&p, &target(), "sha"), failed);
            // A matrix can cancel the remaining required jobs.
            jobs(&mut p)[2]["conclusion"] = json!("CANCELLED");
            assert_eq!(checks(&p, &target(), "sha"), failed);
            jobs(&mut p)[2]["status"] = json!("IN_PROGRESS");
            assert_eq!(checks(&p, &target(), "sha"), Checks::Wait);
        }

        let mut p = pull();
        jobs(&mut p)[0]["conclusion"] = json!("FAILURE");
        jobs(&mut p).as_array_mut().unwrap().push(push);
        let mut s = snapshot("sha");
        s.runs["workflow_runs"][0]["conclusion"] = json!("failure");
        s.jobs["jobs"][0]["conclusion"] = json!("failure");
        add_run(&mut s, json!({"id":2,"event":"push"}));
        assert_eq!(s.checked(&p, &target(), "sha"), failed);
        s.runs["workflow_runs"][0]["status"] = json!("in_progress");
        assert_eq!(s.checked(&p, &target(), "sha"), Checks::Wait);
    }
    #[test]
    fn workflow_ship_repairs_failed_ci_before_review() {
        let failed = Checks::Failed("Build".into());
        let mut p = pull();
        jobs(&mut p)[0]["conclusion"] = json!("FAILURE");
        jobs(&mut p)[1]["conclusion"] = json!("SKIPPED");
        for decision in ["REVIEW_REQUIRED", "CHANGES_REQUESTED"] {
            p["reviewDecision"] = json!(decision);
            assert_eq!(checks(&p, &target(), "sha"), failed);
        }
        p["reviewDecision"] = Value::Null;
        p["reviewThreads"]["nodes"] = json!([{"isResolved":false}]);
        assert_eq!(checks(&p, &target(), "sha"), failed);
        jobs(&mut p)[1]["status"] = json!("IN_PROGRESS");
        assert_eq!(checks(&p, &target(), "sha"), Checks::Wait);
        jobs(&mut p)[1]["status"] = json!("COMPLETED");
        p["isDraft"] = json!(true);
        assert_eq!(checks(&p, &target(), "sha"), Checks::Wait);
    }
    fn snapshot(head: &str) -> Snapshot {
        let jobs = ["Build", "Test"].map(|name| {
            json!({"run_id":1,"head_sha":head,"name":name,"status":"completed","conclusion":"success"})
        });
        Snapshot {
            repo: Value::Null,
            runs: json!({"total_count":1,"workflow_runs":[{"id":1,"workflow_id":5,"run_attempt":1,"status":"completed","conclusion":"success","event":"pull_request","name":"CI","head_branch":"topic","head_sha":head,"head_repository":{"full_name":"a/b"}}]}),
            jobs: json!({"total_count":2,"jobs":jobs}),
        }
    }
    fn add_run(s: &mut Snapshot, fields: Value) {
        let rows = s.runs["workflow_runs"].as_array_mut().unwrap();
        let mut run = rows[0].clone();
        for (key, value) in fields.as_object().unwrap() {
            run[key] = value.clone();
        }
        rows.insert(0, run);
        s.runs["total_count"] = json!(rows.len());
    }

    #[test]
    fn workflow_ship_requires_latest_completed_run() {
        let p = pull();
        let check = |s: &Snapshot| s.checked(&p, &target(), "sha");
        let mut s = snapshot("sha");
        assert_eq!(check(&s), Checks::Pass);
        add_run(&mut s, json!({"id":2,"status":"queued"}));
        assert_eq!(check(&s), Checks::Wait);
        // The new run is green, but the rollup still shows the old one.
        s.runs["workflow_runs"][0]["status"] = json!("completed");
        for job in s.jobs["jobs"].as_array_mut().unwrap() {
            job["run_id"] = json!(2);
        }
        assert_eq!(check(&s), Checks::Wait);
        s.runs["total_count"] = json!(3);
        assert_eq!(check(&s), Checks::Blocked);
        let mut s = snapshot("sha");
        s.runs["workflow_runs"][0]["conclusion"] = json!("failure");
        assert_eq!(check(&s), Checks::Wait);
    }
    #[test]
    fn workflow_ship_requires_jobs_of_the_latest_attempt() {
        // The rollup still shows the green first attempt.
        let p = pull();
        let check = |s: &Snapshot| s.checked(&p, &target(), "sha");
        for conclusion in ["skipped", "failure"] {
            let mut s = snapshot("sha");
            s.runs["workflow_runs"][0]["run_attempt"] = json!(2);
            assert_eq!(s.required_run(&p, &target(), "sha").unwrap().attempt, 2);
            s.jobs["jobs"][1]["conclusion"] = json!(conclusion);
            assert_eq!(check(&s), Checks::Wait);
        }
        let mut s = snapshot("sha");
        s.jobs["jobs"][1]["name"] = json!("Other");
        assert_eq!(check(&s), Checks::Wait);
        let mut s = snapshot("sha");
        s.jobs["jobs"][1]["run_id"] = json!(9);
        assert_eq!(check(&s), Checks::Blocked);
        let mut s = snapshot("sha");
        s.jobs["total_count"] = json!(3);
        assert_eq!(check(&s), Checks::Blocked);
        s.jobs = Value::Null;
        assert_eq!(check(&s), Checks::Blocked);

        // An old failure must not start a repair after a green rerun.
        let mut failed = pull();
        jobs(&mut failed)[0]["conclusion"] = json!("FAILURE");
        let mut s = snapshot("sha");
        s.runs["workflow_runs"][0]["conclusion"] = json!("failure");
        assert_eq!(s.checked(&failed, &target(), "sha"), Checks::Wait);
        s.jobs["jobs"][0]["conclusion"] = json!("failure");
        assert_eq!(
            s.checked(&failed, &target(), "sha"),
            Checks::Failed("Build".into())
        );
    }
    #[test]
    fn workflow_ship_waits_for_every_workflow_on_the_commit() {
        let p = pull();
        let check = |s: &Snapshot| s.checked(&p, &target(), "sha");
        for event in ["pull_request", "push"] {
            let lint = |id: u64, status: &str, conclusion: Value| json!({"id":id,"workflow_id":6,"name":"Lint","event":event,"status":status,"conclusion":conclusion});
            let mut s = snapshot("sha");
            add_run(&mut s, lint(2, "queued", Value::Null));
            assert_eq!(check(&s), Checks::Wait);
            let mut s = snapshot("sha");
            add_run(&mut s, lint(2, "completed", json!("cancelled")));
            assert_eq!(check(&s), Checks::Wait);
            // A later run of the same workflow supersedes the cancelled one.
            add_run(&mut s, lint(3, "completed", json!("success")));
            assert_eq!(check(&s), Checks::Pass);
        }
        let mut s = snapshot("sha");
        add_run(
            &mut s,
            json!({"id":2,"workflow_id":6,"name":"Lint","status":"queued","head_branch":"other"}),
        );
        assert_eq!(check(&s), Checks::Pass);
    }
    #[test]
    fn workflow_ship_merges_only_the_recorded_target() {
        let (base, head) = ("b".repeat(40), "a".repeat(40));
        let r = Remote {
            path: Path::new("/"),
            repo: "a/b".into(),
            base: "develop".into(),
            branch: "topic".into(),
        };
        let mut p = pull();
        p["state"] = json!("OPEN");
        p["headRefOid"] = json!(head);
        p["headRepository"] = json!({"nameWithOwner":"a/b"});
        p["baseRefName"] = json!("develop");
        p["baseRefOid"] = json!(base);
        p["commits"]["nodes"][0]["commit"]["oid"] = json!(head);
        let good = json!({"nameWithOwner":"a/b","head":{"target":{"oid":head}},"base":{"target":{"oid":base}},"pullRequests":{"nodes":[p]}});
        let last = |repo: Value| {
            Snapshot {
                repo,
                ..snapshot(&head)
            }
            .recheck(&r, &base, 3, &head, &target())
        };
        assert_eq!(last(good.clone()), Ok(Checks::Pass));
        for (pointer, value, expected) in [
            (
                "/pullRequests/nodes/0/baseRefName",
                json!("release"),
                Err("remote_changed"),
            ),
            (
                "/pullRequests/nodes/0/state",
                json!("CLOSED"),
                Err("remote_changed"),
            ),
            ("/head/target/oid", json!(base), Err("remote_changed")),
            ("/base/target/oid", json!(head), Err("base_changed")),
            (
                "/pullRequests/nodes/0/reviewDecision",
                json!("REVIEW_REQUIRED"),
                Ok(Checks::Wait),
            ),
            (
                "/pullRequests/nodes/0/state",
                json!("MERGED"),
                Ok(Checks::Wait),
            ),
        ] {
            let mut v = good.clone();
            *v.pointer_mut(pointer).unwrap() = value;
            assert_eq!(last(v), expected, "{pointer}");
        }
    }
    async fn commit(path: &Path, args: &[&str]) -> String {
        let mut argv = vec![
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ];
        argv.extend_from_slice(args);
        exec("git", path, &argv).await.unwrap().trim().to_owned()
    }
    #[tokio::test]
    async fn workflow_ship_refuses_reverted_ci_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let r = Remote {
            path,
            repo: "a/b".into(),
            base: "main".into(),
            branch: "topic".into(),
        };
        let ci = path.join(".github/workflows/ci.yml");
        std::fs::create_dir_all(ci.parent().unwrap()).unwrap();
        exec("git", path, &["init", "-q"]).await.unwrap();
        let mut commits = vec![];
        for (source, workflow) in [("1", "a"), ("2", "a"), ("2", "b"), ("3", "a")] {
            std::fs::write(path.join("source"), source).unwrap();
            std::fs::write(&ci, workflow).unwrap();
            exec("git", path, &["add", "."]).await.unwrap();
            commit(path, &["commit", "-q", "-m", "step"]).await;
            commits.push(commit(path, &["rev-parse", "HEAD"]).await);
        }
        let [base, normal, edited, reverted] = &commits[..] else {
            panic!("expected four commits")
        };
        // The merge result equals its first parent, so only the merged side
        // contains the edit.
        let merged = commit(
            path,
            &[
                "commit-tree",
                &format!("{normal}^{{tree}}"),
                "-p",
                normal,
                "-p",
                reverted,
                "-m",
                "merge",
            ],
        )
        .await;
        assert!(r.publishable(base, normal).await);
        assert!(!r.publishable(normal, base).await);
        for head in [edited, reverted, &merged] {
            assert!(!r.publishable(base, head).await);
        }
    }
    #[tokio::test]
    async fn workflow_ship_timeout_stops_the_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        // The background child stands in for a slow pre-push hook.
        let result = exec_within(
            "sh",
            tmp.path(),
            &["-c", "sleep 60 & echo $! >child; wait"],
            Duration::from_secs(2),
        )
        .await;
        assert!(result.is_err());
        let pid: libc::pid_t = std::fs::read_to_string(tmp.path().join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only checks for existence.
        let alive = || unsafe { libc::kill(pid, 0) == 0 };
        for _ in 0..100 {
            if !alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("child outlived the timed-out command");
    }
    #[tokio::test]
    async fn workflow_ship_push_requires_the_observed_remote_sha() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path();
        let bare = path.join("remote.git");
        let url = bare.to_str().unwrap();
        let r = Remote {
            path,
            repo: "a/b".into(),
            base: "main".into(),
            branch: "topic".into(),
        };
        exec("git", path, &["init", "-q"]).await.unwrap();
        exec("git", path, &["init", "-q", "--bare", url])
            .await
            .unwrap();
        let mut commits = vec![];
        for _ in 0..3 {
            commit(path, &["commit", "-q", "--allow-empty", "-m", "step"]).await;
            commits.push(commit(path, &["rev-parse", "HEAD"]).await);
        }
        let [base, first, second] = &commits[..] else {
            panic!("expected three commits")
        };
        let topic = async || {
            exec("git", &bare, &["rev-parse", "refs/heads/topic"])
                .await
                .unwrap()
                .trim()
                .to_owned()
        };
        // Someone else creates the branch at the base after it was absent.
        exec(
            "git",
            path,
            &["push", "-q", url, &format!("{base}:refs/heads/topic")],
        )
        .await
        .unwrap();
        assert!(!r.push_ref(first, url, None).await);
        assert_eq!(&topic().await, base);
        exec("git", &bare, &["update-ref", "-d", "refs/heads/topic"])
            .await
            .unwrap();
        assert!(r.push_ref(first, url, None).await);
        assert!(!r.push_ref(second, url, Some(base)).await);
        assert_eq!(&topic().await, first);
        assert!(r.push_ref(second, url, Some(first)).await);
        assert_eq!(&topic().await, second);
    }
}
