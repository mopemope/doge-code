# Editing and inspecting schedules

Use `dgc schedule ls` for scheduled launches or `dgc heartbeat ls` for
prompts to existing agents. Both commands print schedule IDs. Use that ID
for edits, even for a heartbeat.

## Change the next runs

```sh
dgc schedule update "$schedule" --cron '0 9 * * mon-fri' --name 'Daily review'
dgc heartbeat update "$heartbeat" --prompt 'Summarize progress' --expires-in 6h
dgc schedule next "$schedule" --count 3
dgc heartbeat next "$heartbeat" --json
```

Supply at least one of `--cron`, `--name`, `--prompt`, `--expires-in` or
`--max-runs`. Omitted settings stay unchanged. An edit keeps the ID, history,
successful run count, current state, target and launch settings. To switch
agents, providers or permission modes, create a separate registration.
Auto-approve targets produce a warning on stderr even with `--json`.

- `--max-runs` sets a lifetime total. It must exceed the number of successful
  launches or sends so far, including manual runs.
- `--expires-in` sets a new expiry relative to now. An expired or ended
  registration cannot be revived.
- Changing the cron expression replaces the pending occurrence with the next
  match after both now and the last consumed scheduled time. Other edits keep
  that occurrence, including one due soon. Pause first with
  `dgc schedule pause ID` if you need time to review the new settings.
  Edits wait for any dispatch in progress and leave paused entries paused.
  Use `dgc schedule resume ID` to start automatic runs again.

`next` previews up to five future automatic times by default. Use
`--count 1` through `--count 100` to change the limit. The daemon evaluates
cron in its timezone. The CLI prints local times with UTC offsets, and
`--json` returns a `times` array of Unix seconds. A paused or ended entry
has no future automatic times. The preview excludes times at or after
expiry, assumes successful dispatches up to the remaining run limit and
omits any overdue dispatch. It leaves the schedule untouched.

## Read run history

```sh
dgc schedule history "$schedule"
dgc heartbeat history "$heartbeat" --json
```

`history` shows the last 20 dispatch attempts, oldest first, including
manual runs. Each row gives the scheduled time, actual time and outcome.
JSON output is an array of records with `scheduled_for`, `at` and
`outcome`. A successful launch or send says nothing about the eventual
result of the agent's turn. Inspect that agent separately.

The list shows a count and timestamp when recent attempts ended in skips,
misses or failures. Consecutive issues are counted within the retained
history. A successful launch or send resets the count. For the full settings
and prompt use `dgc schedule show ID` or `dgc heartbeat show ID`.
