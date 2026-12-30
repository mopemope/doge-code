# Doge-Code (`dgc`)

`dgc` is a local orchestrator for coding agents. A small daemon starts and
supervises [Claude Code](https://github.com/anthropics/claude-code) and
[Codex](https://github.com/openai/codex) CLI sessions in your projects, keeps
them running when no client is attached, and relays every permission request
the agent asks for to you. The `dgc` command line and its terminal UI talk to
the daemon.

dgc does not call LLM APIs itself; each provider CLI does its own model calls
and its own authentication.

## Why

An orchestrator holds the keys to everything its agents can touch: files,
commands, credentials. dgc exists so that layer is small enough to audit and
closed by default:

- **Local only.** The daemon listens on a Unix socket that only your UID can
  connect to. It opens no TCP or UDP port. See [SSH access](#ssh-access) for remote use.
- **No credential handling.** dgc never reads, stores or forwards API keys or
  login tokens. Claude Code and Codex keep their own logins; they inherit the
  daemon's environment, including any keys in it (see
  [Security properties and limits](#security-properties-and-limits)).
- **No network activity of its own.** No telemetry, no self-update, no
  downloading of code.
- **Permissions go to you.** Unless you choose an auto-approve mode for an
  agent, dgc adds no approvals of its own; requests the provider raises wait
  for your answer. An interrupt or a daemon stop cancels pending requests
  (answered deny or cancel). Without a mode from `--mode` or a profile, dgc
  launches Claude in `manual` and Codex uses its `workspace-write` default. See
  [Security properties and limits](#security-properties-and-limits).
- **Few dependencies.** The crates use tokio, serde, clap, ratatui/crossterm and
  a handful of small libraries.

Design: [orchestrator design](docs/superpowers/specs/2026-11-25-orchestrator-design.md).
Status and decisions: [PROGRESS](docs/orchestrator/PROGRESS.md).

## Requirements

- Linux or macOS (Unix sockets; Windows is not supported).
- Rust 1.94 or newer to build. The repository pins 1.99.0 in
  `rust-toolchain.toml`, which rustup uses automatically.
- The `claude` and/or `codex` CLI, installed and logged in. We tested
  Claude Code 2.1.358 and codex-cli 0.180.0. The daemon checks versions at
  startup. Other versions can still run, but the daemon logs a warning
  and `dgc daemon status` marks them `untested`.

## Install

```sh
cargo install --locked --path crates/dgc-cli    # installs ~/.cargo/bin/dgc
# or
cargo build --locked --release -p dgc-cli       # builds target/release/dgc
```

### Upgrading

After installing a new `dgc`, run `dgc daemon stop` (it waits up to 18.5 s
for the daemon's bounded shutdown). A scheduled run still starting its agent
or a purge in progress can take longer. This release uses socket protocol 13. Upgrade both ends and restart before using the stricter workflow and delivery checks.
Protocol 11 adds paged review data, independent review sessions and
queue controls. Protocol 10 added session approval availability.
Every command that connects to the daemon requires the restart when upgrading
from an earlier protocol. The next command starts the new daemon.

Protocol 9 adds a local `turn_id` to events during a turn. In JSON,
`turn_completed` carries an `outcome` of `succeeded`, `failed`, `interrupted`,
or `unknown`. The CLI and TUI show the outcome in the event log. Only an
explicit provider success counts as success. An idle agent, a previous
answer or a clean process exit does not establish the result. Old logs
remain readable. Completions without a recorded outcome appear as unknown.

## Quick start

```sh
dgc daemon status                          # starts the daemon, shows the providers it found
dgc project add ~/src/app                  # prints the project line: ID  NAME  PATH
dgc workspace create --project PRJ --worktree --branch fix-bug
dgc run --workspace WS --provider claude --follow "Fix the failing test"
dgc permit ls                              # from a second terminal
dgc permit allow PERM
dgc send AGENT --behavior queue "Then update the changelog"
dgc                                        # the terminal UI
```

Use the global `--json` flag for machine-readable output. It escapes DEL, C1
controls, and bidirectional formatting characters inside strings as `\uXXXX`,
preserving the values in valid JSON. Among workspace script commands,
`dgc script ls` is the only one that accepts `--json`.
`daemon start` and `daemon stop` always print text, and the TUI requires
interactive terminal output. The CLI starts the daemon on demand, so you rarely
need the daemon commands.

If a pipe reader closes stdout early, for example with `dgc logs ID | head`,
the CLI exits quietly with status 0 when its next write detects the closed pipe.
This applies to text and JSON. A `--follow` stream keeps waiting until it has
output to write. If that write detects the closed pipe, the exit status is 0
even if the agent failed. The exit code conveys no agent status in that case.
If `dgc script trust` detects a closed pipe while writing the preview, it exits
with status 1 without recording trust.

## Development tasks

Run from a local Git checkout. The project is registered on demand. Each
task starts a single Run on a new branch from committed HEAD. Uncommitted
changes stay in place. Use `--base REF` for another starting point.
In a managed worktree, dgc resolves the ref in that worktree, including
`HEAD` and `HEAD~1`.
`--worktree` makes the default explicit. Codex is the default provider.
`--profile NAME`, `--provider claude`, `--model NAME` and `--plan` (planning
prompt with Claude plan or Codex read-only) select launch settings.
For Codex, `--effort minimal|low|medium|high|xhigh` sets reasoning effort
for each turn. The provider decides which values the selected model supports.
Omit it for provider defaults. In the new-agent form, choose Codex with
Tab, edit the model field and cycle effort with Ctrl-E. Changing the provider
or profile resets effort.

```sh
dgc dev --request-id bug-42 --check check "Fix the failing test"
dgc task status TASK
dgc task history TASK
dgc task send TASK "Add a regression test"
dgc script trust --workspace WS
dgc task verify TASK check
dgc task review TASK --provider claude
dgc task wait TASK --timeout 10m
dgc task retry TASK ATTEMPT
dgc task create --from-agent AGENT "Continue from the committed fix"
```

The IDs printed by `dgc dev` are reserved before the worktree and agent
exist. If `dgc workspace path WS` reports `active workspace not found`
right after launch, check `dgc task status TASK` for a queued or failed
launch. Retry the lookup once the worktree exists. Repeat the same
request ID and inputs for a lost launch receipt. Without an ID the CLI
generates a new key. From-agent starts a fresh conversation at the clean
source HEAD. Committed patches can span multiple pages. The original
conversation and workspace are retained.
Send resumes for one turn. Retry needs a failed original attempt and
follows Run retry rules. History shows attempts and recent turns for the
current attempt. Status, verify and review use the latest checkout.
Review and verify launch asynchronously and never grant script trust.
Check the diff and review output before acting. Use `attention` for requests.

Task wait returns 0 for a successful stopped task with a current approved
review, no open notes and all required checks passing. Repeat `--check` on
dev to select required scripts (default `check`). Other results include
1 for manual action, 3 for failure, 4 for permission, 5 for review, 6 for
interruption and 124 for timeout. Wait follows one-shot follow-ups through
provider shutdown. A permission request on a resumed session takes priority
over a failed original attempt. The original failure still requires a retry.
An idle manually resumed session needs user action.
No command advances a workflow implicitly.
This repository provides [dgc.json](dgc.json) and [workflow.toml](workflow.toml).
Configure a non-auto, non-MCP developer profile for the workflow, then
supply a task with `workflow run feature --file workflow.toml --prompt TEXT`
and the project, base and request ID as described below.

### Generated development plans

```sh
dgc plan propose --provider claude "Implement the parser and its tests"
dgc plan show RUN
dgc plan apply RUN --approve DIGEST
dgc plan status RUN
```

Use the planning Run ID from the receipt. Configure at least one launch
profile first. The planner uses the same flags as `dev` and always uses
planning mode. It must return a single JSON object (up to 16 KiB), for example

```json
{"tasks":[{"name":"parser","role":"dev","files":["src/parser"],"prompt":"Implement the parser","depends_on":[]}]}
```

Inspect all prompts, roles (profile names), project and pinned base before
approving. Only non-MCP profiles without auto-approval are eligible. Each
of the 1–32 tasks gets a managed checkout. Parallel tasks must declare
disjoint literal relative paths. File assignments are instructions, not a
sandbox. Status reports observed out-of-scope paths when `scope_checked` is
true, along with workspace IDs and model reports. Review actual changes
before integrating. A workflow finishing does not imply verified code.

Repeat apply with the same digest to admit newly ready tasks. Dependency
commits must be clean and mergeable. A conflict blocks the dependent task.
Use `workflow show plan.RUN` to inspect execution independently of the planner.
Keep the planning agent's history for show, apply and status.

For new plans, dgc adds a commit instruction only to tasks whose changes
feed dependent tasks. Started workflows keep their approved prompts. If you
previewed a plan before upgrading and have yet to start it, inspect the new
preview and approve its current digest.

### Foreground development loop

```sh
dgc task status TASK
dgc task drive TASK --turn LATEST_TURN --provider claude --max-fixes 2 --max-output-tokens 50000 --timeout 15m
dgc plan apply RUN --approve DIGEST --until-blocked 15m
```

Start drive after a successful, stopped development turn. Inspect the
checkout and trust its scripts separately. Drive runs missing required
checks, then requests an independent review. It sends a failed check's
name and exit code or structured review issues to the original agent and
checks the new turn again. It never grants permissions, trusts scripts,
or resolves manual findings. Inspect errors, inconclusive results, stale
evidence or repeated identical failures before continuing.

The limits shown are defaults. Fix count and wall time are per invocation.
The output-token ceiling gates new work using the observed history of this
attempt and its linked reviewers. Missing measurements or incomplete history
block further launches. A running turn can exceed the ceiling. Exit 5 means
attention is needed and 124 means timeout. Timeout and disconnect leave
already submitted operations under daemon supervision. There is no automatic
resubmission. Check status and explicitly supply the current turn to restart.
Use matching CLI and daemon builds for turn checks.

For cross-review, select the other provider before the first review.
For a successful, stopped Claude task with trusted checks, run
`dgc task drive TASK --turn LATEST_TURN --provider codex`. For a Codex
task use `--provider claude`. This option selects the provider for new
reviews. Drive can reuse a current approval from either provider. To
request a fresh review of an already approved checkout, use
`dgc task review TASK --provider codex` or `--provider claude`.

If drive returns `waiting_permission`, find the request with `dgc permit ls`
and inspect it with `dgc permit show PERM`. For an ordinary tool request,
decide whether to allow that one call or deny it.
Use `dgc task wait TASK --timeout 10m` to follow the active session, then
check `dgc task status TASK` for the latest turn before running drive again.

When drive reports a completed task, `observed_output_tokens` includes the
final review, even if you run drive again. The value is `null` when the
total cannot be established.

For approved plans, `--until-blocked` advances ready dependencies until
completion, timeout or a gate such as permission or failure. This option
does not start repair loops on other tasks.

### Publishing a task

Use a stopped single-task run on its original `dgc/TASK` branch. These
commands run locally. Keep other writers out of the checkout. Review
`dgc diff AGENT` and refresh `publish status` after each change.

```sh
dgc publish status TASK
dgc publish stage TASK --snapshot SNAPSHOT -- src/lib.rs
dgc publish commit TASK --snapshot NEW_SNAPSHOT -m 'fix(parser): handle empty input'
dgc publish push TASK --snapshot COMMITTED_SNAPSHOT --repo OWNER/REPO
dgc publish pr TASK --repo OWNER/REPO --base develop --title 'Fix empty input'
dgc publish fix TASK --repo OWNER/REPO --base develop --pr 12 --provider claude
dgc publish cleanup TASK --repo OWNER/REPO --base develop --pr 12 --workflow CI
```

Stage takes literal changed files. Commit includes **all** staged changes.
Normal Git hooks apply. Push requires a clean checkout and one matching
GitHub origin push URL. It sends the pinned commit to the same branch
without force, then checks the remote SHA via `gh`. Use your own authenticated
Git and GitHub CLI. No credentials are passed to the daemon.

PR and fix print previews first. Repeat the same command with
`--approve DIGEST` to create a PR and link it to the run, or to start a
separate repair task from the linked PR head for failed CI or unresolved
review comments. Inspect the new task and integrate fixes explicitly.
Use `delivery watch` to track the original PR. After a network error check
GitHub before retrying. Creating a PR and saving its link are separate steps.

After merge, fetch the merged commit first. Cleanup checks the specified
push workflow and lists candidates. Repeat with `--archive MERGE_SHA` only
for an allowed candidate. The recorded archive base still governs deletion.
Changes beyond that base keep the worktree even if GitHub reports a merge.

### Project operations

Pass an explicit TOML file. dgc does not discover these settings in a checkout.
Replace the IDs with those from `project ls` and your task receipts.

```toml
project = "PROJECT_ID"
output_budget = 500000
retention_days = 90

[goals]
release = ["TASK_ID"]

[templates.docs]
provider = "claude"
prompt = "Update documentation for the public API"
checks = ["check"]
```

```sh
dgc ops search ops.toml parser
dgc ops board ops.toml
dgc --json ops notify ops.toml
dgc ops start ops.toml docs --base COMMIT_SHA --request-id docs-42
dgc ops retain ops.toml
```

Search matches titles, task and run IDs and workflow names. Search shows
attempt status. The board also reads agent histories to report goal progress,
permissions and observed usage across project task workspaces, including
follow-ups, reviews and archived agents. Success counts finished turns,
independent of verification. The output budget is advisory. Incomplete
measurements are reported separately. Notify prints attention items and
exits 5 when action is needed. It makes no external notification calls.

Start and retain preview first. Repeat with `--approve DIGEST` to start a
template or archive up to 100 eligible runs. Retention counts days after
workspace agents are archived and checks have ended. Zero allows immediate
archival. Active, goal-linked, workflow, integration, prerequisite, source
and PR-linked runs are excluded. Archiving compacts the JSON of the run and
its task checks and records the IDs in a private project index. Include
`--history` in search to see these rows. Original receipts and verification
evidence remain readable. No worktree or history is deleted.

### Development readiness

At the repository root, `dgc init --check 'cargo test --locked'` creates
a new dgc.json without replacing files, running commands or granting trust.
Review and commit it before making a worktree. `dgc doctor --development`
checks this directory for the default script. Task status shows file and
trust states and missing check names. Drive reports check_dgc_json,
missing_check or review_script_trust when configuration needs attention.

For plan steps, use the task ID in plan status with task drive (default
check). Execution completion and exit status of apply describe scheduling.
The separate complete flag also requires current verification, review
and confirmed file scope for every step. Board shows verified goal members
separately from successful turns. Board, notify and attention surface
outstanding development checks and reviews.

Drive repeats outdated checks. A Codex resume can use consecutive counters
from the same recorded thread in usage reports and budget decisions.
Unknown usage blocks new model calls but permits trusted verification.
Inspect the final index with publish status. Keep other writers out.
With no unstaged or untracked files, use
`dgc task finalize TASK --turn TURN --snapshot HASH --provider claude -m 'fix: handle empty input'`
to commit all staged changes then verify and review the clean checkout.
Omit -m on an already clean branch. Finalize disables repairs, never pushes,
and may leave a commit even when a later check fails. Inspect status before retrying.

### Development in the TUI

In the tree press `?` to filter commands, or `/` to search loaded agents
by title, ID or branch. Up/Down selects, Enter opens and Esc closes.
Use `P` with an absolute local path to register a project. Select the
project and press `N` for one managed task on its committed HEAD with
the default check. Tab switches Codex/Claude. Enter submits the prompt.
Inspect runs with B before retrying an uncertain submission.

On a stopped one-shot task, `i` then Enter in queue mode sends a
one-turn follow-up bound to the current turn and snapshot. For ordinary
stopped sessions use r. The stream title includes the branch. Use g
to fold tool calls and non-error results. The timer for the latest
tool starts when the event is displayed, including history reloads.
D shows conversation and diff side by side when the right pane
is at least 108 columns wide. File counts describe that patch page.
Use v in D to verify. Back in the tree use l and enter the script name
for its recent output. Reopen for fresh output.
If a send fails while you type, Ctrl-Y in the original input swaps
with the last failed draft. Empty the input to retrieve older failures.
[Terminal recording](docs/orchestrator/m24-screen.txt).

### Turn checkpoints and forks

```sh
dgc dev --checkpoints "Add a parser"
dgc task checkpoints TASK
dgc task diff TASK --turn TURN
dgc task restore TASK --turn TURN --before --dry-run
dgc task restore TASK --turn TURN
dgc task fork TASK --turn TURN --provider claude --dry-run "Try a different approach"
```

The latest attempt retains up to 24 turn records, newest first. Clean
boundaries can use HEAD. For dirty worktrees, opt in at creation with
`--checkpoints`. This stores working file contents, **including new,
non-ignored files**, in the project's Git object database. Check ignore
rules and private files first. The temporary index leaves the real index
alone. Staging boundaries are not saved. No branch, stash or tag pins
these commits. Git garbage collection can expire them. Keep important
work on a branch. Inspect checkpoint ancestry before publishing a fork
or restoration since a push can publish its earlier contents too.

Capture is best effort within the turn observation deadline. Large
or incomplete changes, special index flags, tracked ignored files or
submodules can prevent dirty capture. A missing boundary is never
silently replaced with the current files. Local diff shows the change
during the turn (up to 64 KiB). Replace refs are unsupported.

Restore makes a fresh managed worktree at the end of the turn. Add
`--before` for the starting state. The original remains untouched.
Fork creates a separate development task from the result. It passes
only the selected successful turn's user messages and assistant answer
(up to 16 KiB each in retained events) plus your continuation to the
chosen provider. It starts a fresh session with the original check
names, default permissions and dirty capture off. Both actions support
`--dry-run`. Review the fork prompt before omitting that flag.

### Workspace files and terminal

In the local tree, select an agent and press `f`. Browse directories
with Enter or type a case-insensitive substring to search paths under
the current directory. Ctrl-R goes up or returns from a file to the list.
The list uses Git's tracked and non-ignored new paths (20,000 paths,
1 MiB total). Select an existing regular file, without symlinks.
For script output, press `l`, enter the script name and press Enter on
a diagnostic with a relative `path:line[:column]` without spaces.

- Read UTF-8 text up to 256 KiB and 8,192 lines with line numbers and
  basic coloring for comments and declarations. Type to filter lines.
  Use Up/Down or PgUp/PgDn, and Left/Right for long rows.
- Tab marks a line and clears the filter. Move to the other end of the
  range and press Ctrl-G to append an excerpt (up to 16 KiB) to that
  agent's draft. Without a mark it quotes one line. Tab again unmarks.
  Review the draft before pressing Enter to send.
- For a PNG, JPEG or WebP signature, Ctrl-G adds a workspace path
  reference. The provider needs a suitable tool and permission to read
  the image at that path. The reference can change with the file.
  No image bytes are embedded or uploaded by dgc.
- Inside tmux, `T` in the tree opens a shell window at the workspace.
  Ctrl-E in the text viewer opens that file in a new editor window.
  tmux paths containing `#` or `;` are unsupported. Esc closes the viewer.

The CLI also supports `dgc workspace edit WS src/lib.rs --editor vi`,
`dgc workspace terminal WS` (interactive shell) and
`dgc workspace terminal WS --tmux`. Editors default to VISUAL, then
EDITOR, then vi. Set these to a single executable name or absolute path.
These local programs run as you, outside daemon supervision.
[Terminal recording](docs/orchestrator/m26-screen.txt).

## Daemon

`dgc daemon {run [--detach] | start | stop | status}`:

- `run` runs the daemon in the foreground, logging to stderr; `--detach` starts
  it in the background in a new session and returns once it answers.
- `start` starts it in the background unless it is already running; `stop` asks
  it to shut down and waits until it has released its socket and lock.
- `dgc daemon stop --drain 10m` waits for running or starting agents,
  pending permissions, active workflow drivers, unfinished Run tasks and running scripts. It prints
  changing counts to stderr. The daemon checks its live sessions even if
  saved agent records are missing or stale. Other clients can keep working
  while it waits.
  On a busy timeout it leaves the daemon running and exits 124. Once idle,
  the usual shutdown and socket/lock wait apply. A protocol mismatch stops
  the drain request without terminating an older daemon. If the reply
  itself times out, shutdown status is unknown.
- `status` (starting the daemon if needed) shows its pid, protocol version,
  start time, containment mode, the `PATH` it runs with, and each provider's
  path and version (`tested` / `untested`, or `not found`).

A daemon started in the background (by `start`, `--detach`, or any other
command) logs to `<state>/daemon.log`. `DGC_LOG=error|warn|info|debug|trace`
sets the level (default `info`). Only one daemon runs per state directory.

Providers: at start the daemon uses `claude_path` / `codex_path` from
`<config>/config.toml` (absolute paths), or else finds `claude` / `codex` on its
own `PATH`, and runs `--version` once. A provider that is not found cannot run
agents. Providers inherit the daemon's environment. A daemon started on demand
starts in `/` and inherits its caller's environment after removing Git's
repository-local variables, including its indexed configuration pairs, Claude
nesting markers, and dgc's workspace and supervision markers. The daemon also
removes the same Git variables when it runs Git commands. Provider configuration
and credential variables stay in the inherited environment. To change the
environment, restart the daemon.

If Claude exceeds the control-wait event backlog limit during initialization
or an interrupt, dgc ends the provider session and marks the agent failed
with `Claude event backlog exceeded the limit`.
During normal output, dgc pauses reads when the backlog fills and resumes
them as events are delivered.

When the daemon stops it ends every agent's provider process; after a restart
those agents show as `stopped` and `dgc resume` continues them from their
provider session. After an abrupt daemon stop, restart checks the history of
agents that were running, waiting for permission, or idle and records their
unanswered permission requests as `cancelled`. The scan ends at the latest
turn start or 768 KiB of retained log data, whichever comes first. It runs
before dgc appends recovery events, so log rotation during recovery cannot
hide a request from the scan. When requests need cancellation, dgc saves
the turn result and the cancellations together. This step needs temporary
space for a copy of the current event log plus the recovery events. A retry
reclaims an unfinished private copy named `.events.jsonl.recovering` in the
agent directory. If the event sequence has too few numbers left for recovery,
dgc leaves that agent's state unchanged, logs a warning and continues
recovering other agents.

If an internal agent task stops unexpectedly, dgc ends the provider session,
cancels its pending permission requests, and marks the agent `failed` with
`actor stopped unexpectedly`. Use `dgc resume` to restart the agent.

## Projects and workspaces

`dgc project {add [PATH] | ls | rm ID}` registers a directory (default: the
current one), lists projects, or removes a project that has no active
workspaces. Project and workspace lists skip unreadable records and records
whose ID differs from the filename. Operations targeting a mismatched record
fail, even with `workspace archive --force`. If dgc cannot verify every
workspace record, it blocks `project rm` for all projects because it cannot
tell which project owns the missing information. Restore the affected
records from a known good backup before retrying.

`dgc workspace {create --project ID [--worktree --branch NAME [--base REF]
[--slug S]] | ls [--project ID] | archive ID [--force]}`:

- A local workspace (the default) uses the project directory and is never
  deleted.
- A worktree workspace is a git worktree dgc creates on a new branch (from
  `--base`, default `HEAD`) under `<worktrees>/<repo>-<id>/<slug>`.
- `ls` lists active workspaces.

Use `dgc workspace archive ID --dry-run [--into refs/heads/main]` first.
This read-only check leaves scripts and agents running. It shows the path,
recorded base, removal decision and whether Git would be asked to delete
the branch safely. With `--into`, the comparison separately checks the work
against the specified ref. A clean and merged comparison does not authorize
deletion. Check `allowed` in JSON for the recorded-base decision. The real
archive checks again. Preview cannot be combined with `--force`.

Archiving a workspace stops its scripts before checking worktree safety. If
that check refuses the archive, the scripts stay stopped and the agents
remain unchanged. Before archiving any agents, dgc checks the workspace's
agent records against the live sessions. If a live agent's record is
missing, unreadable or disagrees about workspace membership, the archive
stops even with `--force`. Check storage and retry after restoring the
record. If the checks pass, dgc archives the agents. For a worktree
inside the managed directory, it also removes the worktree (`git worktree remove`)
and safely deletes its branch (`git branch -d`). The safety check refuses a
worktree with uncommitted or untracked changes or commits unreachable from its
recorded base. The error names the reason. With `--force`, dgc removes the
worktree and force-deletes its branch. The check is reachability from that base commit only,
so a branch already merged into main that still carries commits beyond its base
also needs `--force`. Untracked files count as work regardless of git's
`status.showUntrackedFiles`, but gitignored files in the worktree (build output,
`.env`, ...) are removed by a non-force archive, since git treats them as
disposable. When git refuses the safe branch delete the branch is kept and
`archive` prints `branch kept: NAME` (`--json`: `"branch_kept": true`, and
`"worktree_removed"` tells whether the directory was removed). If the project
directory was deleted or moved, archiving one of its worktree workspaces (no
`--force` needed) only archives the record and prints
`worktree kept on disk: PATH`: delete the leftover directory under
`<worktrees>/` yourself. The project can then be removed.

Direct agent creation, resume, and a handoff that starts an agent wait
while their workspace is being archived. Once the archive succeeds, dgc
refuses those requests for that workspace. A resume or handoff stops if the
recorded workspace changes while the request waits. Direct creates, resumes, and
handoffs in other workspaces proceed independently. Scheduled launches and
script starts in every workspace wait for a running archive to finish. A
handoff preview (`--dry-run`) can proceed while its source is available.

Large workspace and Run listings are collected across byte-limited responses.
`workspace path`, `show` and script trust look up the requested workspace
directly. `logs --since` seeks within each retained generation.

## Parallel runs

Use `dgc runs` for independent tasks in a registered Git project. Each task
gets its own managed worktree, branch (`dgc/<task-id>`) and root agent. The
daemon resolves the required base once, so a branch moving while tasks are
queued never changes their starting commit. Local uncommitted changes in
the original checkout are excluded.

```sh
dgc runs start --project "$PROJECT" --base refs/heads/main --provider claude \
  --request-id review-42 --task 'Check the CLI help' --task 'Review the parser'
dgc capacity [--project PROJECT]
dgc runs blocked [--project PROJECT]
dgc runs ls
dgc runs ls --project "$PROJECT"
dgc runs show "$RUN"
dgc runs show "$RUN" --json
dgc runs stop "$RUN" "$ATTEMPT"
dgc runs retry "$RUN" "$FAILED_ATTEMPT"
```

- Supply 1–32 nonempty prompts with repeated `--task`. The provider is
  `claude` (manual) or `codex` (workspace-write). Run agents have no dgc MCP
  server. Only the user can start, inspect, stop or retry a run through these RPCs.
- Start returns the run ID immediately after reservation. Use the same
  `--request-id` (up to 256 bytes) and identical inputs to recover a lost
  receipt. Reusing the ID with different inputs fails. A new ID starts new work.
- The daemon runs up to two attempts across all runs. Set the top-level
  `run_concurrency = 1` in `config.toml` to lower the limit. Restart with
  `dgc daemon stop` after upgrading or changing the setting. Waiting for
  approval or for process shutdown still occupies a slot.
- At an agent limit, an unstarted attempt stays queued without using a run
  slot. The oldest eligible ticket goes first, including another project when
  the first is full. Use `capacity` for global and per-project usage and
  `runs blocked` for reasons and IDs. Inspect `stop_unconfirmed` manually.
  A zero agent limit disables new runs.
- `ls` lists runs newest first. `show` includes the pinned commit, each task's
  workspace, and every attempt with its agent, turn and status. IDs are
  reserved before a workspace or process exists. Use `dgc logs AGENT` for
  output, `dgc permit ls` for pending requests and `dgc workspace ls` for paths.
  With `--json`, mutations return `{"id":"run_…"}`, `ls` returns a `runs` array
  inside an object and `show` returns one run. Attempt records include
  `state`, `status`, `stop_requested` and `stop_confirmed`.
- Stop targets one current attempt. A turn result alone cannot release its
  slot. After restart, ordinary queued tasks are interrupted. The daemon
  can restore an unlaunched reservation from a confirmed
  [background workflow](#background-workflows). Uncertain launches and
  results require review.
  An unconfirmed stop continues to count against the limit.
  For new attempts the daemon records whether the provider reached exec
  and the process group it started in. After startup failure or a daemon
  crash, it checks this evidence on restart, when listing runs and while
  waiting for capacity. A confirmed failed launch frees a slot. A crashed
  attempt can still show **outcome unknown** with `stop_confirmed: true`
  once its process and group are gone. This frees capacity for new work
  without replaying the prompt or making an unknown outcome retryable.
  Missing or inconsistent records (including older attempts without this
  evidence) keep the slot reserved. Inspect `dgc --json runs show RUN`
  and `dgc logs AGENT` before deciding how to proceed.
- Retry accepts only the latest failed attempt after confirmed shutdown.
  It starts a fresh agent in the original checkout. The branch and HEAD must
  still match the recorded branch and base. Running agents or scripts,
  pending changes and untracked files block reuse. Inspect and preserve
  any work first. Failure and cancellation keep the worktree and history.
- `dgc resume AGENT` and review feedback share the run limit with new tasks
  and retries. Both require a free slot now. A retry can wait in the queue.
  Only the latest finished attempt can resume, after confirmed shutdown,
  with its original provider session, an empty queue and a quiet workspace.
  A manual resume keeps its slot even when idle. Archive the agent to end
  the session if you no longer need it. Review feedback stops after one turn.
  Neither changes the original attempt result. After a crash, the daemon
  needs shutdown evidence for that specific resume before reusing the slot.
- `runs ls`, `runs show` and the TUI show global slots used/limit and the
  slot holder separately from the original result. A resumed session can
  hold a slot after the original attempt ended. `runs stop` rejects ended
  attempts. A slot with unconfirmed shutdown remains occupied.
- If worktree creation failed before launch, remove the cause (for example
  a conflicting branch) and use `runs retry` with the failed attempt ID.
  Setup uses the pinned commit again only when all prior attempts failed at
  creation and there is no workspace record. Partial checkouts, dirty trees
  and unknown outcomes still require inspection.
  [Terminal recording](docs/orchestrator/run-slots-screen.txt).

In the TUI select a project and press `B` to browse runs, then `n` to start
two tasks. Enter the base and both prompts, moving with Tab. Choose the
provider with Left/Right and press Enter on that field to start. In the
browser, Left/Right moves between runs and Up/Down selects an attempt.
Use `x` to stop or `r` to retry, then Enter to confirm or Esc to cancel.
Esc closes the browser. Review pending requests from the tree with `p`.
See the [recorded run and restart](docs/orchestrator/parallel-runs-screen.txt).

### Roles, dependencies and integration

Use `runs start --provider claude --profile NAME` to pin the model and mode
of a matching launch profile at reservation time. Profiles that enable MCP
or auto-approval are rejected. Omit the profile for the defaults above.

- Repeat `--depends-on RUN` to include earlier results. Each prerequisite
  must belong to the project. The latest attempt of every task must have
  succeeded and stopped. Commit all changes first. A busy checkout, pending
  shutdown, missing registration, dirty tree or conflict blocks admission.
- `dgc runs integrate RUN --branch verification-42 [--script check]` creates a
  separate managed worktree and prints its workspace ID and path. Git combines
  the task commits using [merge-tree](https://git-scm.com/docs/git-merge-tree)
  and [commit-tree](https://git-scm.com/docs/git-commit-tree) on the run's
  pinned base. This requires Git with `merge-tree --write-tree`. Original
  branches, indexes and checkouts stay in place. No push or merge to the
  target branch is performed.
- The optional script must already be trusted. A failed script launch leaves
  the printed workspace available. Inspect `dgc script ls --workspace WS`,
  review `dgc script trust --workspace WS` if needed, then use
  `dgc script start check --workspace WS`. Check the exit status with
  `script ls` and output with `script logs check --workspace WS`.
  A successful launch alone does not establish a passing test.
- Use `dgc runs integrate RUN --branch trial --script build --script test --wait`
  for sequential, recorded checks (up to 32 distinct names). Without
  `--wait` one script starts asynchronously. Use `runs integrations RUN`
  to find each workspace even if launch failed, then `runs verify WS
  --script test --wait` to run another check. The workspace ID identifies
  the integration. Use `dgc diff WS --base BASE_SHA` for the original diff.
- Waiting returns zero only for the exact requested checks passing on the
  unchanged checkout. `--timeout 30s` stops waiting (124), leaving a started
  script running. Disconnecting does not start remaining checks. Run history
  preserves source attempts, commits, linked finding numbers, and each
  launch and exit (up to 128 launches per workspace, then create a new integration). JSON `passed` requires every configured check's latest
  result, matching trusted configuration, and current Git snapshot. An
  incomplete or changed snapshot, missing exit or signal cannot pass.
  Changes outside Git's snapshot (including ignored files) are not tracked.
- `dgc child PARENT --workspace WS --profile NAME "task"` lets the user
  assign a child to another registered dgc worktree of the same project.
  Create the worktree first. The profile must disable auto-approval.
  The parent retains its normal MCP authority over descendants. Choose a
  parent you trust with this task. MCP creation itself stays in the caller's
  workspace. Worktrees separate checkouts and share the Git repository.

Optional daemon limits in `config.toml` apply to new launches and resumes
including schedules. Each unset limit is unbounded. Live sessions include
idle agents and agents waiting for approval. A full limit rejects admission.
Lowering a limit does not kill sessions or discard existing messages.
The separate `run_concurrency` cap still applies.

```toml
[limits]
max_running_agents = 6
max_running_per_project = 3
max_children_per_agent = 4
max_queued_messages = 30 # per agent, for new queued messages
```

## Workflows

Keep the definition in an explicit TOML file. In this example, define
`developer` and `reviewer` in the daemon's [launch profiles](#launch-profiles)
with MCP and auto-approval disabled. Give the reviewer a read-only role.

```toml
[[workflows.feature.steps]]
name = "implement"
profile = "developer"
prompt = "Implement the agreed change and commit it in this worktree"

[[workflows.feature.steps]]
name = "review"
profile = "reviewer"
prompt = "Review the preceding commits"
depends_on = ["implement"]

[[workflows.feature.steps]]
name = "test"
script = "check"
depends_on = ["implement"]

[[workflows.feature.steps]]
name = "confirm"
require_user = true
depends_on = ["review", "test"]
```

```sh
dgc workflow run feature --file workflow.toml --project "$PROJECT" \
  --base main --request-id feature-42 --dry-run
```

Remove `--dry-run` to advance all ready steps once. Repeat the same command
and request ID after a prerequisite finishes or the daemon restarts. A run
receipt is reused across invocations. The first step pins the base commit.
Changing the plan, input, project or resolved profile settings requires a
new request ID. When reusing a downstream step, dgc checks the attempt IDs
and committed heads of its prerequisites. If the implementation changed
after review, use a new request ID to obtain a fresh review. `--prompt`
supplies a fallback for steps with no prompt.
Use 1–32 steps with distinct names. Names and request keys accept 1–64
ASCII letters, digits, underscores and hyphens. Unknown dependencies and
cycles fail before launch. Dry runs only check the local plan and its order.

Each profile step has its own worktree. Commit changes before dependent
agents start. For a new dependent profile step, `workflow show`, `wait` and
`run` rehearse the merge of the committed heads. Git may write temporary
objects. The probe leaves source branches, indexes and worktrees intact.
An unavailable prerequisite or merge blocks advancement. For a conflict,
inspect the step's `conflicts` and `conflict_count` in JSON or the paths
under the step in text output. A blocked merge makes `run` exit 5.

For example, suppose the existing `combine` workflow has a `join` step
depending on two conflicting profile steps. Repeat its original command
with a resolver and a check.

```sh
dgc workflow show combine.ticket42
dgc workflow run combine --file workflow.toml --project "$PROJECT" \
  --base main --request-id ticket42 --resolve join --provider codex \
  --check check --timeout 15m
```

- Choose `claude` or `codex`. A dedicated one-turn agent edits a separate
  worktree containing conflict markers. Inspect `resolver` for its run,
  agent, workspace, attempt and check. Exit 4 means a permission is pending.
  Review it separately and repeat the command. The foreground wait defaults
  to 15 minutes. Exit 124 stops waiting and leaves submitted work intact.
- After the agent succeeds and stops, dgc requires unstaged edits confined
  to the conflicting paths, without markers or mode changes. Automatic
  resolution supports at most 32 regular UTF-8 text files up to 1 MiB each
  and 8 KiB of path names. Handle unsupported conflicts manually.
- dgc runs the named script (default `check`) from a trusted `dgc.json`.
  For `review_script_trust`, inspect `dgc script trust --workspace WS` in
  the resolver workspace before retrying. For `check_failed`, fix the
  checkout or explicitly retry the same snapshot with
  `dgc review verify AGENT SCRIPT --snapshot HASH`. For a failed agent,
  use `workflow retry` with the step name and the resolver's failed attempt
  ID after shutdown. Then repeat the same `--resolve` command.
- Exit 5 means the target could not advance. Only a passing check on the
  current snapshot, unchanged prerequisites and satisfied gates allow the
  dependent step to start. Exit 0 acknowledges its reservation. Look for
  `resolved_by` on the step. Its worktree starts at a merge of the source
  heads without the marker commit in its history. Repeat the ordinary
  workflow command for later steps. `show` and `wait` never launch work.

You can also [review the conflict and run each action in the TUI](#workflow-conflicts-in-the-tui).

For manual recovery, merge one prerequisite's commit into the other
stopped, clean worktree.
Resolve the conflicts there, review the result and commit the merge.
Check `workflow show` for other steps that depend on the head you changed.
If dgc already reserved a Run against its old commit, even one still
queued, use a new request ID. Otherwise repeat the original workflow
command with the same request ID.

A script step must depend directly on one profile step.
It checks verification evidence for that step's current snapshot. Add
`--start-checks` to launch missing checks from a previously trusted
`dgc.json`. Inspect failures and use `review verify` for an explicit retry.
Use `--confirm confirm` to acknowledge the named checkpoint for one invocation.
This has no effect on provider permission requests. `--json` reports step
states and a `complete` flag. Exit 0 means the advancement request succeeded.
No scheduler runs the remaining steps in the background.

Use the workflow ID `NAME.REQUEST` printed by the first run.

```sh
dgc workflow ls
dgc workflow show feature.ticket42
dgc workflow wait feature.ticket42 --timeout 1m
dgc workflow pause feature.ticket42
dgc workflow resume feature.ticket42
dgc workflow retry feature.ticket42 implement ATTEMPT_ID
dgc workflow cancel feature.ticket42
```

The daemon stores step metadata and an input digest under `workflows/`.
For single advances, repeat the original command and file to advance.
Show and wait are read-only. Pause blocks additional steps. Resume restores
the previous mode. Cancellation permanently ends advancement for this ID.
Both pause and cancellation leave
already submitted runs and checks alone. To stop one, use `runs stop` or
`script stop`. Retry accepts only the named failed attempt with confirmed
shutdown and a clean checkout. Use the workflow command to retry these runs.
Repeat any required `--confirm STEP` on the retry itself.
Upgrade both CLI and daemon together. In the TUI press `B` for the
[workflow ID, step position and phase](docs/orchestrator/workflow-screen.txt).

Wait returns 0 for completion, 1 for an action or pause, 3 for failure, 4 for
permission, 5 for review, 6 for interruption or cancellation and 124 for
timeout. Manual confirmation remains invocation-only. Add a separate step
with `require_review = true` or `require_integration = true` depending on
one profile step. Neither submits work automatically.

- `require_review` requires the latest independent review of the current
  turn and snapshot to succeed with no open findings. The final answer
  must be a JSON object such as `{"verdict":"approved","findings":[]}`
  (4096 bytes maximum). Free text, unfinished messages and malformed answers
  are inconclusive. If the latest reviewer was purged or the review predates
  the saved reviewer identity, request a new review.
- `require_integration` requires a passing integration of the same attempts
  and committed heads.

Add `required_checks = ["lint", "test"]` to the integration step to require
both scripts on the newest integration for these heads. An unsuccessful or
missing latest follow-up blocks progression even when the original Run passed.
`runs wait` still reports the original attempts.

`review show` reports the model verdict separately from execution. For
`changes_requested`, use `dgc review import REVIEWER --snapshot HASH` to
copy up to 16 structured findings into private notes. Each needs severity
(low, medium, high or critical), file, positive line number, description and
reproduction. Identical notes on this snapshot are skipped. Resolve the notes
and request a new review after fixing. No model verdict grants permission.
Missing history, an incomplete review list or changed target requires inspection.

### Background workflows

Use `G` in the TUI or add `--background` to `workflow run` for a graph
containing only agent steps. Each step must have a launch profile with
MCP and auto-approval disabled. For example, save just the first two
steps of the example above as `agents.toml` and run

```sh
dgc workflow run feature --file agents.toml --project "$PROJECT" \
  --base main --request-id ticket43 --background
dgc workflow show feature.ticket43
dgc workflow wait feature.ticket43 --timeout 10m
```

After registration, the daemon runs independent tasks within the configured
limits and starts the next group when the current group has succeeded and
stopped. It checks roughly every two seconds. Closing the TUI or disconnecting
leaves this running. A permission request waits for a human response.
The daemon never grants permission. A conflict, dirty prerequisite,
failure, interruption or uncertain outcome stops automatic advancement.
Inspect the steps before continuing. Explicit script, review, integration
and manual confirmation steps still use the foreground CLI. For automatic
testing and review of every agent step, enable a development cycle below.

- `workflow pause ID` suspends new submissions and retains the plan.
  `workflow resume ID` allows the daemon to continue an armed plan.
- `workflow stop-auto ID` (or `s` in the progress view) disables future
  automatic submissions. Already submitted tasks keep their slots or
  queue positions. Use `runs stop` to stop an individual attempt.
- `workflow show ID` reports the mode and stop reason. JSON includes
  `auto_advance`, `phase` and `auto_stop`. Inspect the workflow after
  a lost reply before submitting anything again.

While enabled or paused, the private workflow record (0600) includes
the reviewed prompts, profile binding and Run receipts. The daemon can
restart without the original file. It rechecks profiles, reuses completed
work, and restores matching queued attempts that never began launching.
It never resends a started or uncertain turn. A profile change blocks
recovery. Use a new request ID for a changed plan. The daemon clears the
extra prompt copy when automation completes or is disabled. The local
TOML and individual Run histories remain.

### Background development cycles

Enter a trusted test script name in **Cycle** in the TUI, or set
`cycle_check` on the workflow and use `workflow run --background`.
Leaving it empty in the TUI keeps the usual agent-only behavior.
For example, with a launch profile named `dev` and a test named `check`

```toml
[workflows.feature]
cycle_check = "check"

[[workflows.feature.steps]]
name = "implement"
profile = "dev"
prompt = "Fix the reported regression and add a regression test."
```

Both providers must be available. Review the project's `dgc.json` and use
`dgc script trust --workspace WS` if you trust it. The script runs in each
task worktree and in the final integration worktree, including code written
by agents. Choose a bounded test that exits and leaves the checkout clean.
This can consume several provider turns per task.

1. The daemon asks each author to commit their changes locally. A dirty
   checkout stops before testing. Review and commit the edits before
   re-enabling automation. No permissions are answered automatically.
2. After a passing check, Claude Code reviews Codex work in plan mode
   and Codex reviews Claude Code work in read-only mode. A failing test
   returns the script name and exit code to the author. A request for
   changes returns structured findings. The daemon repeats testing and
   review after a fix, with up to two repair turns per task.
3. Dependent tasks wait for current approvals. Once every task passes,
   the daemon merges the committed heads into a new local worktree and
   tests the combined result. Only a passing final check completes the
   local cycle. The original branch stays unchanged. Publishing requires
   [explicit GitHub delivery options](#github-delivery-from-the-daemon).
4. Reopen `G` or use `dgc workflow show ID` to see repairs, reviewer IDs,
   integration status and workspace ID. Use `dgc workspace path WS` to
   inspect the result. See the [terminal captures](docs/orchestrator/development-cycle-screen.txt).

Repeated identical failures without changes, inconclusive reviews, stale
evidence, uncertain delivery and a failed integration check stop automation.
Inspect the work before starting a new workflow. For a conflict, inspect
the affected heads and resolve manually before starting a new cycle.
The interactive resolver applies to foreground workflows.

### GitHub delivery from the daemon

Use the local CLI to authorize publication and a merge for one background
development cycle. Use a local base branch at the exact GitHub base SHA.
For example, with the `feature` definition above and a pull request workflow
named `CI` with two mandatory job names

```sh
dgc workflow run feature --file feature.toml --project "$PROJECT" \
  --request-id ticket44 --base develop --background \
  --publish owner/repo --pr-title "Fix the reported regression" \
  --ci-workflow CI --require-job Build --require-job Test --merge
dgc workflow show feature.ticket44
dgc workflow wait feature.ticket44 --timeout 60m
```

- This authorizes real network writes including updates after CI repairs.
  The daemon must have Git push access and an authenticated GitHub CLI
  (`gh`) for github.com. It never asks the client for credentials.
  Set `--pr-body-file PATH` for an optional public description of up to
  8192 bytes. The private workflow record retains the PR text, targets,
  revisions and delivery state. Keep secrets out of the text.
- Use up to 30 agent steps. Names starting with `dgc-ci-` are reserved.
  The daemon checks one matching GitHub origin push URL. Git URL rewrites,
  any commit that changes `.github/workflows` or `.github/actions` (even if
  a later commit reverts it), a moved base, unexpected branches or a
  changed PR head stop publication. The daemon pushes a tested commit to a new `dgc/integration-<run>` branch. Each push
  requires the remote branch to be absent or at the last observed SHA, and
  the new commit must descend from it. The daemon never rewrites history,
  approves reviews, bypasses branch protection or deletes branches.
  Git hooks such as `pre-push` run in the tested integration worktree.
- Supply every mandatory job with `--require-job`. The daemon checks the
  current PR, commit, branch, workflow and review threads. It checks that
  required jobs match the latest attempt of the latest completed Actions
  run. It waits until every workflow on this branch and SHA has finished,
  including push workflows. It stops if this SHA has more than 100 runs or
  the required run has more than 100 jobs.
  The GitHub CLI needs read access to Actions. The daemon requires two
  green observations at least 30 seconds apart before requesting a merge
  commit with an exact head SHA. The repository must allow merge commits.
  Before the request the daemon reads the PR, base and checks again, then
  confirms the local approvals and findings. A changed target or a new
  finding stops the merge. The merge API itself compares only the head, so
  a base changed after that last read is not refused. Use branch protection
  to enforce an up-to-date base at merge time. Completion requires reading
  back the merged PR. Monitor any subsequent base branch CI separately.
- A failed required job can start up to two repair tasks using the first
  step's profile. Each starts from the failed SHA and receives the job
  name to reproduce locally. Repairs can start while reviews are pending
  and when other checks failed too, once all checks have finished.
  The merge still waits for any required approvals. Raw CI logs and review
  comments are excluded.
  Local tests, cross-review and integration verification run again before
  updating the same PR. Missing or skipped required checks cannot pass.
  Incomplete results and unrelated failures cannot trigger a merge.
- Close the TUI freely. Reopen `G` for progress or use `workflow show`
  for the branch, head, PR link and stop reason. [Terminal captures](docs/orchestrator/github-delivery-screen.txt)
  show an isolated exercise. Permissions still require human action.
  Use `workflow pause`, `resume` or `stop-auto` as above. A submitted
  remote operation may finish after a stop. Monitoring waits up to 120
  polls per head. Failed reads count, and both green observations must fit
  in that limit. It stops after three consecutive read errors, including
  the last read before a merge and a merged PR without a merge commit.
  Other delivery errors stop automatic advancement at once. A Git or `gh` call that exceeds 20 seconds is stopped
  together with its hooks and helper processes. To retry observation after a
  stop, inspect GitHub first and repeat the same CLI request. After the
  repair limit this checks the same commit again, such as a CI rerun,
  without further repairs. An uncertain push, PR creation or merge is
  checked against GitHub before further progress and is never blindly resent.

### Parallel workflows in the TUI

Select a project in the tree, press `G` (or choose **Create and monitor
workflows** from `?`) and press `n`. Use a terminal at least 76 × 18.
See the [terminal captures](docs/orchestrator/workflows-screen.txt).

1. Enter a workflow name, Git base (default `HEAD`) and **new local .toml
   path**. Optionally enter a [Cycle test](#background-development-cycles).
   Tab / Shift-Tab move between fields. Press Enter to edit tasks.
   This file includes every prompt. Use a private directory outside the
   repository. The TUI creates it with mode 0600, refuses overwrites,
   symlinks and parent traversal, and resolves relative paths from its
   working directory.
2. Press `n` for each agent task. Enter a unique name and a prompt, then
   select a [launch profile](#launch-profiles) with ←→. Profiles that
   enable MCP or auto-approval are excluded. In the dependencies field use
   ↑↓ and Space to toggle any number of other tasks. Press Enter to save
   the task in memory. Use `e` to edit, `d` to delete and `h` for settings.
   Names use 1–64 ASCII letters, digits, underscores or hyphens. You can
   define up to 32 tasks. Remove incoming references before deleting a
   task. Cycles are rejected.
3. For example, leave two tasks independent and select both as prerequisites
   of a third. Press `g`, review the plan with PgUp/PgDn and press `y` on
   the last page to save and run. Independent tasks use separate worktrees
   and run in parallel as slots permit. Commit prerequisite edits before
   downstream work can use them.
4. Follow the progress bar, active count, task states, providers and
   dependencies. Use ↑↓ for details. **DAEMON AUTO** confirms that the
   daemon owns [automatic advancement](#background-workflows). You can
   inspect a step with Enter in the [conflict screen](#workflow-conflicts-in-the-tui),
   leave with Esc or quit the TUI. Press `s` to stop automatic advancement.

Reopen `G` and select the workflow with Enter. Use `R` to refresh.
Return to the tree and use `p` to review permissions. To re-enable
automation after it stops, press `g` on the progress screen, supply the
original TOML path and any original CLI `--prompt`, then review and confirm
again. The definition and profiles must match the stored digest. A disconnect
keeps a draft in the running TUI. Closing the TUI loses unsaved drafts.

### Workflow conflicts in the TUI

Press `W` in the tree or choose **Workflow conflicts and resolution** from
`?`. Select an existing file-based workflow with ↑↓ and press Enter.
The [terminal capture](docs/orchestrator/conflicts-screen.txt) shows a
conflict between two test additions and the check result.

| Key | Action |
|---|---|
| ↑↓ / ←→ | Select a step / conflicting file |
| `[` / `]` | Previous / next conflict in the original merge |
| PgUp / PgDn / Home | Scroll the excerpt or return to its start |
| `c` / `x` | Launch Claude Code / Codex in a dedicated worktree |
| `D` | Inspect the resolver's current diff and checks. Esc returns here |
| `v` | Verify the current resolution, including a retry after a failed check |
| `r` | Recheck the passing evidence and submit the dependent step |
| `t` | Retry a failed resolver attempt after shutdown |
| `m` | Select or clear a manual checkpoint on its step. Each confirmation lists the selected gates |
| `R` / Esc | Refresh / go back |

Use a terminal at least 76 columns wide and 18 rows high. The numbered
excerpt comes from Git's original merge tree. Each hunk shows up to 240
lines or 24 KiB with a truncation notice. Use `D` for edits after launch.

For launch, verification and resumption, enter the original local workflow
TOML path (default `workflow.toml`, regular file up to 1 MiB) and any original
`--prompt` fallback. Tab moves between fields. Choose the check at launch.
Enter validates the definition and profiles. Review the target and press
`y` to confirm or Esc to cancel. If the confirmation does not fit, enlarge
the terminal. A refresh never starts an agent, runs a check or resumes work.

Use a previously trusted script. If trust is missing, inspect
`dgc script trust --workspace WS` separately using the displayed workspace
ID. For a permission request, return to the tree with Esc, press `p` and
review it in the normal permission dialog. Reopen `W` to continue.
If the inputs changed, refresh and review the new state before trying again.
After `check_passed`, press `r` to submit the step. The screen follows its
status and shows both the resolver and downstream run IDs.

## Following GitHub delivery

Use the local CLI with authenticated GitHub CLI (`gh`) access to GitHub.com.
Use the base repository, PR number, and exact target branch.

```sh
dgc delivery watch --repo owner/repo --pr 42 --base develop --run "$RUN" --workflow CI --timeout 15m
dgc delivery show "$RUN"
dgc delivery watch --repo owner/repo --pr 42 --base develop --through-merge --draft
```

- The optional Run link is immutable. A linked PR head must match the clean, stopped single task HEAD or a passing integration for the current attempts and commits. A mismatch returns 1 without creating a link. Only repository, number and base are
  recorded under `deliveries/`. Only local user clients can watch. The
  daemon receives no login data or comment bodies. GitHub operations are
  read-only. Review draft text as untrusted external input. Nothing is
  posted, sent to an agent, merged or deleted.
- Watch checks the PR head, Actions runs, check runs, commit statuses and
  unresolved inline review threads. After merge it requires a push run on
  the merge SHA and base branch. Repeat `--workflow NAME` for each workflow
  expected to appear. Without names, the watcher cannot predict future jobs.
  Each matching workflow needs a successful job from its own check suite.
  Missing PR associations (for example on some fork builds) stay pending.
  Skipped jobs are listed separately. Cancelled or neutral results cannot pass.
- Polling prints changes only, with two stable observations 30 seconds apart
  for success. `--once` returns a single observation. Use `--through-merge`
  to keep waiting after PR checks pass. Codes are 0 for success, 1 for an
  incomplete snapshot or query error, 3 for failed CI, 5 for pending review
  and 124 for timeout. Limit each query to 100 runs, checks or statuses and
  50 review threads. Incomplete pages prevent a passing result.
- After merge, a linked Run can show stopped, clean worktrees reachable
  from the merge commit available locally. This comparison never overrides
  normal archive checks. Missing commits, squash merges and dirty worktrees
  can leave the candidate list empty.

## Reviewing a run

Compare implementation reports, independent reviews, open findings and actual
checks with `dgc runs compare RUN`. Matching paths across tasks indicate possible
overlap. Missing evidence is marked incomplete. Use `dgc turns AGENT` for
the last 24 turn observations and `dgc review status AGENT` for a single
attempt. Add a private finding with `review note AGENT --snapshot HASH --text TEXT`.
Use `review resolve AGENT NUMBER [--reopen]` to update it. These annotations
send nothing to the provider. See the [quality guide](docs/orchestrator/quality.md).

Press `D` on an attempt in `B`, or on an agent or workspace in the tree.
Use Up/Down, Page Up/Down, Home/End and Left/Right to read the patch.
`R` reloads, Esc returns. [Recorded example](docs/orchestrator/run-review-screen.txt).
Restart an older daemon after upgrading to pick up the new methods.

In this pane, use `c` to draft a line comment, `u` to undo, `s` then Enter
to send the drafts and `v` to run a named trusted script. Use `m` with no
drafts to send a follow-up to a stopped task. Press `C` (Codex) or `L`
(Claude), then Enter to request an independent review. Esc cancels.
Use `t` for review results and `R` for the current patch. Only the latest
matching review with complete history is marked current. If sending a
follow-up fails, check the logs before retrying. Press `m` to reopen the
draft, or reload the patch with `R` first if it changed. Actions require
a run agent with a complete snapshot.

On an untracked filename, `f` loads the same preview as
`dgc diff AGENT --file PATH --snapshot HASH`. Only a complete snapshot
with a regular UTF-8 file up to 24 KiB and no NUL bytes includes the body.
Preview lines are informational. Anchor comments to the filename.
[Development session recording](docs/orchestrator/development-screen.txt).

- `dgc workspace path WS` prints the active checkout path. `dgc show AGENT`
  includes the path and branch when available.
- `dgc diff AGENT_OR_WS [--base REF] [--stat]` shows the current checkout in
  four sections. Committed compares the run's pinned start commit to HEAD
  (otherwise the recorded base or HEAD), staged compares HEAD to the index,
  unstaged compares the index to disk, and untracked lists non-ignored paths.
  Retries share a checkout. Earlier turns retain their recorded results but
  the patch is live. Use the agent ID to see the original attempt's outcome,
  unverified model text and per-turn token counts. Missing counts are
  unknown (`null` in JSON). For Codex, `usage.turn` holds the change in
  cumulative thread counters across the turn, including multiple model calls.
  Older logs, the first turn after resume, missing baselines and decreases
  can leave counts unknown. Older events outside the recent event window
  can be unavailable. The model preview is limited to 4 KiB.
- Use `dgc --json diff AGENT` to obtain `diff.snapshot` or copy the Snapshot
  from the full text view. Protocol 11 pages each section at 24 KiB.
  Use `--files` to list paths, `--file PATH` for a literal path, and
  `--page N` (starting at 1) or `[` / `]` in the TUI to move between pages.
  Pass `--snapshot HASH` to pin subsequent reads. The TUI pins complete
  snapshots automatically. A changed checkout requires a reload.
  Page boundaries can split very long lines. Use the section's original
  row numbers (`first_rows` in section order) for notes on a patch.
  Review the full patch before acting. Each page identifies the same
  complete checkout. Stats, sections over 8 MiB, truncated path lists
  (over 4,096 paths) and uncheckable untracked files (including symlinks,
  more than 1,024 files or over 32 MiB total) are preview only. A changed
  worktree branch or a dirty submodule also prevents a complete snapshot.

**Verification.** Inspect and trust the checkout's `dgc.json` with
`dgc script trust --workspace WS`. Press `v`, enter the script name and
press Enter, or use `dgc review verify AGENT SCRIPT --snapshot HASH`.
This starts the named script asynchronously. Reload to inspect the latest
check. Its private record includes the turn, script, command, directory,
OS, architecture, shell, times, exit status and start/end snapshot hashes.
Only an observed, uninterrupted exit 0 with matching start, end and current
snapshots passes. The trusted `dgc.json` must also match the configuration
used at launch, including when Git ignores that file. A nonzero exit fails. Missing evidence, a stopped check,
an outdated snapshot and no check are distinct from a pass. A model's
report never counts as verification.

Use `dgc review checks AGENT` to see up to 32 distinct scripts, newest
first. Starting a script replaces its own previous result immediately.
Every row is compared against the current checkout. A passing latest check
does not clear another script's failure. In `--json diff`, `verification`
and `evidence` describe the latest launch, and `checks` has one summary
per retained script. The history covers only the scripts you ran.
[Example with two checks](docs/orchestrator/supervision-screen.txt).

**Independent review.** Run
`dgc review request AGENT --provider codex --snapshot HASH`
or select `--provider claude`. Keep the reviewer ID. Use
`dgc review show REVIEWER` to check the original turn and snapshot
against the active checkout and see a recent answer preview (4 KiB).
Use `dgc logs REVIEWER` for the conversation. A match compares the
current checkout with the requested one. Changes made and reverted
between observations may go undetected.

The reviewer is a standalone, one-turn agent in the same worktree, outside
the run slot count. It starts a fresh conversation without the dgc MCP
attachment or the original transcript. It uses Codex `read-only` or
Claude `plan`, with the provider's own settings and permissions. The worktree
is shared and can change. Review the provider's requests before responding.
The daemon rechecks the snapshot after provider initialization, before
sending. During that review it refuses follow-up messages, including steering
and interrupt-and-send. You can still respond to requests or interrupt the turn.
No review is forwarded automatically or counted as verification.
An active review can show a `pending` verdict while waiting for a permission.
After a one-shot review finishes or is interrupted, `task wait` waits for
the reviewer to stop before returning the next task state.

**Feedback.** On a patch row press `c`, type a note and press Enter to
keep it locally. Use `u` to undo the last note, `s` to preview all notes,
then Enter to send or Esc to go back. Leaving the pane with drafts asks
before discarding them. Drafts live only in this TUI. From the CLI use
`dgc review send AGENT --snapshot HASH --notes FILE`. FILE holds a JSON
array such as `[{"section":"staged","row":7,"text":"Handle empty input"}]`.
Count rows from 1 within committed, staged, unstaged or untracked, including
Git headers. Up to 64 notes fit in one 32 KiB feedback prompt.

Verification, independent review and feedback require the latest completed
attempt with confirmed shutdown
and a quiet workspace. Send resumes the same provider session for a separate
turn, preserving the original result. dgc rechecks the patch and untracked
contents before resuming and again before sending. If they changed, undo
old drafts, reload and review again. If the connection breaks, inspect
`dgc logs AGENT` before resending. Review does not merge, push or post a PR.

## Monitoring and waiting

- `dgc doctor [--project PROJECT]` checks the current daemon, providers,
  directory permissions, missing workspaces and recovery status.
- `dgc usage [--today] [--project PROJECT | --agent AGENT | --run RUN]`
  summarizes retained samples and elapsed time. Use `--include-children`
  with an agent. Missing usage stays unknown.
- `dgc storage [--warn-bytes N] [--archived-days N]` reports retained bytes
  and previews cleanup eligibility. Doctor and storage never start a daemon.
  See [diagnostics, usage and cleanup](docs/orchestrator/health.md).

```sh
dgc status
dgc attention --json
dgc wait "$A" "$B" --any --timeout 30s
dgc runs wait "$RUN" --timeout 30m --json
```

- `status` summarizes starting/running, idle and failed agents, pending
  requests, queued Run tasks, global slots and schedules with recent issues.
  Counts come from several read-only calls and can change while reading.
- `status --storage` reports logical bytes of local agent records and events,
  Run ledgers, workspace records, schedules, scripts and daemon.log. It skips
  symlinks and excludes checkout contents. Counts can change during a scan.
  Agent purge leaves Run records and their original inputs in place.
- `attention` lists approvals, questions, plans, failures, unknown outcomes,
  queued tasks, occupied resume slots, unconfirmed stops and recent schedule
  issues without prompt or permission bodies. Run attempt rows include
  the task ID alongside the run and attempt IDs in both text and JSON
  (`task_id`), including in `--watch` output. Use `dgc task status TASK`
  to inspect a development task. A failed or unknown follow-up
  on a Run agent appears separately from the original attempt and its slot.
  A failed resume also appears if the provider stopped before the first
  follow-up turn. That failure has no turn ID.
  Timed rows are newest first.
  Press `!` in the tree for the same list. The TUI shows local requests
  and failures while fetching the full snapshot on a separate connection.
  Up/Down selects a row and Enter reveals its agent when available.
  Reopen to refresh. Use `B` for Run details. A dot (`•`) in the tree
  marks a completion or failure received in this TUI until you select
  that agent outside a dialog. This does not acknowledge a permission.
  [Terminal recording](docs/orchestrator/supervision-screen.txt).
- `dgc attention --watch [--bell] [--timeout 30m]` polls every five seconds.
  Add `--schedule-threshold 3` to notify after three consecutive failed,
  skipped or missed dispatches (range 1–20, default 1). The count resets
  after a successful launch or send. The watcher reports current issues,
  then newly visible items and successful turns.
  It suppresses unchanged rows and old completions on startup. Short-lived
  events between polls can be missed. Output contains IDs and status metadata,
  never prompts or permission bodies. `--json` emits one row per line and
  excludes `--bell`. A disconnect ends the watcher.
  [Terminal recording](docs/orchestrator/attention-screen.txt).
- `wait` checks the latest result when each agent settles. It waits for all
  by default (`--all`) or stops on a result with `--any`. Queued messages
  may move the agent to another turn. Queue discards after an interrupt do
  not hide its result. If the agent subsequently fails before another turn
  starts, `wait` reports that interruption as needing review. Archiving a
  failed agent preserves its failure or need for review in `wait`.
  `runs wait` pins the current attempt
  of each task at the first read, even if a retry starts later.
  The JSON report includes `reason` and per-target `status` and IDs.
  Only `runs wait` targets also include `task_id` and `workspace_id`.
- Exit codes are 0 for explicit success, 3 for failure, 4 for a pending
  permission, 5 for an unknown result, 6 for interruption, 124 for timeout.
  Unknown results and permission requests return immediately, even with
  `--all`. Use `--timeout` with s/m/h/d. A lost connection is an error.
  Waiting never answers a request, cancels work or retries. Old records
  without a turn result cannot establish success.

## Agents

### Recovering a lost response

```sh
dgc run --workspace "$WS" --provider claude --request-id build-42 "Build"
dgc send "$AGENT" --request-id follow-42 "Check the change"
dgc receipt show follow-42
```

IDs are optional, nonblank, up to 256 bytes and shared by regular run/send
within one daemon state root. Parallel runs have their own namespace. Keep
the original inputs and ID. An identical retry returns the same agent
(current state) or original send result. Changing the input is rejected.
Requests without an ID can be repeated intentionally. Upgrade the daemon
first. Older daemons cannot accept these new RPCs.

Receipts under `receipts/` retain IDs, input and key hashes, timestamps and
acceptance results indefinitely, including after queue cancellation or agent
purge. Use `receipt show` for historical results after purge. No prompt copy
is stored there. Only user connections may submit or inspect receipts.
`accepted` records dgc acceptance. Check the returned turn in logs or the
message ID in `queue ls` for later progress. A queued outcome stays queued
in this historical receipt even after cancellation. A rejected request needs
a fresh ID. If the final write or provider response was lost, `unknown`
prevents replay. Inspect the agent before deciding on a new request. This
does not guarantee exactly-once delivery by a provider.

- `run` and `send` accept `--file PATH` or `--file -` (standard input)
  in place of positional text. The file must contain nonempty UTF-8.
  Newlines are preserved. The encoded request must fit the 1 MiB frame.
- `dgc send ID --file task.md --follow` prints the send receipt and follows
  new events until the agent settles, with the same idle exit rule as
  `run --follow`. This is an agent stream. Queued, interrupted and steered
  messages may share it. Use `wait` to check the latest outcome.
- `dgc ls --workspace WS --state waiting_permission` filters the agent list.
  Either option can be used alone. `--state archived` includes archived agents.
- After restarting, `dgc resume --all --dry-run` lists stopped and failed
  agents to inspect. It never starts agents. Run constraints, provider
  availability and queued input still need review before `resume ID`.
  Bulk resume without a preview is unavailable.

- `dgc run --workspace ID [--provider claude|codex] [--profile NAME] [--model M] [--mode MODE]
  [--title T] [--mcp] [--follow] PROMPT` starts an agent and prints its id (`--json`:
  the agent record). Supply a provider or a profile. The title defaults to the
  prompt's first line (60 chars). The daemon cuts titles to 256 UTF-8 bytes
  at a character boundary, including schedule and handoff titles. Agent
  responses apply the same display limit to older records.
  `--mcp` enables the dgc MCP server for the agent. A profile with `mcp = true`
  enables it on every `dgc run` launch using that profile, with no per-launch
  opt-out.
  `--follow` then prints its events until it is idle, stopped, failed or
  archived. When the final state is reported, the exit status is 0 for idle
  and 1 for the other states.
- Model names accept up to 256 UTF-8 bytes and cannot begin with `-`.
  Agent creation, schedule creation and handoff previews check the explicitly
  supplied model, or the profile’s model when no model is supplied.
- Agent creation through the socket accepts up to 32 labels, with keys of
  up to 64 UTF-8 bytes and values of up to 256 UTF-8 bytes. It rejects
  requests that exceed these limits.
- `--mode` is the provider's permission mode. Claude: `acceptEdits`, `auto`,
  `bypassPermissions`, `manual`, `dontAsk`, `plan`. When neither `--mode` nor
  the profile specifies a mode, dgc starts and resumes Claude with
  `--permission-mode manual`. This overrides Claude's configured `defaultMode`.
  Codex: `read-only`, `workspace-write` (default; sandboxed commands inside the workspace run
  without asking), `untrusted` (asks before running commands), `full-access`.
  Auto-approve modes (Claude `bypassPermissions`, `auto`, `acceptEdits`; Codex
  `full-access`) let the provider act without asking: `run` always prints a
  `warning: ... auto-approve ...` line on stderr for them (also with `--json`),
  and `ls` marks such agents `auto-approve`.
- `dgc ls [--all]` (archived agents with `--all` or `--state archived`), `dgc show ID`,
  `dgc interrupt ID`, `dgc archive ID`, `dgc resume ID` (restarts a stopped or
  failed agent, reusing its provider session when available). For agents outside runs,
  resume sends the queued original prompt if the provider failed to start. A resumed
  agent created by a schedule stays available for follow-up input.
  If dgc cannot log the start of a resume, it attempts to restore the
  previous agent record. Once storage is available, check `dgc show ID`
  and retry `dgc resume ID` for a stopped or failed agent.
  In the human-readable `ls` output, children are indented under their
  parent and `mcp` marks enabled agents. If a parent is hidden, its child
  keeps its indentation and shows `↳ parent <short id>`. Each row now
  ends with `depth=N`. For scripts, `dgc ls --json` is the stable
  interface and includes `parent_id`, `depth`, and `mcp`.
  `show` prints the full parent ID. `ls`, the TUI, and MCP fetch the agent
  list in pages automatically, including when the full list exceeds the
  socket's per-message limit.
- `dgc archive ID` stops a live session before saving the archive. If saving
  the record or appending the event fails, the command reports an error.
  Check `dgc show ID` after fixing storage. Retry the archive if the record
  still shows an unarchived agent.
- `dgc purge ID...` permanently deletes archived agent records and their
  stored event history and queues. Use `dgc purge --archived-before DURATION`
  to select agents archived more than that long ago (for example `30m`,
  `12h`, or `7d`). Add `--dry-run` to either form to preview the selection.
  `purged ID` lists each deleted agent; a dry run prints `would purge ID`
  instead and deletes nothing. `skipped ID (REASON)` explains why an agent
  was skipped.
  The `error` reason means a filesystem step failed for that agent. Purge
  continues with the remaining targets.
  Archived agents with an unarchived descendant are kept. If an agent ID
  differs from its record's filename, lists skip the record and direct
  lookups fail. Purge stops before deletion because it needs a complete
  view of the agent tree. Purge requires a
  user connection. Large results list as many IDs as fit within the socket
  budget. Omitted results are reported as `... and N more purged` or
  `... and N more skipped`. The final line is `N purged, M skipped`
  (`N would be purged, M skipped (dry run)` for a dry run).
  The daemon detaches an agent's state before unlinking its record and
  cleans up staged directories left behind by an interruption on restart.
- `dgc send ID [--behavior queue|steer|interrupt] TEXT` prints the outcome:
  `sent` (the agent was idle), `queued` (sent when the turn ends), `steered`,
  or `interrupted_and_sent` (also used when a provider cannot steer). An
  interrupt (`dgc interrupt`, `send --behavior interrupt`, or a steer that
  falls back to one) discards queued messages on success. Each discarded message
  shows in `logs` as `queued message discarded: TEXT`. If the provider rejects
  an interrupt while the turn is still running, pending approvals are cancelled
  and queued messages are sent when the turn finishes. For Claude, dgc waits
  up to one second after a successful interrupt response, within the overall
  20-second interrupt deadline. The history records the interrupted turn's
  available output before the agent becomes idle or starts the replacement.
  If the wait expires or the reader's control-wait backlog would exceed
  2,048 events, dgc discards later output identified as part of the interrupted
  turn. dgc suppresses delayed completions identified as belonging to an
  interrupted Claude or Codex turn. dgc sends each Claude input with a UUID
  and keeps tracking an interrupted input whose UUID appears in
  `still_queued`. When an input has neither started nor returned a result
  by the end of the wait and Claude did not explicitly identify it as queued,
  dgc stops the session for review. It does not send the replacement. Inspect
  `dgc logs AGENT` before resuming. A manual resume can send queued input.

**Pending input.** Use `dgc queue ls AGENT [--offset N]` for stable
message IDs and byte counts (256 at a time). Older queues receive IDs on
first management or resume. `dgc queue show AGENT MESSAGE` shows up to
64 KiB of that pending message. `dgc queue cancel AGENT MESSAGE` removes
only that ID and records a discard. An ID already sent or cancelled fails.
These commands require a user connection and support `--json`.

`dgc resume AGENT --dry-run` reports the current state, session, auto-approval
and queue count without starting the agent. Both single and bulk previews
include the provider, workspace, latest observed status, pending permissions,
held input and a changed-file count when available. An unknown count may
indicate an incomplete Git snapshot. This does not guarantee admission.
Use `dgc resume AGENT --hold-queue` to keep pending messages paused, even
across another daemon restart. With a held queue the agent refuses new
messages. Inspect and cancel individual entries or use `dgc queue release AGENT`
while idle to send the first message and drain the rest on subsequent turns.
An empty queue needs no release. Run admission still requires an empty queue.
Held queues use file version 2 so older daemons reject them on resume.
Release or cancel held input before downgrading. Ordinary queues keep version 1.

Before sending a new turn, dgc records the input and turn ID. This includes
an immediate send, an interrupt replacement and review feedback. An idle
agent shows as running while it waits for the provider to acknowledge the
send. The `user (queue)` label records the requested behavior, including
when the command reports `sent` for immediate delivery.

A `turn started` log entry records the attempt. Use `dgc wait AGENT` for
the result. An explicit rejection fails that turn (exit 3), even after an
earlier success. If the provider connection breaks during delivery, the
send times out or Codex gives conflicting turn IDs, dgc stops the session
with an unknown outcome (exit 5). Inspect
`dgc logs AGENT` before resuming. A resume can send remaining queued
messages but will not repeat the uncertain input.

If Codex reports a missing or unrecognized completion status, dgc records
an unknown outcome and stops the session. Check `dgc logs AGENT` before
resuming. Remaining queued messages stay available for manual resume.
If dgc receives that unknown result while handling an interrupt, it
blocks the replacement. The usual queue discard still applies when the
interrupt succeeds.

If dgc cannot write a turn's completion to the event log, it stops the
session before sending the next queued message or automatically archiving
the agent. Check `dgc show AGENT` for the error. If the provider already
accepted an interrupt, dgc still discards the queue, reports the error
and does not send a replacement.

For queued input dgc also saves the remaining queue before sending. If it
cannot record the turn or save the queue, it stops the session before
sending. If the provider rejects the request or has already exited before
the send, dgc puts the queued message back at the front. If that save
fails, the turn stays failed. Check the agent's log and `queue.json`
before resuming.

If an interrupt stops the turn but dgc cannot save the empty queue, the
command reports an error and dgc stops the session without sending a
replacement. Check the agent's `queue.json` before resuming. It may still
contain messages you intended to discard.

Claude results with mismatched or merged input IDs, deferred tools or a
zero-turn success report an unknown outcome. dgc stops that session and
leaves queued messages for review. This also applies if a mismatched result
arrives after the interrupt wait ends. If a replacement has already started,
its outcome is unknown. A run shows an unknown attempt as needing review.
Automatic archival on schedule completion requires a successful turn.

### Sub-agents (MCP)

Use `dgc run --mcp` or set `mcp = true` in a [launch profile](#launch-profiles)
to let an agent start and manage sub-agents. The TUI's new-agent form uses
the selected profile's MCP setting. Enabled agents get the stdio server
`dgc mcp --agent ID`, which connects to the running local daemon.
`dgc` is a reserved MCP server name. A custom `[mcp_servers.dgc]` in Codex
or `mcpServers.dgc` in Claude can merge with or override the attachment.

| Tool | Arguments (`?` marks optional) | Result |
|---|---|---|
| `create_agent` | `prompt`, `title?`, `provider?`, `model?`, `mode?`, `mcp?` | Starts a child and returns `agent_id`, `provider`, `mode`, and `auto_approve`. The provider defaults to the parent's, and `mcp` defaults to false. |
| `send_agent` | `agent_id`, `text`, `behavior?` | Sends text. Behavior is `queue` (default), `steer`, or `interrupt`. |
| `get_agent` | `agent_id` | Returns `state`, `title`, `provider`, `last_answer`, and `pending_permission`. |
| `wait_agent` | `agent_id`, `timeout_secs?` | Returns the same fields as `get_agent` plus `timed_out`. |
| `wait_agents` | `agent_ids`, `mode?`, `timeout_secs?` | Returns `agents` in request order, each with `agent_id` and the get fields, plus a shared `timed_out`. |
| `list_agents` | `{}` | Lists descendants, including archived agents, with ID, state, title, and provider. |
| `interrupt_agent` | `agent_id` | Interrupts the descendant's current turn. |
| `archive_agent` | `agent_id` | Archives the descendant. |

`wait_agent` returns when the descendant is idle, stopped, failed, archived,
or waiting for permission. It waits 60 seconds by default, with a maximum of
300 seconds. Other MCP requests can proceed during the wait. Clients can
cancel a pending MCP call with `notifications/cancelled`.
Each `dgc mcp` process accepts up to 16 concurrent `tools/call` requests.
Above that limit it immediately returns JSON-RPC error `-32000`
(`too many concurrent tool calls`). Completion or cancellation frees a slot.
`last_answer` is the most recent answer from a successful turn found within
four event pages, limited to 16 KiB at a UTF-8 character boundary. The
history must be continuous from turn start through explicit success, with
no error or rate limit. A failed, interrupted, unfinished or unknown turn
can leave an earlier answer in this field. If no answer qualifies, the
field is empty. Compare the non-null `last_answer_turn_id` and
`latest_turn_id` and require `latest_outcome` to be `succeeded` before
using it for the latest turn. An incomplete turn can have a null outcome.
An unidentifiable turn has a null ID. An explicit unknown outcome stays `unknown`.

`wait_agents` checks 1–8 distinct descendants every 250 ms, with the same
timeout defaults. Mode `all` (default) waits for everyone to settle, `any`
for the first settled descendant. Either returns immediately on observing a
permission request. Any out-of-scope ID fails the entire call. Only the user
can respond to a permission request.

A tool failure returns `isError: true` and a JSON object in `content[0].text`
with a `kind` field and, for two kinds, an integer `code` field. For example,
`{"kind":"daemon_rpc","code":-32602}` reports invalid daemon parameters.
When `DGC_STATE_ROOT` makes the socket path too long, the `daemon_paths` error
also includes a `message` with the variable name, the socket path length, and
the limit in bytes. The message omits the path itself. Other `daemon_paths`
errors include only `kind`.

| `kind` | Meaning |
|---|---|
| `invalid_arguments` | The tool arguments failed validation. |
| `not_descendant` | The target is outside the calling agent's descendants. |
| `forbidden` | The daemon denied the call. The fixed `message` is `not allowed from a supervised agent's process`. |
| `daemon_paths` | The daemon paths could not be resolved. |
| `daemon_unavailable` | The daemon is unavailable. |
| `daemon_disconnected` | The connection to the daemon closed. |
| `daemon_timeout` | The daemon handshake or RPC timed out. |
| `daemon_io` | Daemon communication failed with an I/O error. |
| `daemon_protocol` | The daemon protocol exchange failed. |
| `daemon_rpc` | The daemon returned an RPC error. `code` is its error code. |
| `daemon_version_mismatch` | The daemon protocol version differs. `code` is `-32010`. |

A tool task that panics returns JSON-RPC error `-32603` with the request ID
and the message `Internal error`.

The MCP create tool requires a child to share the workspace of an existing, unarchived
parent. A root has depth 0, and its children are one level deeper than their
parent. The top-level `max_agent_depth` in daemon `config.toml` defaults to 3
and accepts 1–8. A child at the depth limit cannot enable MCP. If no mode is
specified, Claude children use `manual` and Codex children use `workspace-write`.
A child can use an auto-approve mode only if its parent also uses one. After
a parent is archived, its children keep their state and can continue independently.
Every tool other than `create_agent` operates only on descendants of the
calling agent.

For each MCP-enabled Codex launch, dgc sets `mcp_servers.dgc.required=true`.
Codex waits for the server to initialize and the agent fails at startup if
it cannot connect. In modes with user approval, dgc also sets
`mcp_servers.dgc.default_tools_approval_mode="prompt"` so Codex asks before
each dgc MCP tool call. Both settings are passed as launch arguments.
A live MCP-enabled agent (not stopped, failed or archived) can also make its scoped agent calls directly
over the Unix socket, without the provider's per-tool approval prompt. The
daemon still checks parentage, workspace, depth and eligibility for
auto-approve mode.

MCP calls follow the provider's normal approval flow. dgc relays supported
approval requests from parents and children through the usual CLI and TUI
permission controls. Codex MCP tool approvals show the server, tool and
argument summary. Use `dgc permit ls`, then `dgc permit allow ID` or
`dgc permit deny ID`. An approval covers one call. Session approval is unavailable for MCP tool requests. dgc declines MCP input forms and URL requests,
cancels tool approval requests outside an active turn, and records an error
in the agent's events for those requests. The local socket's peer UID
is the security boundary. On Linux and macOS, the daemon also applies the
parent/child rules using the calling agent's process identity.
See [Security properties and limits](#security-properties-and-limits).

### Launch profiles

Define named launch settings in the daemon's `config.toml` and restart the
daemon after editing the file.

```toml
[profiles.review]
provider = "claude"
model = "haiku"
mode = "plan"
mcp = true
notes = "Review changes before editing"

[profiles.quick-edit]
provider = "codex"
mode = "full-access"
notes = "Runs commands and edits files without asking"
```

The `review` profile starts Claude in plan mode with shell commands that
require approval relayed to you.

Names contain 1–32 ASCII letters, digits, underscores, or hyphens. `provider`
must be `claude` or `codex`. `model`, `mode`, and `notes` are optional
strings. `mcp` is an optional boolean that defaults to false. The profile's
`mcp = true` enables MCP for `dgc run` and the TUI's new-agent dialog only.
Handoff and scheduled launches start with MCP disabled. The daemon checks
profile names, fields, and provider modes at startup, even when a provider CLI
is unavailable.

- `dgc profile ls [--json]` lists profiles by name, including their notes.
  It marks MCP-enabled profiles `mcp` and includes the boolean in JSON.
- `dgc run --workspace ID --profile review "Review the latest changes"` uses
  the profile's settings. `--model` and `--mode` override those settings.
  If you also supply `--provider`, it must match the profile's provider.
- Choosing a profile with an auto-approve mode enables that mode when you
  launch the agent. `profile ls` marks such profiles `auto-approve`, and
  `run` prints the usual warning if the effective mode auto-approves.

### Permissions

`dgc permit ls [--agent ID]` lists pending requests
`PERM_ID  AGENT_ID  KIND  SUMMARY` (oldest first). `dgc permit show ID` shows the
request's details, including questions with POSIX shell quoting for choice
labels and an example answer command, or the plan file path and text.
Since protocol 8, `permit ls --json` combines all pages into one
`permissions` array of summaries (ID, agent ID, kind, summary and creation
time). Use `permit show ID --json` for a single pending request's full fields.
Both `allow` and `answer` fetch the details again before sending. If the lookup
fails or the request has ended, the command fails without approving it.

Plan text is limited to 64 KiB.
If Claude sent no plan text, the request still accepts approval or denial.

- `dgc permit answer ID --choice 1=blue --choice 2=a --choice 2=b --other 3="green, but darker"`
  answers a Claude or Codex question request. Use the 1-based question number and the
  exact choice label. Each question needs an answer. Repeat `--choice` for a
  multi-select question. `--other` can accompany choices on a multi-select
  question or serve as the sole answer to either kind of question.
- `dgc permit allow ID [--session]` approves an ordinary request or plan.
  `permit show` indicates when session approval is available
  (`session_scope: true` in JSON). Only explicit Codex session choices and
  Codex sandbox permission grants support it. An unsupported `--session`
  fails and leaves the request pending. Questions require `dgc permit answer`. An unrecognized question format
  can only be denied.
- `dgc permit deny ID [--message TEXT]` refuses a request. Only Claude requests
  accept an optional reason, which Claude receives as the tool error text.
  A blank reason uses the standard denial message.

Codex managed network requests show the protocol, destination and the supplied
reason. A matching Codex resolution withdraws an outstanding request even if
the turn continues. [Terminal example](docs/orchestrator/network-approval-screen.txt).

Requests stay pending until answered, cancelled by the provider, interrupted,
or the daemon stops. A summary longer than 4 KiB is cut and ends with
`…(truncated, N bytes total)`. The provider's payload is in
`permit show ID --json` (`raw`, up to 64 KiB; larger payloads are replaced by
`{"truncated":true}`). Questions and Claude plan text appear in the
structured `questions` and `body` fields. A Codex request for extra sandbox
permissions (network access, file system paths) is listed with kind `other` and a
`permissions: ...` summary; `allow` grants them for the turn,
`allow --session` for the session, `deny` grants none.

### Logs

`dgc logs ID [--since SEQ] [--tail N] [--follow]` prints the stored events
after `SEQ` (all events by default). `--tail N` prints the newest `N` events in
sequence order and overrides `--since`. The tail page holds up to 1000 events
within 768 KiB. If the newest event alone exceeds that budget, a positive `N`
still returns that event. `--follow` keeps streaming until Ctrl-C or the daemon stops.
If the agent is purged, the stream ends with an error and exit status 1.
`--json` prints one event JSON object per line. Each human line is `[seq] <event>`:
`user (queue): TEXT`, `assistant: TEXT`, `tool: NAME SUMMARY`,
`tool result: SUMMARY` / `tool error: SUMMARY`,
`permission requested PERM_ID (KIND): SUMMARY`,
`permission resolved PERM_ID: allow|allow_for_session|deny|cancelled`,
`permission mode: MODE`, `warning: [auto] permission mode: MODE (...)`,
`turn started`, `turn completed`, `rate limited: DETAIL`, `error: MESSAGE`,
`state: STATE`, `queued message discarded: TEXT`. Continuation lines of
multi-line text are indented by four spaces. A prompt or reply longer than
256 KiB is stored as several events (reply parts before the last show as
`assistant (partial)`). Human-readable output shows control characters in
daemon-supplied text (agent output, summaries, errors) escaped (`\r`, `\t`,
`\x1b`, `\u{202e}`; newlines are kept only where text may span lines), so a
terminal escape cannot hide or rewrite what is displayed.

For a rejected Codex JSON-RPC request, dgc reports the method and numeric
error code. It omits the provider's free-form RPC error text, which can
echo input. A recognized failure to start the required dgc MCP server
also has a fixed diagnostic. Agent output and turn errors remain in the
agent's private history.

When Claude first reports a mode during initialization, dgc records it if it
differs from the requested mode, allows auto-approval, or comes from a resumed process.
For this comparison, an omitted mode and `manual` both mean `default`.
Later notices record changes. An unrecognized mode name is shown as `unknown`
with the auto-approval warning; a notice whose mode is not a string is ignored.

### Handoff between providers

You can hand off an unarchived agent to the other provider before or after
it reaches a usage limit. The new agent starts in the same workspace and the
source agent remains available. Both agents can work in the same checkout
concurrently.

```sh
dgc handoff ID --to codex --dry-run
dgc handoff ID --to codex --follow
```

- `dgc handoff ID [--to claude|codex] [--profile NAME] [--model M] [--mode MODE]
  [--dry-run] [--follow] [--json]` defaults to the other provider when you omit
  both `--to` and `--profile`. `--to` must match the selected profile.
  `--model` and `--mode` override the profile. The new agent uses the same
  default mode as `dgc run` for the chosen provider unless a mode is set.
  Auto-approve modes print a warning on stderr.
- `--dry-run` prints the prompt without starting an agent. A launch prints
  the new agent's ID and optionally follows it. A CLI launch uses the
  current state and sends no expected preview, even after a separate dry run.
  With `--json`, the first result contains `prompt` and `agent` (`null` for
  a dry run).
- Review the `--dry-run` output or TUI preview before sending. Prior instructions,
  the last answer, and Git status and diff stat are forwarded to the target provider.
- `run --follow` and `logs --follow` print one handoff suggestion when they
  encounter a rate limit. In JSON mode they emit the event as usual.

dgc assembles the prompt locally without calling an LLM. It uses the source
title, the first 16 KiB of the initial instruction, up to three recent
instructions, the last answer from a successful turn without a rate limit
or error (tail up to 4 KiB), `git status --short` and `git diff --stat` (up to
4 KiB apiece), and the absolute path to the source event log. A truncated
initial instruction points to the full text in the log. A missing or
rotated-out initial instruction is marked unavailable.

For turns with IDs, the handoff includes an answer only if the retained
tail contains the turn from start through success without gaps. If no
answer qualifies, the answer section is empty. For older logs without
turn IDs, handoff can still include text without a completion marker.
When a completion is present, its outcome must be `succeeded`.

Environment variables, configuration and credential files, account or plan
metadata, and rate-limit details are outside the prompt's sources. Values
already present in conversation text and filenames can appear. The prompt is
capped at 32 KiB. If the title and log path leave too little space for the
required headings and preface, handoff returns an error.

dgc records at most one `rate limited` event per turn. Claude Code triggers
it on a rejected or unknown `rate_limit_event` status string, or on an HTTP 429
in a result or assistant row. It ignores a `rate_limit_event` if `status` or
`overageStatus` is `allowed` or `allowed_warning`, or if `isUsingOverage` is true.
Codex triggers it when `account/rateLimits/updated` reports a non-null
`rateLimitReachedType`, or when an error reports `usageLimitExceeded` or
`rateLimitExceeded` with `willRetry` false or absent. The event carries the
provider, a reason of up to 48 characters, and a Unix reset time when
available. The detection conditions come from recorded provider traffic and
schemas and are tested with synthetic scenarios. The real-provider handoff
was tested with Claude Haiku and Codex GPT-6 Luna. Real usage-limit exhaustion
remains unobserved.

## Schedules and heartbeats

Use `schedule update ID` or `heartbeat update ID` with one or more of
`--cron EXPR`, `--name NAME`, `--prompt TEXT`, `--expires-in DURATION` and
`--max-runs N`. Inspect retained attempts with `history ID` and preview future
times with `next ID [--count N]` under either command. The list includes a
consecutive issue count and timestamp. See [schedule editing](docs/orchestrator/schedules.md).

A schedule launches a new agent in a workspace on each run. A heartbeat sends
the same prompt to an existing agent when it is idle. At startup dgc skips
schedule and heartbeat records whose filenames do not match their IDs.
Keeping a copy under a different filename cannot reactivate a removed schedule.

- `dgc schedule create --cron EXPR --workspace WS (--provider P | --profile N)
  [--model M] [--mode MODE] [--name NAME] [--max-runs N] [--expires-in DUR] [--archive-when-done]
  PROMPT` registers a schedule and prints its id. Choose exactly one of
  `--provider` and `--profile`. As with `dgc run`, pass the prompt as one
  positional argument and use shell quoting for spaces or line breaks.
- `dgc heartbeat create AGENT --cron EXPR [--name NAME] [--max-runs N]
  [--expires-in DUR] PROMPT` registers a heartbeat for that agent. Use the
  returned schedule id to show or remove the heartbeat.
- `dgc schedule ls [--json]` and `dgc heartbeat ls [--json]` list the id, name,
  cron expression, state, next run, run count and limit, and target.
  `dgc schedule show ID [--json]` and `dgc heartbeat show ID [--json]` show the
  settings, prompt, and up to 20 recent runs.
- `dgc schedule pause ID` pauses timed runs, and `dgc schedule resume ID`
  recalculates the next run and resumes them. The text list and details show
  `-` for the next run while paused. `dgc schedule run ID` triggers
  a run immediately, including while paused. A manual run leaves the next
  scheduled time in place unless the schedule ends. `dgc schedule rm ID` and
  `dgc heartbeat rm ID` remove the registration.

```sh
dgc schedule create --cron '0 9 * * mon-fri' --workspace "$ws" --profile review \
  --name 'Weekday review' --expires-in 7d 'Review the latest changes'
dgc heartbeat create "$agent" --cron '*/30 * * * *' --max-runs 4 'Check for updates'
```

Quote cron expressions so the shell passes them as one argument. The five
fields are minute, hour, day of month, month, and day of week. They accept
`*`, numbers, ranges (`a-b`), lists (`a,b`), and steps (`*/n`, `a-b/n`).
Month and weekday names (`jan`–`dec` and `sun`–`sat`) are case-insensitive.
Both `0` and `7` mean Sunday. When neither the day-of-month nor the weekday
field begins with `*`, either field can match. Otherwise both must match.
The supported macros are `@hourly`, `@daily`, `@weekly`, `@monthly`,
`@yearly`, and `@annually`. An expression must have a match within five years.

The daemon evaluates cron in its local time. Restart it after changing its
`TZ`. Run the CLI with the same timezone as the daemon to see corresponding
local timestamps (`YYYY-MM-DD HH:MM ±hhmm`). At the start of daylight saving
time, a skipped clock minute never fires. At the end, a repeated minute
fires once.

`--expires-in` takes a positive integer followed by `m`, `h`, or `d`
(minutes, hours, or 24-hour days). The schedule ends when the expiry or the
run limit is reached, and ended schedules have no next run. The run limit
counts successful launches and sends, including manual runs. The daemon
checks expiry and lateness after waiting for any workspace archive and
inspecting the target. If the run is more than 120 seconds overdue, it
records one `missed` entry and computes the next run. Creation and resume
also use the time after any wait to check expiry and choose the next run.

A scheduled launch is `skipped` if the previous agent is still starting,
running, or waiting for permission, even if its record is missing.
A heartbeat uses the live agent's state and skips a busy,
stopped or failed agent. If a live agent's record is missing, lists another
workspace or says the agent has stopped, failed or been archived, the daemon
holds the heartbeat until it can verify the target. Manual runs return an
error. Timed runs remain subject to expiry and the 120-second grace period.
If the agent restarts during a send, the daemon never retries that send
on the replacement agent.

Before launching or sending, the daemon saves both the scheduled time it
has processed and the next run. A crash can leave the result out of the
history and count. If the clock moves backward, dgc can move the next run
earlier, but never back to or before a processed scheduled time. This also
applies after a restart or `schedule resume`. Manual runs do not consume
scheduled times.

For records from older versions, dgc keeps the saved next run as the
earliest possible time. It also checks the history for late timed runs in
case the older daemon already moved the next run backward. Older records
cannot distinguish a run made exactly on time from a manual run at that
second. If the clock already moved backward before upgrading, check the
next run with `dgc schedule show ID`.

If saving a run fails after the provider accepted it, the daemon keeps the
run in memory. `ls` and `show` include it while the daemon retries the save.

A scheduled agent stops when it goes idle with an empty queue.
`--archive-when-done` archives an opted-in schedule's agent after a successful
run. `dgc schedule show` displays `archive when done: yes` when enabled. Failed
or interrupted runs remain available for inspection. Agents from schedules
without the flag stay listed until you archive them. If you resume a
stopped agent with `dgc resume AGENT`, that agent stays live when idle. A heartbeat
ends if its agent is archived or disappears. Either registration ends if
its workspace is archived or disappears.

The daemon resolves and saves the provider, model, permission mode, and
auto-approve setting when you create a schedule. Later profile edits do not
change it. When you leave the mode unspecified, the daemon saves `manual`
for Claude or `workspace-write` for Codex. Creating an auto-approve schedule
or a heartbeat targeting an auto-approve agent prints a `warning:` line on
stderr, including with `--json`. The text list and details mark auto-approve
schedules and heartbeats whose target agent uses auto-approve. A missing
heartbeat target appears by id alone. Provider permission requests wait for
the user, including on unattended runs.

Prompts and names are stored in the schedule's `0600`
`schedules/<id>.json` record under the daemon's state directory. The
scheduled agent's record also includes the first line of the prompt in its
title (`<name>: <first line>`, or just the first line for an unnamed schedule).
The prompt is stored in that agent's `events.jsonl` and, while queued, its
`queue.json`. Heartbeat prompts are stored in the target agent's corresponding
files.

## Workspace scripts

Put a `dgc.json` file in the root of the workspace. For example, this defines a
script named `check` that runs from the workspace root.

```json
{
  "version": 1,
  "scripts": {
    "check": { "command": "cargo test --locked", "cwd": "." }
  }
}
```

`dgc.json` must be a regular UTF-8 file of at most 64 KiB. Symlinks, unknown
keys, duplicate script names, and versions other than `1` are rejected. The
file may define up to 32 scripts with names matching `[A-Za-z0-9_-]{1,32}`.
Each `command` must have 1 to 4096 bytes and contain no NUL. The optional
`cwd` defaults to the workspace root. If set, it must be a relative path to
an existing directory within the workspace, with no `..` components or
symlinks that resolve outside the workspace.

- `dgc script ls --workspace WS [--json]` shows trust, script names, working
  directories, commands, and execution states. Runs whose definition has
  been removed remain visible as `(not in dgc.json)` and can still be stopped.
- `dgc script trust --workspace WS [--yes]` shows the project, file path, and
  parsed definitions before asking for confirmation. The prompt requires
  terminals on both stdin and stdout. If either stream is redirected,
  explicitly pass `--yes` to trust the displayed configuration.
- `dgc script start NAME --workspace WS` runs the named script from a trusted
  configuration. `dgc script stop NAME --workspace WS` stops it.
- `dgc script logs NAME --workspace WS [--follow]` reads the last 64 KiB of
  combined output by default. With `--follow`, it reads from the start of
  the retained output until the script exits and its output is drained. It
  reads the next page immediately after a full page and waits 500 ms after
  shorter pages. It marks output skipped due to rotation. A daemon
  disconnect or a reset of the log offsets ends the follow with a nonzero
  exit status.

Script trust covers only the exact bytes of `dgc.json`. An agent with
workspace write access (for example, Codex in `workspace-write` mode or
Claude with allow rules) can change files the commands execute or read,
such as `./dev.sh`, `package.json` scripts, `Makefile`, or `build.rs`,
without changing `dgc.json`. The next `dgc script start` runs those commands
against the changed files with the daemon's environment, outside any sandbox.

All worktrees of a project share its trust history, which keeps the 16 most
recently trusted contents. Any byte change requires confirmation again
unless that exact content is still in the project's trust history. Starting
a script before the first trust confirmation returns `script_untrusted`.
If a project has trusted contents and the current file is outside that
history, starting a script returns `script_file_changed` and asks you to
review the file again. If the file changes during a trust confirmation, the
trust command asks you to review the new content.

The daemon launches `/bin/sh -c` in a dedicated process group with standard
input redirected from `/dev/null`. Scripts inherit the daemon's environment
plus `DGC_WORKSPACE_ID`, `DGC_WORKSPACE_PATH`, and `DGC_SCRIPT_NAME`. The
daemon appends stdout and stderr to `scripts/<workspace_id>/<name>.log`
under the state directory and rotates the file at 8 MiB, keeping one `.log.1`
generation. The daemon stores script output only in these `0600` logs and
stores trusted `dgc.json` contents only in `0600`
`script-trust/<project_id>.json` records. Neither appears in `daemon.log`.

`script stop`, workspace archive, and normal daemon shutdown send SIGTERM
to the script's process group, then SIGKILL if needed after 5 seconds.
`ChildProcess` also kills group members left after the script's leader exits,
so background jobs in that group end with the script. Descendants that
leave the process group (for example through `setsid` or a double fork that
detaches) escape stop, archive, and shutdown. If they hold an output pipe
open, the daemon stops reading from it after at most 1 second once the
leader exits. A daemon crash can leave scripts running. Execution state is
kept in memory and scripts are not restarted when the daemon restarts.

## Terminal UI

`dgc tui` (or `dgc` with no arguments) opens a full-screen terminal UI for all
projects, workspaces and agents. It needs a terminal on stdout (and no
`--json`), starts the daemon if it is not running, and works against the same
state as the other commands. Quitting leaves the daemon and every agent
running; the next `dgc tui` shows them again. Recorded sessions cover the
[general TUI](docs/orchestrator/m2-tui-screen.txt),
[profiles and handoff](docs/orchestrator/m4-tui-screen.txt), and
[sub-agent trees](docs/orchestrator/m6-tui-screen.txt).

Layout: on the left the tree (project, workspace, agent) with a state symbol per
agent (`●` starting/running, `○` idle, `!` waiting for a permission, `✗`
failed, `■` stopped). `[auto]` marks an auto-approve mode, and `[mcp]`
marks MCP. Children are indented under their parent. If a parent is
archived or absent from the current list, or the stored parent link is
invalid, the child keeps its depth under the workspace. The tree adds
`↳ parent <short id>` if the complete note fits alongside the title and
markers.
On the right is the selected agent's stream (a tail page on selection, then
live events, with the last 2000 displayed lines kept),
below it the input line, and at the bottom a status bar (connection, agent
count, agents waiting for a permission, errors, key hints). In a narrow tree
(under 50 columns) provider names are dropped. Agents and permissions update
live. Projects and workspaces added or archived by other commands appear on the
next reload. The TUI requests one after 5 s with no reload pending, or on demand
with `R`. With no project the tree says
`no projects — add one with: dgc project add <path>`.

Keys in the tree:

| Key | Action |
|---|---|
| `↑` `↓` / `k` `j` | move; `←` collapse or go to the parent; `→` expand or enter |
| `Enter` | expand/collapse a project or workspace; on an agent, start typing |
| `i` | type to the selected agent |
| `n` | new agent in the selected workspace (form: profile, provider, model, mode, title, prompt) |
| `w` | new workspace in the selected project (local, or worktree with branch and optional base) |
| `B` | browse runs or start two independent tasks in the selected project |
| `G` | [create and monitor parallel workflows](#parallel-workflows-in-the-tui), set dependencies and continue |
| `W` | inspect [workflow conflicts](#workflow-conflicts-in-the-tui), launch a resolver, verify and resume |
| `H` | preview and confirm a handoff of the selected agent |
| `x` | interrupt the selected agent (discards its queued messages) |
| `r` | resume a stopped or failed agent |
| `A` | archive the selected agent (asks first: `y`/`Enter` or `n`/`Esc`) |
| `p` | jump to the next agent with a pending permission and open its dialog |
| `R` | reload the tree from the daemon now (it also reloads every 5 s) |
| `Tab` / `Shift-Tab` | change the send mode: queue, steer, interrupt |
| `PgUp` / `PgDn` | scroll the stream |
| `q`, `Ctrl-C` | quit (`Ctrl-C` also works in input and most dialogs) |

In forms `↑` `↓` move between fields, `Tab` switches the provider (or the
workspace isolation), `Enter` creates, and `Esc` cancels. The new-agent form
loads profiles when it opens. On the profile field, `Tab` and `Shift-Tab` cycle
through `(none)` and the profiles by name. Choosing a profile fills provider,
model and mode. The `[mcp]` mark on the profile indicates that it also enables
MCP for the new agent. You can edit provider, model and mode before creating
the agent. Choosing `(none)` resets the fields and disables MCP. A blank model
uses the provider's default model. A blank mode uses dgc's default for that
provider (`manual` for Claude). The form warns in red when the effective mode
auto-approves. The new-agent form needs a prompt, and a worktree
workspace needs a branch. Failures stay in the form. A created agent or
workspace is selected only if its form is still open when the daemon answers;
after `Esc` it is still created, but the cursor stays where you left it.

When the TUI receives a usage-limit event live or loads it from the selected
agent's history, it marks that agent with `⇄` in the tree and shows a handoff
hint above its stream. For a limit hit while the TUI was closed, the marker
appears only after you select that agent and its history loads. The hint clears
after the agent completes a later turn without a limit, or is archived. Select
any agent in the tree and press `H` for a
handoff. In the dialog, use `↑`/`↓` to select the target, profile or mode
field. `Tab` switches the target on the target field, and `Tab`/`Shift-Tab`
cycle profiles on the profile field. The mode field accepts text or paste
and shows a red warning for auto-approve modes. Use `PgUp`/`PgDn` to scroll
the escaped dry-run preview. Once the preview is visible and the brief
confirmation delay has passed, press `Enter` to start or `Esc` to cancel.
The daemon compares the rebuilt prompt with the preview. If they differ,
the TUI displays a fresh preview and asks you to confirm again. If the source
agent or another agent keeps changing the checkout, confirmation can keep
reporting “the state changed”. Interrupt or stop the source agent first. Pending
permission dialogs wait while the handoff dialog is open.

Press `z` in tree focus to expand the conversation. The stream highlights
Markdown headings, bullets, quotes and fenced code in answers and progress.
Codex plans and commentary are progress events, separate from final answers.

In conversation input, Ctrl-N inserts a line break. Up to four lines are
visible at once. Type `@src/ma` and press Ctrl-F to complete a local
workspace path. Only the name is inserted. Multiple matches appear in the
status bar. Completion skips symlinks, `.git`, whitespace and control
characters and stops at 4096 directory entries. It is disabled remotely.

Sending: `i` focuses the input. `Enter` sends the draft to the agent that was
selected when you pressed `i` (the input title shows it: `→ agt_…xxxxxx TITLE`).
An unsent draft belongs to the agent it was typed for: after `Esc`, selecting
another agent shows that agent's own draft (empty if none) and never sends the
first agent's text; going back restores it. `Tab` changes the mode (the active
one is highlighted in the input title), `PgUp`/`PgDn` scroll, `Esc` goes back to
the tree. Pasting (bracketed paste) inserts the text into the input or the
focused form field as one line: line breaks and tabs become spaces, so a paste
never sends, never changes the mode and never submits a form. A permission
dialog accepts paste only in its Other or denial reason field. The tree and
archive confirmation ignore paste. The modes
are the `dgc send` behaviors: `queue` (default; sent when the current turn
ends), `steer` and `interrupt`. Claude agents cannot steer, so there `steer`
interrupts and then sends, which also discards the queue. A successful send
with `steer` or `interrupt` returns the input to `queue`. When the daemon
accepts a message the status bar says what happened to it for a few seconds:
`queued — delivered when the turn ends`, `sent`, `steered` or
`interrupted and sent`. A queued message appears in the stream when dgc
attempts to send it or discards it. If the send fails, the mode stays selected,
the text returns to an empty input, and the error shows in the status bar. If the
agent you were typing to is archived or disappears, the input keeps its text and shows
`no target — select an agent`; leave with `Esc` and pick another agent. The
text stays with that removed agent and is not shown again.

### Permission dialog

Codex `item/tool/requestUserInput` uses this dialog and `dgc permit answer`.
Each question takes a single answer. Use Other for free text. Denying or
cancelling returns no answers. dgc refuses secret or unsupported questions,
including duplicate IDs, more than four questions, over eight choices per
question or request parameters larger than 16 KiB. The provider can withdraw
a request. dgc never picks an answer on a timer.

The status bar counts pending approvals, questions and plans separately.
Each running TUI sends a terminal bell once per pending request ID, including
requests found at startup. Reconnecting does not ring again for the same ID.
Whether the bell sounds depends on the terminal settings.
During a disconnect or reload after a lost connection, the count is unknown
and replies are disabled until the list is current. The TUI loads details
when you review a summary. While loading, only `Esc` closes the notice.
If loading fails, press `Esc`, then `p` to retry. See the
[terminal recording](docs/orchestrator/permission-inbox-screen.txt).

A pending permission of the selected agent opens a dialog automatically when
you are in the tree and the input is empty. While you type in the input it never
opens by itself; the input title and the status bar show
`permission waiting — Esc then p to review` instead (`p` opens it, also from a
non-empty input after `Esc`). The dialog shows the agent, request kind and
request details. For Claude, Bash shows the command, file tools (Write, Edit,
...) show the path, and other tools show the first of `command`, `file_path`,
`notebook_path` or `path`, or the input as compact JSON. For Codex it shows the
command, a file change summary, or the requested permissions. The provider's
payload is in `dgc permit show ID --json` (`raw`, up to 64 KiB; larger payloads are
replaced by `{"truncated":true}`). Questions and Claude plan text are carried
in the structured `questions` and `body` fields. A `↪` in the left margin marks
a wrapped continuation.

| Request | Approval or answer | Review controls |
|---|---|---|
| Claude or Codex question | `Enter` submits after every question has an answer. | `1`–`9` selects a single answer or moves the cursor in a multiple-choice question. `Space` toggles that choice. `Tab` / `Shift-Tab` moves between questions. `o` opens Other. |
| Claude plan | `a` approves this plan. | The escaped plan path, when present, appears before the body. A missing body shows `Claude sent no plan text`. A body capped at 64 KiB ends with a truncation notice. |
| Other request | `a` allows once. Only requests supporting session approval show and accept `s`. | The daemon marks summaries it capped at 4 KiB. |

Use `↑` `↓` or `PgUp` / `PgDn` to scroll. Approval and question submission
require every row of the request to have been visible contiguously from the
top. `End` alone leaves skipped rows unread, and a window too small to show the
request keeps approval and submission off.

Use `d` to refuse. For Claude, `m` opens a one-line reason field. Press `Enter`
there to deny with that reason. In Other, `Enter` saves the typed answer. The
saved value appears in the question with its own wrapped rows and is included
in the required review before submission. In either editor,
`Esc` discards the edit and returns to the request. Outside an editor, `Esc`
closes the dialog and leaves the request pending. Press `p` to reopen it.

If a displayed request is resolved elsewhere, the TUI shows
`This request was resolved elsewhere — press Esc`. The same notice appears
if a reply fails while the dialog is waiting and the request is gone. The
notice consumes all keys and paste until `Esc` returns focus to the tree.
The next pending request can then open and arm normally. A successful denial
from the reason editor shows `Denial sent — press Esc` with the same key and
paste handling. Successful responses sent with `a`, `d`, or the question's
Enter key complete without a notice.

Permission controls arm after 0.5–0.75 seconds on opening a dialog, switching
requests, resizing the terminal, or closing an editor. The dialog displays
"keys enabled shortly" during this delay.

### Disconnects

If the daemon goes away (`dgc daemon stop`, a crash, an old daemon that cannot
answer) the status bar shows `daemon disconnected: REASON` and the last tree
stays on screen, but nothing can be sent. The TUI retries every second, spawns
the daemon only on its first connection attempt (never again after a
disconnect), and reloads everything when `dgc daemon start` brings it back
(agents the restart ended show as stopped; resume them with `r`). A request that
gets no answer in time counts as a disconnect: 15 s for reads, 90 s for
requests that change something (send, create, interrupt, resume, archive,
permission answers), which the daemon may spend waiting on the provider or git.

## SSH access

For a remote terminal, verify the SSH host key, connect with
`ssh -t HOST 'tmux new-session -A -s dgc dgc'` and detach with Ctrl-b then d.
Reconnect with the same command. Press `z` in tree focus to expand the selected
stream, then `z` again to return. The normal dialog geometry and permission
checks apply even while zoomed. Use `!` for current issues, the unread dot
for agent updates and `attention --watch --bell` in another terminal.

To run a local client, start dgc on the trusted remote host first and
verify its absolute socket path. Use the same dgc build at both ends.
Create a fresh local directory and leave the forwarding command running.

```sh
forward=$(mktemp -d)
printf '%s\n' "$forward/daemon.sock"
ssh -N -o ExitOnForwardFailure=yes -o StrictHostKeyChecking=yes \
  -L "$forward/daemon.sock:/run/user/1000/dgc/daemon.sock" HOST
```

Replace the example remote path. In a second terminal pass the **printed
local path** to `dgc --remote-socket /absolute/path/daemon.sock tui` or
`dgc --remote-socket /absolute/path/daemon.sock status`. The socket and
parent directory must be private and owned by you. This option never
starts a daemon or falls back to the local endpoint. It rejects supervised
clients, daemon management, MCP, project management, workflow files and
local storage or diagnostic operations. Stop SSH to close the tunnel.

The SSH connection authenticates the host. The daemon sees the remote SSH
process and applies its usual peer checks. Forward only to a trusted account
and keep the local socket away from other users and supervised processes.
Anyone able to use the forward may have the remote user's authority. The TUI
marks this mode `REMOTE`, reconnects to the same path and reloads outstanding
requests after a disconnect. Inspect uncertain results before retrying.
See [OpenSSH forwarding](https://man.openbsd.org/ssh.1),
[tmux sessions](https://man.openbsd.org/tmux.1) and a
[52-column terminal recording](docs/orchestrator/remote-screen.txt).

## Storage and environment

Locations follow XDG. `DGC_STATE_ROOT=<dir>` replaces all of them with
`<dir>/run`, `<dir>/state`, `<dir>/config` and `<dir>/data` (for tests and
experiments).

| What | Location |
|---|---|
| Socket | `$XDG_RUNTIME_DIR/dgc/daemon.sock`, else `~/.local/state/dgc/run/daemon.sock` |
| Projects, workspaces, agents, events, lock, `daemon.log` | `$XDG_STATE_HOME/dgc` (`~/.local/state/dgc`) |
| Workflow definitions, active or paused daemon plans and receipts | `$XDG_STATE_HOME/dgc/workflows/` |
| Schedule and heartbeat records | `$XDG_STATE_HOME/dgc/schedules/` |
| Workspace script output | `$XDG_STATE_HOME/dgc/scripts/` |
| Trusted `dgc.json` snapshots | `$XDG_STATE_HOME/dgc/script-trust/` |
| Config (`claude_path`, `codex_path`, `events_max_bytes`, `run_concurrency`, `limits`, `max_agent_depth`, `archived_retention_days`, `profiles`) | `$XDG_CONFIG_HOME/dgc/config.toml` |
| Managed worktrees | `$XDG_DATA_HOME/dgc/worktrees` (`~/.local/share/dgc/worktrees`) |

The daemon's run ledger stores request IDs, task inputs (including prompts)
and attempt history in private `runs/<id>.json` files (0600). These records
are separate from agent history and survive agent purges. Restarting the
daemon never resends a task whose launch or result is uncertain.

Each agent's events are in `agents/<id>/events.jsonl` under the state
directory, rotated at `events_max_bytes` (default 32 MiB). When reading
either generation, dgc skips malformed entries and events whose agent ID
differs from the directory ID. A permission request must also name the
same agent. Skipped entries stay on disk until normal rotation and count
toward the 768 KiB recovery scan limit. The daemon omits them from history
and handoff summaries and ignores their sequence numbers during recovery.

The absolute socket path may be at most 100 bytes. If `DGC_STATE_ROOT`
makes it longer, dgc reports the limit and asks for a shorter `DGC_STATE_ROOT`
before trying to connect or start the daemon.
The top-level `max_agent_depth` setting defaults to 3 and accepts 1 through 8.
Root agents have depth 0.

Set the top-level `archived_retention_days = N` in `config.toml` to purge
agents archived more than `N` days ago at daemon startup and once an hour.
The setting accepts integers from 1 through 3650 and defaults to disabled.
Startup maintenance runs while the daemon serves commands. Older archived
records without an archive timestamp receive a timestamp before the first
retention pass. If the system clock is earlier than the newest agent creation
time, the daemon defers backfill and retention until the clock catches up,
warns in `daemon.log`, and retries on the next hourly pass. Retention uses the
wall clock. A large forward clock jump can purge records earlier than intended.

| Variable | Effect |
|---|---|
| `DGC_STATE_ROOT` | put socket, state, config and worktrees under one directory |
| `DGC_LOG` | daemon log level: `error`, `warn`, `info` (default), `debug`, `trace` |

## Security properties and limits

- The daemon listens only on a Unix socket (0600, in a 0700 directory) and
  checks the peer's UID on every connection; other users are refused. It opens
  no TCP or UDP port. All state files are 0600 and directories 0700.
- The trust boundary is your UID. Codex's `workspace-write` sandbox can reach
  the dgc socket. On Linux and macOS, processes descended from the daemon can
  use read-only RPCs, including access to other agents' events, permission
  summaries and script logs. `dgc` inside a workspace script has read-only
  access. Unarchived MCP-enabled agents can also create children and send to,
  interrupt or archive their descendants. Every other RPC requires a user
  connection, for example permission responses, script listing, trust and
  startup, and daemon shutdown. The CLI reports denials as `FORBIDDEN` (`-32011`).
- Relays through processes outside the daemon's descendants use the relay's
  identity. Examples include an existing tmux server reachable over its Unix
  socket and a systemd user service reached over D-Bus. macOS ancestry checks
  are best effort. Detached orphans can move to launchd and then be classified
  as user connections. The check provides no macOS security boundary. Other
  Unix platforms use only the UID check. For untrusted content, choose
  Codex `--mode untrusted` or `--mode read-only` on every platform.
- Linux startup requires the kernel to allow subreaper registration and
  `/proc/self` to resolve to the daemon's PID. A graceful shutdown (`dgc daemon
  stop`, or SIGTERM, SIGINT or SIGHUP to `dgc daemon run`; SIGHUP stays ignored
  under `nohup`) kills and reaps
  adopted descendants within a bounded cleanup period. A provider that does not
  answer the shutdown is killed first, so its detached descendants are adopted
  and stopped too. Processes that were already children of `dgc daemon run`
  when it started are left alone. The warning count includes descendants the
  daemon lacks permission to stop.
- Managed children inherit `DGC_SUPERVISED=1`. In an environment with a nonempty
  marker, commands can connect to an existing daemon. Autostart, `dgc daemon
  start`, and `dgc daemon run` cannot launch one. A process can clear the marker,
  so startup also checks the previous generation. Containment addresses
  accidental survivors. The trust boundary remains the UID. A process with
  your UID can leave a cgroup when it has permission to migrate or append
  `{"clean":true}` to the generation journal. Deleting or corrupting the
  journal has the same effect: the next daemon no longer recognizes the old
  generation cgroup, so processes inside it are not stopped or restricted and
  the cgroup is left in place.
- The daemon records its managed children in a private, 0600 generation file.
  On restart it takes the instance lock and attempts to stop the previous
  generation before binding the socket. Recovery ignores records from a
  different boot or a live daemon. If the stop budget expires, the daemon warns
  and starts serving while keeping surviving processes on record. `resume`
  reports the PID of a surviving process for that agent and can be retried
  after the process exits. An error naming `generation.jsonl` indicates a
  journal that dgc could not safely open or update, for example a symlink.
- On Linux with usable cgroup v2 delegation, the daemon moves its managed
  children into a generation cgroup before exec. This covers descendants that
  used `setsid`. Before cleanup, startup moves the daemon out of enclosing
  cgroups recorded for its state root. Its destination is the parent of the
  outermost recorded group. An enclosing group belonging to another state
  root still contains the daemon and any new generation cgroup it creates.
  If migration fails, status reports `process groups (nested)` and the
  recorded cgroups get supervised access.
- Linux recovery uses `cgroup.kill` when it can freeze the cgroup and verify
  that each process's real and effective UIDs both match the daemon UID. When credentials
  differ, including descendants that changed UID through `sudo`, recovery
  signals only verified same-UID processes and warns with a count of the
  processes it leaves running. When frozen, those individual SIGKILL signals
  are sent before thawing. If such a mixed cgroup cannot be frozen, recovery
  signals none of its processes and carries the cgroup over. Surviving
  cgroups carry over across restarts.
  Each new daemon checks them again and removes those that have emptied.
  The current and tracked previous cgroups get supervised access. Ancestry
  can identify a registered agent and apply its existing permissions.
  When the daemon is tracking cgroups and cannot read a peer's membership,
  the peer gets restricted access.
- On macOS or when Linux cgroup containment is unavailable, the daemon warns
  and uses recorded process groups. Linux sends a group signal when the leader
  and observed members all have the daemon's UID, and otherwise checks and
  signals individual members. macOS retains group signaling, and `sudo` may
  relay the signal to root-owned children on macOS. Descendants that leave a group, for
  example with `setsid`, can survive a crash. A group whose original leader
  was already reaped can also survive when the daemon cannot verify its
  identity. These survivors may connect as user processes after a restart.
  `dgc daemon status` shows `containment: cgroup` or
  `containment: process groups (REASON)`. JSON status exposes `containment.mode`
  and `containment.reason`.
- Unverified peers get read-only access. This includes an ancestor hidden by
  `hidepid`, an ancestry walk over 64 hops, a PID namespace mismatch, or an
  unavailable pidfd when the accept-time fallback cannot verify the peer.
  The user's own CLI cannot approve from such a connection. On Linux kernels
  older than 6.5, without `SO_PEERPIDFD`, the fallback checks that the peer is
  alive and started by the accept tick. A PID recycled within the accept
  latency can be misidentified as a user connection.
- Restart the daemon after upgrading dgc to socket protocol 11. Every command
  that connects to the daemon requires matching protocol versions.
- dgc never reads provider credential files, and the daemon log never contains
  prompt or agent text. Provider children inherit the daemon's environment
  (including any API keys in it). Prompts and agent output are stored as-is in
  the agent's 0600 state files (`events.jsonl`, `queue.json` for queued
  messages, and the agent record, whose title defaults to the prompt's first
  line), so they can contain secrets the agent printed.
- Schedule and heartbeat prompts and names are stored in `schedules/`, script
  output in `scripts/`, and trusted `dgc.json` snapshots in `script-trust/`,
  all in 0600 files. The daemon log omits these contents and records script
  lifecycle events with workspace and script identifiers, PIDs and exit status
  where applicable. Script commands inherit the daemon's environment and run
  outside any sandbox. See [Workspace scripts](#workspace-scripts).
- The permission dialog and `permit ls` show dgc's summary of a request, not
  everything the agent will do (for example not the content of a file it
  writes), and a summary longer than 4 KiB is cut.
- Outside the listed auto-approve modes dgc adds no approvals of its own, but
  the selected mode and your provider settings still decide what
  runs without asking: Codex's default `workspace-write` runs sandboxed
  commands in the workspace. With no mode from `--mode` or a profile, dgc
  starts and resumes Claude in `manual`. Claude still applies your allow
  rules. With `--mode untrusted` (Codex) or `--mode manual` (Claude), requests wait for
  `permit allow|deny` (the provider's own built-in safe-command and allow-rule
  exceptions still apply).
- dgc starts Claude with `useAutoModeDuringPlan` set to `false`. Shell commands
  that require approval in plan mode reach the permission relay. Claude can
  enter plan mode on its own. `dgc logs` and the TUI stream show
  reported permission-mode changes. Changes to auto-approve modes carry a
  `warning:` and an `[auto]` marker.
- dgc deletes a worktree only when it created it, inside its managed
  directory, and (without `--force`) only when no work would be lost; see
  [Projects and workspaces](#projects-and-workspaces).

## Running as a service

Optional: `status`, `run` and the other commands start the daemon on demand.
Examples only; dgc installs neither file. Use an absolute
`ExecStart`/`ProgramArguments` path and make sure `claude` / `codex` are on the
service's `PATH` (or set `claude_path` / `codex_path` in the config). The
service's environment is the one the providers get.

```ini
# ~/.config/systemd/user/dgc.service  (systemctl --user enable --now dgc)
[Unit]
Description=dgc orchestrator daemon

[Service]
ExecStart=%h/.cargo/bin/dgc daemon run
Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin
Restart=on-failure

[Install]
WantedBy=default.target
```

```xml
<!-- ~/Library/LaunchAgents/dev.dgc.daemon.plist  (launchctl load -w <file>) -->
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>dev.dgc.daemon</string>
  <key>ProgramArguments</key>
  <array><string>/Users/you/.cargo/bin/dgc</string><string>daemon</string><string>run</string></array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
```

## Development

Start with [AGENTS.md](AGENTS.md); the crate layout is in
[architecture](docs/ai/architecture.md) and the required checks in the
[verification matrix](docs/ai/workflow.md). Development scripts need
Python 3.11+.

```bash
cargo fmt --all
bash scripts/verify.sh test tui::      # focused tests; a filter matching zero tests fails
bash scripts/verify.sh rust            # fmt check, warning-free Clippy, all tests (locked)
bash scripts/verify.sh guidance        # docs links, CI/wrapper agreement, script tests
bash scripts/verify.sh msrv            # cargo check with the MSRV toolchain (1.94)
bash scripts/verify.sh tui-deps        # the active Crossterm generation
bash scripts/verify.sh macos           # platform-dependent tests, macOS only
cargo build --locked --release -p dgc-cli
```

The checks expect the pinned toolchain (1.99.0, `rust-toolchain.toml`); newer
Clippy versions can report different warnings. If `cargo --version` in the
repository shows another version (for example because a non-rustup `cargo` comes
first on `PATH`), put the pinned toolchain first:
`PATH=$HOME/.rustup/toolchains/1.99.0-<host-triple>/bin:$PATH`.

Tests use `dgc-fake-provider` to replay recorded or hand-written scenarios.
Run the suite with a `PATH` free of real provider binaries, since daemon startup
can probe an unconfigured provider with `--version`.
[Provider fixtures](crates/dgc-daemon/tests/fixtures/README.md)

## Roadmap

- **M4:** launch profiles and a suggested handoff to the other provider when
  an agent hits a usage limit.
- **M5:** schedules (start agents on a cron schedule), heartbeats (periodic
  follow-ups to an agent), and supervised workspace scripts.
- **M6:** an MCP server for agents, so an agent can start and drive sub-agents
  through dgc.
- **M7** covers [recovery and diagnostics](#monitoring-and-waiting).
- **M8** covers [review evidence and findings](#reviewing-a-run).
- **M9** covers [roles, dependencies and integration](#roles-dependencies-and-integration).
- **M10** covers [workflows](#workflows), schedule changes, storage reports and
  [SSH access](#ssh-access).
- **M11** covers [execution limits and blocked tasks](#parallel-runs).
- **M12** covers [durable request receipts](#recovering-a-lost-response).
- **M13** covers [integration history and verification](#roles-dependencies-and-integration).
- **M14** covers [persistent workflow control and evidence gates](#workflows).
- **M15** covers [read-only GitHub tracking](#following-github-delivery).

- **M16** checks review verdicts, required tests and PR identity.

- **M17** adds [development tasks](#development-tasks).

- **M18** adds Codex questions, progress and [interactive review](docs/orchestrator/development-screen.txt).

- **M19** adds [generated development plans](#generated-development-plans).
- **M20** adds a [bounded development loop](#foreground-development-loop).
- **M21** adds [explicit Git and GitHub operations](#publishing-a-task).
- **M22** adds [project operations](#project-operations).

- **M23** Development readiness.

- **M24** Development in the TUI.

- **M25** Turn checkpoints and forks.

- **M26** Workspace files and terminal.

## License

MIT.
