use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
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
}
