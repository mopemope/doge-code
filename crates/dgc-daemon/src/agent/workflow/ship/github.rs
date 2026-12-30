//! Bounded local CLI calls. gh owns authentication. Never persist process
//! output or forward logs, remote comments or commands to the provider.
use super::*;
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
pub(super) struct Snapshot(Value);
pub(super) fn sha(v: &Value) -> Result<&str, RpcError> {
    v.as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("invalid delivery SHA"))
}

async fn exec(program: &str, path: &Path, args: &[&str]) -> Result<String, ()> {
    let child = crate::workspace::local_command(program, path)
        .configure(|cmd| {
            cmd.args(args)
                .env("GH_PROMPT_DISABLED", "1")
                .env("GIT_NO_REPLACE_OBJECTS", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
        })
        .spawn(None)
        .map_err(|_| ())?;
    tokio::time::timeout(Duration::from_secs(20), async move {
        let mut child = child;
        let mut out = String::new();
        const LIMIT: u64 = 512 * 1024;
        child
            .take_stdout()
            .ok_or(())?
            .take(LIMIT + 1)
            .read_to_string(&mut out)
            .await
            .map_err(|_| ())?;
        if out.len() as u64 > LIMIT || !child.wait().await.map_err(|_| ())?.success() {
            return Err(());
        }
        Ok(out)
    })
    .await
    .map_err(|_| ())?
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

    pub(super) async fn read(&self) -> Result<Snapshot, ()> {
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
        Ok(Snapshot(
            v.pointer_mut("/data/repository").ok_or(())?.take(),
        ))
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
        // Require a real descendant and keep the CI configuration outside
        // the automated publication and repair scope.
        (exec(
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
            .is_ok())
        .then(|| url.to_owned())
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
impl Snapshot {
    pub(super) fn same_base(&self, base: &str) -> bool {
        self.0["base"]["target"]["oid"] == base
    }
    pub(super) fn current(
        &self,
        r: &Remote<'_>,
        base: &str,
        number: Option<u64>,
    ) -> Result<(Option<&str>, Option<&Value>), ()> {
        let repo = &self.0;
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
    pub(super) fn mergeable(
        &self,
        r: &Remote<'_>,
        base: &str,
        number: u64,
        head: &str,
        target: &Target,
    ) -> bool {
        self.same_base(base)
            && self
                .current(r, base, Some(number))
                .is_ok_and(|(ref_head, pr)| {
                    ref_head == Some(head)
                        && pr.is_some_and(|p| {
                            p["headRefOid"] == head
                                && p["state"] == "OPEN"
                                && checks(p, target, head) == Checks::Pass
                        })
                })
    }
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
    let mut skipped = false;
    for row in rows {
        match row["__typename"].as_str() {
            Some("StatusContext") => match row["state"].as_str() {
                Some("SUCCESS") => (),
                Some("PENDING" | "EXPECTED") => pending = true,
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
                    Some("SKIPPED") => skipped |= required,
                    Some("FAILURE") if required => failed = Some(name.to_owned()),
                    _ => return Blocked,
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
    if skipped {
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
        let ok = |v: Value| Snapshot(v).mergeable(&r, &base, 3, &head, &target());
        assert!(ok(good.clone()));
        for (pointer, value) in [
            ("/pullRequests/nodes/0/baseRefName", json!("release")),
            ("/pullRequests/nodes/0/state", json!("CLOSED")),
            (
                "/pullRequests/nodes/0/reviewDecision",
                json!("REVIEW_REQUIRED"),
            ),
            ("/base/target/oid", json!(head)),
            ("/head/target/oid", json!(base)),
        ] {
            let mut v = good.clone();
            *v.pointer_mut(pointer).unwrap() = value;
            assert!(!ok(v), "{pointer}");
        }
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
            exec(
                "git",
                path,
                &[
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "step",
                ],
            )
            .await
            .unwrap();
            let sha = exec("git", path, &["rev-parse", "HEAD"]).await.unwrap();
            commits.push(sha.trim().to_owned());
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
