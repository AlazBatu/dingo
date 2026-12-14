# Contributing and local self-development

Dingo supports two related workflows:

1. **Self-development.** Rebuild `dingo`, detect a newer installed binary,
   and reload it without losing work.
2. **Upstream contributions.** Turn local diagnostics or a finished branch into
   a GitHub issue or pull request through `gh`, with a dry-run preview and
   secret redaction.

Dingo implements both workflows in `crates/dingo-core/src/selfdev.rs`. Neither
workflow makes network requests until you run a contribution.

## Local self-development

Build and install the binary as usual:

```sh
cargo build --release
cargo install --path crates/dingo-cli
```

A running process keeps executing the binary it started with. Dingo identifies
each build by package version, file size, and modification time:

```rust
use dingo_core::selfdev::{build_id_for_path, check_installed_binary_update, BuildStatus};

let build_id = build_id_for_path(&exe)?;
let status = check_installed_binary_update(&exe, &build_id);

if status.is_update_available() {
    // Restart the daemon when it is idle; never kill active runs.
    println!("new dingo build is ready: {status:?}");
}
```

`check_installed_binary_update` compares the running executable with the first
executable named `dingo` on `PATH`. It reports:

- `BuildStatus::Current`. The running build is the newest on disk.
- `BuildStatus::Updated { .. }`. A newer build exists, including when you
  replaced the executable under the same path.
- `BuildStatus::Unknown { .. }`. Dingo could not read the file metadata.

Reloading is manual. Finish or pause active runs, then restart the daemon. New
CLI commands use the installed binary. Dingo does not download or swap files in
the background.

## GitHub issue and pull-request flow

The only external dependency is the GitHub CLI. Authenticate once:

```sh
gh auth login
```

Build a draft in memory first:

```rust
use dingo_core::selfdev::{
    execute_contribute, prepare_issue_draft, prepare_pr_draft,
};

// Issue from a summary plus logs.
let issue = prepare_issue_draft(
    "Crash on launch",
    "Dingo exits after login.",
    &std::fs::read_to_string("build.log")?,
);

// Pull request from the current branch.
let pr = prepare_pr_draft(std::path::Path::new("."))?;

// Preview what would run without submitting.
let preview = execute_contribute(&issue, true)?;
println!("{}", preview.command);

// Submit after review.
let created = execute_contribute(&pr, false)?;
println!("{:?}", created.url);
```

The CLI provides `dingo contribute issue` and `dingo contribute pr`. Pass
`--dry-run` to preview the command.

### Redaction

Before embedding text in a draft, `sanitize_diagnostics` removes:

- URL userinfo (`https://user:password@host`),
- `Bearer` tokens,
- `key=value` and `key: value` assignments for tokens, secrets, passwords, and
  authorization values,
- provider prefixes such as `sk-`, `ghp_`, `github_pat_`, `xox...`, `AKIA...`,
  and `AIza...`,
- JWT compact serialization,
- Unix and Windows home directories (`/Users/<name>`, `/home/<name>`,
  `C:\Users\<name>`).

Redaction runs again inside `execute_contribute`, so a hand-built draft cannot
bypass it. It is idempotent and leaves ordinary prose unchanged.

### Safety guarantees

- Builders are pure. `prepare_pr_draft` reads git metadata only and does not
  push, fetch, or call GitHub.
- Dry runs return a shell-quoted command preview and spawn no process.
- Real runs pass `gh` arguments as a vector instead of through a shell, so the
  shell cannot re-interpret titles, bodies, labels, or branch names.
- Dingo requires non-empty titles and `owner/name` repository strings, and
  rejects labels or branch names starting with `-`.
- Pull-request drafts record the branch, base, commits, changed files, diff
  stat, and a verification checklist. Base detection checks
  `refs/remotes/origin/HEAD`, then `main`, then `master`.

## Tests

Self-dev and contribution tests are offline and use temporary directories:

```sh
cargo test -p dingo-core selfdev
```
