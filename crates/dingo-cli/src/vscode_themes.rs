//! Finds the color themes installed for VS Code and its relatives, so one can be used in Dingo.
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

const EDITORS: [&str; 5] = [
    ".vscode",
    ".vscode-insiders",
    ".cursor",
    ".windsurf",
    ".vscode-oss",
];
const MAX_THEME_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INCLUDES: usize = 5;

struct Theme {
    label: String,
    dark: bool,
    file: PathBuf,
}

fn installed(home: &Path) -> Vec<Theme> {
    let mut found: Vec<Theme> = Vec::new();
    let folders = EDITORS
        .iter()
        .filter_map(|e| std::fs::read_dir(home.join(e).join("extensions")).ok())
        .flatten()
        .flatten();
    for folder in folders {
        let folder = folder.path();
        let Some(package) = read_json(&folder.join("package.json")) else {
            continue;
        };
        for theme in package["contributes"]["themes"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let (Some(label), Some(path)) = (theme["label"].as_str(), theme["path"].as_str())
            else {
                continue;
            };
            // `%name%` stands for a translation kept elsewhere; the id reads better.
            let label = match theme["id"].as_str() {
                Some(id) if label.starts_with('%') => id,
                _ => label,
            };
            if let Some(file) = inside(&folder, &folder, path) {
                if !found.iter().any(|t| t.label == label) {
                    found.push(Theme {
                        label: label.to_owned(),
                        dark: !matches!(theme["uiTheme"].as_str(), Some("vs" | "hc-light")),
                        file,
                    });
                }
            }
        }
    }
    found.sort_by_key(|t| t.label.to_lowercase());
    found
}

/// A file an extension names, as long as it stays in that extension's folder.
fn inside(extension: &Path, from: &Path, named: &str) -> Option<PathBuf> {
    let named = Path::new(named);
    if named.is_absolute()
        || named
            .components()
            .any(|c| matches!(c, Component::Prefix(_)))
    {
        return None;
    }
    let file = from.join(named).canonicalize().ok()?;
    file.starts_with(extension.canonicalize().ok()?)
        .then_some(file)
}

fn read_json(path: &Path) -> Option<Value> {
    if path.metadata().ok()?.len() > MAX_THEME_BYTES {
        return None;
    }
    parse(&std::fs::read_to_string(path).ok()?).ok()
}

/// Theme files are JSON with comments and trailing commas.
pub fn parse(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push(c);
                while let Some(c) = chars.next() {
                    out.push(c);
                    match c {
                        '\\' => out.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == '*' && c == '/' {
                        break;
                    }
                    last = c;
                }
            }
            '}' | ']' => {
                let kept = out.trim_end().len();
                if out[..kept].ends_with(',') {
                    out.truncate(kept - 1);
                }
                out.push(c);
            }
            c => out.push(c),
        }
    }
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

/// The interface colors of a theme, with those of the files it builds on underneath.
fn colors(extension: &Path, file: &Path, depth: usize) -> Option<Map<String, Value>> {
    let theme = read_json(file)?;
    let mut all = theme["include"]
        .as_str()
        .filter(|_| depth < MAX_INCLUDES)
        .and_then(|base| inside(extension, file.parent()?, base))
        .and_then(|base| colors(extension, &base, depth + 1))
        .unwrap_or_default();
    all.extend(theme["colors"].as_object().cloned().unwrap_or_default());
    Some(all)
}

pub fn list(home: &Path) -> Value {
    let themes: Vec<Value> = installed(home)
        .iter()
        .map(|t| json!({ "label": t.label, "dark": t.dark }))
        .collect();
    json!({ "themes": themes })
}

pub fn read(home: &Path, label: &str) -> Result<Value, String> {
    let theme = installed(home)
        .into_iter()
        .find(|t| t.label == label)
        .ok_or("This theme is no longer installed.")?;
    let extension = theme
        .file
        .ancestors()
        .find(|dir| dir.join("package.json").is_file())
        .unwrap_or(&theme.file);
    let colors = colors(extension, &theme.file, 0).ok_or("This theme cannot be read.")?;
    Ok(json!({ "label": theme.label, "dark": theme.dark, "colors": colors }))
}

/// A theme file the user picked.
pub fn from_text(text: &str) -> Result<Value, String> {
    let theme = parse(text).map_err(|e| format!("This is not a VS Code theme file. {e}"))?;
    let Some(colors) = theme["colors"].as_object() else {
        return Err("This theme file has no interface colors.".into());
    };
    let dark = !matches!(theme["type"].as_str(), Some("light" | "hc-light" | "vs"));
    Ok(
        json!({ "label": theme["name"].as_str().unwrap_or("Imported"), "dark": dark, "colors": colors }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_are_found_with_the_files_they_build_on() {
        let home = std::env::temp_dir().join(format!("dingo-themes-{}", uuid::Uuid::new_v4()));
        let ext = home.join(".cursor/extensions/me.night-1.0.0");
        std::fs::create_dir_all(ext.join("themes")).unwrap();
        let write = |name: &str, text: &str| std::fs::write(ext.join(name), text).unwrap();
        write(
            "package.json",
            r#"{"contributes":{"themes":[
              {"label":"Night","uiTheme":"vs-dark","path":"./themes/night.json"},
              {"label":"Day","uiTheme":"vs","path":"themes/base.json"},
              {"label":"Out","uiTheme":"vs","path":"../../../secret.json"}]}}"#,
        );
        write(
            "themes/night.json",
            "{ // comment\n \"include\": \"./base.json\", /* more */ \"colors\": {\"foreground\":\"#fff\",}, }",
        );
        write(
            "themes/base.json",
            r##"{"colors":{"editor.background":"#111111","foreground":"#eee","x":"// \"no\""}}"##,
        );
        // An extension pack contributes nothing.
        let pack = home.join(".cursor/extensions/me.pack-1.0.0");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::write(pack.join("package.json"), r#"{"name":"pack"}"#).unwrap();
        std::fs::write(home.join("secret.json"), r#"{"colors":{}}"#).unwrap();

        let listed = list(&home);
        assert_eq!(
            listed["themes"],
            json!([{"label":"Day","dark":false},{"label":"Night","dark":true}])
        );
        let night = read(&home, "Night").unwrap();
        assert_eq!(night["colors"]["foreground"], "#fff");
        assert_eq!(night["colors"]["editor.background"], "#111111");
        assert!(read(&home, "Out").is_err());
        assert!(from_text("not json").is_err());
        assert!(from_text("{}").is_err());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
