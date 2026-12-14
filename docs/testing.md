# Testing

The whole suite is offline and deterministic.

```sh
cargo fmt --all
cargo clippy --all-targets
cargo test                                   # everything
cargo test -p dingo-core --lib -- --test-threads=32   # stress parallelism
cargo test -p dingo-core --test offline_e2e  # end-to-end run harness (<1s)
```

## Rules

- **No network.** Adapters are tested against scripted `CliAdapter`s or a
  loopback mock server bound to `127.0.0.1:0` (ephemeral port).
- **No env mutation.** Never call `std::env::set_var`/`remove_var` in tests;
  inject paths/config through function arguments (e.g. `data_dir`).
- **No real sleeps.** Never `sleep` to synchronize. Use channels/joins, and
  inject backoff/time (`backoff_base_ms`, `sleep_with_cancel`) instead of
  waiting on wall-clock time. Don't assert on elapsed time.
- **Unique temp paths.** Use a per-test directory (`uuid`-suffixed, removed on
  drop), never the shared `std::env::temp_dir()` itself.
- Bound blocking I/O in mock servers with read timeouts so a failure cannot hang.

`crates/dingo-core/tests/offline_e2e.rs` shows the pattern: temp git repo,
scripted adapter, in-memory store, real verify commands, assertions on final
`RunStatus` and persisted events/verifications.
