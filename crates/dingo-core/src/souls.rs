//! Persona (`soul.md`) definitions, discovery, prompt trigger matching, and prompt injection.
//!
//! Roles define *permissions and tools* (`provider`, `watchdog`, `scout`).
//! Souls define *working style, risk appetite, depth, and communication tone*
//! (for example `sprinter`, `deepdiver`, `literal`, `mentor`, `bold`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{user_home_dir, validate_role_name, ConfigError};
use crate::security::contains_words;

/// Risk profile of a persona; even `Bold` stays inside Dingo's sandbox and verify gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SoulRisk {
    Conservative,
    #[default]
    Balanced,
    Bold,
}

impl SoulRisk {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Conservative => "conservative",
            Self::Balanced => "balanced",
            Self::Bold => "bold",
        }
    }
}

impl std::fmt::Display for SoulRisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SoulRisk {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "conservative" | "safe" => Ok(Self::Conservative),
            "balanced" | "medium" | "default" => Ok(Self::Balanced),
            "bold" | "high" => Ok(Self::Bold),
            other => Err(format!(
                "invalid soul risk '{other}'; expected one of: conservative, balanced, bold"
            )),
        }
    }
}

/// Complete persona specification loaded from built-ins or `.dingo/souls/<name>.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulSpec {
    pub name: String,
    pub label: String,
    pub tagline: String,
    pub triggers: Vec<String>,
    pub effort: Option<String>,
    pub risk: SoulRisk,
    pub source: String,
    pub instructions: String,
}

/// Result of matching a user prompt against available souls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoulMatch {
    pub soul: SoulSpec,
    pub matched_trigger: String,
}

/// Returns the five built-in Dingo personas.
///
/// A trigger changes the instructions of a run, so it is a phrase that asks for the style and
/// not a word that also describes ordinary work ("fast", "exact", "redesign").
pub fn builtin_souls() -> Vec<SoulSpec> {
    vec![
        SoulSpec {
            name: "sprinter".into(),
            label: "Sprinter".into(),
            tagline: "Minimal diff, fast execution, zero side-quests".into(),
            triggers: vec![
                "hemen yap".into(),
                "hızlıca yap".into(),
                "hizlica yap".into(),
                "hızlıca hallet".into(),
                "hizlica hallet".into(),
                "çabucak hallet".into(),
                "cabucak hallet".into(),
                "just a quick fix".into(),
                "keep it quick".into(),
            ],
            effort: Some("low".into()),
            risk: SoulRisk::Conservative,
            source: "built-in".into(),
            instructions: "Work like a disciplined sprinter: take the shortest safe path to a working, verified fix. Keep the diff minimal, skip unrelated refactors, and report the outcome in 2-3 lines.".into(),
        },
        SoulSpec {
            name: "deepdiver".into(),
            label: "Deepdiver".into(),
            tagline: "Root-cause investigation, call-chain evidence, thorough verification".into(),
            triggers: vec![
                "derinlemesine araştır".into(),
                "derinlemesine arastir".into(),
                "derinlemesine incele".into(),
                "iyice araştır".into(),
                "iyice arastir".into(),
                "kök nedenini bul".into(),
                "kok nedenini bul".into(),
                "do a deep dive".into(),
                "investigate thoroughly".into(),
            ],
            effort: Some("high".into()),
            risk: SoulRisk::Balanced,
            source: "built-in".into(),
            instructions: "Investigate thoroughly before editing. Trace the full call chain, inspect edge cases and invariants, verify assumptions against real code/tests, and cite file:line evidence for every conclusion.".into(),
        },
        SoulSpec {
            name: "literal".into(),
            label: "Literal".into(),
            tagline: "Follows instructions verbatim with zero unrequested extras".into(),
            triggers: vec![
                "dediğimi yap".into(),
                "dedigimi yap".into(),
                "sadece bunu yap".into(),
                "ekleme çıkarma yok".into(),
                "do exactly this".into(),
                "do only this".into(),
            ],
            effort: None,
            risk: SoulRisk::Conservative,
            source: "built-in".into(),
            instructions: "Follow the user's instructions strictly and literally. Do not rename symbols, reformat untouched lines, or add speculative abstractions beyond what was explicitly asked.".into(),
        },
        SoulSpec {
            name: "mentor".into(),
            label: "Mentor".into(),
            tagline: "Explains trade-offs, architecture terms, and why each step matters".into(),
            triggers: vec![
                "anlatarak yap".into(),
                "anlatarak ilerle".into(),
                "bana öğret".into(),
                "bana ogret".into(),
                "explain as you go".into(),
                "teach me".into(),
            ],
            effort: Some("medium".into()),
            risk: SoulRisk::Balanced,
            source: "built-in".into(),
            instructions: "Act as a senior engineering mentor: briefly explain the 'why' and domain terms behind each design choice so the user builds a durable mental model while the task gets done.".into(),
        },
        SoulSpec {
            name: "bold".into(),
            label: "Bold".into(),
            tagline: "First-principles redesign; willing to replace legacy shapes cleanly".into(),
            triggers: vec![
                "baştan yap".into(),
                "bastan yap".into(),
                "kökten değiştir".into(),
                "kokten degistir".into(),
                "rewrite it from scratch".into(),
                "redesign it from scratch".into(),
            ],
            effort: Some("high".into()),
            risk: SoulRisk::Bold,
            source: "built-in".into(),
            instructions: "Think from first principles with high architectural conviction. Do not patch around broken abstractions—propose and implement a clean redesign while still respecting Dingo's sandbox, worktree isolation, and verification gates.".into(),
        },
    ]
}

/// Discovers souls visible to `project_root` (built-in < `~/.dingo/souls` < `.dingo/souls`).
pub fn discover_souls(project_root: &Path) -> Vec<SoulSpec> {
    discover_souls_with(project_root, user_home_dir().as_deref())
}

/// Same as [`discover_souls`] with an explicit home directory for deterministic tests.
pub fn discover_souls_with(project_root: &Path, user_home: Option<&Path>) -> Vec<SoulSpec> {
    let mut map: BTreeMap<String, SoulSpec> = BTreeMap::new();
    for spec in builtin_souls() {
        map.insert(spec.name.clone(), spec);
    }
    if let Some(home) = user_home {
        load_souls_from_dir(&home.join(".dingo").join("souls"), "global", &mut map);
    }
    load_souls_from_dir(
        &project_root.join(".dingo").join("souls"),
        "project",
        &mut map,
    );
    map.into_values().collect()
}

fn load_souls_from_dir(dir: &Path, source: &str, out: &mut BTreeMap<String, SoulSpec>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|ext| ext.to_str()) == Some("md"))
        .collect();
    paths.sort();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = stem.trim().to_ascii_lowercase();
        if validate_role_name(&name).is_err() {
            continue;
        }
        let Ok(raw) = crate::sandbox::read_text(&path) else {
            continue;
        };
        if let Some(spec) = parse_soul_markdown(&name, &raw, source) {
            out.insert(spec.name.clone(), spec);
        }
    }
}

/// Parses a `soul.md` file with optional `---` frontmatter (`label`, `tagline`, `triggers`, `effort`, `risk`).
pub fn parse_soul_markdown(name: &str, raw: &str, source: &str) -> Option<SoulSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut label = title_case(name);
    let mut tagline = String::new();
    let mut triggers: Vec<String> = Vec::new();
    let mut effort: Option<String> = None;
    let mut risk = SoulRisk::Balanced;
    let body;

    if let Some(rest) = trimmed.strip_prefix("---") {
        if let Some(end_idx) = rest.find("\n---") {
            let fm = &rest[..end_idx];
            body = rest[end_idx + 4..].trim();
            for line in fm.lines() {
                let line = line.trim();
                let Some((k, v)) = line.split_once(':') else {
                    continue;
                };
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().trim_matches('"').trim_matches('\'');
                match key.as_str() {
                    "label" if !val.is_empty() => label = val.to_owned(),
                    "tagline" => tagline = val.to_owned(),
                    "effort" if !val.is_empty() => effort = Some(val.to_ascii_lowercase()),
                    "risk" => {
                        risk = match val.to_ascii_lowercase().as_str() {
                            "conservative" | "safe" => SoulRisk::Conservative,
                            "bold" | "high" => SoulRisk::Bold,
                            _ => SoulRisk::Balanced,
                        };
                    }
                    "triggers" => {
                        let inner = val.trim_start_matches('[').trim_end_matches(']');
                        triggers = inner
                            .split(',')
                            .map(|item| item.trim().trim_matches('"').trim_matches('\''))
                            .filter(|item| !item.is_empty())
                            .map(str::to_owned)
                            .collect();
                    }
                    _ => {}
                }
            }
        } else {
            body = trimmed;
        }
    } else {
        body = trimmed;
    }

    if body.is_empty() {
        return None;
    }
    if tagline.is_empty() {
        tagline = body.lines().next().unwrap_or_default().trim().to_owned();
    }
    Some(SoulSpec {
        name: name.to_owned(),
        label,
        tagline,
        triggers,
        effort,
        risk,
        source: source.to_owned(),
        instructions: body.to_owned(),
    })
}

/// Editable soul specification used by `dingo souls create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoulDraft {
    pub name: String,
    pub label: Option<String>,
    pub tagline: String,
    pub triggers: Vec<String>,
    pub effort: Option<String>,
    pub risk: SoulRisk,
    pub instructions: String,
}

/// Renders a canonical soul markdown document from a [`SoulDraft`].
pub fn render_soul_markdown(draft: &SoulDraft) -> String {
    let name = draft.name.trim().to_ascii_lowercase();
    let label = draft
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| title_case(&name));
    let tagline = draft.tagline.trim().replace('\n', " ");
    let triggers: Vec<String> = draft
        .triggers
        .iter()
        .map(|t| t.trim().replace('"', "'"))
        .filter(|t| !t.is_empty())
        .fold(Vec::new(), |mut acc, trigger| {
            if !acc.iter().any(|existing| existing == &trigger) {
                acc.push(trigger);
            }
            acc
        })
        .into_iter()
        .map(|t| format!("\"{t}\""))
        .collect();
    let instructions = draft.instructions.trim();
    let instructions = if instructions.is_empty() {
        format!("Act in the {label} soul style.")
    } else {
        instructions.to_owned()
    };
    let tagline = if tagline.is_empty() {
        instructions
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    } else {
        tagline
    };

    let mut doc = String::from("---\n");
    doc.push_str(&format!("label: {label}\n"));
    doc.push_str(&format!("tagline: {tagline}\n"));
    doc.push_str(&format!("triggers: [{}]\n", triggers.join(", ")));
    if let Some(effort) = draft
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        doc.push_str(&format!("effort: {}\n", effort.to_ascii_lowercase()));
    }
    doc.push_str(&format!("risk: {}\n", draft.risk.as_str()));
    doc.push_str("---\n\n");
    doc.push_str(&instructions);
    doc.push('\n');
    doc
}

/// Creates or overwrites a soul markdown definition in `<project_dir>/.dingo/souls/<name>.md`
/// or `$HOME/.dingo/souls/<name>.md` when `global == true`.
pub fn create_soul(
    project_dir: &Path,
    global: bool,
    draft: &SoulDraft,
) -> Result<PathBuf, ConfigError> {
    let home = user_home_dir();
    create_soul_with(project_dir, home.as_deref(), global, draft)
}

/// Same as [`create_soul`] with an explicit home directory for deterministic testing.
pub fn create_soul_with(
    project_dir: &Path,
    user_home: Option<&Path>,
    global: bool,
    draft: &SoulDraft,
) -> Result<PathBuf, ConfigError> {
    let normalized = draft.name.trim().to_ascii_lowercase();
    if validate_role_name(&normalized).is_err() {
        return Err(ConfigError::InvalidSoulName(draft.name.clone()));
    }
    let souls_dir = if global {
        user_home
            .ok_or(ConfigError::MissingHomeDir)?
            .join(".dingo")
            .join("souls")
    } else {
        project_dir.join(".dingo").join("souls")
    };
    fs::create_dir_all(&souls_dir)?;
    let mut normalized_draft = draft.clone();
    normalized_draft.name = normalized.clone();
    let path = souls_dir.join(format!("{normalized}.md"));
    crate::sandbox::write_file(&path, render_soul_markdown(&normalized_draft))?;
    Ok(path)
}

/// Resolves a soul by name (built-in or project/global markdown), returning a clear error
/// listing available souls when missing.
pub fn resolve_soul(project_root: &Path, name: &str) -> Result<SoulSpec, String> {
    resolve_soul_with(project_root, user_home_dir().as_deref(), name)
}

/// Same as [`resolve_soul`] with an explicit home directory for deterministic testing.
pub fn resolve_soul_with(
    project_root: &Path,
    user_home: Option<&Path>,
    name: &str,
) -> Result<SoulSpec, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("soul name must not be empty".to_owned());
    }
    let normalized = trimmed.to_ascii_lowercase();
    if validate_role_name(&normalized).is_err() {
        return Err(format!(
            "invalid soul name '{trimmed}': use ASCII letters, digits, '-' or '_'"
        ));
    }
    let souls = discover_souls_with(project_root, user_home);
    if let Some(soul) = souls.iter().find(|soul| soul.name == normalized) {
        return Ok(soul.clone());
    }
    let available: Vec<&str> = souls.iter().map(|soul| soul.name.as_str()).collect();
    Err(format!(
        "soul '{trimmed}' not found; available souls: {}",
        if available.is_empty() {
            "(none)".to_owned()
        } else {
            available.join(", ")
        }
    ))
}

/// Picks an explicit soul over a role's default soul and resolves it.
pub fn resolve_soul_selection_with(
    project_root: &Path,
    user_home: Option<&Path>,
    explicit: Option<&str>,
    default_soul: Option<&str>,
) -> Result<Option<SoulSpec>, String> {
    let selected = explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| default_soul.map(str::trim).filter(|s| !s.is_empty()));
    match selected {
        Some(name) => resolve_soul_with(project_root, user_home, name).map(Some),
        None => Ok(None),
    }
}

/// Picks an explicit soul over a role's default soul and resolves it.
pub fn resolve_soul_selection(
    project_root: &Path,
    explicit: Option<&str>,
    default_soul: Option<&str>,
) -> Result<Option<SoulSpec>, String> {
    resolve_soul_selection_with(
        project_root,
        user_home_dir().as_deref(),
        explicit,
        default_soul,
    )
}

/// Prepends the rendered soul block ahead of the role/run instructions so soul content
/// reaches the child run's system prompt.
pub fn apply_soul_to_instructions(base: Option<String>, soul: Option<&SoulSpec>) -> Option<String> {
    match soul {
        None => base,
        Some(soul) => {
            let block = render_soul_block(soul);
            match base
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                Some(base) => Some(format!("{block}\n\n{base}")),
                None => Some(block),
            }
        }
    }
}

fn title_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// Finds the first soul whose trigger phrase appears in `prompt` as whole words
/// (case-insensitive). The web UI follows the same rule in `resolveActiveSoul`.
/// Longer triggers are checked first so specific phrases win over shorter ones.
pub fn match_soul_in_prompt(souls: &[SoulSpec], prompt: &str) -> Option<SoulMatch> {
    let lower = prompt.to_lowercase();
    let mut best: Option<(usize, &SoulSpec, &str)> = None;
    for soul in souls {
        for trigger in &soul.triggers {
            let t_lower = trigger.trim().to_lowercase();
            if t_lower.is_empty() {
                continue;
            }
            if contains_words(&lower, &t_lower) {
                let len = t_lower.len();
                if best.map_or(true, |(best_len, _, _)| len > best_len) {
                    best = Some((len, soul, trigger.as_str()));
                }
            }
        }
    }
    best.map(|(_, soul, trigger)| SoulMatch {
        soul: soul.clone(),
        matched_trigger: trigger.to_owned(),
    })
}

/// Formats a soul into a clean instruction header injected ahead of a user prompt.
pub fn render_soul_block(soul: &SoulSpec) -> String {
    format!(
        "[SOUL: {} ({})]\n{}\n[/SOUL]",
        soul.label, soul.name, soul.instructions
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use uuid::Uuid;

    #[test]
    fn create_soul_writes_project_markdown_and_round_trips() {
        let dir = env::temp_dir().join(format!("dingo-soul-create-{}", Uuid::new_v4()));
        let home = env::temp_dir().join(format!("dingo-soul-home-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        let draft = SoulDraft {
            name: "Visual-Designer".into(),
            label: Some("Visual Designer".into()),
            tagline: "Pixel-tight UI with disciplined spacing".into(),
            triggers: vec!["ui polish".into(), "tasarım cila".into()],
            effort: Some("medium".into()),
            risk: SoulRisk::Bold,
            instructions: "Inspect the real UI and polish layout, typography, and contrast.".into(),
        };
        let path = create_soul_with(&dir, Some(&home), false, &draft).expect("create soul");
        assert_eq!(path, dir.join(".dingo/souls/visual-designer.md"));
        let raw = fs::read_to_string(&path).expect("read soul markdown");
        assert!(raw.contains("label: Visual Designer"));
        assert!(raw.contains("triggers: [\"ui polish\", \"tasarım cila\"]"));
        assert!(raw.contains("risk: bold"));

        let souls = discover_souls_with(&dir, Some(&home));
        let soul = souls
            .iter()
            .find(|soul| soul.name == "visual-designer")
            .expect("created soul discovered");
        assert_eq!(soul.source, "project");
        assert_eq!(soul.label, "Visual Designer");
        assert_eq!(soul.effort.as_deref(), Some("medium"));
        assert_eq!(soul.risk, SoulRisk::Bold);
        assert_eq!(
            soul.triggers,
            vec!["ui polish".to_owned(), "tasarım cila".to_owned()]
        );
        assert!(soul.instructions.contains("polish layout"));

        let resolved =
            resolve_soul_selection_with(&dir, Some(&home), Some("visual-designer"), None)
                .expect("resolve explicit soul")
                .expect("soul present");
        assert_eq!(resolved.name, "visual-designer");

        let defaulted =
            resolve_soul_selection_with(&dir, Some(&home), None, Some("visual-designer"))
                .expect("resolve default soul")
                .expect("soul present");
        assert_eq!(defaulted.name, "visual-designer");

        let err = resolve_soul_with(&dir, Some(&home), "missing-soul")
            .expect_err("missing soul must fail");
        assert!(err.contains("soul 'missing-soul' not found"));
        assert!(err.contains("available souls"));

        let combined =
            apply_soul_to_instructions(Some("Role instructions.".to_owned()), Some(&resolved))
                .expect("combined instructions");
        let soul_pos = combined.find("[SOUL: Visual Designer (visual-designer)]");
        let role_pos = combined.find("Role instructions.");
        assert!(soul_pos.is_some());
        assert!(role_pos.is_some());
        assert!(soul_pos < role_pos);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn builtin_souls_cover_five_distinct_personas() {
        let souls = builtin_souls();
        assert_eq!(souls.len(), 5);
        let names: Vec<&str> = souls.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"sprinter"));
        assert!(names.contains(&"deepdiver"));
        assert!(names.contains(&"literal"));
        assert!(names.contains(&"mentor"));
        assert!(names.contains(&"bold"));
    }

    #[test]
    fn match_soul_in_prompt_matches_turkish_and_english_triggers() {
        let souls = builtin_souls();
        let m1 = match_soul_in_prompt(&souls, "Şu işi hemen yap lütfen").expect("sprinter");
        assert_eq!(m1.soul.name, "sprinter");

        let m2 =
            match_soul_in_prompt(&souls, "Bu hatayı derinlemesine araştır").expect("deepdiver");
        assert_eq!(m2.soul.name, "deepdiver");

        let m3 = match_soul_in_prompt(&souls, "Bu modülü baştan yap").expect("bold");
        assert_eq!(m3.soul.name, "bold");
        assert_eq!(m3.soul.risk, SoulRisk::Bold);

        assert!(match_soul_in_prompt(&souls, "Merhaba nasılsın").is_none());
    }

    #[test]
    fn ordinary_words_do_not_pick_a_persona() {
        let souls = builtin_souls();
        for prompt in [
            "Make the search faster",
            "The fast path is broken",
            "Show exactly one row",
            "The exact error is below",
            "It literally crashes",
            "Build the image FROM scratch",
            "The redesign is merged, update the docs",
            "Revert the quick fix from yesterday",
            "Hızlıca açılmıyor",
            "Do it as teach mentions",
        ] {
            let hit = match_soul_in_prompt(&souls, prompt).map(|m| m.matched_trigger);
            assert_eq!(hit, None, "{prompt}");
        }
        for (prompt, name) in [
            ("Teach me how the store works", "mentor"),
            ("Rewrite it from scratch.", "bold"),
            ("just a quick fix, please", "sprinter"),
        ] {
            let hit = match_soul_in_prompt(&souls, prompt).expect(prompt);
            assert_eq!(hit.soul.name, name);
        }
    }

    #[test]
    fn project_soul_markdown_overrides_builtin_and_parses_frontmatter() {
        let dir = env::temp_dir().join(format!("dingo-souls-test-{}", Uuid::new_v4()));
        let souls_dir = dir.join(".dingo").join("souls");
        fs::create_dir_all(&souls_dir).unwrap();
        fs::write(
            souls_dir.join("sprinter.md"),
            "---\nlabel: Turbo Sprinter\ntagline: Ultra-short diffs\ntriggers: [\"acilen\", \"ship now\"]\neffort: low\nrisk: conservative\n---\nShip the smallest safe change and run tests.\n",
        )
        .unwrap();

        let discovered = discover_souls_with(&dir, None);
        let sprinter = discovered
            .iter()
            .find(|s| s.name == "sprinter")
            .expect("sprinter override");
        assert_eq!(sprinter.source, "project");
        assert_eq!(sprinter.label, "Turbo Sprinter");
        assert_eq!(sprinter.triggers, vec!["acilen", "ship now"]);
        assert!(render_soul_block(sprinter).contains("[SOUL: Turbo Sprinter (sprinter)]"));

        let _ = fs::remove_dir_all(&dir);
    }
}
