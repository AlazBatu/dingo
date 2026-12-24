//! Interactive Connections overlay: adapter login & API key manager.
//!
//! Opened with `/login` (aliases `/auth`, `/providers`). It lists every adapter
//! with a live-probed status, the auth source (OAuth / Keys / Env / CLI /
//! Local) and one exact action per row. API-key providers get a masked inline
//! key entry; CLI/OAuth/Local providers expose their login command.
//!
//! The raw key is never written to the chat buffer, the banner or the status
//! line: only the masked width leaves this module.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use super::*;

/// Footer keybindings rendered inside the modal and mirrored in the status bar.
pub(crate) const LOGIN_FOOTER: &str =
    "↑/↓: select  Enter: sign in / set key  x: remove key  c: copy cmd  r: refresh  Esc: close";

/// How an adapter authenticates and what the user can do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthMode {
    /// Key from an env var or the key store of this computer.
    ApiKey(&'static str),
    /// External CLI that owns its login (`claude`, `codex`, `opencode`, `agy`).
    Cli(&'static str),
    /// OAuth token cache written by the CLI or by dingo.
    OAuth(&'static str),
    /// Local runtime with no credentials (`ollama serve`).
    Local(&'static str),
}

/// `AUTH` column for a key that Dingo stores.
const STORED_KEY: &str = "Keys";
/// `AUTH` column for a running Ollama that has nothing to run.
const NO_MODEL: &str = "No model";

impl AuthMode {
    pub(crate) fn command(self) -> Option<&'static str> {
        match self {
            Self::ApiKey(_) => None,
            Self::Cli(cmd) | Self::OAuth(cmd) | Self::Local(cmd) => Some(cmd),
        }
    }

    pub(crate) fn is_api_key(self) -> bool {
        matches!(self, Self::ApiKey(_))
    }

    /// Static auth-source label shown in the `AUTH` column.
    fn source_label(self) -> &'static str {
        match self {
            Self::ApiKey(_) => STORED_KEY,
            Self::Cli(_) => "CLI",
            Self::OAuth(_) => "OAuth",
            Self::Local(_) => "Local",
        }
    }
}

/// Adapter definition: stable order, label and probe inputs.
struct ProviderDef {
    id: &'static str,
    label: &'static str,
    mode: AuthMode,
    binary: Option<&'static str>,
}

const PROVIDERS: &[ProviderDef] = &[
    ProviderDef {
        id: "claude",
        label: "Claude Code CLI",
        mode: AuthMode::Cli("claude auth login"),
        binary: Some("claude"),
    },
    ProviderDef {
        id: "claude-oauth",
        label: "Claude OAuth (subscription)",
        mode: AuthMode::OAuth("claude auth login"),
        binary: Some("claude"),
    },
    ProviderDef {
        id: "codex",
        label: "OpenAI Codex CLI",
        mode: AuthMode::Cli("codex login"),
        binary: Some("codex"),
    },
    ProviderDef {
        id: "opencode",
        label: "OpenCode CLI",
        mode: AuthMode::Cli("opencode auth login"),
        binary: Some("opencode"),
    },
    ProviderDef {
        id: "agy",
        label: "Antigravity CLI",
        mode: AuthMode::Cli("agy login"),
        binary: Some("agy"),
    },
    ProviderDef {
        id: "antigravity",
        label: "Antigravity (Gemini OAuth)",
        mode: AuthMode::OAuth("agy login"),
        binary: Some("agy"),
    },
    ProviderDef {
        id: "anthropic",
        label: "Anthropic Messages API",
        mode: AuthMode::ApiKey("ANTHROPIC_API_KEY"),
        binary: None,
    },
    ProviderDef {
        id: "openai",
        label: "OpenAI API",
        mode: AuthMode::ApiKey("OPENAI_API_KEY"),
        binary: None,
    },
    ProviderDef {
        id: "openrouter",
        label: "OpenRouter API",
        mode: AuthMode::ApiKey("OPENROUTER_API_KEY"),
        binary: None,
    },
    ProviderDef {
        id: "deepseek",
        label: "DeepSeek API",
        mode: AuthMode::ApiKey("DEEPSEEK_API_KEY"),
        binary: None,
    },
    ProviderDef {
        id: "refuseless",
        label: "Refuseless gateway",
        mode: AuthMode::ApiKey("REFUSELESS_API_KEY"),
        binary: None,
    },
    ProviderDef {
        id: "ollama",
        label: "Ollama (local)",
        mode: AuthMode::Local("ollama serve"),
        binary: Some("ollama"),
    },
];

/// Live probe result for one adapter row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderStatus {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) mode: AuthMode,
    /// Where the working credential came from; `None` when nothing was found.
    pub(crate) source: Option<&'static str>,
    pub(crate) connected: bool,
}

impl ProviderStatus {
    /// Command that makes this row ready.
    fn command(&self) -> Option<&'static str> {
        if self.source == Some(NO_MODEL) {
            return Some(dingo_core::openai_compat::OLLAMA_PULL_COMMAND);
        }
        self.mode.command()
    }

    /// Exact hint for the selected row.
    pub(crate) fn action_hint(&self) -> String {
        match self.mode {
            AuthMode::ApiKey(env_var) => {
                if self.source != Some(STORED_KEY) && crate::web::key_store().is_none() {
                    format!("Set {env_var}")
                } else if self.connected {
                    "Enter: replace key · x: remove".to_owned()
                } else {
                    "Enter: paste API key".to_owned()
                }
            }
            _ => {
                let cmd = self.command().unwrap_or("login");
                format!("Enter/c: {cmd}")
            }
        }
    }

    fn status_word(&self) -> &'static str {
        // Only the CLI itself knows whether its login still works.
        if self.connected && matches!(self.mode, AuthMode::Cli(_)) {
            "installed"
        } else if self.connected {
            "connected"
        } else {
            "missing"
        }
    }
}

/// State of the Connections overlay while it is open.
#[derive(Debug)]
pub(crate) struct LoginState {
    pub(crate) providers: Vec<ProviderStatus>,
    pub(crate) selected: usize,
    /// Masked inline API-key entry; `Some` while the user is typing a key.
    pub(crate) key_input: Option<TextInput>,
    /// Where a typed key is saved; `None` when only environment variables work.
    pub(crate) key_store: Option<&'static str>,
    pub(crate) status: String,
}

impl LoginState {
    /// Probes every adapter. Runs on open and on `r`.
    pub(crate) fn probe() -> Self {
        let providers: Vec<ProviderStatus> = PROVIDERS.iter().map(probe_provider).collect();
        let ready = providers.iter().filter(|p| p.connected).count();
        Self {
            providers,
            selected: 0,
            key_input: None,
            key_store: crate::web::key_store(),
            status: format!(
                "Connections: {ready}/{} ready · Enter to sign in or set a key",
                PROVIDERS.len()
            ),
        }
    }

    pub(crate) fn selected_provider(&self) -> Option<&ProviderStatus> {
        self.providers
            .get(self.selected.min(self.providers.len().saturating_sub(1)))
    }

    /// Index of `id` in the fixed adapter order.
    #[cfg(test)]
    pub(crate) fn index_of(&self, id: &str) -> Option<usize> {
        self.providers.iter().position(|p| p.id == id)
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        if self.providers.is_empty() {
            return;
        }
        let last = self.providers.len() - 1;
        let next = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected.saturating_add(delta as usize)
        };
        self.selected = next.min(last);
    }

    /// Re-probes every adapter in place and keeps the selection stable.
    pub(crate) fn refresh(&mut self) {
        for (idx, def) in PROVIDERS.iter().enumerate() {
            if idx < self.providers.len() {
                self.providers[idx] = probe_provider(def);
            }
        }
        let ready = self.providers.iter().filter(|p| p.connected).count();
        self.status = format!("Refreshed: {ready}/{} ready", self.providers.len());
    }

    /// Re-probes only the adapter at `idx` so set/remove updates instantly.
    fn refresh_one(&mut self, idx: usize) {
        if let Some(def) = PROVIDERS.get(idx) {
            if let Some(slot) = self.providers.get_mut(idx) {
                *slot = probe_provider(def);
            }
        }
    }

    /// `*` per typed character; the raw key never leaves the entry buffer.
    pub(crate) fn masked_key(&self) -> Option<String> {
        self.key_input
            .as_ref()
            .map(|input| "*".repeat(input.as_str().chars().count()))
    }

    fn input_prefix(&self) -> String {
        let id = self.selected_provider().map(|p| p.id).unwrap_or("provider");
        format!(" {id} API key: ")
    }

    /// One key press inside the overlay. Returns `true` when the overlay closes.
    pub(crate) fn handle_key(&mut self, key: KeyEvent) -> bool {
        if self.key_input.is_some() {
            return self.handle_key_input(key);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            return false;
        }
        match key.code {
            KeyCode::Esc => return true,
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('c') => self.copy_selected_command(),
            KeyCode::Char('x') | KeyCode::Delete => self.remove_selected_key(),
            KeyCode::Enter => self.activate_selected(),
            _ => {}
        }
        false
    }

    /// Masked inline entry: typing, Backspace/Delete, Ctrl+U, Enter saves, Esc cancels.
    fn handle_key_input(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            self.key_input = None;
            self.status = "API key entry cancelled (nothing stored)".to_owned();
            return false;
        }
        if key.code == KeyCode::Enter {
            return self.save_key();
        }
        if ctrl && matches!(key.code, KeyCode::Char('u') | KeyCode::Char('U')) {
            if let Some(input) = self.key_input.as_mut() {
                input.clear();
            }
            return false;
        }
        let Some(input) = self.key_input.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Backspace => {
                input.backspace();
            }
            KeyCode::Delete => {
                input.delete();
            }
            KeyCode::Left => input.move_left(),
            KeyCode::Right => input.move_right(),
            KeyCode::Home => input.move_home(),
            KeyCode::End => input.move_end(),
            KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                input.insert_char(ch);
            }
            _ => {}
        }
        false
    }

    /// Name of the key store for a sentence.
    fn store_name(&self) -> &'static str {
        self.key_store.unwrap_or("the key store")
    }

    /// Stores the typed key and refreshes that row immediately.
    fn save_key(&mut self) -> bool {
        let Some(input) = self.key_input.as_mut() else {
            return false;
        };
        let raw = input.take();
        let key = raw.trim().to_owned();
        if key.is_empty() {
            self.key_input = Some(TextInput::new());
            self.status = "API key is empty — nothing stored".to_owned();
            return false;
        }
        if self.providers.is_empty() {
            return false;
        }
        let idx = self.selected.min(self.providers.len() - 1);
        let id = self.providers[idx].id;
        match dingo_core::providers::write_provider_api_key(id, &key) {
            Ok(()) => {
                self.key_input = None;
                self.refresh_one(idx);
                self.status = format!(
                    "Saved {id} API key to {} (hidden, {})",
                    self.store_name(),
                    masked_len(&key)
                );
            }
            Err(err) => {
                // Keep the entry so the user can retry; the key itself stays masked.
                self.key_input = Some(TextInput::new());
                self.status = format!("Failed to save {id} key: {err}");
            }
        }
        false
    }

    fn activate_selected(&mut self) {
        let Some(provider) = self.selected_provider() else {
            return;
        };
        if let AuthMode::ApiKey(env_var) = provider.mode {
            let id = provider.id;
            self.status = match self.key_store {
                Some(store) => {
                    self.key_input = Some(TextInput::new());
                    format!("Type or paste the {id} key · Enter saves to {store} · Esc cancels")
                }
                None => format!("Set {env_var} in your environment, then start Dingo again"),
            };
            return;
        }
        self.copy_selected_command();
        self.maybe_open_terminal();
    }

    fn copy_selected_command(&mut self) {
        let Some(provider) = self.selected_provider() else {
            return;
        };
        let Some(command) = provider.command() else {
            self.status = format!("{} uses an API key — press Enter to set it", provider.id);
            return;
        };
        let id = provider.id;
        self.status = match copy_to_clipboard(command) {
            Ok(method) => format!("Copied `{command}` for {id} via {method}"),
            Err(err) => format!("Copy failed ({err}) · run `{command}` for {id}"),
        };
    }

    /// Opens Terminal with the login command on macOS; otherwise the copied
    /// command in the status line is the actionable hint.
    fn maybe_open_terminal(&mut self) {
        let Some(provider) = self.selected_provider() else {
            return;
        };
        let Some(command) = provider.command() else {
            return;
        };
        let bin = command.split_whitespace().next().unwrap_or(command);
        if !binary_exists(bin) {
            self.status
                .push_str(" · binary not found, install it first");
            return;
        }
        if open_in_terminal(command) {
            self.status.push_str(" · opened Terminal");
        } else {
            self.status.push_str(" · run it in a shell");
        }
    }

    fn remove_selected_key(&mut self) {
        if self.providers.is_empty() {
            return;
        }
        let idx = self.selected.min(self.providers.len() - 1);
        let provider = &self.providers[idx];
        let id = provider.id;
        if !provider.mode.is_api_key() {
            self.status = format!("{id} logs in through its CLI — press Enter to copy the command");
            return;
        }
        match dingo_core::providers::delete_provider_api_key(id) {
            Ok(()) => {
                self.refresh_one(idx);
                let still_env = self
                    .providers
                    .get(idx)
                    .is_some_and(|p| p.connected && p.source == Some("Env"));
                self.status = if still_env {
                    format!("Removed the stored {id} key (env var still provides it)")
                } else {
                    format!("Removed {id} API key from {}", self.store_name())
                };
            }
            Err(err) => {
                self.status = format!("Failed to remove {id} key: {err}");
            }
        }
    }

    /// Rows rendered inside the modal body.
    fn lines(&self) -> Vec<Line<'static>> {
        let accent = theme::accent();
        let mut lines = Vec::with_capacity(self.providers.len() + 5);
        lines.push(Line::from(Span::styled(
            format!(" {:<28}{:<11}{:<9}ACTION", "ADAPTER", "STATUS", "AUTH"),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        )));
        for (idx, provider) in self.providers.iter().enumerate() {
            let selected = idx == self.selected;
            let dot = if provider.connected { "●" } else { "○" };
            let dot_color = if provider.connected {
                Color::Green
            } else {
                Color::Red
            };
            let auth = provider.source.unwrap_or("-");
            let hint = provider.action_hint();
            let tail = format!(
                "{:<28}{:<11}{:<9}{}",
                provider.label,
                provider.status_word(),
                auth,
                hint
            );
            if selected {
                lines.push(Line::from(Span::styled(
                    format!(" {dot} {tail}"),
                    Style::default()
                        .fg(Color::Black)
                        .bg(accent)
                        .add_modifier(Modifier::BOLD),
                )));
            } else {
                lines.push(Line::from(vec![
                    Span::styled(format!(" {dot} "), Style::default().fg(dot_color)),
                    Span::styled(tail, Style::default().fg(Color::Gray)),
                ]));
            }
        }
        if let Some(masked) = self.masked_key() {
            lines.push(Line::from(vec![
                Span::styled(self.input_prefix(), Style::default().fg(theme::accent())),
                Span::styled(
                    masked,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "  (Enter: save · Esc: cancel · Ctrl+U: clear)",
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" {}", self.status),
            Style::default().fg(Color::Gray),
        )));
        lines.push(Line::from(Span::styled(
            format!(" {LOGIN_FOOTER}"),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
        lines
    }
}

fn masked_len(key: &str) -> String {
    format!("{} char(s)", key.chars().count())
}

/// Probes one adapter: env → key store → OAuth cache → CLI binary → local port.
fn probe_provider(def: &ProviderDef) -> ProviderStatus {
    let (source, connected) = match def.mode {
        AuthMode::ApiKey(env_var) => {
            let in_env = std::env::var(env_var)
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            if in_env {
                (Some("Env"), true)
            } else if dingo_core::providers::read_provider_api_key(def.id).is_some() {
                (Some(STORED_KEY), true)
            } else {
                (None, false)
            }
        }
        AuthMode::Cli(_) => {
            let found = def.binary.is_some_and(binary_exists);
            (Some(AuthMode::Cli("").source_label()), found)
        }
        AuthMode::OAuth(_) => {
            let creds = match def.id {
                "claude-oauth" => claude_credentials_present(),
                "antigravity" => antigravity_credentials_present(),
                _ => false,
            };
            (Some(AuthMode::OAuth("").source_label()), creds)
        }
        AuthMode::Local(_) => match dingo_core::openai_compat::installed_ollama_models() {
            Some(models) if models.is_empty() => (Some(NO_MODEL), false),
            models => (Some(AuthMode::Local("").source_label()), models.is_some()),
        },
    };
    ProviderStatus {
        id: def.id,
        label: def.label,
        mode: def.mode,
        source,
        connected,
    }
}

/// `true` when `name` resolves to an executable on PATH or a known install dir.
fn binary_exists(name: &str) -> bool {
    dingo_core::cli_shims::resolve_cli_binary(name) != Path::new(name)
}

fn dingo_home() -> Option<PathBuf> {
    dingo_core::config::resolve_data_dir().ok()
}

fn home_path(relative: &str) -> Option<PathBuf> {
    crate::home_dir().map(|home| home.join(relative))
}

/// Claude subscription credentials from the CLI keychain file or dingo's token cache.
fn claude_credentials_present() -> bool {
    home_path(".claude/.credentials.json").is_some_and(|p| p.is_file())
        || dingo_home()
            .map(|dir| dir.join("claude-oauth-token.json"))
            .is_some_and(|p| p.is_file())
}

/// Antigravity bearer token from env or the dingo token cache.
fn antigravity_credentials_present() -> bool {
    std::env::var("ANTIGRAVITY_ACCESS_TOKEN")
        .ok()
        .is_some_and(|t| !t.trim().is_empty())
        || dingo_home()
            .map(|dir| dir.join("antigravity-token.json"))
            .is_some_and(|p| p.is_file())
}

/// Opens Terminal with `command` on macOS, unless the TUI is running headless in tests.
#[cfg(target_os = "macos")]
fn open_in_terminal(command: &str) -> bool {
    if std::env::var_os("DINGO_TEST_NO_GUI").is_some() {
        return false;
    }
    let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
    let script =
        format!("tell application \"Terminal\"\n activate\n do script \"{escaped}\"\nend tell");
    std::process::Command::new("osascript")
        .args(["-e", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(not(target_os = "macos"))]
fn open_in_terminal(_command: &str) -> bool {
    false
}

/// Opens the overlay and probes every adapter.
pub(crate) fn open_login_modal(state: &mut AttachState) {
    let login = LoginState::probe();
    let ready = login.providers.iter().filter(|p| p.connected).count();
    state.login = Some(login);
    state.banner = Some(format!(
        "Connections: {ready}/12 ready · ↑/↓ select · Enter sign in · Esc close"
    ));
    state.dirty = true;
}

/// Routes one key press to the overlay. Returns `true` when the overlay closed.
pub(crate) fn handle_login_key(key: KeyEvent, state: &mut AttachState) {
    let Some(mut login) = state.login.take() else {
        return;
    };
    let close = login.handle_key(key);
    if close {
        state.banner = Some("Connections closed".to_owned());
    } else {
        state.login = Some(login);
    }
    state.dirty = true;
}

/// Ctrl+C inside the overlay: cancel the masked entry, then close the overlay.
pub(crate) fn handle_login_ctrl_c(state: &mut AttachState) {
    if let Some(login) = state.login.as_mut() {
        if login.key_input.take().is_some() {
            login.status = "API key entry cancelled (nothing stored)".to_owned();
        } else {
            state.login = None;
            state.banner = Some("Connections closed".to_owned());
        }
        state.dirty = true;
    }
}

/// Clipboard paste into the masked entry; ignored everywhere else.
pub(crate) fn login_paste(state: &mut AttachState, text: &str) {
    let Some(login) = state.login.as_mut() else {
        return;
    };
    if let Some(input) = login.key_input.as_mut() {
        input.insert_str(text.trim());
        state.dirty = true;
    }
}

/// Draws the centered Connections overlay on top of the workspace.
pub(crate) fn draw_login_modal(frame: &mut ratatui::Frame<'_>, state: &AttachState) {
    let Some(login) = state.login.as_ref() else {
        return;
    };
    let screen = frame.area();
    let lines = login.lines();
    let width = screen
        .width
        .saturating_sub(4)
        .min(104)
        .max(screen.width.clamp(1, 24));
    let height = (lines.len() as u16 + 2)
        .min(screen.height.saturating_sub(2).max(3))
        .max(3);
    let x = screen.x + (screen.width.saturating_sub(width)) / 2;
    let y = screen.y + (screen.height.saturating_sub(height)) / 2;
    let rect = Rect::new(x, y, width, height);

    frame.render_widget(Clear, rect);
    let body = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::accent()))
            .title(Span::styled(
                " Connections — adapters, logins & API keys ",
                Style::default()
                    .fg(theme::accent())
                    .add_modifier(Modifier::BOLD),
            )),
    );
    frame.render_widget(body, rect);

    if let (Some(masked), Some(_)) = (login.masked_key(), login.key_input.as_ref()) {
        let line_idx = 1 + login.providers.len();
        let prefix_chars = login.input_prefix().chars().count();
        let col = rect.x + 1 + (prefix_chars + masked.chars().count()) as u16;
        let row = rect.y + 1 + line_idx as u16;
        if col < rect.x + rect.width && row < rect.y + rect.height {
            frame.set_cursor_position(Position::new(col, row));
        }
    }
}
