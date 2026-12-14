# Event schema versioning

`AgentEvent` (the `events` table payloads, the daemon socket, and the
`event` envelopes of `run --json` / `logs --json`) is versioned with a
semantic `major.minor` string, `EVENT_SCHEMA_VERSION` in
`dingo_core::adapter` (currently `1.0`).

Where it appears:

- `run --json` / `dispatch --json` / `logs --json` envelopes: `"schema_version"`.
- Every daemon `ServerEnvelope` (next to `protocol_version`); absent on old
  servers and defaulted to the current version when parsing.

## Policy

- **Within a major version changes are additive only**: new event variants and
  new optional fields. Existing fields and variants are never renamed, removed,
  or retyped. Bump **minor** for additions.
- **Bump major** for any removal, rename, or type change.
- Readers must ignore unknown fields. Unknown event `type`s decode to
  `AgentEvent::Unknown` (via `#[serde(other)]`) so a newer database or server
  never crashes an older client; renderers skip or summarize them.
- `is_compatible_schema(client, server)` returns true when the major versions
  match (minor may differ). Unparsable versions are incompatible.

## Tests

Golden fixtures for every `AgentEvent` variant (as an old client wrote them)
live in the `adapter.rs` test module and must keep deserializing.
