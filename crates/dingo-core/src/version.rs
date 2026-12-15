//! Self-dev version labeling, release channel detection, and automatic update checks.
//!
//! Official releases use `vX.Y.Z`; local/custom builds use `vX.Y.Z-dev` (canary).
//! Update checks are best-effort: network failures are reported in [`UpdateCheck::error`]
//! and never panic. Successful results are cached for 24h in `<data_dir>/update-check.json`;
//! failed checks are not persisted so the next check retries.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// How long a successful update check result stays fresh.
pub const CACHE_TTL_SECS: u64 = 86_400;

const CACHE_FILE: &str = "update-check.json";

/// Result of comparing the running build against the latest published release.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheck {
    pub current: String,
    pub channel: String,
    pub latest: Option<String>,
    pub update_available: bool,
    pub url: Option<String>,
    pub checked_at: u64,
    pub error: Option<String>,
}

/// Returns the build channel baked in by `build.rs`: `"release"` or `"dev"`.
pub fn channel() -> &'static str {
    match option_env!("DINGO_VERSION_CHANNEL") {
        Some("release") => "release",
        _ => "dev",
    }
}

/// Returns the display version label: `vX.Y.Z` on release builds, `vX.Y.Z-dev` on dev builds.
pub fn version_label() -> String {
    format_version_label(channel(), env!("CARGO_PKG_VERSION"))
}

fn format_version_label(channel: &str, package_version: &str) -> String {
    let raw = package_version.trim();
    let core = raw.strip_prefix('v').unwrap_or(raw);
    if channel == "release" || core.ends_with("-dev") {
        format!("v{core}")
    } else {
        format!("v{core}-dev")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    // Drop build metadata (`+...`); it does not affect precedence.
    let without_build = stripped
        .split_once('+')
        .map(|(core, _)| core)
        .unwrap_or(stripped);
    let (core, prerelease) = match without_build.split_once('-') {
        Some((core, pre)) => {
            if pre.is_empty()
                || pre.starts_with('.')
                || pre.ends_with('.')
                || pre.contains("..")
                || !pre
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return None;
            }
            (core, Some(pre.to_owned()))
        }
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parse_number(parts.next()?)?;
    let minor = parse_number(parts.next()?)?;
    let patch = parse_number(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn parse_number(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

/// Returns `true` when `candidate` is newer than `current`.
///
/// Accepts an optional leading `v`. Malformed versions never compare as newer.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(current), Some(candidate)) = (parse_version(current), parse_version(candidate))
    else {
        return false;
    };
    compare_versions(&candidate, &current) == Ordering::Greater
}

fn compare_versions(a: &ParsedVersion, b: &ParsedVersion) -> Ordering {
    (a.major, a.minor, a.patch)
        .cmp(&(b.major, b.minor, b.patch))
        .then_with(|| match (&a.prerelease, &b.prerelease) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(x), Some(y)) => compare_prerelease(x, y),
        })
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut left = a.split(['.', '-']);
    let mut right = b.split(['.', '-']);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(nx), Ok(ny)) => nx.cmp(&ny),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CACHE_FILE)
}

fn read_cache(data_dir: &Path) -> Option<UpdateCheck> {
    let raw = fs::read_to_string(cache_path(data_dir)).ok()?;
    serde_json::from_str::<UpdateCheck>(&raw).ok()
}

fn write_cache(data_dir: &Path, check: &UpdateCheck) {
    if fs::create_dir_all(data_dir).is_err() {
        return;
    }
    let Ok(text) = serde_json::to_string_pretty(check) else {
        return;
    };
    let _ = fs::write(cache_path(data_dir), text);
}

fn is_fresh(check: &UpdateCheck, now: u64) -> bool {
    now.saturating_sub(check.checked_at) < CACHE_TTL_SECS
}

/// Reads the cached update check without touching the network.
///
/// Returns `None` when the cache is missing, corrupt, stale, or belongs to another
/// version/channel. Used for one-line CLI notices on `dingo version`.
pub fn cached_update(data_dir: &Path) -> Option<UpdateCheck> {
    let cached = read_cache(data_dir)?;
    if cached.current != version_label()
        || cached.channel != channel()
        || !is_fresh(&cached, now_unix_secs())
    {
        return None;
    }
    Some(cached)
}

/// Checks whether a newer Dingo release is published.
///
/// Uses the 24h cache unless `force` is true. Endpoint resolution order:
/// `DINGO_UPDATE_URL`, `DINGO_UPDATE_REPO` (`owner/name`), or the git `origin`
/// remote when it points at GitHub. Without an endpoint, returns an unconfigured
/// result (`latest: None`, `error: None`).
pub fn check_for_update(data_dir: &Path, force: bool) -> UpdateCheck {
    check_for_update_with(data_dir, force, now_unix_secs(), fetch_latest)
}

fn check_for_update_with<F>(data_dir: &Path, force: bool, now: u64, fetch: F) -> UpdateCheck
where
    F: FnOnce() -> Result<Option<(String, Option<String>)>, String>,
{
    let current = version_label();
    let channel_name = channel().to_owned();

    if !force {
        if let Some(cached) = read_cache(data_dir) {
            if is_fresh(&cached, now) && cached.current == current && cached.channel == channel_name
            {
                return cached;
            }
        }
    }

    let build = |latest: Option<String>,
                 url: Option<String>,
                 update_available: bool,
                 error: Option<String>| {
        UpdateCheck {
            current: current.clone(),
            channel: channel_name.clone(),
            latest,
            update_available,
            url,
            checked_at: now,
            error,
        }
    };

    match fetch() {
        Ok(None) => {
            let result = build(None, None, false, None);
            write_cache(data_dir, &result);
            result
        }
        Ok(Some((raw_latest, url))) => {
            let latest = raw_latest.trim().to_owned();
            if let Err(error) = validate_version(&latest) {
                // Failed checks are not persisted so the next call retries.
                return build(None, None, false, Some(error));
            }
            let update_available = is_newer_version(&current, &latest);
            let result = build(Some(latest), url, update_available, None);
            write_cache(data_dir, &result);
            result
        }
        Err(error) => {
            // Failed checks are not persisted so the next call retries.
            build(None, None, false, Some(error))
        }
    }
}

fn validate_version(raw: &str) -> Result<ParsedVersion, String> {
    parse_version(raw).ok_or_else(|| format!("invalid update version: {raw}"))
}

fn fetch_latest() -> Result<Option<(String, Option<String>)>, String> {
    let Some(endpoint) = resolve_endpoint() else {
        return Ok(None);
    };
    fetch_endpoint(&endpoint).map(Some)
}

fn resolve_endpoint() -> Option<String> {
    let env_url = std::env::var("DINGO_UPDATE_URL").ok();
    let env_repo = std::env::var("DINGO_UPDATE_REPO").ok();
    let git_remote = git_origin_remote();
    resolve_endpoint_from(
        env_url.as_deref(),
        env_repo.as_deref(),
        git_remote.as_deref(),
    )
}

fn resolve_endpoint_from(
    env_url: Option<&str>,
    env_repo: Option<&str>,
    git_remote: Option<&str>,
) -> Option<String> {
    if let Some(url) = env_url.map(str::trim).filter(|url| !url.is_empty()) {
        return Some(url.to_owned());
    }
    if let Some(repo) = env_repo.and_then(normalize_repo) {
        return Some(github_latest_endpoint(&repo));
    }
    let repo = normalize_repo(git_remote?)?;
    Some(github_latest_endpoint(&repo))
}

fn github_latest_endpoint(repo: &str) -> String {
    format!("https://api.github.com/repos/{repo}/releases/latest")
}

fn normalize_repo(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains("://") || trimmed.starts_with("git@") {
        return repo_from_remote(trimmed);
    }
    let without_git = trimmed
        .trim_matches('/')
        .strip_suffix(".git")
        .unwrap_or(trimmed.trim_matches('/'));
    let parts: Vec<&str> = without_git.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() == 2 {
        Some(format!("{}/{}", parts[0], parts[1]))
    } else {
        repo_from_remote(&format!("https://github.com/{without_git}"))
    }
}

fn repo_from_remote(remote: &str) -> Option<String> {
    let trimmed = remote.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let (host, path) = if let Some(rest) = trimmed.strip_prefix("git@") {
        rest.split_once(':')?
    } else {
        let rest = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .or_else(|| trimmed.strip_prefix("ssh://"))?;
        let rest = rest.split_once('@').map(|(_, tail)| tail).unwrap_or(rest);
        rest.split_once('/')?
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 {
        return None;
    }
    Some(format!("{}/{}", segments[0], segments[1]))
}

fn git_origin_remote() -> Option<String> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn fetch_endpoint(endpoint: &str) -> Result<(String, Option<String>), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(2))
        .timeout_read(Duration::from_secs(3))
        .timeout_write(Duration::from_secs(2))
        .build();
    let response = agent
        .get(endpoint)
        .set("User-Agent", concat!("dingo/", env!("CARGO_PKG_VERSION")))
        .set("Accept", "application/json, text/plain;q=0.9, */*;q=0.1")
        .call()
        .map_err(|err| match err {
            ureq::Error::Status(code, _) => format!("update check failed: HTTP {code}"),
            ureq::Error::Transport(transport) => format!("update check failed: {transport}"),
        })?;
    let body = response
        .into_string()
        .map_err(|err| format!("update check failed: invalid response body: {err}"))?;
    parse_update_body(&body, endpoint)
}

fn parse_update_body(body: &str, endpoint: &str) -> Result<(String, Option<String>), String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("update check failed: empty response".to_owned());
    }
    if trimmed.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("invalid update metadata JSON: {err}"))?;
        let raw = value
            .get("tag_name")
            .and_then(|v| v.as_str())
            .or_else(|| value.get("version").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "update metadata missing tag_name/version".to_owned())?;
        validate_version(raw)?;
        let url = value
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| Some(endpoint.to_owned()));
        return Ok((raw.to_owned(), url));
    }
    let line = trimmed.lines().next().unwrap_or("").trim();
    validate_version(line)?;
    Ok((line.to_owned(), Some(endpoint.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = NEXT_TEMP.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("dingo-version-{label}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn channel_label_formatting_matches_build_channel() {
        assert_eq!(format_version_label("dev", "0.1.0"), "v0.1.0-dev");
        assert_eq!(format_version_label("release", "0.1.0"), "v0.1.0");
        assert_eq!(format_version_label("dev", "0.1.0-dev"), "v0.1.0-dev");
        assert_eq!(format_version_label("release", "v0.2.3"), "v0.2.3");

        let label = version_label();
        assert!(label.starts_with('v'));
        match channel() {
            "release" => assert!(!label.ends_with("-dev")),
            "dev" => assert!(label.ends_with("-dev")),
            other => panic!("unexpected channel: {other}"),
        }
    }

    #[test]
    fn newer_version_comparison_handles_release_and_dev_channels() {
        assert!(is_newer_version("v0.1.0-dev", "v0.2.0"));
        assert!(is_newer_version("v0.1.0-dev", "v0.1.0"));
        assert!(!is_newer_version("v0.1.0", "v0.1.0-dev"));
        assert!(!is_newer_version("v0.1.0", "v0.1.0"));
        assert!(!is_newer_version("v0.2.0", "v0.1.9"));
        assert!(is_newer_version("0.1.0-dev", "0.1.0"));
        assert!(is_newer_version("v0.1.0-dev", "v0.1.0-dev.1"));
        assert!(is_newer_version("v0.1.0-dev.2", "v0.1.0-dev.10"));
        assert!(!is_newer_version("not-a-version", "v0.2.0"));
        assert!(!is_newer_version("v0.1.0", "garbage"));
        assert!(!is_newer_version("v0.1", "v0.2.0"));
        assert!(!is_newer_version("v0.1.0", "v0.1.0.1"));
    }

    #[test]
    fn cache_hit_avoids_fetch_and_force_refetches() {
        let dir = TempDir::new("cache-hit");
        let first = check_for_update_with(dir.path(), false, 1_000, || {
            Ok(Some((
                "v9.9.9".to_owned(),
                Some("https://example.test/release".to_owned()),
            )))
        });
        assert_eq!(first.latest.as_deref(), Some("v9.9.9"));
        assert!(first.update_available);
        assert_eq!(first.checked_at, 1_000);
        assert_eq!(first.current, version_label());
        assert_eq!(first.channel, channel());
        assert!(first.error.is_none());
        assert!(dir.path().join("update-check.json").exists());

        let cached = check_for_update_with(dir.path(), false, 1_100, || {
            panic!("fresh cache must avoid fetch")
        });
        assert_eq!(cached.latest.as_deref(), Some("v9.9.9"));
        assert_eq!(cached.checked_at, 1_000);

        let forced = check_for_update_with(dir.path(), true, 1_100, || {
            Ok(Some(("v10.0.0".to_owned(), None)))
        });
        assert_eq!(forced.latest.as_deref(), Some("v10.0.0"));
        assert_eq!(forced.checked_at, 1_100);
    }

    #[test]
    fn ttl_expiry_refetches_after_24h() {
        let dir = TempDir::new("ttl");
        check_for_update_with(dir.path(), false, 1_000, || {
            Ok(Some(("v0.0.1".to_owned(), None)))
        });
        let refreshed = check_for_update_with(dir.path(), false, 1_000 + CACHE_TTL_SECS, || {
            Ok(Some(("v0.0.2".to_owned(), None)))
        });
        assert_eq!(refreshed.latest.as_deref(), Some("v0.0.2"));
        assert_eq!(refreshed.checked_at, 1_000 + CACHE_TTL_SECS);
    }

    #[test]
    fn stale_or_corrupt_cache_is_ignored() {
        let dir = TempDir::new("stale");
        fs::write(cache_path(dir.path()), "not json").expect("write corrupt cache");
        let result = check_for_update_with(dir.path(), false, 5_000, || {
            Ok(Some(("v0.0.2".to_owned(), None)))
        });
        assert_eq!(result.latest.as_deref(), Some("v0.0.2"));

        let mut foreign = result.clone();
        foreign.current = "v0.0.0-dev".to_owned();
        write_cache(dir.path(), &foreign);
        let refetched = check_for_update_with(dir.path(), false, 5_100, || {
            Ok(Some(("v0.0.3".to_owned(), None)))
        });
        assert_eq!(refetched.latest.as_deref(), Some("v0.0.3"));
    }

    #[test]
    fn fetch_error_is_reported_and_not_persisted() {
        let dir = TempDir::new("error");
        let failed = check_for_update_with(dir.path(), false, 2_000, || {
            Err("update check failed: HTTP 503".to_owned())
        });
        assert_eq!(
            failed.error.as_deref(),
            Some("update check failed: HTTP 503")
        );
        assert_eq!(failed.latest, None);
        assert!(!failed.update_available);
        assert_eq!(failed.checked_at, 2_000);
        assert!(!dir.path().join("update-check.json").exists());

        let retried = check_for_update_with(dir.path(), false, 2_100, || {
            Ok(Some(("v9.0.0".to_owned(), None)))
        });
        assert_eq!(retried.latest.as_deref(), Some("v9.0.0"));
        assert!(retried.error.is_none());
    }

    #[test]
    fn malformed_fetch_version_reports_error() {
        let dir = TempDir::new("malformed-latest");
        let result = check_for_update_with(dir.path(), false, 3_000, || {
            Ok(Some(("not-a-version".to_owned(), None)))
        });
        assert!(result.error.is_some());
        assert_eq!(result.latest, None);
        assert!(!result.update_available);
    }

    #[test]
    fn unconfigured_endpoint_returns_current_info_without_error() {
        assert_eq!(resolve_endpoint_from(None, None, None), None);
        assert_eq!(
            resolve_endpoint_from(Some("https://updates.example/latest"), Some("a/b"), None),
            Some("https://updates.example/latest".to_owned())
        );
        assert_eq!(
            resolve_endpoint_from(None, Some("acme/dingo"), None),
            Some("https://api.github.com/repos/acme/dingo/releases/latest".to_owned())
        );
        assert_eq!(
            resolve_endpoint_from(None, None, Some("git@github.com:acme/dingo.git")),
            Some("https://api.github.com/repos/acme/dingo/releases/latest".to_owned())
        );
        assert_eq!(
            resolve_endpoint_from(None, None, Some("https://github.com/acme/dingo.git")),
            Some("https://api.github.com/repos/acme/dingo/releases/latest".to_owned())
        );
        assert_eq!(
            resolve_endpoint_from(None, None, Some("git@gitlab.com:acme/dingo.git")),
            None
        );

        let dir = TempDir::new("unconfigured");
        let result = check_for_update_with(dir.path(), false, 4_000, || Ok(None));
        assert_eq!(result.current, version_label());
        assert_eq!(result.channel, channel());
        assert_eq!(result.latest, None);
        assert!(!result.update_available);
        assert_eq!(result.error, None);
    }

    #[test]
    fn parses_github_json_version_json_and_plain_text() {
        let (version, url) = parse_update_body(
            r#"{"tag_name":"v1.2.3","html_url":"https://github.com/acme/dingo/releases/tag/v1.2.3"}"#,
            "https://api.github.com/repos/acme/dingo/releases/latest",
        )
        .expect("github json");
        assert_eq!(version, "v1.2.3");
        assert_eq!(
            url.as_deref(),
            Some("https://github.com/acme/dingo/releases/tag/v1.2.3")
        );

        let (version, url) =
            parse_update_body(r#"{"version":"v2.0.0"}"#, "https://updates.example/latest")
                .expect("version json");
        assert_eq!(version, "v2.0.0");
        assert_eq!(url.as_deref(), Some("https://updates.example/latest"));

        let (version, url) =
            parse_update_body("v3.4.5\n", "https://updates.example/plain").expect("plain text");
        assert_eq!(version, "v3.4.5");
        assert_eq!(url.as_deref(), Some("https://updates.example/plain"));

        assert!(parse_update_body("", "https://updates.example").is_err());
        assert!(parse_update_body("{not json", "https://updates.example").is_err());
        assert!(parse_update_body(r#"{"tag_name":"nope"}"#, "https://updates.example").is_err());
        assert!(parse_update_body(r#"{"tag_name":""}"#, "https://updates.example").is_err());
        assert!(parse_update_body("plain garbage", "https://updates.example").is_err());
    }
}
