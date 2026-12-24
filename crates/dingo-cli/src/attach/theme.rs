//! The colors of the TUI, and what it keeps in `ui-state.json`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

use ratatui::style::{Color, Modifier, Style};

use super::InputAction;

/// Key under which the chosen theme is stored in `ui-state.json`. The remaining keys of that
/// file map project roots to the last selected run id, so this one cannot collide with a path.
const THEME_KEY: &str = "__theme";

/// Which colors to use. `Auto` follows the background the terminal reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Theme {
    Auto,
    Dark,
    Light,
}

impl Theme {
    pub(crate) const ALL: [Theme; 3] = [Theme::Auto, Theme::Dark, Theme::Light];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Auto => "follows the terminal",
            Self::Dark => "for a dark background",
            Self::Light => "for a light background",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Theme> {
        let wanted = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|t| t.name() == wanted)
    }
}

/// What the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Colors {
    /// The terminal's own 16 colors. They fit any background, so this is also the choice
    /// when the background is not known.
    Terminal,
    Dark,
    Light,
    /// `NO_COLOR` is set: only bold, dim and reversed text.
    None,
}

static THEME: AtomicU8 = AtomicU8::new(Theme::Auto as u8);
static BACKGROUND: AtomicU8 = AtomicU8::new(Colors::Terminal as u8);

pub(crate) fn current() -> Theme {
    let stored = THEME.load(Ordering::Relaxed);
    Theme::ALL
        .into_iter()
        .find(|t| *t as u8 == stored)
        .unwrap_or(Theme::Auto)
}

pub(crate) fn set_current(theme: Theme) {
    THEME.store(theme as u8, Ordering::Relaxed);
}

/// Remembers what the terminal said about its background.
pub(crate) fn set_background(dark: Option<bool>) {
    let colors = match dark {
        Some(true) => Colors::Dark,
        Some(false) => Colors::Light,
        None => Colors::Terminal,
    };
    BACKGROUND.store(colors as u8, Ordering::Relaxed);
}

pub(crate) fn colors() -> Colors {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    choose_colors(
        !env("NO_COLOR").is_empty(),
        matches!(env("COLORTERM").as_str(), "truecolor" | "24bit"),
        current(),
        BACKGROUND.load(Ordering::Relaxed),
    )
}

fn choose_colors(no_color: bool, true_color: bool, theme: Theme, background: u8) -> Colors {
    match theme {
        _ if no_color => Colors::None,
        _ if !true_color => Colors::Terminal,
        Theme::Dark => Colors::Dark,
        Theme::Light => Colors::Light,
        Theme::Auto if background == Colors::Dark as u8 => Colors::Dark,
        Theme::Auto if background == Colors::Light as u8 => Colors::Light,
        Theme::Auto => Colors::Terminal,
    }
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// One role a piece of text can have. Every style in the TUI comes from here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ink {
    /// What matters.
    Text,
    /// Body text next to it.
    Soft,
    /// Support: hints, counts, times.
    Mute,
    /// Rules and tree lines that carry no color of their own.
    Line,
    /// The logo's teal: Alpha, the message box, the current choice.
    Accent,
    /// Something waits for the person.
    Wait,
    Good,
    Bad,
    Code,
    Hunter,
    Scout,
    Watchdog,
    /// Any other agent.
    Helper,
}

pub(crate) fn ink(ink: Ink) -> Style {
    let plain = Style::default();
    let pair = |dark: u32, light: u32, terminal: Style| match colors() {
        Colors::Dark => plain.fg(rgb(dark)),
        Colors::Light => plain.fg(rgb(light)),
        Colors::Terminal => terminal,
        Colors::None => Style {
            fg: None,
            ..terminal
        },
    };
    let dim = plain.add_modifier(Modifier::DIM);
    match ink {
        Ink::Text => pair(0xebe8e4, 0x211e1b, plain),
        Ink::Soft => pair(0xb9b4ae, 0x4d4843, plain),
        Ink::Mute => pair(0x918b84, 0x6b655e, dim),
        Ink::Line => pair(0x57524d, 0xb9b2aa, dim),
        Ink::Accent => pair(0x45c6b2, 0x0c7a6c, plain.fg(Color::Cyan)),
        Ink::Wait => pair(0xf0bd62, 0x8a5a00, plain.fg(Color::Yellow)),
        Ink::Good => pair(0x93cf70, 0x3f7212, plain.fg(Color::Green)),
        Ink::Bad => pair(0xf2807c, 0xb52d2d, plain.fg(Color::Red)),
        Ink::Code => pair(0xd9b98c, 0x8a5a1c, plain.fg(Color::Cyan)),
        Ink::Hunter => pair(0xe39a5b, 0xb05f1a, plain.fg(Color::LightRed)),
        Ink::Scout => pair(0x7fb2ee, 0x23609f, plain.fg(Color::Blue)),
        Ink::Watchdog => pair(0xb596ea, 0x7146b8, plain.fg(Color::Magenta)),
        Ink::Helper => pair(0xe58fb8, 0xa33a6e, plain.fg(Color::LightMagenta)),
    }
}

pub(crate) fn bold(which: Ink) -> Style {
    ink(which).add_modifier(Modifier::BOLD)
}

/// The row under the cursor in a list.
pub(crate) fn row() -> Style {
    match colors() {
        Colors::Dark => Style::default().bg(rgb(0x33302d)),
        Colors::Light => Style::default().bg(rgb(0xe9e4de)),
        Colors::Terminal | Colors::None => Style::default().add_modifier(Modifier::REVERSED),
    }
}

/// The chosen answer of a question, filled with the color of the question.
pub(crate) fn chosen(which: Ink) -> Style {
    bold(which).add_modifier(Modifier::REVERSED)
}

/// The lane color of an agent.
pub(crate) fn role_ink(role: &str) -> Ink {
    match dingo_core::role_id_for_name(role).as_str() {
        "alpha" | "orchestrator" => Ink::Accent,
        "hunter" => Ink::Hunter,
        "scout" => Ink::Scout,
        "watchdog" => Ink::Watchdog,
        _ => Ink::Helper,
    }
}

fn ui_state_file(data_dir: &Path) -> PathBuf {
    data_dir.join("ui-state.json")
}

/// Reads `ui-state.json` as an object. A missing, unreadable or corrupt file yields an empty
/// map so callers degrade silently instead of losing the rest of the TUI state.
pub(crate) fn read_ui_state(data_dir: &Path) -> serde_json::Map<String, serde_json::Value> {
    fs::read_to_string(ui_state_file(data_dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Merges `key` into `ui-state.json` atomically (temp file + rename), keeping every other key
/// (theme, last-selected runs, collapsed groups) intact across concurrent TUI instances.
pub(crate) fn update_ui_state(data_dir: &Path, key: &str, value: serde_json::Value) {
    let path = ui_state_file(data_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut map = read_ui_state(data_dir);
    map.insert(key.to_owned(), value);
    if let Ok(json) = serde_json::to_string_pretty(&map) {
        use std::sync::atomic::AtomicU64;
        static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::write(&tmp, json).is_ok() && fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

pub(crate) fn load_theme(data_dir: &Path) -> Option<Theme> {
    read_ui_state(data_dir)
        .get(THEME_KEY)
        .and_then(|v| v.as_str())
        .and_then(Theme::parse)
}

pub(crate) fn save_theme(data_dir: &Path, theme: Theme) {
    update_ui_state(
        data_dir,
        THEME_KEY,
        serde_json::Value::String(theme.name().to_owned()),
    );
}

/// Parses `/theme [name]` and its `/color` alias; returns `None` for other input.
pub(crate) fn parse_theme_command(trimmed: &str) -> Option<InputAction> {
    let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((cmd, rest)) => (cmd, rest.trim()),
        None => (trimmed, ""),
    };
    if cmd != "/theme" && cmd != "/color" {
        return None;
    }
    if rest.is_empty() {
        return Some(InputAction::ListThemes);
    }
    Some(match Theme::parse(rest) {
        Some(theme) => InputAction::SetTheme(theme),
        None => {
            let names: Vec<&str> = Theme::ALL.iter().map(|t| t.name()).collect();
            InputAction::Notice(format!(
                "unknown theme '{rest}'; usage: /theme <{}>",
                names.join("|")
            ))
        }
    })
}

/// Lines describing the available themes, marking the active one.
pub(crate) fn theme_lines() -> Vec<String> {
    let active = current();
    Theme::ALL
        .into_iter()
        .map(|t| {
            let mark = if t == active { "●" } else { "○" };
            format!("  {mark} {:<11} {}", t.name(), t.description())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_follow_the_terminal_and_the_choice() {
        let (dark, unknown) = (Colors::Dark as u8, Colors::Terminal as u8);
        assert_eq!(choose_colors(true, true, Theme::Dark, dark), Colors::None);
        assert_eq!(
            choose_colors(false, false, Theme::Dark, dark),
            Colors::Terminal
        );
        assert_eq!(choose_colors(false, true, Theme::Auto, dark), Colors::Dark);
        assert_eq!(
            choose_colors(false, true, Theme::Auto, unknown),
            Colors::Terminal
        );
        assert_eq!(
            choose_colors(false, true, Theme::Light, dark),
            Colors::Light
        );
    }

    #[test]
    fn saving_the_theme_keeps_the_selected_run() {
        let dir = std::env::temp_dir().join(format!("dingo-theme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ui-state.json"),
            r#"{"/proj":"run-1","__theme":"amber"}"#,
        )
        .unwrap();

        // A name from an older version falls back to the default.
        assert_eq!(load_theme(&dir), None);
        save_theme(&dir, Theme::Light);
        assert_eq!(load_theme(&dir), Some(Theme::Light));
        let map = read_ui_state(&dir);
        assert_eq!(map.get("/proj").and_then(|v| v.as_str()), Some("run-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_theme_and_color_commands() {
        assert_eq!(parse_theme_command("/theme"), Some(InputAction::ListThemes));
        assert_eq!(
            parse_theme_command("/color Dark"),
            Some(InputAction::SetTheme(Theme::Dark))
        );
        assert!(matches!(
            parse_theme_command("/theme purple"),
            Some(InputAction::Notice(_))
        ));
        assert_eq!(parse_theme_command("/themes"), None);
    }
}
