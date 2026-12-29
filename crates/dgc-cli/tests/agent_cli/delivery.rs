use super::*;

// Synthetic gh API responses. No network calls or real authentication.
pub(super) fn watch(a: &AgentEnv, scenario: &str, args: &[&str]) -> Output {
    let bin = a.env.dir.path().join("mock-gh");
    fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("gh");
    fs::write(&fake,r#"#!/usr/bin/python3
import json,sys,os
key=os.environ['SCENARIO']
args=' '.join(sys.argv)
assert sys.argv[1:4]==['api','--hostname','github.com']
head='a'*40
from pathlib import Path
base=Path(sys.argv[0]).parent/'commit'
if (base.parent/'head').exists(): head=(base.parent/'head').read_text()
merge=base.read_text() if base.exists() else 'b'*40
branch=(base.parent/'branch').read_text() if (base.parent/'branch').exists() else 'topic'
merged=key=='merged'
sha=merge if merged else head
if key=='offline':
 print('raw provider output should remain private',file=sys.stderr)
 sys.exit(2)
if 'graphql' in args:
 threads=[]
 if key in ('review','review_pending'):
  threads=[dict(isResolved=False,isOutdated=False,comments=dict(nodes=[dict(url='https://example.invalid/1',path='file.rs',body='fix this\x1b[2J')]))]
 p=dict(number=12,headRefName=branch,baseRefName='develop',headRefOid=head,state='MERGED' if merged else 'OPEN',mergeCommit=dict(oid=merge) if merged else None,reviewDecision=None,reviewThreads=dict(pageInfo=dict(hasNextPage=False),nodes=threads))
 if key=='changed':
  marker=os.path.join(os.path.dirname(sys.argv[0]),'repeat')
  if os.path.exists(marker):p['headRefOid']='c'*40
  open(marker,'a').close()
 data=[] if key=='malformed' else dict(data=dict(repository=dict(pullRequest=p)))
elif 'actions/runs' in args:
 assert sha in args
 rows=[dict(id=1,workflow_id=2,run_number=1,run_attempt=1,name='CI',event='push' if merged else 'pull_request',head_sha=sha,head_branch='develop' if merged else branch,status='completed',conclusion='success',html_url='https://example.invalid/run')]
 rows[0]['check_suite_id']=99
 rows[0]['pull_requests']=[] if key=='unlinked' else [dict(number=12,base=dict(ref='main' if key=='different' else 'develop'),head=dict(sha=head))]
 if key=='mixed':rows.append(dict(rows[0],id=2,run_number=2,pull_requests=[]))
 if key in ('missing','review_pending'):rows=[]
 if key=='rerun':rows.append(dict(rows[0],run_attempt=2,status='in_progress',conclusion=None))
 data=dict(total_count=len(rows),workflow_runs=rows)
elif 'check-runs' in args:
 assert sha in args
 jobs=[dict(name='job',id=1,head_sha=sha,status='completed',conclusion='cancelled' if key=='cancelled' else 'success',html_url='https://example.invalid/job'),dict(name='optional',id=2,head_sha=sha,status='completed',conclusion='skipped')]
 for j in jobs:j['check_suite']=dict(id=3 if key=='other' else 99)
 if key=='skip':jobs=jobs[1:]
 if key=='zero':jobs=[]
 data=dict(total_count=len(jobs),check_runs=jobs)
else:
 assert '/status?' in args and sha in args
 data=dict(sha=sha,total_count=1,statuses=[dict(context='external',state='failure' if key=='red' else 'success')])
print(json.dumps(data))
"#).unwrap();
    fs::set_permissions(fake, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    a.env
        .command(&[
            "--json",
            "delivery",
            "watch",
            "--repo",
            "owner/repo",
            "--pr",
            "12",
            "--base",
            "develop",
            "--once",
            "--workflow",
            "CI",
        ])
        .args(args)
        .env("PATH", &bin)
        .env("SCENARIO", scenario)
        .output()
        .unwrap()
}
#[test]
fn m15_delivery_checks_both_revisions_and_links_run() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let r = parallel_start(&a, &project, "delivery");
    let run = r["id"].as_str().unwrap();
    let page = parallel_wait(&a, run, &["succeeded", "succeeded"]);
    let folder = a.env.dir.path().join("mock-gh");
    fs::create_dir_all(&folder).unwrap();
    let ws = page["tasks"][0]["workspace_id"].as_str().unwrap();
    let path = PathBuf::from(stdout(&a.run(&["workspace", "path", ws])).trim());
    fs::write(
        path.join("dgc.json"),
        r#"{"version":1,"scripts":{"ok":{"command":"exit 0"}}}"#,
    )
    .unwrap();
    git(&path, &["add", "."]);
    git(&path, &["commit", "-qm", "add script"]);
    assert_success(&a.run(&["script", "trust", "--workspace", ws, "--yes"]));
    let linked = json(&a.run(&[
        "--json",
        "runs",
        "integrate",
        run,
        "--branch",
        "linked",
        "--script",
        "ok",
        "--wait",
    ]));
    let head = linked["integrations"][0]["head"].as_str().unwrap();
    fs::write(folder.join("head"), head).unwrap();
    let green = json(&watch(&a, "green", &["--run", run]));
    assert_eq!(green["event"], "pull_request");
    assert_eq!(green["passed"], 2);
    assert_eq!(green["skipped"], 1);
    assert_success(&a.run(&["daemon", "stop"]));
    let link = json(&a.run(&["--json", "delivery", "show", run]));
    assert_eq!(link["link"]["pr"], 12);
    let merged = json(&watch(&a, "merged", &["--run", run]));
    assert_eq!(merged["sha"], "b".repeat(40));
    assert_eq!(merged["head"], head);
    assert_eq!(merged["event"], "push");
    assert_eq!(merged["candidates"].as_array().unwrap().len(), 0);
    fs::write(a.env.dir.path().join("mock-gh/commit"), head).unwrap();
    let local = json(&watch(&a, "merged", &["--run", run]));
    assert_eq!(local["candidates"].as_array().unwrap().len(), 2, "{local}");
}
#[test]
fn m15_delivery_incomplete_or_failed_is_never_green() {
    let a = AgentEnv::new("claude_turn", None).with_workspace(None);
    for (scenario, code) in [
        ("mixed", 1),
        ("unlinked", 1),
        ("different", 1),
        ("skip", 1),
        ("other", 1),
        ("zero", 1),
        ("missing", 1),
        ("rerun", 1),
        ("changed", 1),
        ("cancelled", 3),
        ("red", 3),
        ("review", 5),
    ] {
        let out = watch(&a, scenario, &["--draft"]);
        assert_eq!(
            out.status.code(),
            Some(code),
            "{scenario} {} {}",
            stdout(&out),
            stderr(&out)
        );
        let r: Value = serde_json::from_slice(&out.stdout).unwrap();
        if scenario == "review" {
            assert!(r["draft"].as_str().unwrap().contains("fix this"));
            assert!(!stdout(&out).contains('\x1b'));
        }
    }
    assert_eq!(watch(&a, "malformed", &[]).status.code(), Some(1));
    let failed = watch(&a, "offline", &[]);
    assert!(!failed.status.success());
    assert!(!stderr(&failed).contains("raw provider"));
}
#[test]
fn m16_delivery_rejects_unrelated_head() {
    let a = AgentEnv::new("claude_turn", None);
    let project = parallel_project(&a);
    let r = parallel_start(&a, &project, "identity");
    let id = r["id"].as_str().unwrap();
    parallel_wait(&a, id, &["succeeded", "succeeded"]);
    let out = watch(&a, "green", &["--run", id]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["state"],
        "head_mismatch"
    );
    assert!(json(&a.run(&["--json", "delivery", "show", id]))["link"].is_null());
}
