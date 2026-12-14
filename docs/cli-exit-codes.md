# Dingo CLI exit codes and JSON contracts

This page documents stable process exit codes and the machine-readable output
contract for `dingo`. Scripts and CI may rely on both.

## Exit codes

| Constant | Code | Meaning |
| --- | --- | --- |
| `EXIT_OK` | `0` | Success. |
| `EXIT_ERROR` | `1` | General runtime, adapter, or I/O error. |
| `EXIT_USAGE` | `2` | Invalid arguments, configuration, or validation error. |
| `EXIT_VERIFY_OR_REVIEW_FAILED` | `3` | Verification or review gate failed, or a goal/workflow stopped unsuccessfully. |
| `EXIT_CANCELLED` | `4` | A run, goal, workflow, or interactive confirmation was cancelled. |
| `EXIT_TIMEOUT` | `5` | A timeout was exceeded. |
| `EXIT_CONFLICT_OR_BUSY` | `6` | Merge conflict, dirty/unmerged worktree, or a busy daemon/active run. |

Handlers return these codes directly where the outcome is known
(`run`, `dispatch`, `merge`, `merge-queue`, `goal`, `workflow`, `logs`,
`delete`). Errors that bubble out of other handlers are classified in `main()`
by matching the error text (cancelled, timeout, busy/conflict/dirty, usage,
otherwise general error).

## `--json` contracts

There are two JSON shapes:

1. **Single object** — most commands emit exactly one JSON object on stdout.
   Nothing else is written to stdout; diagnostics go to stderr.
2. **NDJSON stream** — streaming commands emit one JSON object per line.

### Single-object commands

`init`, `status`, `merge`, `merge-queue`, `rewind`, `compare`, `skills`, `mcp`,
`compact`, `roles`, `search`, `fork`, `gc`, `delete`, `workflows`, `workflow`,
`goal`, `models`, `memory <action>`, `docs <action>`, and `quota` emit a single
JSON object when `--json` is passed.

Destructive commands stay safe in JSON mode:

- `gc --json` without `--yes` reports `"dry_run": true` and deletes nothing.
- `delete --json` without `--yes` reports `"requires_confirmation": true` and
  exits with `EXIT_USAGE`.

### Streaming commands (NDJSON)

`dingo run --json`, `dingo dispatch --json --wait`, and `dingo logs --json`
emit one JSON object per line.

Every `RunProgress` event is wrapped in an envelope:

```json
{"type":"run_started","run_id":"...","role":"worker","timestamp_ms":1700000000000,"seq":1,"payload":{...}}
{"type":"status_changed","run_id":"...","timestamp_ms":1700000000001,"seq":2,"payload":{"status":"running","attempt":0,"max_attempts":1}}
{"type":"event","run_id":"...","role":"worker","timestamp_ms":1700000000002,"seq":3,"event":{"type":"text_delta","text":"..."}}
{"type":"verification","run_id":"...","timestamp_ms":1700000000003,"seq":4,"payload":{"command":"cargo test","exit_code":0,"passed":true}}
{"type":"review_outcome","run_id":"...","timestamp_ms":1700000000004,"seq":5,"payload":{"approved":true,"feedback":null}}
```

Fields:

- `type` — envelope kind (`run_started`, `status_changed`, `worktree_created`,
  `event`, `verification`, `review_outcome`, `run_result`).
- `run_id` — run identifier the event belongs to.
- `role` — agent role where applicable (`run_started`, `event`).
- `timestamp_ms` — wall-clock time in milliseconds since the Unix epoch.
- `seq` — monotonic counter for the stream (starts at 1).
- `payload` / `event` — event-specific body.

At the end of a waiting `run`/`dispatch`, a final summary line is emitted:

```json
{
  "type": "run_result",
  "run_id": "...",
  "status": "completed",
  "verifications": [{"command":"cargo test","exit_code":0,"stdout":"","stderr":"","passed":true}],
  "usage": {"input_tokens":10,"output_tokens":20,"cache_read_tokens":3,"cache_write_tokens":4},
  "exit_code": 0
}
```

The `exit_code` field matches the process exit code.

### `dingo logs -f`

`dingo logs <run> --json` emits each stored event as:

```json
{"type":"event","run_id":"...","seq":7,"role":"worker","timestamp_ms":1700000000000,"event":{"type":"text_delta","text":"..."}}
```

Add `-f` / `--follow` to keep tailing newly appended events. The CLI polls
`state.db` roughly every 150 ms using `list_events_after(run_id, last_seq)` and
exits when the run reaches a terminal status: `completed`, `ready_for_merge`,
`failed`, or `cancelled`.

`--follow` also works without `--json`, printing the human-readable event
lines as they arrive.

## Daemon protocol notes

Clients correlate requests with the daemon using a unique `req_id` carried in a
`ClientEnvelope`. Replies arrive as `ServerEnvelope` with the matching
`req_id`; the synchronous `Start` reply is `ServerMessage::Started { run_id }`,
so clients never guess the run identity from the prompt text. Legacy daemons
that emit a bare `ServerMessage` are still accepted.

Event envelopes carry an additive `schema_version` field; see
[event-schema.md](event-schema.md) for the versioning and compatibility policy.
