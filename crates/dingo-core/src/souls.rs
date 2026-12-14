//! Persona (`soul.md`) definitions, discovery, prompt trigger matching, and prompt injection.
//!
//! Roles define *permissions and tools* (`worker`, `reviewer`, `planner`).
//! Souls define *working style, risk appetite, depth, and communication tone*
//! (for example `sprinter`, `deepdiver`, `literal`, `mentor`, `bold`).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::{user_home_dir, validate_role_name};

/// Risk profile of a persona; even `Bold` stays inside Dingo's sandbox and verify gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoulRisk {
    Conservative,
    Balanced,
    Bold,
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
pub fn builtin_souls() -> Vec<SoulSpec> {
    vec![
        SoulSpec {
            name: "sprinter".into(),
            label: "Sprinter".into(),
            tagline: "Minimal diff, fast execution, zero side-quests".into(),
            triggers: vec![
                "hemen yap".into(),
                "hızlıca".into(),
                "hizlica".into(),
                "çabuk".into(),
                "cabuk".into(),
                "quick fix".into(),
                "fast".into(),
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
                "derinlemesine".into(),
                "kök neden".into(),
                "kok neden".into(),
                "iyice araştır".into(),
                "iyice arastir".into(),
                "deep dive".into(),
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
                "sadece bunu".into(),
                "ekleme çıkarma yok".into(),
                "exact".into(),
                "literally".into(),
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
                "anlatarak".into(),
                "öğret".into(),
                "ogret".into(),
                "nedenini açıkla".into(),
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
                "from scratch".into(),
                "redesign".into(),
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
        let Ok(raw) = fs::read_to_string(&path) else {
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

fn title_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// Finds the first soul whose trigger phrase appears in `prompt` (case-insensitive).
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
            if lower.contains(&t_lower) {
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
        let m1 = match_soul_in_prompt(&souls, "Şu işi hemen yapalım lütfen").expect("sprinter");
        assert_eq!(m1.soul.name, "sprinter");

        let m2 =
            match_soul_in_prompt(&souls, "Bu hatayı derinlemesine araştır").expect("deepdiver");
        assert_eq!(m2.soul.name, "deepdiver");

        let m3 = match_soul_in_prompt(&souls, "Bu modülü baştan yapıyoruz").expect("bold");
        assert_eq!(m3.soul.name, "bold");
        assert_eq!(m3.soul.risk, SoulRisk::Bold);

        assert!(match_soul_in_prompt(&souls, "Merhaba nasılsın").is_none());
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
