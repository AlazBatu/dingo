mod prepare;

use std::env;
use std::path::{Path, PathBuf};

fn find_desktop_dir() -> Result<PathBuf, String> {
    if let Ok(cwd) = env::current_dir() {
        if cwd.join("tauri.conf.json").is_file() {
            return Ok(cwd);
        }
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .ancestors()
        .find(|candidate| candidate.join("tauri.conf.json").is_file())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            format!(
                "desktop/ directory not found (searched from: {}).",
                manifest_dir.display()
            )
        })
}

fn target_argument() -> Option<String> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--target" {
            return args.next();
        }
        if let Some(value) = arg.strip_prefix("--target=") {
            return Some(value.to_owned());
        }
    }
    None
}

fn main() {
    let desktop_dir = match find_desktop_dir() {
        Ok(dir) => dir,
        Err(error) => {
            eprintln!("prepare-sidecar: {error}");
            std::process::exit(1);
        }
    };

    let target = target_argument()
        .or_else(|| {
            env::var("TAURI_ENV_TARGET_TRIPLE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| prepare::host_triple().ok());
    let Some(target) = target else {
        eprintln!("prepare-sidecar: could not determine the target triple.");
        std::process::exit(1);
    };

    match prepare::prepare_sidecar(&desktop_dir, &target) {
        Ok(path) => println!("Dingo CLI sidecar ready: {}", path.display()),
        Err(error) => {
            eprintln!("prepare-sidecar: {error}");
            std::process::exit(1);
        }
    }
}
