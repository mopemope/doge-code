# Architecture

dgc is a daemon that supervises Claude Code and Codex CLI processes, plus a
client binary (`dgc`) with a CLI and a terminal UI. This page maps the code. The
requirements and their reasons are in the
[design](../superpowers/specs/2026-11-25-orchestrator-design.md); decisions that
refine or depart from it (limits, timeouts, safety rules) are in
[PROGRESS "決定事項"](../orchestrator/PROGRESS.md#決定事項). Look a detail up
there or in the module docs rather than copying it here. User-visible behavior is
in the [README](../../README.md).

```
dgc (CLI / TUI) ── Unix socket, newline-delimited JSON-RPC ── dgc daemon run
                   (requests/responses + event notifications)   ├ Store, EventLog
                                                               ├ WorkspaceManager ── git
                                                               └ AgentManager ─ actor per agent
                                                                   ├ ClaudeAdapter ── claude -p (stream-json)
                                                                   └ CodexAdapter  ── codex app-server
```

## Crates

| Crate | Kind | Responsibility |
|---|---|---|
| `crates/dgc-protocol` | lib | Wire types: JSON-RPC envelopes and error codes, method names and params/results, ids (`prj_`/`ws_`/`agt_`/`perm_` + uuid v7), entities, normalized `AgentEvent`s, size limits and truncation/chunking helpers. No I/O. |
| `crates/dgc-daemon` | lib + test bin | The daemon: paths, config, lock, store, event log, workspaces, agents, provider adapters, process groups, socket server, subscriptions. `src/bin/dgc-fake-provider.rs` replays scenarios for tests. |
| `crates/dgc-client` | lib | One socket connection: `hello`, sequential `call`, subscriptions, and autostart (`connect_or_spawn` runs `dgc daemon run` in a new session). |
| `crates/dgc-cli` | bin `dgc` | Subcommands (`commands/`), human/JSON output with escaping (`output.rs`), and the TUI (`tui/`). |

Dependencies are deliberately few; adding one needs a reason in PROGRESS
"決定事項" (design §5.1).

## Daemon

Dedicated startup order (`server.rs`, `run_daemon_with_cleanup`): instance
lock → leave enclosing cgroups recorded for this state root on Linux → attempt recovery of the
previous generation and replace its journal → store →
bind the socket and set modes → resolve providers (`provider/resolve.rs`: configured
absolute path or the daemon's own `PATH`, `--version` with a timeout) →
`AgentManager::recover_purge_trash` (reconcile staged purge records) →
`AgentManager::recover_live_on_startup` (agents that were live become
`stopped`) → accept. Archive timestamp backfill and the first retention pass
run in a background worker while the listener serves clients. Shutdown stops
accepting, flushes connections, joins maintenance, shuts every agent down
(provider process groups included), stops adopted Linux orphans, removes the
current cgroup and marks the generation clean, then removes the socket and
releases the lock.

- **Paths** (`paths.rs`): XDG locations or `DGC_STATE_ROOT`; directories are
  created 0700.
- **Store** (`store.rs`) stores each project, workspace, agent and schedule in
  a versioned 0600 JSON file with atomic writes and no symlink following.
  Direct reads reject unknown versions and IDs that disagree with the filename.
  Ordinary lists and schedule recovery skip broken entries with a warning.
  Project removal requires a complete workspace inventory. Agent purge
  reports the unreadable agent file's name on error.
- **Event log** (`events_log.rs`): per agent `events.jsonl` with one rotated
  generation; `seq` is monotonic per agent and survives restarts. It holds
  prompts and agent output; besides it only the agent's `queue.json` (queued
  messages) and its record (title, by default the prompt's first line) contain
  prompt text. History pages and subscription backfill read both generations
  under the agent's log lock without opening an append handle or repairing files.
  EventHistory checks the requested agent ID on both forward and reverse
  reads, including cursor probes, sequence restoration and handoff snapshots.
  A permission request must also carry that ID. Mismatched entries count
  against the recovery scan's byte limit like malformed lines. Appends reject
  a mismatched request before rotating or assigning a sequence number.
  At startup, recovery reads the unfinished turn and unanswered permission
  IDs before writing any recovery events. It checks sequence capacity for
  the turn result, cancellations and final state. Appends reject overflow.
  When there are cancellations, the daemon streams the current generation
  and the recovery events into a private temporary file under the log lock.
  It atomically replaces the current file before broadcasting and discards
  the old handle. The next ordinary append applies the rotation limit.
  A retry can reclaim the reserved `.events.jsonl.recovering` file only
  if it is a regular 0600 file with one link owned by the directory owner.
- **Answer selection** (`answer.rs`). MCP snapshots and handoffs select
  the latest nonempty assistant text from a contiguous turn with matching
  agent and turn IDs. Stop at its first completion and require success
  without errors or rate limits. Only handoffs accept legacy untagged
  fragments with missing boundaries. MCP limits the UTF-8 prefix while
  handoff strips controls before taking the tail.
- **Workspaces** (`workspace.rs`): projects, local and worktree workspaces.
  git runs as a bounded child with a sanitized environment. Removal of a
  worktree is gated by ownership, `is_managed_path`, and the archive safety
  check; destructive flags are confined to the force path.
- **Agents** (`agent.rs`, `agent/actor.rs`): one actor task per live agent owns
  its `ProviderSession` and message queue (persisted as `queue.json`). The
  manager talks to actors with commands and oneshot replies. Every event is
  appended to the log, then broadcast. Provider calls are bounded
  (`ProviderTimeouts`); a timeout fails the agent.
- **Archive maintenance** (`agent.rs`, `store.rs`, `server.rs`). Archive
  saves `archived_at` in RFC 3339. Backfill fills missing dates before the
  configured retention pass and defers if the clock is earlier than the
  newest creation date. Purge validates descendant protection against a
  creation generation.
  Purge は最大 256 件ずつ処理する。各対象の状態をライフサイクルとログの排他内で
  `.purging-*` に退避し、`agents` を一度同期してから、同じ排他を対象ごとに
  取り直して記録を削除する。再度ディレクトリを同期し、排他外で退避先を削除する。
  退避中も記録を参照でき、履歴は空になる。引き継ぎは `NOT_FOUND` を返し、
  購読は記録が消えた時点で終了する。
  同じ対象を同時に処理する purge は予約済みの ID をスキップする。
  最初の同期が失敗した組の記録は残り、起動時に回復する。起動時は残った記録の
  安全条件を再確認し、削除または復元を同期してから退避先を片付ける。
  退避先の削除でシンボリックリンクをたどらない。
- **Schedules** (`schedule/manager.rs`). New-agent schedules may set
  `archive_when_done` to archive successful runs after their normal idle
  stop. The setting defaults to false. Failed and interrupted runs keep
  their records for inspection. Before a timed launch or heartbeat send,
  the daemon writes `timing.consumed_through` and `next_run_at` together.
  This private store field bounds cron recalculation across clock changes,
  restarts and resume. Manual runs preserve it. Legacy records use the
  saved next run as the earliest eligible occurrence.
  Timer workers and manual runs read the clock after acquiring the archive
  gate and inspecting the target. Creation and resume sample it after
  acquiring their locks. A heartbeat checks the stored workspace against
  the live registry and retains the checked actor's sender across the
  schedule write. The actor checks for idle again before
  sending. A missing or conflicting record for a live agent leaves the
  occurrence pending when found before the schedule write. If the actor
  exits after that write, the daemon rechecks the live registry before
  ending the schedule and never resends to a replacement.
- **Processes** (`process.rs`): each provider leads its own process group;
  terminate is SIGTERM then SIGKILL to the group, and dropping a child kills
  it. Stdout is read line by line with a size cap; only a stderr tail is kept
  for error messages. Every child process in dgc-daemon goes through
  `spawn_registry`, which sets `DGC_SUPERVISED=1`, records PID, start time,
  group and agent in `<state>/run/generation.jsonl`, and associates provider PIDs
  with agents. The dedicated daemon uses the 0600 journal during startup
  recovery, with an 8-second stop budget. Expiration preserves the records
  and allows startup. Linux uses `cgroup.kill` for a validated, frozen
  generation cgroup when every process has matching real and effective UIDs.
  Individual signals in frozen groups are sent before thawing. Linux can
  signal a recorded process group when its leader and observed members have
  verified credentials. The fallback rescans and checks each identity and UID
  before signaling it.
  Surviving cgroups are written to the next journal. A surviving process blocks
  resume of its agent until it exits.
  On Linux, the dedicated daemon is a subreaper. It reaps unregistered children by PID under
  the spawn lock and terminates the remaining orphan tree during graceful
  shutdown, before releasing the instance lock.
- **Handlers** (`handlers.rs`): parse params and map `WorkspaceError` /
  `AgentError` to RPC errors.

## Socket protocol

`server.rs` accepts connections on the Unix socket, checks the peer UID, and
requires `hello` (protocol major version) first. Messages are one JSON object per
line with a size cap; an oversized line closes the connection. Each connection
has one bounded outbound queue and a writer task; responses wait for room,
notifications do not. Methods are listed in `dgc-protocol/src/methods.rs`
(`project.*`, `workspace.*`, `agent.*`, `permission.*`, `subscribe` /
`unsubscribe`, `daemon.status` / `daemon.shutdown`).

The accept loop captures the peer credentials and timing information after
validating the UID. Each connection task classifies its peer before the
handshake and saves `User`, `Agent(id)` or `Restricted` in `ConnCtx`. On Linux
and macOS, the bounded ancestry walk runs in the blocking pool. The dispatcher
checks a typed `RpcMethod` allowlist before handlers run. An unarchived
MCP-enabled caller can create a child with itself as parent, in its own
workspace and without a launch profile. It can send to, interrupt or archive
strict descendants. Other supervised or unverified peers have read-only
access. `agent.purge` is user-only. Denials return `FORBIDDEN` (`-32011`).

`agent.list` reads sorted record names after the cursor and opens enough
records for one count- and byte-bounded page. It resolves ancestry from
parent IDs with a page-local cache. CLI, TUI and MCP follow `next` until null.
`agent.purge` bounds the returned ID lists and reports full counts separately.

Subscriptions (`subscription.rs`) forward `event` notifications for one agent
or all agents. A one-agent subscription can backfill from `since_seq` before
going live without gaps or duplicates. A client that cannot keep up gets one
`lagged` notification and the subscription ends; it recovers with `agent.events`
and subscribes again. `agent.events` pages are bounded by count and bytes.
Purge sends `subscription_ended` to the subscriptions for the removed agent.
The Rust client delivers this terminal notification and closes that stream.
Forward pages start after `since_seq`. With `reverse: true`, a page contains
the newest events strictly before `since_seq` in ascending sequence order.
Use the first event's sequence as the next backward cursor. `tail` reads
the newest page and is incompatible with `reverse: true`.

## Provider adapters

`provider/mod.rs` defines `ProviderAdapter` / `ProviderSession` and the contract
every adapter keeps. Calls are bounded, errors omit provider text, unexpected
exit emits `Exited` once, and a successful `interrupt` prevents new completion
and permission events for the interrupted turn. Before changing state or
starting the replacement turn, the actor records the ordered snapshot from
`drain_interrupt_events`.

- **Claude** (`provider/claude.rs`): `claude -p` with stream-json input and
  output and `--permission-prompt-tool stdio`, so tool permission requests
  arrive as control requests on stdout and are answered on stdin. Claude cannot
  steer, so the manager falls back to interrupt-and-send. The reader can reach
  the interrupted turn's `result` while the event channel is full. The adapter
  snapshots the channel and the reader backlog under one lock. If the bounded
  result wait expires, the reader drops later content while it tracks the
  interrupted turn. An old `result` or an inferred replacement start ends
  that tracking.
  Exhausting the backlog also ends that wait while keeping the session alive.
  dgc sends a UUID with each prompt and tracks any matching `still_queued`
  entry. An empty list can mean the CLI cancelled the queued prompt or took it
  before interrupting it. The result wait covers both cases. If the wait ends
  without a result, an explicit empty list enables the heuristic of treating
  the first init after sending a replacement as its start. An old init that
  arrives after the wait can cause dgc to attribute the old result to the
  replacement.
- **Codex** (`provider/codex.rs`): `codex app-server` over stdio JSON-RPC
  (`thread/start` or `thread/resume`, `turn/start`, `turn/steer`,
  `turn/interrupt`). Approval server requests become permission requests;
  unknown server requests are refused with an `error` event. The `--mode` maps
  to an approval policy and sandbox. If an interrupt finds that the reader
  already applied the turn's completion, it invalidates any unpublished
  completion under the same lock used to publish it.

Wire shapes come from recordings of the tested CLI versions in
`crates/dgc-daemon/tests/fixtures/` (see its README). Tests replay recorded or
synthetic scenarios through `dgc-fake-provider`. Run the tests with a `PATH`
free of real provider binaries. Daemon startup probes executables on `PATH`
when its configuration omits a provider path.

## Relaying permission decisions

Socket protocol 11 adds user-only `agent.queue`, `review.request` and
`review.show`. Patch hashes cover complete sections before pagination.
`checks/<agent>.json` keeps the latest evidence with up to 31 previous
scripts on that turn. A standalone reviewer records only the review link
in `agents/<reviewer>/review.json`. Its prompt and response use the normal
private event log. Review sessions do not own the original run's slot.

Socket protocol 10 exposes `session_scope` on actionable requests. Both the adapter and actor reject unavailable scopes. Codex withdrawals match the thread and typed server request ID. An ambiguous unstarted Claude interrupt stops the session for review before replacement.

Socket protocol 9 added local turn IDs and explicit terminal outcomes.
The actor accepts a completion once for its current ID. A provider session
maps that ID to a Claude prompt or a Codex wire turn. Legacy completions
default to unknown. Stop the old daemon with `dgc daemon stop` after upgrade.

`agent/ledger.rs` exposes the daemon-side Run API. Reservation stores the
typed ordered inputs and initial attempt identities in one atomic record.
A durable Starting claim precedes launch. Recovery marks Starting and
Running attempts for review without dispatch. Shutdown confirmation is
independent of the turn result. Only a confirmed, failed attempt can be
replaced by an explicitly reserved retry. The existing single-agent CLI
does not create runs.

`agent/runs.rs` owns a FIFO dispatcher for user-only `run.start`, `run.list`,
`run.stop` and `run.retry`. It reserves the inputs and a single resolved
commit before queueing. Ordinary queued work is interrupted on restart.
Confirmed daemon workflows can recover reserved tickets as described below.
The dispatcher
checks the global slot count before each launch and waits for actor removal
when full. It holds the per-workspace start gate, then the script start gate
for final checkout checks and registration. The ledger lock never spans Git
or an await. Run agents are one-turn roots with dgc MCP disabled. A retry
requires a confirmed failure and rechecks the same clean branch and commit.
If all earlier attempts failed at worktree creation and no workspace record
exists, an explicit retry may repeat setup from the pinned commit.

The server routes agent resume through the dispatcher to identify run agents
across all attempts, including superseded ones. Retry reservation, dispatch,
manual run resume and review send take the same admission mutex before the
workspace and script gates. Only dispatch can wait for capacity, with the
mutex released. Both resume paths persist a fresh task-level resume ID under
the live and ledger locks before actor registration. The spawn observer
copies it into the process record. Recovery needs matching evidence for
this launch to clear the reservation. The original turn and result stay
intact. Standalone agents keep their existing workspace read gate.

`run.list` returns one run by default. Batch requests include additional
runs up to a byte budget. The older cursor points to the first unsent run.
Neither response includes prompt bodies. `workspace.list` uses an exclusive
ID cursor or an exact ID. The CLI and TUI share the paged client helper.
Event pages seek to an earlier valid sequence boundary per retained file.
An undecodable probe falls back to sequential scanning.

`daemon.drain` and `workspace.archivePreview` are user-only. A drain probe
excludes agent submissions, workflow advances, scheduled launches and Run dispatch while
checking for work and flushing a successful shutdown response. Only the
successful idle check triggers shutdown. Archive previews share the removal
checks and never enter the archive handler. A separate comparison ref
cannot replace a stored base for deletion.

For worktree runs the actor scopes a spawn observer to the provider startup
future. In `spawn_registry` a close-on-exec pipe reports the child's process
group leader PID just before exec. This distinguishes failure before exec
from errors after a child was created. The actor persists the observation
in `agents/<agent_id>/run-process.json` (0600) bound to the attempt and
turn. The existing generation recovery owns process cleanup. Slot recovery
only probes for absence (signal 0) and requires ESRCH for both PID and PGID
or evidence that exec was never reached. Missing evidence, PID reuse and
uncertain probes keep capacity reserved. Recovery updates only the current
terminal attempt's stop flag after matching all IDs. Absence alone cannot
prove a turn result.

`agent/workflow/driver.rs` persists an explicitly approved agent graph,
its prompts and a binding to the resolved profiles in the existing private
workflow record. A daemon task shares the workflow lock with user controls
and takes the launch gate for each pass. The driver advances settled groups
through the same guarded evaluator as the CLI. It never answers permissions
or confirms gates. An active driver prevents idle drain between groups.
Shutdown cancels the pass, including waits on Git or the workflow lock.

An explicit `cycle` request adds a trusted test name to the binding.
`agent/workflow/cycle.rs` derives the next action from the author's turn,
checkout snapshot, script verdict and linked opposite-provider reviewer.
The daemon saves a pending marker before each side effect and replaces it
with the receipt after delivery. An uncertain effect blocks further actions.
The cycle retains only identifiers, snapshots and failure hashes beyond
the ordinary driver state. Dependency admission rechecks approval evidence.
Final integration uses the existing Git object builder, separate worktree
and integration check records. It never updates a source branch.

`agent/workflow/ship.rs` extends only an explicit `ship` request. The
driver binding includes the destination, required CI jobs, PR text and
repair bases. Observation RPCs return persisted progress without contacting
GitHub. The daemon queries GitHub outside the workflow lock and checks the
active record and integration again before writing an intent. The Git and
gh subprocesses in `ship/github.rs` use the spawn registry, bounded reads
and deadlines. Each remote mutation has a separate read-back phase.
The daemon loop runs one task per active workflow, never two for the same
one, so a slow GitHub reply does not delay the others. A panicked turn
releases its driver, so only a new request continues it. The workflow lock
still serializes local turns. Shutdown cancels these tasks and waits.
Git commands for a delivery run in the integration worktree.
A rerun keeps its Actions run ID, so the required jobs are read again from
the latest attempt before a success or failure counts.
Each command owns its process group, which a timeout terminates.
A push carries an exact lease on the observed remote SHA. A merge follows
a second full read. After it the driver evaluates local evidence again and
holds the admission lock until the merge intent is durable, because findings
and reviews are stored outside the workflow record. A stopped or
merged stage releases the driver in the same record write, and an
unexpected delivery error removes the workflow from the active set.
A required CI failure adds a reserved repair step at the pushed SHA.
It reuses the normal Run ledger, check, review and recovery paths. The
next integration tests the reviewed descendant in a fresh worktree.
The remote branch stays fixed for the lifetime of the PR.

Before ledger reconciliation, recovery selects only matching Reserved
attempts of armed workflows. A paused workflow retains existing submissions
and stays out of the active set. A digest in the atomic Run record binds
the reservation to the approved plan if a crash precedes the corresponding
workflow receipt update. Dispatch rechecks checkout and capacity. Starting
or Running attempts never receive replacement tickets. A changed profile,
missing receipt or failed advance stops automation. The extra prompt copy
is removed on completion, cancellation or disarming.

User-only `review.diff`, `review.verify` and `review.send` share the run
service. `agent/review/diff.rs` collects bounded Git output and hashes the
checkout, including untracked file bytes. The script supervisor writes the
latest verification to a private `checks/<agent_id>.json` record before
launch and after observing termination. The TUI owns unsent drafts.
Feedback uses the admission lock and workspace gate, then the actor checks
the snapshot after session startup. This turn has no attempt binding.
Original outcomes come from the ledger, with text and usage filtered by turn.

Since protocol 8, the daemon separates `permission.list` summaries from `permission.get`
details. List pages use the last returned permission ID as an exclusive
`after` cursor, even after deletion. Each page is limited to 128 entries and
256 KiB of encoded JSON. The client follows `next` until absent and rejects
out-of-order pages. A live request event already contains the detail.
The actor checks the pending entry's session identity and provider request
before dispatching a decision. The daemon owns the authoritative pending
request and validates each decision against its provider and kind. An invalid
response leaves the request pending. If a provider withdrawal or interrupt
cancels a request before the response is applied, the daemon returns
`NOT_FOUND`.

- A Claude `AskUserQuestion` request exposes its structured questions and
  choices. An allow decision must supply one validated answer per question.
  The adapter preserves the provider's original questions and fills
  `updatedInput.answers` using question text as the key. Single-select answers
  are strings. Multi-select answers are arrays, with free text appended when
  supplied. Unsupported question shapes can only be denied.
- For `ExitPlanMode`, the body comes from that request's `input.plan` and is
  capped at 64 KiB at a UTF-8 boundary. CLI and TUI show the escaped
  `planFilePath` before the body, when present. If Claude sends no body, the
  request explicitly says so and allows either decision. Each submission
  carries its own body, including after an edit.
- Claude denials can carry a reason. Codex requests reject reasons and
  structured answers. The daemon log omits the question, answers, denial
  reason, plan body, and plan file path.

## TUI

`crates/dgc-cli/src/tui/` follows a pure model/update/render split:

- `state.rs`: `AppState` (tree, selection, streams, drafts, dialogs,
  connection, status). Nothing else holds UI state.
- `update.rs`: `update(state, AppEvent) -> Vec<Effect>`; the only place state
  changes. Key handling, history loading with generations, snapshot refresh,
  permission dialog arming and `seen_end` live here.
- `render.rs`: draws a frame from `&AppState` only.
- `layout.rs`: pure geometry, wrapping and width measurement shared by render
  and update (`permission_layout`). Question and plan approval depend on the
  same visible rows as rendering. The dialog has a separate editor for free
  text and denial reasons.
- `input.rs`: key mapping and the line editor (paste handling).
- `workflows.rs` owns the builder, confirmation and progress views.
  The draft uses task indices until it compiles to the CLI definition.
  The backend saves a new private local TOML before the initial advance.
  Confirmation submits a single daemon drive request. Inspection is
  read-only. On ambiguous delivery the board inspects once without
  resubmitting. Closing the board leaves the driver active. Retained
  drafts require fresh capability and profile checks after a disconnect.
- `conflicts.rs` tracks the selected workflow, step and original merge excerpt.
  Read-only inspections use a separate connection. The CLI and TUI share
  `workflow_input.rs` to check the original plan digest. Only explicit actions
  may launch, verify or resume. The daemon binds those actions to the
  conflict and checks the resolver attempt and snapshot before advancing.
- `backend.rs`: owns the RPC and subscription connections, executes `Effect`s,
  turns results and notifications into `AppEvent`s, reconnects after a
  disconnect, and bounds every call (reads and mutating calls separately).
- `mod.rs`: the runtime: terminal setup and restore (raw mode, alternate
  screen, bracketed paste, panic hook, signals), the input thread, ticks, and
  the loop that feeds events to `update`, hands effects to the backend and
  draws.

The permission-safety rules the TUI must keep are listed in
[AGENTS.md](../../AGENTS.md#tui-permission-safety).

## Security boundary

The trust boundary is the user's UID (design §9). The daemon uses a 0700 socket
directory and 0600 socket, checks the peer UID on every connection, and opens
no network listener. Within that UID, the socket authorization layer restricts
supervised processes on Linux and macOS. Linux also checks cgroup membership at
accept. Only generation cgroups recorded for this state root are eligible
for migration, stopping, and membership-based classification. Daemons and
their new generation cgroups remain within enclosing foreign cgroups.
A peer in the current or surviving previous cgroup keeps its registered
agent context when ancestry proves it and otherwise receives restricted access.
When the daemon is tracking cgroups, unreadable peer membership restricts access.
Relays use their own process identity. Other Unix platforms use the UID check.
dgc never reads provider credentials. Providers inherit the daemon's
environment. `tracing` (and so
`daemon.log`) carries IDs and states only;
prompt and agent text is stored only in each agent's 0600 state files
(`events.jsonl`, `queue.json`, the agent record's title), and
`scripts/check-sensitive-logging.py` guards every crate source directory. dgc never
approves on the user's behalf: requests the provider raises wait for the user,
and only an interrupt or shutdown cancels them (answered deny or cancel). What
runs without a request is decided by the provider's mode and the user's provider
settings; auto-approve modes are used only when chosen explicitly and are always
shown. Every human-readable surface escapes daemon-supplied text before display.
