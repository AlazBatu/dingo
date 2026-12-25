//! Whether a provider can be used right now.
use super::{Provider, ProviderId, Reach, SignIn};
use crate::config::user_home_dir;
use serde::{Deserialize, Serialize};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

/// Live authentication/availability result for one workflow backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthState {
    pub provider: ProviderId,
    pub available: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ProviderAuthState {
    pub fn available(provider: ProviderId, status: impl Into<String>) -> Self {
        Self {
            provider,
            available: true,
            status: status.into(),
            hint: None,
        }
    }

    pub fn unavailable(
        provider: ProviderId,
        status: impl Into<String>,
        hint: Option<String>,
    ) -> Self {
        Self {
            provider,
            available: false,
            status: status.into(),
            hint,
        }
    }
}

const FALLBACK: &str = "or configure a fallback backend";

impl Provider {
    /// Looks for the program, the key or the server, and asks for the login where only the
    /// program itself knows.
    pub fn probe(&self) -> ProviderAuthState {
        let missing = |status: String, hint: String| {
            ProviderAuthState::unavailable(self.id, status, Some(format!("{hint} {FALLBACK}")))
        };
        let label = self.label;
        if let Some(program) = self.program().filter(|program| !installed(program.binary)) {
            let binary = program.binary;
            return missing(
                format!("{binary} CLI not installed"),
                format!("install {label} and {}", self.how_to_sign_in()),
            );
        }
        let login = match (self.id, &self.reach) {
            (ProviderId::CLAUDE, _) => claude_login(),
            (ProviderId::CODEX, _) => codex_login(),
            (ProviderId::AGY, _) => agy_login(),
            (ProviderId::CLAUDE_OAUTH, _) => crate::credentials::resolve_claude_tokens()
                .map(drop)
                .map_err(|e| e.to_string()),
            (ProviderId::ANTIGRAVITY, _) => crate::credentials::resolve_antigravity_token()
                .map(drop)
                .map_err(|e| e.to_string()),
            // A program that starts without a login says itself what it lacks.
            (_, Reach::Program(_)) => Ok(()),
            (_, Reach::Api(api)) => match self.sign_in {
                SignIn::Key("") => {
                    return ProviderAuthState::unavailable(self.id, "no longer set up", None)
                }
                SignIn::Key(env) if self.key().is_none() => {
                    return missing(
                        format!("{env} is missing"),
                        format!("store a key with `/key {} <api-key>`, set {env}", self.id),
                    )
                }
                SignIn::Server(_) if !answers(&api.address()) => {
                    return missing(format!("{label} is not running"), self.how_to_sign_in())
                }
                _ => Ok(()),
            },
        };
        match login {
            Ok(()) => ProviderAuthState::available(self.id, format!("{label} is ready")),
            Err(why) => missing(format!("{label}: {why}"), self.how_to_sign_in()),
        }
    }

    /// The API key, from the environment or else the key store.
    pub fn key(&self) -> Option<String> {
        let env = self.key_env()?;
        std::env::var(env)
            .ok()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .or_else(|| crate::credentials::read_provider_api_key(self.id.name()))
    }

    pub fn is_installed(&self) -> bool {
        self.program()
            .is_some_and(|program| installed(program.binary))
    }
}

pub(crate) fn installed(binary: &str) -> bool {
    let path = Path::new(binary);
    crate::cli_shims::resolve_cli_binary(binary) != path || (path.is_absolute() && path.is_file())
}

fn answers(address: &str) -> bool {
    let Ok(url) = url::Url::parse(address) else {
        return false;
    };
    let host = url.host_str().unwrap_or("127.0.0.1").to_owned();
    let addresses = (host, url.port_or_known_default().unwrap_or(80)).to_socket_addrs();
    addresses.is_ok_and(|mut addresses| {
        addresses.any(|at| TcpStream::connect_timeout(&at, Duration::from_millis(120)).is_ok())
    })
}

fn codex_login() -> Result<(), String> {
    let file = user_home_dir().is_some_and(|home| home.join(".codex/auth.json").is_file());
    // Dingo hands a stored key to its own API client only, never to a CLI.
    if file || in_env("OPENAI_API_KEY") {
        Ok(())
    } else {
        Err("not logged in".to_owned())
    }
}

fn in_env(env: &str) -> bool {
    std::env::var(env).is_ok_and(|value| !value.trim().is_empty())
}

fn has_claude_credentials_file() -> bool {
    user_home_dir()
        .map(|home| home.join(".claude").join(".credentials.json").is_file())
        .unwrap_or(false)
}

fn parse_claude_auth_status_logged_in(text: &str) -> Option<bool> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&text[start..=end]).ok()?;
    value
        .get("loggedIn")
        .or_else(|| value.get("logged_in"))
        .and_then(serde_json::Value::as_bool)
}

/// Asks Claude Code itself.
fn claude_login() -> Result<(), String> {
    let mut cmd = crate::cli_shims::probe_command("claude");
    cmd.args(["auth", "status"]);
    cmd.env_remove("DINGO_RUN_ID");
    let options = crate::process::RunCommandOptions {
        wall_timeout: Some(Duration::from_secs(4)),
        ..crate::process::RunCommandOptions::default()
    };
    if let Ok(out) = crate::process::run_command_capture(cmd, &options, None) {
        let combined = format!("{}\n{}", out.stdout, out.stderr);
        if let Some(logged_in) = parse_claude_auth_status_logged_in(&combined) {
            return if logged_in {
                Ok(())
            } else {
                Err("Claude CLI is not logged in (loggedIn:false)".to_owned())
            };
        }
        let lower = combined.to_ascii_lowercase();
        if lower.contains("not logged in")
            || lower.contains("loggedin\":false")
            || lower.contains("loggedin\": false")
        {
            return Err("Claude CLI is not logged in".to_owned());
        }
        if out.success() && lower.contains("logged in") {
            return Ok(());
        }
    }
    if has_claude_credentials_file() || in_env("ANTHROPIC_API_KEY") {
        Ok(())
    } else {
        Err("Claude CLI is not logged in".to_owned())
    }
}

fn agy_login() -> Result<(), String> {
    match crate::credentials::resolve_antigravity_token() {
        Ok(_) => return Ok(()),
        Err(err) if cfg!(target_os = "macos") => return Err(err.to_string()),
        Err(_) => {}
    }
    // Its token can be read on macOS only. Elsewhere, listing models needs the login.
    let mut cmd = crate::cli_shims::probe_command("agy");
    cmd.arg("models");
    cmd.env_remove("DINGO_RUN_ID");
    let options = crate::process::RunCommandOptions {
        wall_timeout: Some(Duration::from_secs(6)),
        ..crate::process::RunCommandOptions::default()
    };
    match crate::process::run_command_capture(cmd, &options, None) {
        Ok(out) if out.success() && !out.stdout.trim().is_empty() => Ok(()),
        Ok(_) => Err("`agy models` lists no models".to_owned()),
        Err(err) => Err(format!("`agy models` did not run: {err}")),
    }
}
