//! Stages the Dingo CLI as a Tauri sidecar for a specific target triple.
//!
//! Shared by `build.rs` (so `cargo check`/`cargo test` work in a clean checkout)
//! and by the standalone `prepare-sidecar` helper invoked from
//! `beforeBuildCommand` during `cargo tauri build`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

#[allow(dead_code)]
pub fn parse_host_triple(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.strip_prefix("host: ")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

#[allow(dead_code)]
pub fn host_triple() -> Result<String, String> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let output = Command::new(&rustc)
        .arg("-vV")
        .output()
        .map_err(|error| format!("Could not run rustc: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "rustc -vV failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_host_triple(&stdout)
        .ok_or_else(|| "No host target triple in rustc -vV output.".to_owned())
}

pub const PLACEHOLDER_MARKER: &str = "DINGO_SIDECAR_PLACEHOLDER";

pub fn sidecar_file_name(target: &str) -> String {
    if target.contains("windows") {
        format!("dingo-{target}.exe")
    } else {
        format!("dingo-{target}")
    }
}

pub fn clean_stale_sidecars(binaries_dir: &Path, keep: Option<&str>) -> Result<(), String> {
    let entries = match fs::read_dir(binaries_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "Could not read directory {}: {error}",
                binaries_dir.display()
            ))
        }
    };

    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "Could not read directory {}: {error}",
                binaries_dir.display()
            )
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if keep == Some(name) {
            continue;
        }
        if !(name.starts_with("dingo-") || name.starts_with(".dingo-")) {
            continue;
        }
        if path.is_file() || path.is_symlink() {
            fs::remove_file(&path).map_err(|error| {
                format!("Could not remove old sidecar ({}): {error}", path.display())
            })?;
        }
    }
    Ok(())
}

fn latest_mtime_in(path: &Path, newest: &mut Option<SystemTime>) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            latest_mtime_in(&entry.path(), newest);
        }
    } else if let Ok(modified) = metadata.modified() {
        if newest.is_none_or(|current| modified > current) {
            *newest = Some(modified);
        }
    }
}

#[allow(dead_code)]
pub fn latest_cli_source_mtime(desktop_dir: &Path) -> Option<SystemTime> {
    let root = desktop_dir.parent()?;
    let mut newest = None;
    let candidates = [
        root.join("Cargo.toml"),
        root.join("Cargo.lock"),
        root.join("crates/dingo-cli/Cargo.toml"),
        root.join("crates/dingo-cli/build.rs"),
        root.join("crates/dingo-cli/src"),
        root.join("crates/dingo-core/Cargo.toml"),
        root.join("crates/dingo-core/build.rs"),
        root.join("crates/dingo-core/src"),
    ];
    for candidate in candidates {
        latest_mtime_in(&candidate, &mut newest);
    }
    newest
}

#[allow(dead_code)]
pub fn is_placeholder_sidecar(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let prefix = &bytes[..bytes.len().min(256)];
    prefix
        .windows(PLACEHOLDER_MARKER.len())
        .any(|window| window == PLACEHOLDER_MARKER.as_bytes())
}

#[allow(dead_code)]
pub fn sidecar_is_fresh(desktop_dir: &Path, target: &str) -> bool {
    let dest = desktop_dir.join("binaries").join(sidecar_file_name(target));
    let Ok(metadata) = fs::metadata(&dest) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return false;
    }
    if is_placeholder_sidecar(&dest) {
        return false;
    }
    let Ok(dest_mtime) = metadata.modified() else {
        return false;
    };
    let Some(source_mtime) = latest_cli_source_mtime(desktop_dir) else {
        return false;
    };
    dest_mtime >= source_mtime
}

/// Writes a tiny development placeholder so `cargo check`/`cargo test` work in a
/// clean checkout before the real sidecar is built by `beforeBuildCommand`.
#[allow(dead_code)]
pub fn write_debug_placeholder(desktop_dir: &Path, target: &str) -> Result<PathBuf, String> {
    let binaries_dir = desktop_dir.join("binaries");
    fs::create_dir_all(&binaries_dir).map_err(|error| {
        format!(
            "Could not create directory {}: {error}",
            binaries_dir.display()
        )
    })?;
    clean_stale_sidecars(&binaries_dir, None)?;
    let dest = binaries_dir.join(sidecar_file_name(target));
    let dest_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Invalid sidecar destination: {}", dest.display()))?;
    let tmp = binaries_dir.join(format!(".{dest_name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);

    #[cfg(unix)]
    let contents = format!(
        "#!/bin/sh\n# {PLACEHOLDER_MARKER}\necho 'Dingo CLI sidecar is not built yet. \
         Run desktop/scripts/prepare-sidecar or set DINGO_BIN.' >&2\nexit 127\n"
    );
    #[cfg(not(unix))]
    let contents = format!("# {PLACEHOLDER_MARKER}\n");

    fs::write(&tmp, contents.as_bytes()).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Could not write the development sidecar ({}): {error}",
            tmp.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).map_err(|error| {
            let _ = fs::remove_file(&tmp);
            format!(
                "Could not set sidecar permissions ({}): {error}",
                tmp.display()
            )
        })?;
    }
    fs::rename(&tmp, &dest).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Could not install the development sidecar ({}): {error}",
            dest.display()
        )
    })?;
    clean_stale_sidecars(&binaries_dir, Some(dest_name))?;
    Ok(dest)
}

pub fn prepare_sidecar(desktop_dir: &Path, target: &str) -> Result<PathBuf, String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("Target triple cannot be empty.".to_owned());
    }
    if target.starts_with("universal-") {
        return Err(format!(
            "Universal packaging (`{target}`) is not supported. Run a separate \
             `cargo tauri build --target <triple>` for each platform and architecture."
        ));
    }

    let root = desktop_dir
        .parent()
        .ok_or_else(|| format!("No parent directory for {}.", desktop_dir.display()))?;
    if !root.join("Cargo.toml").is_file() || !root.join("crates/dingo-cli").is_dir() {
        return Err(format!(
            "Dingo workspace not found: {} (desktop/ must sit directly under the repository root).",
            root.display()
        ));
    }

    let binaries_dir = desktop_dir.join("binaries");
    fs::create_dir_all(&binaries_dir).map_err(|error| {
        format!(
            "Could not create directory {}: {error}",
            binaries_dir.display()
        )
    })?;

    // Never leave a previous build's binary behind if this build fails.
    clean_stale_sidecars(&binaries_dir, None)?;

    let target_dir = root.join("target");
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut command = Command::new(&cargo);
    command
        .current_dir(root)
        .env("CARGO_TARGET_DIR", &target_dir)
        .env_remove("CARGO_BUILD_TARGET")
        .arg("build")
        .arg("--release")
        .arg("-p")
        .arg("dingo-cli")
        .arg("--target")
        .arg(target);
    let status = command.status().map_err(|error| {
        format!(
            "Could not start cargo ({}): {error}",
            Path::new(&cargo).display()
        )
    })?;
    if !status.success() {
        return Err(format!(
            "Dingo CLI build failed: cargo build --release -p dingo-cli --target {target}"
        ));
    }

    let built_name = if target.contains("windows") {
        "dingo.exe"
    } else {
        "dingo"
    };
    let built = target_dir.join(target).join("release").join(built_name);
    let metadata = fs::metadata(&built)
        .map_err(|error| format!("Built Dingo CLI not found ({}): {error}", built.display()))?;
    if metadata.len() == 0 {
        return Err(format!("Built Dingo CLI is empty: {}", built.display()));
    }

    let dest = binaries_dir.join(sidecar_file_name(target));
    let dest_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("Invalid sidecar destination: {}", dest.display()))?;
    let tmp = binaries_dir.join(format!(".{dest_name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::copy(&built, &tmp).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Could not copy Dingo CLI ({} -> {}): {error}",
            built.display(),
            tmp.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(0o755);
        if let Err(error) = fs::set_permissions(&tmp, permissions) {
            let _ = fs::remove_file(&tmp);
            return Err(format!(
                "Could not make the sidecar executable ({}): {error}",
                tmp.display()
            ));
        }
    }
    if let Err(error) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "Could not install the sidecar ({}): {error}",
            dest.display()
        ));
    }

    clean_stale_sidecars(&binaries_dir, Some(dest_name))?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_triple_from_rustc_output() {
        let sample =
            "rustc 1.90.0\ncommit-hash: abc\nhost: aarch64-apple-darwin\nrelease: 1.90.0\n";
        assert_eq!(
            parse_host_triple(sample).as_deref(),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(parse_host_triple("rustc 1.90.0\n"), None);
    }

    #[test]
    fn sidecar_name_matches_platform_extension() {
        assert_eq!(
            sidecar_file_name("aarch64-apple-darwin"),
            "dingo-aarch64-apple-darwin"
        );
        assert_eq!(
            sidecar_file_name("x86_64-pc-windows-msvc"),
            "dingo-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            sidecar_file_name("x86_64-unknown-linux-gnu"),
            "dingo-x86_64-unknown-linux-gnu"
        );
    }

    #[test]
    fn placeholder_sidecar_is_never_considered_fresh() {
        let dir = env::temp_dir().join(format!(
            "prepare-sidecar-placeholder-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = dir.clone();
        let desktop = root.join("desktop");
        fs::create_dir_all(desktop.join("binaries")).unwrap();
        fs::create_dir_all(root.join("crates/dingo-cli/src")).unwrap();
        fs::write(root.join("Cargo.toml"), b"[workspace]\n").unwrap();
        fs::write(root.join("crates/dingo-cli/src/lib.rs"), b"pub fn x() {}\n").unwrap();

        let target = "aarch64-apple-darwin";
        let placeholder = desktop.join("binaries").join(sidecar_file_name(target));
        fs::write(
            &placeholder,
            format!("#!/bin/sh\n# {PLACEHOLDER_MARKER}\nexit 127\n"),
        )
        .unwrap();

        assert!(is_placeholder_sidecar(&placeholder));
        assert!(!sidecar_is_fresh(&desktop, target));

        // A non-placeholder sidecar with a fresh timestamp is accepted.
        fs::write(&placeholder, b"#!/bin/sh\nexit 0\n").unwrap();
        assert!(!is_placeholder_sidecar(&placeholder));
        assert!(sidecar_is_fresh(&desktop, target));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_cleanup_removes_other_triples_and_temps() {
        let dir = env::temp_dir().join(format!(
            "prepare-sidecar-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("dingo-old-triple"), b"old").unwrap();
        fs::write(dir.join(".dingo-new.tmp-1"), b"tmp").unwrap();
        fs::write(dir.join("dingo-keep-triple"), b"keep").unwrap();
        fs::write(dir.join("unrelated.txt"), b"keep").unwrap();

        clean_stale_sidecars(&dir, Some("dingo-keep-triple")).unwrap();

        assert!(dir.join("dingo-keep-triple").is_file());
        assert!(dir.join("unrelated.txt").is_file());
        assert!(!dir.join("dingo-old-triple").exists());
        assert!(!dir.join(".dingo-new.tmp-1").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
