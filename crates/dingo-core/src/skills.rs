//! `SKILL.md` discovery, precedence resolution, and compact prompt catalog formatting.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cli_settings::repo_root_of;
use crate::config::{strip_markdown_frontmatter, ProjectConfig};

/// Per-project skill selection persisted in `data_dir/project-skills.json` (and optionally
/// seeded from `.dingo/config.toml` under `[skills]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SkillPreferences {
    /// Ordered list of skill names highlighted at the top of the system prompt.
    pub pinned: Vec<String>,
    /// Skill names hidden from the system prompt catalog for this project.
    pub disabled: Vec<String>,
}

impl SkillPreferences {
    /// Normalizes lists: trims, deduplicates case-insensitively preserving order, and ensures
    /// a skill cannot be both pinned and disabled (`disabled` yields to explicit `pinned`).
    pub fn normalized(&self) -> Self {
        let mut pinned = Vec::new();
        let mut seen_pinned = HashSet::new();
        for name in &self.pinned {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen_pinned.insert(key) {
                pinned.push(trimmed.to_owned());
            }
        }

        let mut disabled = Vec::new();
        let mut seen_disabled = HashSet::new();
        for name in &self.disabled {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if !seen_pinned.contains(&key) && seen_disabled.insert(key) {
                disabled.push(trimmed.to_owned());
            }
        }

        Self { pinned, disabled }
    }
}

fn project_skills_path(data_dir: &Path) -> PathBuf {
    data_dir.join("project-skills.json")
}

fn project_key(project_root: &Path) -> String {
    fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .display()
        .to_string()
}

/// Loads effective skill preferences for `project_root`.
///
/// Precedence: saved per-project selection in `data_dir/project-skills.json` wins when present;
/// otherwise falls back to `[skills]` in `<project_root>/.dingo/config.toml`.
pub fn load_project_skill_preferences(
    data_dir: Option<&Path>,
    project_root: &Path,
) -> SkillPreferences {
    if let Some(dir) = data_dir {
        if let Ok(raw) = crate::sandbox::read_text(project_skills_path(dir)) {
            if let Ok(map) = serde_json::from_str::<BTreeMap<String, SkillPreferences>>(&raw) {
                let canonical = project_key(project_root);
                let raw_key = project_root.display().to_string();
                if let Some(prefs) = map.get(&canonical).or_else(|| map.get(&raw_key)) {
                    return prefs.normalized();
                }
            }
        }
    }

    if let Ok(Some(cfg)) = ProjectConfig::load_from_dir(project_root) {
        return SkillPreferences {
            pinned: cfg.skills.pinned,
            disabled: cfg.skills.disabled,
        }
        .normalized();
    }

    SkillPreferences::default()
}

/// Persists per-project skill preferences atomically under `data_dir/project-skills.json`
/// without modifying files inside the repository checkout.
pub fn save_project_skill_preferences(
    data_dir: &Path,
    project_root: &Path,
    prefs: &SkillPreferences,
) -> std::io::Result<()> {
    let path = project_skills_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut map: BTreeMap<String, SkillPreferences> = crate::sandbox::read_text(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let normalized = prefs.normalized();
    let key = project_key(project_root);
    map.insert(key, normalized);
    let json = serde_json::to_string_pretty(&map)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4()));
    crate::sandbox::write_file(&tmp, json)?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Returns `"project"` when `skill_path` resides in the repository of `project_root`, otherwise
/// `"global"`.
pub fn skill_scope(skill_path: &Path, project_root: &Path) -> &'static str {
    let repo = repo_root_of(project_root);
    let canonical_project = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let canonical_skill = fs::canonicalize(skill_path).unwrap_or_else(|_| skill_path.to_path_buf());
    if skill_path.starts_with(repo) || canonical_skill.starts_with(&canonical_project) {
        "project"
    } else {
        "global"
    }
}

/// Resolves pack/source group names for discovered skills using the current user's `$HOME`.
///
/// Keys in the returned map are lowercased `SkillSummary.name` values.
pub fn resolve_skill_groups(
    skills: &[SkillSummary],
    project_root: &Path,
) -> HashMap<String, String> {
    let home = crate::config::user_home_dir();
    resolve_skill_groups_with(skills, project_root, home.as_deref())
}

/// Resolves pack/source group names for discovered skills using an explicit `home_dir`.
///
/// Detection order for global skills:
/// 1. Symlink target (e.g. `open-pstack/pstack/skills/<name>` -> `"pstack"`, Claude plugin cache).
/// 2. `~/.agents/.skill-lock.json` (`skills.<name>.source`).
/// 3. `~/.claude/.skill-manifests/*.txt` (file stem as pack name).
/// 4. `~/.claude/plugins/installed_plugins.json` (multi-skill plugins walking `skills/**/SKILL.md`).
/// 5. Prefix family fallback (`<prefix>-*`) when 4+ ungrouped global skills share a hyphenated prefix.
pub fn resolve_skill_groups_with(
    skills: &[SkillSummary],
    project_root: &Path,
    home_dir: Option<&Path>,
) -> HashMap<String, String> {
    let lock_map = home_dir.map(load_skill_lock_groups).unwrap_or_default();
    let manifest_map = home_dir
        .map(load_claude_manifest_groups)
        .unwrap_or_default();
    let plugin_map = home_dir.map(load_claude_plugin_groups).unwrap_or_default();

    let mut groups: HashMap<String, String> = HashMap::new();
    let mut ungrouped_global: Vec<String> = Vec::new();

    for skill in skills {
        if skill_scope(&skill.path, project_root) == "project" {
            continue;
        }
        let name_key = skill.name.to_ascii_lowercase();
        let dir_key = skill
            .path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase);

        let group = skill
            .path
            .parent()
            .and_then(group_from_symlink)
            .or_else(|| lookup_group_key(&lock_map, &name_key, dir_key.as_deref()))
            .or_else(|| lookup_group_key(&manifest_map, &name_key, dir_key.as_deref()))
            .or_else(|| lookup_group_key(&plugin_map, &name_key, dir_key.as_deref()));

        if let Some(pack) = group {
            groups.insert(name_key, pack);
        } else {
            ungrouped_global.push(name_key);
        }
    }

    const MIN_PREFIX_FAMILY_LEN: usize = 3;
    const MIN_PREFIX_FAMILY_SIZE: usize = 4;

    let mut by_prefix: HashMap<String, Vec<String>> = HashMap::new();
    for key in ungrouped_global {
        if let Some((prefix, rest)) = key.split_once('-') {
            if prefix.len() >= MIN_PREFIX_FAMILY_LEN && !rest.is_empty() {
                by_prefix.entry(prefix.to_owned()).or_default().push(key);
            }
        }
    }
    for (prefix, members) in by_prefix {
        if members.len() >= MIN_PREFIX_FAMILY_SIZE {
            let label = format!("{prefix}-*");
            for member in members {
                groups.insert(member, label.clone());
            }
        }
    }

    groups
}

fn lookup_group_key(
    map: &HashMap<String, String>,
    name_key: &str,
    dir_key: Option<&str>,
) -> Option<String> {
    map.get(name_key)
        .or_else(|| dir_key.and_then(|k| map.get(k)))
        .cloned()
}

fn group_from_symlink(skill_dir: &Path) -> Option<String> {
    let target = fs::read_link(skill_dir).ok()?;
    let target_str = target.to_string_lossy().replace('\\', "/");
    if target_str.contains("/open-pstack/pstack/skills/")
        || target_str.starts_with("open-pstack/pstack/skills/")
    {
        return Some("pstack".to_owned());
    }
    if let Some((_, after_cache)) = target_str.split_once("/.claude/plugins/cache/") {
        let mut parts = after_cache.split('/').filter(|s| !s.is_empty());
        let _marketplace = parts.next()?;
        let plugin = parts.next()?;
        return Some(plugin.to_owned());
    }
    None
}

fn load_skill_lock_groups(home_dir: &Path) -> HashMap<String, String> {
    let path = home_dir.join(".agents").join(".skill-lock.json");
    let Ok(raw) = crate::sandbox::read_text(path) else {
        return HashMap::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return HashMap::new();
    };
    let Some(skills_obj) = val.get("skills").and_then(|v| v.as_object()) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (name, meta) in skills_obj {
        if let Some(source) = meta
            .get("source")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(name.to_ascii_lowercase(), source.to_owned());
        }
    }
    out
}

fn load_claude_manifest_groups(home_dir: &Path) -> HashMap<String, String> {
    let dir = home_dir.join(".claude").join(".skill-manifests");
    let Ok(entries) = fs::read_dir(dir) else {
        return HashMap::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("txt"))
        .collect();
    files.sort();

    let mut out = HashMap::new();
    for file in files {
        let Some(pack) = file
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Ok(raw) = crate::sandbox::read_text(&file) else {
            continue;
        };
        for line in raw.lines() {
            let trimmed = line.trim().trim_end_matches('/');
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
            if !name.is_empty() {
                out.insert(name.to_ascii_lowercase(), pack.to_owned());
            }
        }
    }
    out
}

fn load_claude_plugin_groups(home_dir: &Path) -> HashMap<String, String> {
    let path = home_dir
        .join(".claude")
        .join("plugins")
        .join("installed_plugins.json");
    let Ok(raw) = crate::sandbox::read_text(path) else {
        return HashMap::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return HashMap::new();
    };
    let Some(plugins) = val.get("plugins").and_then(|v| v.as_object()) else {
        return HashMap::new();
    };

    let mut keys: Vec<&String> = plugins.keys().collect();
    keys.sort();

    let mut out = HashMap::new();
    for plugin_key in keys {
        let plugin_name = plugin_key.split('@').next().unwrap_or(plugin_key).trim();
        if plugin_name.is_empty() {
            continue;
        }
        let Some(entries) = plugins.get(plugin_key).and_then(|v| v.as_array()) else {
            continue;
        };
        let mut names = HashSet::new();
        let mut distinct_skills = 0usize;
        for entry in entries {
            let Some(install_path) = entry.get("installPath").and_then(|v| v.as_str()) else {
                continue;
            };
            let skills_dir = Path::new(install_path).join("skills");
            if skills_dir.is_dir() {
                distinct_skills += collect_skill_names_bounded(&skills_dir, 3, &mut names);
            }
        }
        if distinct_skills >= 2 {
            for skill_name in names {
                out.entry(skill_name)
                    .or_insert_with(|| plugin_name.to_owned());
            }
        }
    }
    out
}

fn collect_skill_names_bounded(dir: &Path, depth_left: usize, out: &mut HashSet<String>) -> usize {
    if depth_left == 0 {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if skill_md.is_file() {
            count += 1;
            if let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) {
                out.insert(dir_name.to_ascii_lowercase());
            }
            if let Ok(raw) = crate::sandbox::read_text(&skill_md) {
                if let (Some(fm_name), _) = parse_frontmatter_fields(&raw) {
                    let trimmed = fm_name.trim();
                    if !trimmed.is_empty() {
                        out.insert(trimmed.to_ascii_lowercase());
                    }
                }
            }
        } else {
            count += collect_skill_names_bounded(&path, depth_left - 1, out);
        }
    }
    count
}

fn truncate_single_line_desc(raw: &str, max_chars: usize) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let short: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Formats the system-prompt skill sections with pinned project skills highlighted first,
/// then the project's own ones, and disabled skills omitted. For a vendor CLI that starts
/// without the repository's settings this list is the only way to the project's skills, so it
/// names their paths relative to `exec_dir`: that may be a worktree, a copy of the whole
/// repository, and reading outside of it can take an approval.
pub fn format_prioritized_skills_prompt(
    skills: &[SkillSummary],
    prefs: &SkillPreferences,
    project_root: &Path,
    exec_dir: &Path,
) -> String {
    const MAX_OTHER: usize = 12;
    const MAX_OWN: usize = 50;
    let repo = repo_root_of(project_root);
    let start = if crate::config::same_file(project_root, exec_dir) {
        project_root
    } else {
        repo
    };
    let (mut skills, others): (Vec<_>, Vec<_>) = skills
        .iter()
        .cloned()
        .partition(|skill| skill.path.starts_with(repo));
    let max_listed = skills.len().min(MAX_OWN) + MAX_OTHER;
    for skill in &mut skills {
        let up = start.ancestors().enumerate();
        let rel = up.filter_map(|(up, dir)| Some((up, skill.path.strip_prefix(dir).ok()?)));
        if let Some((up, rel)) = rel.min_by_key(|(up, _)| *up) {
            skill.path = Path::new(&"../".repeat(up)).join(rel);
        }
    }
    skills.extend(others);
    let norm = prefs.normalized();
    let disabled_keys: HashSet<String> = norm
        .disabled
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let by_key: BTreeMap<String, &SkillSummary> = skills
        .iter()
        .filter(|s| !disabled_keys.contains(&s.name.to_ascii_lowercase()))
        .map(|s| (s.name.to_ascii_lowercase(), s))
        .collect();

    let mut pinned_skills: Vec<&SkillSummary> = Vec::new();
    let mut pinned_keys: HashSet<String> = HashSet::new();
    for name in &norm.pinned {
        let key = name.to_ascii_lowercase();
        if let Some(skill) = by_key.get(&key) {
            if pinned_keys.insert(key) {
                pinned_skills.push(*skill);
            }
        }
    }

    let other_skills: Vec<SkillSummary> = skills
        .iter()
        .filter(|s| {
            let key = s.name.to_ascii_lowercase();
            !disabled_keys.contains(&key) && !pinned_keys.contains(&key)
        })
        .cloned()
        .collect();

    let mut out = String::new();
    if !pinned_skills.is_empty() {
        out.push_str(
            "Priority skills for this project (prefer and apply these via `load_skill` or by reading their SKILL.md when relevant):\n",
        );
        for skill in &pinned_skills {
            let desc = truncate_single_line_desc(&skill.description, 120);
            if desc.is_empty() {
                let _ = writeln!(out, "- {} (path: {})", skill.name, skill.path.display());
            } else {
                let _ = writeln!(
                    out,
                    "- {}: {desc} (path: {})",
                    skill.name,
                    skill.path.display()
                );
            }
        }
    }

    let catalog = format_skills_catalog(&other_skills, max_listed);
    if !catalog.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        if pinned_skills.is_empty() {
            out.push_str(
                "Available skills (use `load_skill` or read the SKILL.md when relevant):\n",
            );
        } else {
            out.push_str(
                "Other available skills (use `load_skill` or read the SKILL.md when relevant):\n",
            );
        }
        out.push_str(&catalog);
    }

    out
}

/// The skills switched off for `project_root`, by every name a CLI may know them by: the one in
/// the settings, the skill's own and its folder's.
pub(crate) fn switched_off_skills(data_dir: Option<&Path>, project_root: &Path) -> Vec<String> {
    let off = load_project_skill_preferences(data_dir, project_root).disabled;
    if off.is_empty() {
        return off;
    }
    let is_off = |name: &str| off.iter().any(|o| o.eq_ignore_ascii_case(name));
    let mut names: std::collections::BTreeSet<String> = off.iter().cloned().collect();
    for skill in discover_skills(project_root) {
        if is_off(&skill.name) {
            let folder = skill.path.parent().and_then(Path::file_name);
            names.extend(folder.map(|name| name.to_string_lossy().into_owned()));
            names.insert(skill.name);
        }
    }
    names.into_iter().collect()
}

/// Lightweight metadata for a discovered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

/// Full parsed skill definition including stripped markdown instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub body: String,
}

/// Discovers `SKILL.md` files across user and repository locations in ascending priority.
pub fn discover_skills(project_root: &Path) -> Vec<SkillSummary> {
    let home = crate::config::user_home_dir();
    discover_skills_with(project_root, home.as_deref())
}

/// Discovers skills using an explicit `home_dir` (for deterministic testing).
pub fn discover_skills_with(project_root: &Path, home_dir: Option<&Path>) -> Vec<SkillSummary> {
    let mut by_key: BTreeMap<String, SkillSummary> = BTreeMap::new();

    for root in skill_search_roots(project_root, home_dir) {
        if !root.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };

        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();

        for dir in dirs {
            let skill_file = dir.join("SKILL.md");
            if !skill_file.is_file() {
                continue;
            }
            if let Some(skill) = parse_skill_file(&skill_file) {
                let key = skill.name.to_ascii_lowercase();
                by_key.insert(
                    key,
                    SkillSummary {
                        name: skill.name,
                        description: skill.description,
                        path: skill.path,
                    },
                );
            }
        }
    }

    let mut list: Vec<SkillSummary> = by_key.into_values().collect();
    list.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    list
}

/// Loads the highest-priority skill matching `name` (case-insensitive).
pub fn load_skill(project_root: &Path, name: &str) -> Option<Skill> {
    let home = crate::config::user_home_dir();
    load_skill_with(project_root, home.as_deref(), name)
}

/// Loads a skill by name using an explicit `home_dir`.
pub fn load_skill_with(project_root: &Path, home_dir: Option<&Path>, name: &str) -> Option<Skill> {
    let target = name.trim().to_ascii_lowercase();
    if target.is_empty() {
        return None;
    }

    let summary = discover_skills_with(project_root, home_dir)
        .into_iter()
        .find(|s| s.name.to_ascii_lowercase() == target)?;

    parse_skill_file(&summary.path)
}

/// Formats a compact, cache-friendly bullet list of skills (capped to `max_items`).
pub fn format_skills_catalog(skills: &[SkillSummary], max_items: usize) -> String {
    const MAX_DESC_CHARS: usize = 72;
    if skills.is_empty() || max_items == 0 {
        return String::new();
    }

    let mut out = String::new();
    let shown = skills.len().min(max_items);
    for skill in &skills[..shown] {
        let desc = truncate_single_line_desc(&skill.description, MAX_DESC_CHARS);
        let path = skill.path.display();
        if desc.is_empty() {
            let _ = writeln!(out, "- {} (path: {path})", skill.name);
        } else {
            let _ = writeln!(out, "- {}: {desc} (path: {path})", skill.name);
        }
    }
    if skills.len() > max_items {
        let _ = writeln!(
            out,
            "- ... ({} more skills available via load_skill)",
            skills.len() - max_items
        );
    }
    out
}

/// The folders of a project that may have a `skills` folder, in ascending priority.
pub(crate) const PROJECT_FOLDERS: [&str; 4] = [".agents", ".claude", ".opencode", ".dingo"];

fn skill_search_roots(project_root: &Path, home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_dir {
        roots.push(home.join(".agents").join("skills"));
        roots.push(home.join(".claude").join("skills"));
        roots.push(home.join(".dingo").join("skills"));
    }
    let repo = repo_root_of(project_root);
    let dirs = project_root
        .ancestors()
        .take_while(|dir| dir.starts_with(repo));
    for dir in dirs.collect::<Vec<_>>().into_iter().rev() {
        for folder in PROJECT_FOLDERS {
            roots.push(dir.join(folder).join("skills"));
        }
    }
    roots
}

fn parse_skill_file(path: &Path) -> Option<Skill> {
    let raw = crate::sandbox::read_text(path).ok()?;
    let fallback_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();

    let (fm_name, fm_desc) = parse_frontmatter_fields(&raw);
    let name = fm_name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_name);

    if name.is_empty() {
        return None;
    }

    let (description_clean, _) =
        crate::security::strip_invisible_unicode(fm_desc.as_deref().unwrap_or_default());
    let description = description_clean.trim().to_owned();
    let (body_clean, _) =
        crate::security::strip_invisible_unicode(strip_markdown_frontmatter(&raw));
    let body = body_clean.trim().to_owned();
    let (name_clean, _) = crate::security::strip_invisible_unicode(&name);
    let name = name_clean.trim().to_owned();
    if name.is_empty() {
        return None;
    }

    Some(Skill {
        name,
        description,
        path: path.to_path_buf(),
        body,
    })
}

fn parse_frontmatter_fields(input: &str) -> (Option<String>, Option<String>) {
    let normalized = input.strip_prefix('\u{feff}').unwrap_or(input);
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| normalized.strip_prefix("---\r\n"))
    else {
        return (None, None);
    };

    let Some(end_idx) = rest.find("\n---") else {
        return (None, None);
    };

    let yaml = &rest[..end_idx];
    let mut name = None;
    let mut description = None;

    for line in yaml.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("name:") {
            name = Some(unquote(val.trim()));
        } else if let Some(val) = trimmed.strip_prefix("description:") {
            description = Some(unquote(val.trim()));
        }
    }

    (name, description)
}

/// Strips YAML scalar quotes and resolves their escapes: `''` inside single
/// quotes, `\"`, `\\`, `\n` and `\t` inside double quotes.
fn unquote(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    if !(s.len() >= 2 && s.starts_with('"') && s.ends_with('"')) {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut chars = s[1..s.len() - 1].chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn frontmatter_unescapes_quoted_yaml_scalars() {
        let (name, description) = parse_frontmatter_fields(
            "---\nname: 'it''s'\ndescription: \"Use for \\\"automate me\\\" and C:\\\\tmp\"\n---\nbody",
        );
        assert_eq!(name.as_deref(), Some("it's"));
        assert_eq!(
            description.as_deref(),
            Some("Use for \"automate me\" and C:\\tmp")
        );
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn project_skill_preferences_roundtrip_and_prioritize_prompt() {
        let data = TempDirGuard::new("dingo-skill-data");
        let proj = TempDirGuard::new("dingo-skill-proj-pref");

        let skills = vec![
            SkillSummary {
                name: "alpha".into(),
                description: "First alphabetical".into(),
                path: PathBuf::from("/global/alpha/SKILL.md"),
            },
            SkillSummary {
                name: "impeccable".into(),
                description: "Design craft".into(),
                path: PathBuf::from("/global/impeccable/SKILL.md"),
            },
            SkillSummary {
                name: "poteto-mode".into(),
                description: "Playbook runner".into(),
                path: PathBuf::from("/global/poteto-mode/SKILL.md"),
            },
        ];

        let prefs = SkillPreferences {
            pinned: vec!["poteto-mode".into(), "impeccable".into()],
            disabled: vec!["alpha".into()],
        };
        save_project_skill_preferences(&data.0, &proj.0, &prefs).expect("save prefs");
        let loaded = load_project_skill_preferences(Some(&data.0), &proj.0);
        assert_eq!(loaded, prefs);

        let renamed = proj.0.join(".dingo/skills/alpha-folder");
        fs::create_dir_all(&renamed).expect("mkdir alpha-folder");
        fs::write(
            renamed.join("SKILL.md"),
            "---\nname: Alpha\ndescription: d\n---\nbody",
        )
        .expect("write alpha");
        assert_eq!(
            switched_off_skills(Some(&data.0), &proj.0),
            ["Alpha", "alpha", "alpha-folder"]
        );
        assert!(switched_off_skills(Some(&proj.0), &proj.0).is_empty());

        let block = format_prioritized_skills_prompt(&skills, &loaded, &proj.0, &proj.0);
        assert!(block.contains("Priority skills for this project"));
        let p_pos = block.find("- poteto-mode:").expect("poteto-mode");
        let i_pos = block.find("- impeccable:").expect("impeccable");
        assert!(p_pos < i_pos, "pinned order must be preserved: {block}");
        assert!(block.contains("/global/impeccable/SKILL.md"));
        assert!(!block.contains("alpha"), "disabled skill must be omitted");

        let mut skills: Vec<_> = (0..20)
            .map(|n| SkillSummary {
                name: format!("global-{n:02}"),
                description: String::new(),
                path: PathBuf::from(format!("/global/{n}/SKILL.md")),
            })
            .collect();
        skills.push(SkillSummary {
            name: "own".into(),
            description: String::new(),
            path: proj.0.join(".claude/skills/own/SKILL.md"),
        });
        let block = format_prioritized_skills_prompt(&skills, &prefs, &proj.0, &proj.0);
        let own = PathBuf::from(".claude/skills/own/SKILL.md");
        let first = format!("relevant):\n- own (path: {})\n", own.display());
        assert!(block.contains(&first), "the project's skills lead: {block}");
        assert!(block.contains("- global-11 "), "{block}");
        assert!(block.contains("(8 more skills"), "{block}");

        fs::create_dir(proj.0.join(".git")).expect("create .git");
        let web = proj.0.join("apps/web");
        fs::create_dir_all(&web).expect("create project");
        for (exec_dir, path) in [
            (web.as_path(), "../../.claude/skills/own/SKILL.md"),
            (Path::new("/a/worktree"), ".claude/skills/own/SKILL.md"),
        ] {
            let block = format_prioritized_skills_prompt(&skills, &prefs, &web, exec_dir);
            assert!(block.contains(&format!("(path: {path})")), "{block}");
        }
    }

    #[test]
    fn discovers_and_resolves_project_over_user_precedence() {
        let home = TempDirGuard::new("dingo-skill-home");
        let project = TempDirGuard::new("dingo-skill-proj");

        let user_tdd = home.0.join(".agents/skills/tdd");
        fs::create_dir_all(&user_tdd).expect("mkdir user tdd");
        fs::write(
            user_tdd.join("SKILL.md"),
            "---\nname: tdd\ndescription: \"User TDD\"\n---\nUser body",
        )
        .expect("write user tdd");

        let user_debug = home.0.join(".agents/skills/debug");
        fs::create_dir_all(&user_debug).expect("mkdir user debug");
        fs::write(
            user_debug.join("SKILL.md"),
            "---\nname: debug\ndescription: User debug\n---\nDebug body",
        )
        .expect("write user debug");

        let proj_tdd = project.0.join(".dingo/skills/tdd");
        fs::create_dir_all(&proj_tdd).expect("mkdir proj tdd");
        fs::write(
            proj_tdd.join("SKILL.md"),
            "---\nname: tdd\ndescription: Project TDD override\n---\nProject body",
        )
        .expect("write proj tdd");

        let skills = discover_skills_with(&project.0, Some(&home.0));
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "debug");
        assert_eq!(skills[1].name, "tdd");
        assert_eq!(skills[1].description, "Project TDD override");

        let loaded = load_skill_with(&project.0, Some(&home.0), "TDD").expect("load tdd");
        assert_eq!(loaded.body, "Project body");

        let catalog = format_skills_catalog(&skills, 40);
        assert!(catalog.contains("- debug: User debug"));
        assert!(catalog.contains("- tdd: Project TDD override"));
    }

    #[test]
    fn resolves_skill_groups_from_lockfile_manifests_plugins_symlinks_and_prefixes() {
        let home = TempDirGuard::new("dingo-group-home");
        let project = TempDirGuard::new("dingo-group-proj");

        let lock_dir = home.0.join(".agents");
        fs::create_dir_all(&lock_dir).expect("mkdir .agents");
        fs::write(
            lock_dir.join(".skill-lock.json"),
            r#"{"version":3,"skills":{"brainstorming":{"source":"obra/superpowers"},"debugging":{"source":"obra/superpowers"}}}"#,
        )
        .expect("write lockfile");

        let manifest_dir = home.0.join(".claude/.skill-manifests");
        fs::create_dir_all(&manifest_dir).expect("mkdir manifests");
        fs::write(
            manifest_dir.join("claude-bughunter.txt"),
            "skills/hunt-xss\nskills/hunt-ssrf\n",
        )
        .expect("write manifest");

        let plugin_root = home.0.join("plugin-cache/mattpocock-skills/1.0.0");
        for sub in ["engineering/tdd", "engineering/grilling"] {
            let d = plugin_root.join("skills").join(sub);
            fs::create_dir_all(&d).expect("mkdir nested plugin skill");
            fs::write(d.join("SKILL.md"), "---\nname: stub\n---\n").expect("write stub");
        }
        let plugins_dir = home.0.join(".claude/plugins");
        fs::create_dir_all(&plugins_dir).expect("mkdir plugins");
        fs::write(
            plugins_dir.join("installed_plugins.json"),
            serde_json::json!({
                "version": 2,
                "plugins": {
                    "mattpocock-skills@claude-plugins-official": [
                        { "installPath": plugin_root.display().to_string() }
                    ]
                }
            })
            .to_string(),
        )
        .expect("write installed_plugins");

        let pstack_target = home
            .0
            .join(".local/share/open-pstack/pstack/skills/poteto-mode");
        fs::create_dir_all(&pstack_target).expect("mkdir pstack target");
        fs::write(
            pstack_target.join("SKILL.md"),
            "---\nname: poteto-mode\ndescription: Playbook\n---\n",
        )
        .expect("write pstack skill");
        let agents_skills = home.0.join(".agents/skills");
        fs::create_dir_all(&agents_skills).expect("mkdir agents skills");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&pstack_target, agents_skills.join("poteto-mode"))
            .expect("symlink pstack");

        for name in [
            "brainstorming",
            "debugging",
            "hunt-xss",
            "hunt-ssrf",
            "tdd",
            "grilling",
            "better-colors",
            "better-layout",
            "better-ui",
            "better-motion",
            "solo-skill",
        ] {
            let d = agents_skills.join(name);
            fs::create_dir_all(&d).expect("mkdir skill");
            fs::write(
                d.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Desc {name}\n---\n"),
            )
            .expect("write skill");
        }
        let proj_skill = project.0.join(".dingo/skills/local-only");
        fs::create_dir_all(&proj_skill).expect("mkdir project skill");
        fs::write(
            proj_skill.join("SKILL.md"),
            "---\nname: local-only\ndescription: Local\n---\n",
        )
        .expect("write local skill");

        let skills = discover_skills_with(&project.0, Some(&home.0));
        let groups = resolve_skill_groups_with(&skills, &project.0, Some(&home.0));

        assert_eq!(
            groups.get("brainstorming").map(String::as_str),
            Some("obra/superpowers")
        );
        assert_eq!(
            groups.get("hunt-xss").map(String::as_str),
            Some("claude-bughunter")
        );
        assert_eq!(
            groups.get("tdd").map(String::as_str),
            Some("mattpocock-skills")
        );
        assert_eq!(
            groups.get("grilling").map(String::as_str),
            Some("mattpocock-skills")
        );
        #[cfg(unix)]
        assert_eq!(
            groups.get("poteto-mode").map(String::as_str),
            Some("pstack")
        );
        assert_eq!(
            groups.get("better-colors").map(String::as_str),
            Some("better-*")
        );
        assert_eq!(
            groups.get("better-motion").map(String::as_str),
            Some("better-*")
        );
        assert!(!groups.contains_key("solo-skill"));
        assert!(!groups.contains_key("local-only"));
    }
}
