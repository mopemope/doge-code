"""TUI acceptance test. Run from the repository root with debug binaries and tmux."""

import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

repo = Path.cwd()
exe = repo / "target/debug/dgc"
fake = repo / "target/debug/dgc-fake-provider"
fixtures = repo / "crates/dgc-cli/tests/fixtures/scenarios"
tmux = shutil.which("tmux")
assert tmux and exe.exists() and fake.exists()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    env = dict(HOME=tmp, PATH="/usr/bin:/bin", DGC_STATE_ROOT=tmp, LANG="C.UTF-8",
               TERM="xterm-256color", GIT_CONFIG_NOSYSTEM="1")

    def run(*args):
        return subprocess.check_output(args, env=env, cwd=tmp, text=True, timeout=30)

    def tm(*args):
        return run(tmux, "-S", root / "tm", "-f", "/dev/null", *args)

    def screen(*needles):
        for _ in range(120):
            text = tm("capture-pane", "-p")
            if all(word in text for word in needles):
                return text.rstrip()
            time.sleep(0.1)
        raise AssertionError(text)

    wrapper = root / "claude"
    wrapper.write_text(f"""#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.347 (Claude Code)'; exit 0; fi
if mkdir '{root}/first' 2>/dev/null; then
  exec '{fake}' '{fixtures}/claude_permit_plan.jsonl' "$@"
fi
echo review-marker > result.txt
git add result.txt
exec '{fake}' '{fixtures}/claude_turn.jsonl' "$@"
""")
    wrapper.chmod(0o700)
    (root / "config").mkdir()
    (root / "config/config.toml").write_text(
        f'claude_path = "{wrapper}"\ncodex_path = "/bin/false"\n')
    project = root / "demo"
    project.mkdir()
    try:
        run("git", "-C", project, "init", "-q", "-b", "main")
        run("git", "-C", project, "-c", "user.name=test", "-c",
            "user.email=test@example.invalid", "commit", "--allow-empty", "-qm", "base")
        run(exe, "project", "add", project)
        tm("new-session", "-d", "-x", "136", "-y", "36", str(exe), "tui")
        screen("demo")
        tm("send-keys", "B")
        screen("No runs yet")
        tm("send-keys", "n", "main", "Tab", "Review plan", "Tab", "Report", "Tab", "Enter")
        mixed = screen("waiting for approval", "succeeded")
        before = json.loads(run(exe, "--json", "runs", "ls"))["runs"]
        assert len(before) == 1
        run(exe, "daemon", "stop")
        run(exe, "daemon", "status")
        restored = screen("interrupted", "succeeded")
        after = json.loads(run(exe, "--json", "runs", "ls"))["runs"]
        assert after[0]["id"] == before[0]["id"]
        selected = None
        for index, task in enumerate(after[0]["tasks"]):
            assert len(task["attempts"]) == 1
            if task["attempts"][0]["status"] == "succeeded":
                selected = task
                tm("send-keys", "Home", *(["Down"] * index), "D")
        diff = screen("Staged", "+review-marker", "result.txt")
        assert selected
        tm("send-keys", "End", "Up", "Up", "c", "Check empty input", "Enter", "s")
        preview = screen("Enter send all", "Staged #7", "Check empty input")
        checkout = Path(run(exe, "workspace", "path", selected["workspace_id"]).strip())
        (checkout / "result.txt").write_text("changed-marker\n")
        run("git", "-C", checkout, "add", "result.txt")
        tm("send-keys", "Enter")
        screen("diff changed", "1 drafts")
        tm("send-keys", "u", "R")
        screen("+changed-marker", "0 drafts")
        agent = selected["attempts"][0]["agent_id"]
        assert "Check empty input" not in run(exe, "logs", agent)
        print(mixed, restored, diff, preview, sep="\n\n")
    finally:
        if (root / "tm").exists():
            subprocess.run([tmux, "-S", root / "tm", "kill-server"], env=env)
        run(exe, "daemon", "stop")
