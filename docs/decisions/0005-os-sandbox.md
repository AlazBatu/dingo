# ADR-0005: OS-level Sandbox for `bash` and Verification Commands

- **Status:** Accepted
- **Date:** 2026-12-07

## Context

Dingo's native tool harness (`tools.rs`) spawns `sh -c` for the `bash` tool and for
verification commands (`workspace.rs`). Nothing prevents those shells from writing
outside the project workspace. ADR-0004 deferred true containment to an OS-level
sandbox (`sandbox-exec` on macOS, landlock on Linux).

## Decisions

1. **macOS `sandbox-exec` wrapper (MVP).** A new `sandbox` module wraps shell
   invocations in `/usr/bin/sandbox-exec` with a Seatbelt profile that starts from
   `(allow default)`, denies every `file-write*` operation, then re-allows writes only
   under the canonicalized workspace root, `/tmp`, `/private/tmp`, `/private/var/folders`,
   `/dev/null`, `/dev/tty`, and any configured extra-writable paths. Network access stays
   allowed.
2. **Three modes** (`[defaults].sandbox` in `.dingo/config.toml`, serde `snake_case`,
   default `off`):
   - `off` — no sandboxing (unchanged behavior).
   - `workspace_write` — writes allowed under the workspace root + scratch dirs.
   - `read_only` — no workspace writes; only scratch dirs and device files remain writable.
3. **Minimal threading.** The mode is set process-wide via a `Mutex`-backed setter at the
   start of each run (`engine.rs`), instead of threading a new field through `RunOptions`
   and `ToolRunContext`. The `bash` tool and verification commands read it through
   `global_sandbox()` and pass their own working directory as the workspace root. This
   keeps the diff small; the daemon re-sets the value per run.
4. **Toolchain cache dirs.** In `workspace_write` mode, the built-in toolchain cache
   directories that already exist under `$HOME` are added to the writable set automatically
   (`.cargo`, `.rustup`, `.npm`, `.cache`, `.gradle`, `.m2`, `.local/share`,
   `Library/Caches`), so `cargo`, `npm`, and friends can populate their caches.
5. **Extra writable paths.** `[defaults].sandbox_extra_writable: Vec<String>` (default
   empty) adds user-specified writable paths; a leading `~` is expanded against `$HOME`.
6. **Network policy.** `[defaults].sandbox_network: "allow" | "deny"` (default `allow`);
   `deny` appends `(deny network*)` to the Seatbelt profile, blocking all network access.
7. **Agent CLI exec deny.** Tool shells (`bash` tool, verification commands) are wrapped by
   `wrap_shell_command`, which appends `(deny process-exec (literal …))` for the real
   `claude`/`opencode`/`agy`/`codex` binaries discovered on `PATH` and the usual install dirs
   (plus their symlink targets). This closes the absolute-path bypass of the `PATH` shims in
   `cli_shims.rs`: inside a sandboxed shell the only way to use another agent is
   `dingo dispatch`, whose adapter processes the daemon spawns outside this sandbox. Exporting
   `DINGO_ALLOW_DIRECT_CLI` in Dingo's own environment deliberately removes the exec deny (the
   variable is forwarded to run shells); setting it only inside a run's shell does not.

## Scope and consequences

- **macOS exec deny.** The `process-exec` deny is a Seatbelt rule, so it applies on macOS only.
  Linux Landlock (ABI v1) can only grant, not revoke, execute access; Linux keeps the `PATH`
  shims and a symlink/copy through another path is not caught there.
- **Exec deny needs a sandbox mode.** With `[defaults].sandbox = "off"` (the default) the tool
  shell is not wrapped, so only the `PATH` shims apply. A nested `dingo run` started from a
  sandboxed shell cannot spawn the vendor CLI either; use `dingo dispatch`, which delegates to
  the daemon.
- **External CLIs not covered.** The `sandbox` wrapper applies only to shells spawned by
  Dingo's native tool harness (`bash` tool and verification commands). Vendor CLI adapters
  (`claude`, `opencode`, `agy`) run their own internal tool loops and are not contained by
  this sandbox; they continue to rely on worktree isolation and the vendor CLI's approval
  mode (see ADR-0004).
- **Network deny is binary.** `sandbox_network = "deny"` blocks all sockets, including
  loopback, and there is no per-host allowlist. Local unix-socket based tooling is also
  denied; anything needing IPC must stay in `allow` mode.
- **Toolchain caches best-effort.** The built-in toolchain dirs are only added when they
  already exist under `$HOME`; a toolchain installed in a non-standard location must be
  listed explicitly in `sandbox_extra_writable`.
- Default `off` preserves all existing behavior and tests.
