//! Live TUI accent themes for `/theme` and `/color`, persisted in `ui-state.json`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

use ratatui::style::Color;

use super::InputAction;

/// Key under which the chosen theme is stored in `ui-state.json`. The remaining keys of that
/// file map project roots to the last selected run id, so this one cannot collide with a path.
const THEME_KEY: &str = "__theme";
/// Key holding the project roots whose Sessions group is collapsed. Not a path, so it cannot
/// collide with the last-selected-run entries.
const COLLAPSED_PROJECTS_KEY: &str = "collapsed_projects";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Amber,
    Terracotta,
    Emerald,
    Cyan,
    Mono,
}

impl Theme {
    pub(crate) const ALL: [Theme; 5] = [
        Theme::Amber,
        Theme::Terracotta,
        Theme::Emerald,
        Theme::Cyan,
        Theme::Mono,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Amber => "amber",
            Self::Terracotta => "terracotta",
            Self::Emerald => "emerald",
            Self::Cyan => "cyan",
            Self::Mono => "mono",
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Amber => "warm amber accent (default)",
            Self::Terracotta => "earthy terracotta accent",
            Self::Emerald => "green accent",
            Self::Cyan => "cool cyan accent",
            Self::Mono => "high-contrast white, no hue",
        }
    }

    pub(crate) const fn color(self) -> Color {
        match self {
            Self::Amber => Color::Rgb(217, 130, 0),
            Self::Terracotta => Color::Rgb(204, 107, 73),
            Self::Emerald => Color::Rgb(46, 184, 114),
            Self::Cyan => Color::Rgb(0, 188, 212),
            Self::Mono => Color::White,
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Theme> {
        let wanted = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|t| t.name() == wanted)
    }

    const fn index(self) -> u8 {
        match self {
            Self::Amber => 0,
            Self::Terracotta => 1,
            Self::Emerald => 2,
            Self::Cyan => 3,
            Self::Mono => 4,
        }
    }

    fn from_index(i: u8) -> Theme {
        Self::ALL
            .into_iter()
            .find(|t| t.index() == i)
            .unwrap_or(Theme::Amber)
    }
}

static ACTIVE: AtomicU8 = AtomicU8::new(0);

pub(crate) fn current() -> Theme {
    Theme::from_index(ACTIVE.load(Ordering::Relaxed))
}

pub(crate) fn set_current(theme: Theme) {
    ACTIVE.store(theme.index(), Ordering::Relaxed);
}

/// Accent color of the active theme (selection, focus, headings, portrait).
pub(crate) fn accent() -> Color {
    current().color()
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

/// Project roots whose Sessions group is collapsed, read from `ui-state.json`.
///
/// Non-string, empty and relative entries are dropped; a corrupt file yields an empty set so
/// the list simply opens fully expanded.
pub(crate) fn load_collapsed_projects(data_dir: &Path) -> HashSet<PathBuf> {
    let map = read_ui_state(data_dir);
    let Some(items) = map.get(COLLAPSED_PROJECTS_KEY).and_then(|v| v.as_array()) else {
        return HashSet::new();
    };
    items
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect()
}

/// Persists the collapsed Sessions groups, sorted for a stable file.
pub(crate) fn save_collapsed_projects(data_dir: &Path, roots: &HashSet<PathBuf>) {
    let mut items: Vec<String> = roots
        .iter()
        .filter(|p| p.is_absolute())
        .map(|p| p.display().to_string())
        .collect();
    items.sort();
    let value = serde_json::Value::Array(
        items
            .into_iter()
            .map(serde_json::Value::String)
            .collect::<Vec<_>>(),
    );
    update_ui_state(data_dir, COLLAPSED_PROJECTS_KEY, value);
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
    fn parses_names_case_insensitively() {
        assert_eq!(Theme::parse("Emerald"), Some(Theme::Emerald));
        assert_eq!(Theme::parse(" mono "), Some(Theme::Mono));
        assert_eq!(Theme::parse("purple"), None);
    }

    #[test]
    fn index_round_trips_for_every_theme() {
        for t in Theme::ALL {
            assert_eq!(Theme::from_index(t.index()), t);
        }
    }

    #[test]
    fn persists_theme_without_clobbering_run_selection() {
        let dir = std::env::temp_dir().join(format!("dingo-theme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ui-state.json"), r#"{"/proj":"run-1"}"#).unwrap();

        assert_eq!(load_theme(&dir), None);
        save_theme(&dir, Theme::Terracotta);
        assert_eq!(load_theme(&dir), Some(Theme::Terracotta));

        let raw = fs::read_to_string(dir.join("ui-state.json")).unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.get("/proj").and_then(|v| v.as_str()), Some("run-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collapsed_projects_round_trip_without_clobbering_other_keys() {
        let dir = std::env::temp_dir().join(format!("dingo-collapsed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ui-state.json"),
            r#"{"/proj":"run-1","__theme":"emerald"}"#,
        )
        .unwrap();

        assert!(load_collapsed_projects(&dir).is_empty());
        let alpha = std::env::temp_dir().join("dingo-alpha");
        let beta = std::env::temp_dir().join("dingo-beta");
        let mut expected_sorted = vec![
            alpha.to_string_lossy().into_owned(),
            beta.to_string_lossy().into_owned(),
        ];
        expected_sorted.sort();
        let roots = HashSet::from([beta.clone(), alpha.clone(), PathBuf::from("relative/path")]);
        save_collapsed_projects(&dir, &roots);

        assert_eq!(
            load_collapsed_projects(&dir),
            HashSet::from([alpha.clone(), beta.clone()]),
            "only absolute project roots survive"
        );
        let raw = fs::read_to_string(dir.join("ui-state.json")).unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.get("/proj").and_then(|v| v.as_str()), Some("run-1"));
        assert_eq!(map.get(THEME_KEY).and_then(|v| v.as_str()), Some("emerald"));
        assert_eq!(
            map.get(COLLAPSED_PROJECTS_KEY)
                .and_then(|v| v.as_array())
                .map(|items| items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect::<Vec<_>>()),
            Some(expected_sorted)
        );

        // Saving again keeps the other keys and can clear the collapse set.
        save_collapsed_projects(&dir, &HashSet::new());
        assert!(load_collapsed_projects(&dir).is_empty());
        assert_eq!(load_theme(&dir), Some(Theme::Emerald));
        let raw = fs::read_to_string(dir.join("ui-state.json")).unwrap();
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.get("/proj").and_then(|v| v.as_str()), Some("run-1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_ui_state_loads_empty_collapsed_projects() {
        let dir = std::env::temp_dir().join(format!("dingo-collapsed-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ui-state.json"), "{not json").unwrap();

        assert!(load_collapsed_projects(&dir).is_empty());
        assert_eq!(load_theme(&dir), None);
        // Writing over a corrupt file starts from an empty map instead of failing.
        let alpha = std::env::temp_dir().join("dingo-alpha");
        save_collapsed_projects(&dir, &HashSet::from([alpha.clone()]));
        assert_eq!(load_collapsed_projects(&dir), HashSet::from([alpha]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_theme_and_color_commands() {
        assert_eq!(parse_theme_command("/theme"), Some(InputAction::ListThemes));
        assert_eq!(parse_theme_command("/color"), Some(InputAction::ListThemes));
        assert_eq!(
            parse_theme_command("/theme Emerald"),
            Some(InputAction::SetTheme(Theme::Emerald))
        );
        assert_eq!(
            parse_theme_command("/color mono"),
            Some(InputAction::SetTheme(Theme::Mono))
        );
        assert!(matches!(
            parse_theme_command("/theme purple"),
            Some(InputAction::Notice(_))
        ));
        assert_eq!(parse_theme_command("/themes"), None);
        assert_eq!(parse_theme_command("/todos"), None);
    }

    #[test]
    fn lists_every_theme_and_marks_active() {
        set_current(Theme::Amber);
        let lines = theme_lines();
        assert_eq!(lines.len(), Theme::ALL.len());
        assert!(lines[0].contains('●'));
        assert!(lines[1].contains('○'));
    }
}
