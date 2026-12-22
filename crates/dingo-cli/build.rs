use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Resolves a git metadata path. Build scripts run with the crate root as cwd, which is also
/// what `git rev-parse --git-path` prints relative paths against, so no rebasing is needed.
fn git_path(spec: &str) -> Option<PathBuf> {
    let raw = git(&["rev-parse", "--git-path", spec])?;
    Some(Path::new(&raw).to_path_buf())
}

fn is_release_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix('v') else {
        return false;
    };
    let mut parts = rest.split('.');
    let (Some(major), Some(minor), Some(patch), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [major, minor, patch]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn main() {
    // Windows defaults to a 1 MiB main-thread stack (vs 8 MiB on macOS/Linux);
    // give the CLI binary an 8 MiB stack so debug/clap frames never hit STATUS_STACK_OVERFLOW.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/STACK:8388608");
    }

    let git_hash = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=DINGO_GIT_HASH={git_hash}");

    println!("cargo:rerun-if-env-changed=DINGO_RELEASE");
    let release_env = std::env::var("DINGO_RELEASE").ok();
    let forced_release = release_env.as_deref().map(str::trim) == Some("1");
    let release_tag =
        git(&["describe", "--tags", "--exact-match"]).is_some_and(|tag| is_release_tag(tag.trim()));
    let channel = if forced_release || release_tag {
        "release"
    } else {
        "dev"
    };
    println!("cargo:rustc-env=DINGO_VERSION_CHANNEL={channel}");

    // `HEAD` alone never changes when commits land on a branch: it is a symbolic ref.
    // Watch the file it points at (plus `packed-refs`) so the hash cannot go stale.
    // A packed branch has no loose ref to watch until the next commit.
    let mut changed = vec![git_path("HEAD"), git_path("logs/HEAD")];
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        changed.push(git_path(&reference));
    }
    changed.push(git_path("packed-refs"));

    for path in changed.into_iter().flatten() {
        // Cargo rebuilds on every run when a watched path is missing, so only watch real files.
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
