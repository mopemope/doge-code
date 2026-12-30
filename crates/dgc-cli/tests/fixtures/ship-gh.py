#!/usr/bin/env python3
"""Synthetic GitHub CLI, backed by an isolated bare Git remote."""
import json
from pathlib import Path
import subprocess
import sys
import time

root = Path(__file__).resolve().parent
bare = root / "origin.git"
args = sys.argv[1:]
assert args[:3] == ["api", "--hostname", "github.com"]
repo = "fixture/doge-code"
pr = root / "pr"
merged = root / "merged"
fields = dict(s.split("=", 1) for s in args if "=" in s)


def git(*cmd):
    return subprocess.check_output(["git", "--git-dir", str(bare), *cmd], text=True).strip()


def emit(obj):
    print(json.dumps(obj))
    sys.exit(0)


if args[3] == f"repos/{repo}/pulls":
    assert args[4:6] == ["--method", "POST"] and not pr.exists()
    assert fields["head"].startswith("dgc/integration-run_")
    pr.write_text(json.dumps(fields))
    emit({"number": 7})
if args[3] == f"repos/{repo}/pulls/7/merge":
    assert args[4:6] == ["--method", "PUT"] and not merged.exists()
    head = fields["sha"]
    assert head == git("rev-parse", json.loads(pr.read_text())["head"])
    assert git("show", head + ":ci-proof.txt") == "fixed"
    merged.write_text(head)
    emit({"merged": True})
if args[3].startswith(f"repos/{repo}/actions/runs?"):
    assert not (root / "retargeted").exists(), "Actions unavailable on retarget"
    branch = json.loads(pr.read_text())["head"]
    head = git("rev-parse", branch)
    assert f"head_sha={head}&per_page=100" in args[3] and args[4] == "--jq"
    ok = git("show", head + ":ci-proof.txt") == "fixed"
    emit(dict(total_count=1, workflow_runs=[dict(id=34, workflow_id=5, run_attempt=2, head_branch=branch,
              head_sha=head, head_repository=dict(full_name=repo), event="pull_request",
              name="CI", status="completed", conclusion="success" if ok else "failure")]))
if args[3] == f"repos/{repo}/actions/runs/34/attempts/2/jobs?per_page=100":
    assert args[4] == "--jq"
    head = git("rev-parse", json.loads(pr.read_text())["head"])
    ok = git("show", head + ":ci-proof.txt") == "fixed"
    emit(dict(total_count=1, jobs=[dict(run_id=34, head_sha=head, name="Test",
              status="completed", conclusion="success" if ok else "failure")]))
assert args[3] == "graphql"
assert fields["owner"] + "/" + fields["name"] == repo
base = git("rev-parse", fields["base"])
head = git("for-each-ref", "--format=%(objectname)", fields["source"])
nodes = []


def due(name):
    """True once, after the number of further queries stored in the file."""
    switch = root / name
    if not switch.exists():
        return False
    left = int(switch.read_text())
    if left:
        switch.write_text(str(left - 1))
        return False
    switch.unlink()
    return True


# Report another target branch in a single reply.
moved = due("retarget")
if moved:
    (root / "retargeted").touch()
else:
    (root / "retargeted").unlink(missing_ok=True)
# Hold a single reply until the test has changed local evidence.
if due("delay"):
    (root / "delayed").touch()
    deadline = time.monotonic() + 15
    while not (root / "release").exists() and time.monotonic() < deadline:
        time.sleep(0.05)
if pr.exists():
    req = json.loads(pr.read_text())
    ok = git("show", head + ":ci-proof.txt") == "fixed"
    job = dict(__typename="CheckRun", name="Test", status="COMPLETED",
               conclusion="SUCCESS" if ok else "FAILURE",
               checkSuite=dict(branch=dict(name=req["head"]),matchingPullRequests=dict(nodes=[dict(number=7)]),app=dict(slug="github-actions"),
                               workflowRun=dict(event="pull_request", databaseId=34,
                                                workflow=dict(name="CI"))))
    contexts = dict(pageInfo=dict(hasNextPage=False), nodes=[job])
    commit = dict(oid=head, statusCheckRollup=dict(state=job["conclusion"], contexts=contexts))
    nodes.append(dict(number=7, state="MERGED" if merged.exists() else "OPEN",
                      baseRefName="release" if moved else req["base"], baseRefOid=base, headRefName=req["head"],
                      headRefOid=head, headRepository=dict(nameWithOwner=repo),
                      reviewDecision=None, isDraft=False, mergeStateStatus="CLEAN",
                      reviewThreads=dict(pageInfo=dict(hasNextPage=False), nodes=[]),
                      mergeCommit=dict(oid=head), commits=dict(nodes=[dict(commit=commit)])))
emit(dict(data=dict(repository=dict(nameWithOwner=repo, pullRequests=dict(nodes=nodes),
                                    base=dict(target=dict(oid=base)),
                                    head=dict(target=dict(oid=head)) if head else None))))
