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
    /// The terminal's own 16 colors, for a terminal that has no others. Its theme decides how
    /// they look, so teal can turn out purple.
    Terminal,
    Dark,
    Light,
    /// The background is not known: medium colors that can be read on a dark and on a light one.
    Any,
    /// The same with the 256 fixed colors.
    Any256,
    /// `NO_COLOR` is set: only bold, dim and reversed text.
    None,
}

static THEME: AtomicU8 = AtomicU8::new(Theme::Auto as u8);
static BACKGROUND: AtomicU8 = AtomicU8::new(Colors::Any as u8);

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
        None => Colors::Any,
    };
    BACKGROUND.store(colors as u8, Ordering::Relaxed);
}

pub(crate) fn colors() -> Colors {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    choose_colors(
        !env("NO_COLOR").is_empty(),
        match env("COLORTERM").as_str() {
            "truecolor" | "24bit" => Colors::Any,
            _ if env("TERM").contains("256color") => Colors::Any256,
            _ => Colors::Terminal,
        },
        current(),
        BACKGROUND.load(Ordering::Relaxed),
    )
}

/// `able` is the best the terminal can show without knowing its background.
fn choose_colors(no_color: bool, able: Colors, theme: Theme, background: u8) -> Colors {
    match theme {
        _ if no_color => Colors::None,
        _ if able != Colors::Any => able,
        Theme::Dark => Colors::Dark,
        Theme::Light => Colors::Light,
        Theme::Auto if background == Colors::Dark as u8 => Colors::Dark,
        Theme::Auto if background == Colors::Light as u8 => Colors::Light,
        Theme::Auto => Colors::Any,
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

/// The nearest of the 216 fixed colors.
fn nearest_256(hex: u32) -> Color {
    let step = |value: u32| match value & 0xff {
        0..=47 => 0u32,
        48..=114 => 1,
        value => (value - 35) / 40,
    };
    Color::Indexed((16 + 36 * step(hex >> 16) + 6 * step(hex >> 8) + step(hex)) as u8)
}

/// A color for dark, for light and for unknown backgrounds, and the terminal's own.
type Shades = (u32, u32, u32, Color);

const fn shades(ink: Ink) -> Option<Shades> {
    Some(match ink {
        Ink::Accent => (0x45c6b2, 0x0c7a6c, 0x1f9484, Color::Cyan),
        Ink::Wait => (0xf0bd62, 0x8a5a00, 0xb0750f, Color::Yellow),
        Ink::Good => (0x93cf70, 0x3f7212, 0x5a9132, Color::Green),
        Ink::Bad => (0xf2807c, 0xb52d2d, 0xd9534f, Color::Red),
        Ink::Code => (0xd9b98c, 0x8a5a1c, 0xa87a3c, Color::Cyan),
        Ink::Hunter => (0xe39a5b, 0xb05f1a, 0xc8712c, Color::LightRed),
        Ink::Scout => (0x7fb2ee, 0x23609f, 0x4a86c8, Color::Blue),
        Ink::Watchdog => (0xb596ea, 0x7146b8, 0x9270d0, Color::Magenta),
        Ink::Helper => (0xe58fb8, 0xa33a6e, 0xc75c91, Color::LightMagenta),
        Ink::Text | Ink::Soft | Ink::Mute | Ink::Line => return None,
    })
}

pub(crate) fn ink(ink: Ink) -> Style {
    let plain = Style::default();
    let colors = colors();
    if let Some((dark, light, any, terminal)) = shades(ink) {
        return match colors {
            Colors::Dark => plain.fg(rgb(dark)),
            Colors::Light => plain.fg(rgb(light)),
            Colors::Any => plain.fg(rgb(any)),
            Colors::Any256 => plain.fg(nearest_256(any)),
            Colors::Terminal => plain.fg(terminal),
            Colors::None => plain,
        };
    }
    // Plain text keeps the terminal's own color unless its background is known.
    let (dark, light, other) = match ink {
        Ink::Soft => (0xb9b4ae, 0x4d4843, plain),
        Ink::Mute => (0x918b84, 0x6b655e, plain.add_modifier(Modifier::DIM)),
        Ink::Line => (0x57524d, 0xb9b2aa, plain.add_modifier(Modifier::DIM)),
        _ => (0xebe8e4, 0x211e1b, plain),
    };
    match colors {
        Colors::Dark => plain.fg(rgb(dark)),
        Colors::Light => plain.fg(rgb(light)),
        _ => other,
    }
}

pub(crate) fn bold(which: Ink) -> Style {
    ink(which).add_modifier(Modifier::BOLD)
}

/// The row under the cursor in a list.
pub(crate) fn row() -> Style {
    // One color for the whole row, because its own colors would turn into patches.
    let plain = Style::default().remove_modifier(Modifier::DIM);
    match colors() {
        Colors::Dark => Style::default().bg(rgb(0x33302d)),
        Colors::Light => Style::default().bg(rgb(0xe9e4de)),
        Colors::Any => plain.fg(rgb(0xffffff)).bg(rgb(0x1f7a6e)),
        Colors::Any256 => plain.fg(Color::Indexed(231)).bg(Color::Indexed(23)),
        Colors::Terminal | Colors::None => plain.fg(Color::Reset).add_modifier(Modifier::REVERSED),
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
        let (dark, unknown) = (Colors::Dark as u8, Colors::Any as u8);
        let choose = choose_colors;
        assert_eq!(choose(true, Colors::Any, Theme::Dark, dark), Colors::None);
        for able in [Colors::Terminal, Colors::Any256] {
            assert_eq!(choose(false, able, Theme::Dark, dark), able);
        }
        assert_eq!(choose(false, Colors::Any, Theme::Auto, dark), Colors::Dark);
        assert_eq!(
            choose(false, Colors::Any, Theme::Auto, unknown),
            Colors::Any
        );
        assert_eq!(
            choose(false, Colors::Any, Theme::Light, dark),
            Colors::Light
        );
    }

    #[test]
    fn colors_for_an_unknown_background_can_be_read_on_both() {
        let light = |hex: u32| {
            let part = |shift: u32| {
                let value = f64::from(hex >> shift & 0xff) / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(16) + 0.7152 * part(8) + 0.0722 * part(0)
        };
        let contrast = |a: u32, b: u32| {
            let (a, b) = (light(a) + 0.05, light(b) + 0.05);
            a.max(b) / a.min(b)
        };
        for ink in [
            Ink::Accent,
            Ink::Wait,
            Ink::Good,
            Ink::Bad,
            Ink::Code,
            Ink::Hunter,
            Ink::Scout,
            Ink::Watchdog,
            Ink::Helper,
        ] {
            let (_, _, any, _) = shades(ink).unwrap();
            for background in [0xffffff, 0x1e1e1e, 0x000000] {
                let found = contrast(any, background);
                assert!(found > 3.5, "{ink:?} on {background:06x}: {found:.2}");
            }
        }
        assert_eq!(nearest_256(0x1f9484), Color::Indexed(30));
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
