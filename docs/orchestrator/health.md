# Diagnostics, usage and cleanup

Use `--json` with any of these reports. They omit prompts, answers, permission
text, agent titles, provider paths, raw version strings and the environment.

## Check a machine or project

```sh
dgc doctor
dgc doctor --project PROJECT_ID --json
```

Doctor does not start the daemon, launch providers, check credentials or repair
files. It checks the state and socket modes, counts retained bytes, and tries
the daemon handshake and status queries with a 10-second timeout. Provider
availability and tested-version flags reflect discovery at daemon startup.
They cannot confirm that a provider is still installed or logged in.

The project filter limits directory checks to one registered project and its
active workspaces. Missing directories are reported by ID. Containment,
pending permissions and Run attempts needing review or lacking confirmed
process exit are daemon-wide. Check `dgc attention` before retrying interrupted
work. Exit 0 means no action was identified. Exit 1 means checks failed or the
report contains suggested actions. Missing measurements are unknown.

## Read retained usage

```sh
dgc usage --today
dgc usage --project PROJECT_ID
dgc usage --agent AGENT_ID --include-children
dgc usage --run RUN_ID --json
```

Usage connects with the usual daemon autostart behavior. The default includes
all retained agents, including archived ones. Choose one scope at a time.

- A project includes agents attached to its **active workspaces**. After
  workspace archival, use an agent ID to inspect retained history.
- A Run includes the original turn of each attempt, including retries.
  Later follow-ups on the same agent are excluded. An attempt without a
  retained agent contributes to `unavailable_attempt_agents`.
- With an agent or Run, `--include-children` adds all retained turns of
  descendants reachable by recorded parent IDs. Missing intermediate records
  can interrupt a chain. A child record does not identify a parent turn.
- Add `--today` to select turns by completion date in the client's local time.
  Agent counts always describe the current snapshot. Active agents are
  starting, running, waiting for permission or idle.

Each agent's scan ends at the newest event observed when that scan began.
Rotation, missing pages and malformed records can leave gaps. The report
flags detectable gaps and empty histories. A purge can remove all evidence
of an agent. These counts cover retained observations only.

The two providers expose different token measurements.

- Claude reports `input_tokens` and `output_tokens` from each result.
  Cache creation and cache reads are separate fields and are excluded.
- Codex records only the final `last` sample for each completed turn. The
  sample may omit earlier model calls in the turn. Adding the cumulative
  thread totals would repeatedly count earlier turns.

Duration is elapsed wall time between matching start and completion events,
including waits. Concurrent durations can overlap. Missing start records,
sequence gaps within the turn and backwards timestamps yield an unknown
duration. Each metric shows the sum of observed values and the number of
completed turns missing that measurement. No observation is shown as
`unknown` (JSON `null`). No billing amount or missing token count is inferred.

## Inspect retained state

```sh
dgc storage
dgc storage --warn-bytes 536870912 --archived-days 14 --json
dgc purge --archived-before 14d --dry-run
```

Storage sums logical bytes of regular files in known state categories,
including agent logs and queues, script output, trust snapshots, Run inputs,
checks, project and workspace records, schedules and the daemon log. It
skips symlinks and excludes worktree contents. Concurrent writes or rotation
can change the result. The default 1 GiB warning threshold is advisory.
Crossing it leaves the exit code unchanged.

With a running daemon and permission to preview purges, storage reports how
many agents are eligible under the existing purge checks. The default age
for this preview is 30 days. The count is unknown when the preview is
unavailable. Storage never starts the daemon or deletes anything. Review
the suggested dry run before deciding whether to purge. Run inputs and
script output survive agent purges.
