use std::env;
use std::path::Path;

#[path = "scripts/prepare-sidecar/src/prepare.rs"]
mod prepare;

fn main() {
    let desktop_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    for relative in [
        "tauri.conf.json",
        "../Cargo.toml",
        "../Cargo.lock",
        "../crates/dingo-cli/Cargo.toml",
        "../crates/dingo-cli/build.rs",
        "../crates/dingo-cli/src",
        "../crates/dingo-core/Cargo.toml",
        "../crates/dingo-core/build.rs",
        "../crates/dingo-core/src",
    ] {
        println!("cargo:rerun-if-changed={relative}");
    }
    println!("cargo:rerun-if-env-changed=TAURI_ENV_TARGET_TRIPLE");
    println!("cargo:rerun-if-env-changed=TARGET");

    let target = env::var("TAURI_ENV_TARGET_TRIPLE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env::var("TARGET").ok())
        .expect("Cargo must provide the target triple");
    let target = target.trim();

    let binaries_dir = desktop_dir.join("binaries");
    if prepare::sidecar_is_fresh(desktop_dir, target) {
        let _ =
            prepare::clean_stale_sidecars(&binaries_dir, Some(&prepare::sidecar_file_name(target)));
    } else if env::var("PROFILE").as_deref() == Ok("debug") {
        // `cargo check`, `cargo test` and `cargo run` in a clean checkout must
        // compile without first building the whole CLI. The real sidecar is
        // always built by `beforeBuildCommand` during `cargo tauri build`.
        if let Err(error) = prepare::write_debug_placeholder(desktop_dir, target) {
            panic!("Could not prepare the development sidecar: {error}");
        }
    } else if let Err(error) = prepare::prepare_sidecar(desktop_dir, target) {
        panic!("Could not prepare the Dingo CLI sidecar: {error}");
    }

    // Linux is left out: its web view does not record from the microphone.
    if target.ends_with("-apple-darwin") || target.contains("-windows-") {
        for relative in ["Cargo.toml", "Cargo.lock", "src", "vendor"] {
            println!("cargo:rerun-if-changed=tinyasr-helper/{relative}");
        }
        bundle_rust_helper(
            desktop_dir,
            &binaries_dir,
            target,
            "tinyasr-helper",
            "dictation-tinyasr",
        );
    }

    if target.contains("-windows-") {
        for relative in ["Cargo.toml", "Cargo.lock", "src"] {
            println!("cargo:rerun-if-changed=meeting-capture-win/{relative}");
        }
        bundle_rust_helper(
            desktop_dir,
            &binaries_dir,
            target,
            "meeting-capture-win",
            "meeting-capture",
        );
    }

    if target.ends_with("-apple-darwin") {
        println!("cargo:rerun-if-changed=voice");
        println!("cargo:rerun-if-changed=meeting-capture");
        println!("cargo:rerun-if-changed=Info.plist");
        let destination = binaries_dir.join(format!("dictation-{target}"));
        let mc_dest = binaries_dir.join(format!("meeting-capture-{target}"));
        if env::var("PROFILE").as_deref() == Ok("debug") {
            // Never package a placeholder as a working transcription helper.
            if !destination.exists() {
                std::fs::write(destination, []).expect("dictation placeholder");
            }
            if !mc_dest.exists() {
                std::fs::write(mc_dest, []).expect("meeting-capture placeholder");
            }
        } else {
            let arch = if target.starts_with("aarch64") {
                "arm64"
            } else {
                "x86_64"
            };
            let status = std::process::Command::new("swift")
                .current_dir(desktop_dir)
                .args([
                    "build",
                    "--package-path",
                    "voice",
                    "--scratch-path",
                    "target/voice",
                    "--only-use-versions-from-resolved-file",
                    "-c",
                    "release",
                    "--arch",
                    arch,
                ])
                .status()
                .expect("Swift is required to build local dictation");
            assert!(status.success(), "Failed to build local dictation");
            let binary = desktop_dir.join("target/voice/release/dictation");
            std::fs::copy(binary, destination).expect("bundle dictation");

            let mc_status = std::process::Command::new("swift")
                .current_dir(desktop_dir)
                .args([
                    "build",
                    "--package-path",
                    "meeting-capture",
                    "--scratch-path",
                    "target/meeting-capture",
                    "-c",
                    "release",
                    "--arch",
                    arch,
                ])
                .status()
                .expect("Swift is required to build meeting-capture");
            assert!(mc_status.success(), "Failed to build meeting-capture");
            let mc_bin = desktop_dir.join("target/meeting-capture/release/meeting-capture");
            std::fs::copy(mc_bin, mc_dest).expect("bundle meeting-capture");
        }
    }
    tauri_build::build()
}

/// Builds the crate in `folder`, which has its own workspace, and stages its program as a sidecar.
fn bundle_rust_helper(
    desktop_dir: &Path,
    binaries_dir: &Path,
    target: &str,
    folder: &str,
    name: &str,
) {
    let suffix = if target.contains("-windows-") {
        ".exe"
    } else {
        ""
    };
    let destination = binaries_dir.join(format!("{name}-{target}{suffix}"));
    if env::var("PROFILE").as_deref() == Ok("debug") {
        // Never package a placeholder as a working helper.
        if !destination.exists() {
            std::fs::write(destination, []).expect("helper placeholder");
        }
        return;
    }
    let status = std::process::Command::new("cargo")
        .current_dir(desktop_dir)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .args(["build", "--manifest-path"])
        .arg(format!("{folder}/Cargo.toml"))
        .args(["--release", "--locked", "--target", target])
        .status()
        .unwrap_or_else(|error| panic!("Cargo is required to build {name}: {error}"));
    assert!(status.success(), "Failed to build {name}");
    let binary = desktop_dir
        .join(folder)
        .join("target")
        .join(target)
        .join(format!("release/{name}{suffix}"));
    std::fs::copy(binary, destination).unwrap_or_else(|error| panic!("bundle {name}: {error}"));
}
