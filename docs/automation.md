# Automation for scheduled jobs and GitHub pull requests

`dingo` includes two automation helpers that run without a long-running
scheduler daemon.

## Scheduled jobs

Define recurring prompts in `.dingo/schedules.toml`:

```toml
[[job]]
name = "nightly-cleanup"
cron = "0 2 * * *"          # minute hour day-of-month month day-of-week (UTC)
prompt = "Run nightly cleanup and commit the result"
role = "worker"              # optional
worker = "claude"            # optional (claude, opencode, claude-oauth, antigravity, agy)

[[job]]
name = "hourly-status"
cron = "0 * * * *"
prompt = "Report repo health and open a summary"
```

Cron fields support `*`, lists (`a,b`), ranges (`a-b`), and steps (`*/n`, `a-b/n`).
Day-of-week accepts `0` or `7` for Sunday.

### Commands

- `dingo schedule list` shows jobs and their next run time in UTC.
  Add `--json` for machine-readable output.
- `dingo schedule run-due` dispatches every job whose next scheduled time falls
  between the persisted last-check timestamp (stored at
  `<data_dir>/schedule-last-check`) and now, then advances that timestamp.

`run-due` reuses the same code path as `dingo dispatch`. Configure cron or
launchd to run it every minute:

```cron
* * * * * cd /path/to/project && dingo schedule run-due
```

No long-running daemon is required. Each invocation is self-contained. Jobs that
become due while the machine is asleep run on the next `run-due` because the
persisted timestamp bounds the window instead of wall-clock drift.

## GitHub pull requests

For a run that finished in `ready_for_merge` or `completed` with an isolated
worktree branch:

```bash
dingo pr create <run-id>          # or a unique prefix
dingo pr create <run-id> --draft  # open as draft
```

This runs `git push -u origin <branch>` and then
`gh pr create --head <branch> --base <base_branch> --title <name|prompt> --body <summary>`.
It requires an installed and authenticated GitHub CLI (`gh`). If `gh` is
missing, the command fails with exit code `2` (see `docs/cli-exit-codes.md`).
