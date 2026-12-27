//! Optional knowledge-base wiki scaffolding and health/taxonomy verification (`dingo docs`).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::ProjectConfig;
use crate::store::now_ms;

const DOCS_HOOK_START: &str = "# >>> dingo docs hook >>>";
const DOCS_HOOK_END: &str = "# <<< dingo docs hook <<<";

/// Summary of files created and preserved by [`init_project_docs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsInitReport {
    pub wiki_dir: PathBuf,
    pub created: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    pub git_hook_path: Option<PathBuf>,
    /// Set when `.dingo/config.toml` got its `[memory]` and `[docs]` sections.
    pub config_edit: Option<ConfigEdit>,
}

/// The project config before and after an edit, for carrying the user's approval over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEdit {
    pub before: String,
    pub after: String,
}

/// Persisted gate state (`.dingo/docs-gate.json`) raised on stale code commits or wiki drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsGateState {
    pub trigger: String,
    pub commit_sha: Option<String>,
    pub changed_code_files: Vec<String>,
    pub broken_links: Vec<String>,
    pub orphan_pages: Vec<String>,
    pub taxonomy_warnings: Vec<String>,
    pub updated_at_ms: i64,
}

impl DocsGateState {
    /// Returns `true` when any stale code changes or wiki health errors remain unresolved.
    pub fn is_pending(&self) -> bool {
        !self.changed_code_files.is_empty()
            || !self.broken_links.is_empty()
            || !self.orphan_pages.is_empty()
            || !self.taxonomy_warnings.is_empty()
    }
}

/// Knowledge-base health check findings returned by [`check_project_docs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocsHealthReport {
    pub wiki_dir: PathBuf,
    pub page_count: usize,
    pub broken_links: Vec<String>,
    pub orphan_pages: Vec<String>,
    pub taxonomy_warnings: Vec<String>,
}

fn normalize_wiki_rel_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("wiki_dir cannot be empty".to_owned());
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!(
            "wiki_dir '{trimmed}' must be relative to project root"
        ));
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("wiki_dir '{trimmed}' cannot escape project root"));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("wiki_dir cannot resolve to '.'".to_owned());
    }
    Ok(clean)
}

fn write_scaffold_file(
    path: &Path,
    content: &str,
    force: bool,
    report: &mut DocsInitReport,
) -> Result<(), String> {
    if path.exists() && !force {
        report.skipped.push(path.to_path_buf());
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    crate::sandbox::write_file(path, content).map_err(|e| e.to_string())?;
    report.created.push(path.to_path_buf());
    Ok(())
}

/// Scaffolds an optional structured wiki + session handoff layout under `project_root`
/// and installs the default `post-commit` docs check hook when inside a git repo.
pub fn init_project_docs(
    project_root: &Path,
    wiki_dir_override: Option<&str>,
    force: bool,
) -> Result<DocsInitReport, String> {
    init_project_docs_with_options(project_root, wiki_dir_override, force, true)
}

/// Same as [`init_project_docs`] with explicit control over git `post-commit` hook installation.
pub fn init_project_docs_with_options(
    project_root: &Path,
    wiki_dir_override: Option<&str>,
    force: bool,
    install_hook: bool,
) -> Result<DocsInitReport, String> {
    let cfg = ProjectConfig::load_from_dir(project_root)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let rel_str = wiki_dir_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg.docs.wiki_dir.trim().is_empty() {
                "docs/wiki"
            } else {
                cfg.docs.wiki_dir.trim()
            }
        });
    let wiki_rel = normalize_wiki_rel_path(rel_str)?;
    let wiki_root = project_root.join(&wiki_rel);

    fs::create_dir_all(wiki_root.join("modules")).map_err(|e| e.to_string())?;
    fs::create_dir_all(wiki_root.join("decisions")).map_err(|e| e.to_string())?;
    fs::create_dir_all(wiki_root.join("plans")).map_err(|e| e.to_string())?;
    fs::create_dir_all(project_root.join(".remember")).map_err(|e| e.to_string())?;

    let mut report = DocsInitReport {
        wiki_dir: wiki_root.clone(),
        created: Vec::new(),
        skipped: Vec::new(),
        git_hook_path: None,
        config_edit: None,
    };

    let schema_md = r#"# Wiki Schema

This repository uses a single-source documentation taxonomy:

| Path | Holds | Must NOT hold |
|---|---|---|
| `backlog.md` | Pending work, follow-ups, open ideas | Completed history |
| `modules/*` | Current implemented module behavior | Pending `TODO` / `⏳` items |
| `decisions/*` | Accepted ADRs with `**Why:**` rationale | Undecided backlog tasks |
| `plans/*` | Execution plans for specific tasks | General project reference |
| `architecture.md` | System architecture & module map | Backlog items |
| `index.md` | Navigation links (`[[page]]`) | Detailed specs |

Run `dingo docs check` to verify `[[wikilinks]]`, orphan pages, and taxonomy drift.
"#;

    let index_md = format!(
        "# Knowledge Base Index\n\n\
         - [[architecture]] — System overview and module boundaries\n\
         - [[backlog]] — Single source for pending work and follow-ups\n\n\
         ## Structure\n\
         - `{wiki_display}/modules/` — Implemented module references\n\
         - `{wiki_display}/decisions/` — Architecture Decision Records (ADRs)\n\
         - `{wiki_display}/plans/` — Execution plans\n",
        wiki_display = wiki_rel.display()
    );

    let arch_md = "# Architecture\n\n\
        ## Summary\n\n\
        High-level system map, runtime boundaries, and external dependencies. Back to [[index]].\n";

    let backlog_md = "# Backlog\n\n\
        Single source of truth for pending tasks and follow-ups. Back to [[index]].\n";

    let now_md = "# Session Handoff\n\n\
        Short cross-session status notes synced by Dingo.\n";

    let agents_md = format!(
        "# Project Agent Instructions\n\n\
         - Knowledge base root: `{wiki_display}/index.md` (taxonomy rules in `{wiki_display}/SCHEMA.md`).\n\
         - Keep pending work in `{wiki_display}/backlog.md` and document implemented behavior in `{wiki_display}/modules/*`.\n\
         - Session handoff notes live in `.remember/now.md` and SQLite project memory (`memory_search` / `memory_get`).\n",
        wiki_display = wiki_rel.display()
    );

    write_scaffold_file(&wiki_root.join("SCHEMA.md"), schema_md, force, &mut report)?;
    write_scaffold_file(&wiki_root.join("index.md"), &index_md, force, &mut report)?;
    write_scaffold_file(
        &wiki_root.join("architecture.md"),
        arch_md,
        force,
        &mut report,
    )?;
    write_scaffold_file(
        &wiki_root.join("backlog.md"),
        backlog_md,
        force,
        &mut report,
    )?;
    write_scaffold_file(&wiki_root.join("modules/.gitkeep"), "", force, &mut report)?;
    write_scaffold_file(
        &wiki_root.join("decisions/.gitkeep"),
        "",
        force,
        &mut report,
    )?;
    write_scaffold_file(&wiki_root.join("plans/.gitkeep"), "", force, &mut report)?;
    write_scaffold_file(
        &project_root.join(".remember/now.md"),
        now_md,
        force,
        &mut report,
    )?;

    let has_agents = project_root.join("AGENTS.md").exists();
    let has_claude = project_root.join("CLAUDE.md").exists();
    if (!has_agents && !has_claude) || (force && !has_claude) {
        write_scaffold_file(
            &project_root.join("AGENTS.md"),
            &agents_md,
            force,
            &mut report,
        )?;
    }

    let config_path = project_root.join(".dingo").join("config.toml");
    if config_path.exists() {
        // With `/` on every system, because the project's config is shared.
        let names: Vec<_> = wiki_rel.iter().map(|name| name.to_string_lossy()).collect();
        let wiki_dir = toml::Value::from(names.join("/"));
        let before = crate::sandbox::read_text(&config_path).map_err(|e| e.to_string())?;
        let mut raw = before.clone();
        if !raw.contains("[memory]") {
            if !raw.ends_with('\n') {
                raw.push('\n');
            }
            raw.push_str("\n[memory]\nenabled = true\nauto_capture = true\nsync_now_md = true\n");
        }
        if !raw.contains("[docs]") {
            if !raw.ends_with('\n') {
                raw.push('\n');
            }
            raw.push_str(&format!(
                "\n[docs]\nenabled = true\nwiki_dir = {wiki_dir}\nauto_gate = true\ninstall_git_hook = {}\n",
                install_hook && cfg.docs.install_git_hook
            ));
        }
        if raw != before {
            crate::sandbox::write_file(&config_path, &raw).map_err(|e| e.to_string())?;
            report.config_edit = Some(ConfigEdit { before, after: raw });
        }
    }

    if install_hook && cfg.docs.install_git_hook {
        report.git_hook_path = install_post_commit_hook(project_root)?;
    }

    Ok(report)
}

/// Installs an idempotent git `post-commit` hook that runs `dingo docs hook --trigger post-commit`.
pub fn install_post_commit_hook(project_root: &Path) -> Result<Option<PathBuf>, String> {
    let out = crate::git::command(project_root, &["rev-parse", "--git-path", "hooks"])
        .and_then(|mut git| git.output());
    let Ok(out) = out else {
        return Ok(None);
    };
    if !out.status.success() {
        return Ok(None);
    }
    let raw_dir = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if raw_dir.is_empty() {
        return Ok(None);
    }
    let hooks_path = Path::new(&raw_dir);
    let hooks_dir = if hooks_path.is_relative() {
        project_root.join(hooks_path)
    } else {
        hooks_path.to_path_buf()
    };
    fs::create_dir_all(&hooks_dir).map_err(|e| e.to_string())?;
    let hook_path = hooks_dir.join("post-commit");

    let block = format!(
        "{DOCS_HOOK_START}\n\
         if command -v dingo >/dev/null 2>&1; then\n    \
         dingo docs hook --trigger post-commit || true\n\
         fi\n\
         {DOCS_HOOK_END}"
    );

    if hook_path.exists() {
        let existing = crate::sandbox::read_text(&hook_path).map_err(|e| e.to_string())?;
        if !existing.contains(DOCS_HOOK_START) {
            let mut updated = existing.trim_end().to_owned();
            if !updated.is_empty() {
                updated.push_str("\n\n");
            } else {
                updated.push_str("#!/usr/bin/env sh\n\n");
            }
            updated.push_str(&block);
            updated.push('\n');
            crate::sandbox::write_file(&hook_path, updated).map_err(|e| e.to_string())?;
        }
    } else {
        let script = format!("#!/usr/bin/env sh\n\n{block}\n");
        crate::sandbox::write_file(&hook_path, script).map_err(|e| e.to_string())?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(&hook_path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o755);
            let _ = fs::set_permissions(&hook_path, perms);
        }
    }

    Ok(Some(hook_path))
}

fn resolve_existing_wiki_dir(
    project_root: &Path,
    wiki_dir_override: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(raw) = wiki_dir_override.map(str::trim).filter(|s| !s.is_empty()) {
        let rel = normalize_wiki_rel_path(raw)?;
        let candidate = project_root.join(rel);
        if candidate.is_dir() {
            return Ok(candidate);
        }
        return Err(format!(
            "wiki directory '{}' does not exist (run `dingo docs init` first)",
            candidate.display()
        ));
    }

    let cfg = ProjectConfig::load_from_dir(project_root)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let mut candidates = Vec::new();
    if let Ok(rel) = normalize_wiki_rel_path(&cfg.docs.wiki_dir) {
        candidates.push(project_root.join(rel));
    }
    candidates.push(project_root.join("docs").join("wiki"));
    candidates.push(project_root.join("wiki"));

    for candidate in candidates {
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }

    Err("no wiki directory found (`docs/wiki` or `wiki`); run `dingo docs init` first".to_owned())
}

fn collect_md_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_md_files(&path, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn strip_inline_code_spans(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_code = false;
    for ch in line.chars() {
        if ch == '`' {
            in_code = !in_code;
        } else if !in_code {
            out.push(ch);
        }
    }
    out
}

fn extract_wikilinks_from_line(line: &str) -> Vec<String> {
    let clean = strip_inline_code_spans(line);
    let mut links = Vec::new();
    let mut rest = clean.as_str();
    while let Some(start) = rest.find("[[") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else {
            break;
        };
        let raw_inner = after[..end].trim();
        let target = raw_inner
            .split('|')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches(".md");
        if !target.is_empty() {
            links.push(target.to_owned());
        }
        rest = &after[end + 2..];
    }
    links
}

/// Validates wiki `[[links]]`, orphan pages missing from `index.md`, and single-source taxonomy drift.
pub fn check_project_docs(
    project_root: &Path,
    wiki_dir_override: Option<&str>,
) -> Result<DocsHealthReport, String> {
    let wiki_root = resolve_existing_wiki_dir(project_root, wiki_dir_override)?;
    let mut files = Vec::new();
    collect_md_files(&wiki_root, &mut files)?;
    files.sort();

    let mut page_keys = BTreeSet::new();
    let mut rel_pages = Vec::new();
    for file in &files {
        let Ok(rel) = file.strip_prefix(&wiki_root) else {
            continue;
        };
        let rel_no_ext = rel
            .with_extension("")
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let stem = rel
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        page_keys.insert(rel_no_ext.clone());
        if !stem.is_empty() {
            page_keys.insert(stem);
        }
        rel_pages.push((
            file.clone(),
            rel.to_string_lossy().replace('\\', "/"),
            rel_no_ext,
        ));
    }

    let mut broken_links = Vec::new();
    let mut taxonomy_warnings = Vec::new();
    let mut index_raw_lower = None;

    for (abs_path, rel_path, _rel_no_ext) in &rel_pages {
        let content = crate::sandbox::read_text(abs_path).map_err(|e| e.to_string())?;
        if rel_path.eq_ignore_ascii_case("index.md") {
            index_raw_lower = Some(content.to_ascii_lowercase());
        }

        let in_strict_dir = rel_path.starts_with("modules/") || rel_path.starts_with("decisions/");
        let mut in_fence = false;

        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }

            for target in extract_wikilinks_from_line(line) {
                let normalized = target.replace('\\', "/").to_ascii_lowercase();
                if !page_keys.contains(&normalized) {
                    broken_links.push(format!("{rel_path}:{}: broken link [[{target}]]", idx + 1));
                }
            }

            if in_strict_dir {
                let lower = line.to_ascii_lowercase();
                if line.contains('⏳')
                    || line.contains("TODO:")
                    || line.contains("FIXME:")
                    || lower.contains("follow-up")
                {
                    taxonomy_warnings.push(format!(
                        "{rel_path}:{}: pending marker belongs in backlog.md",
                        idx + 1
                    ));
                }
            }
        }
    }

    let mut orphan_pages = Vec::new();
    if let Some(ref idx_lower) = index_raw_lower {
        let mut index_links = BTreeSet::new();
        for line in idx_lower.lines() {
            for link in extract_wikilinks_from_line(line) {
                index_links.insert(link.replace('\\', "/"));
            }
        }

        for (_abs_path, rel_path, rel_no_ext) in &rel_pages {
            if rel_path.eq_ignore_ascii_case("index.md")
                || rel_path.eq_ignore_ascii_case("schema.md")
            {
                continue;
            }
            let stem = Path::new(rel_no_ext)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(rel_no_ext);
            let linked_wiki = index_links.contains(rel_no_ext) || index_links.contains(stem);
            let linked_md = idx_lower.contains(&rel_path.to_ascii_lowercase());
            if !linked_wiki && !linked_md {
                orphan_pages.push(rel_path.clone());
            }
        }
    }

    Ok(DocsHealthReport {
        wiki_dir: wiki_root,
        page_count: rel_pages.len(),
        broken_links,
        orphan_pages,
        taxonomy_warnings,
    })
}

/// Returns the `.dingo/docs-gate.json` path under `project_root`.
pub fn docs_gate_path(project_root: &Path) -> PathBuf {
    project_root.join(".dingo").join("docs-gate.json")
}

/// Loads any persisted unresolved wiki gate state from `.dingo/docs-gate.json`.
pub fn load_docs_gate(project_root: &Path) -> Option<DocsGateState> {
    let raw = crate::sandbox::read_text(docs_gate_path(project_root)).ok()?;
    serde_json::from_str::<DocsGateState>(&raw).ok()
}

/// Clears `.dingo/docs-gate.json` if present and returns `true` if a pending gate was cleared.
pub fn resolve_docs_gate(project_root: &Path) -> Result<bool, String> {
    let path = docs_gate_path(project_root);
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(&path).map_err(|e| e.to_string())?;
    Ok(true)
}

fn git_head_short_sha(project_root: &Path) -> Option<String> {
    let out = crate::git::command(project_root, &["rev-parse", "--short", "HEAD"])
        .and_then(|mut git| git.output())
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!sha.is_empty()).then_some(sha)
}

pub(crate) fn git_head_changed_files(project_root: &Path) -> Vec<String> {
    let changed = [
        "diff-tree",
        "--no-commit-id",
        "--name-only",
        "-r",
        "--root",
        "HEAD",
    ];
    let out = crate::git::command(project_root, &changed).and_then(|mut git| git.output());
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn normalize_repo_rel(project_root: &Path, raw: &str) -> String {
    let path = Path::new(raw.trim());
    let rel = path.strip_prefix(project_root).unwrap_or(path);
    let cleaned: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    cleaned.join("/")
}

/// Evaluates wiki health and stale-code drift after a commit, merge, or run completion,
/// persisting or clearing `.dingo/docs-gate.json` accordingly.
pub fn evaluate_and_record_docs_gate(
    project_root: &Path,
    trigger: &str,
    changed_files: Option<&[String]>,
) -> Result<Option<DocsGateState>, String> {
    let health = check_project_docs(project_root, None)?;
    let wiki_rel = health
        .wiki_dir
        .strip_prefix(project_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "docs/wiki".to_owned());
    let wiki_prefix = format!("{}/", wiki_rel.trim_end_matches('/'));

    let raw_files: Vec<String> = match changed_files {
        Some(list) => list.to_vec(),
        None if matches!(trigger, "post-commit" | "merge") => git_head_changed_files(project_root),
        None => Vec::new(),
    };

    let mut touched_wiki = false;
    let mut code_files = BTreeSet::new();
    for raw in raw_files {
        let rel = normalize_repo_rel(project_root, &raw);
        if rel.is_empty() {
            continue;
        }
        if rel.starts_with(&wiki_prefix)
            || rel == wiki_rel
            || rel == "AGENTS.md"
            || rel == "CLAUDE.md"
        {
            touched_wiki = true;
            continue;
        }
        if rel.starts_with(".remember/")
            || rel == ".remember"
            || rel.starts_with(".dingo/")
            || rel == ".dingo"
        {
            continue;
        }
        code_files.insert(rel);
    }

    let previous = load_docs_gate(project_root);
    let changed_code_files: Vec<String> = if touched_wiki {
        Vec::new()
    } else if !code_files.is_empty() {
        let mut merged = BTreeSet::new();
        if let Some(prev) = previous {
            for f in prev.changed_code_files {
                merged.insert(f);
            }
        }
        for f in code_files {
            merged.insert(f);
        }
        merged.into_iter().take(20).collect()
    } else {
        previous.map(|p| p.changed_code_files).unwrap_or_default()
    };

    let state = DocsGateState {
        trigger: trigger.to_owned(),
        commit_sha: if matches!(trigger, "post-commit" | "merge") {
            git_head_short_sha(project_root)
        } else {
            None
        },
        changed_code_files,
        broken_links: health.broken_links,
        orphan_pages: health.orphan_pages,
        taxonomy_warnings: health.taxonomy_warnings,
        updated_at_ms: now_ms(),
    };

    if state.is_pending() {
        crate::workspace::ensure_git_info_exclude(project_root, ".dingo/docs-gate.json");
        let path = docs_gate_path(project_root);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
        crate::sandbox::write_file(&path, json).map_err(|e| e.to_string())?;
        Ok(Some(state))
    } else {
        let _ = resolve_docs_gate(project_root);
        Ok(None)
    }
}

/// Formats an automatic pre-turn `[DOCS-GATE — Action Required]` warning block when `docs.auto_gate`
/// is enabled and either wiki health checks fail or code changes remain undocumented.
pub fn format_docs_gate_prompt(project_root: &Path) -> Option<String> {
    let cfg = ProjectConfig::load_from_dir(project_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    if !cfg.docs.enabled || !cfg.docs.auto_gate {
        return None;
    }

    let persisted = load_docs_gate(project_root);
    let live_health = check_project_docs(project_root, None).ok();

    let changed_code_files = persisted
        .as_ref()
        .map(|g| g.changed_code_files.clone())
        .unwrap_or_default();
    let broken_links = live_health
        .as_ref()
        .map(|h| h.broken_links.clone())
        .or_else(|| persisted.as_ref().map(|g| g.broken_links.clone()))
        .unwrap_or_default();
    let orphan_pages = live_health
        .as_ref()
        .map(|h| h.orphan_pages.clone())
        .or_else(|| persisted.as_ref().map(|g| g.orphan_pages.clone()))
        .unwrap_or_default();
    let taxonomy_warnings = live_health
        .as_ref()
        .map(|h| h.taxonomy_warnings.clone())
        .or_else(|| persisted.as_ref().map(|g| g.taxonomy_warnings.clone()))
        .unwrap_or_default();

    if changed_code_files.is_empty()
        && broken_links.is_empty()
        && orphan_pages.is_empty()
        && taxonomy_warnings.is_empty()
    {
        return None;
    }

    let mut out = String::from(
        "[DOCS-GATE — Action Required]\n\
         Project documentation issues or undocumented code changes detected:\n",
    );
    if !changed_code_files.is_empty() {
        let preview: Vec<&str> = changed_code_files
            .iter()
            .take(8)
            .map(String::as_str)
            .collect();
        let sha_note = persisted
            .as_ref()
            .and_then(|g| g.commit_sha.as_deref())
            .map(|s| format!(" (commit {s})"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- Stale wiki risk{sha_note}: code changed without wiki update -> {}",
            preview.join(", ")
        );
    }
    for item in broken_links.iter().take(6) {
        let _ = writeln!(out, "- Broken link: {item}");
    }
    for item in orphan_pages.iter().take(6) {
        let _ = writeln!(out, "- Orphan page (missing from index.md): {item}");
    }
    for item in taxonomy_warnings.iter().take(6) {
        let _ = writeln!(out, "- Taxonomy drift: {item}");
    }
    out.push_str(
        "Update the affected wiki page(s) (and index.md if adding pages), then run `dingo docs check` (or `dingo docs resolve` if no doc change is needed).",
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scaffolds_docs_without_clobbering_existing_agents_md() {
        let dir = TempDirGuard::new("dingo-docs-init");
        fs::write(dir.0.join("CLAUDE.md"), "# Custom Claude Rules\n").expect("write claude");
        fs::create_dir_all(dir.0.join(".dingo")).expect("create .dingo");
        fs::write(
            dir.0.join(".dingo/config.toml"),
            ProjectConfig::default_toml(&dir.0),
        )
        .expect("write config");

        let report = init_project_docs(&dir.0, None, false).expect("init docs");
        assert!(report.wiki_dir.ends_with("docs/wiki"));
        assert!(dir.0.join("docs/wiki/SCHEMA.md").exists());
        assert!(dir.0.join("docs/wiki/index.md").exists());
        assert!(dir.0.join(".remember/now.md").exists());
        // Existing CLAUDE.md prevents generating duplicate AGENTS.md.
        assert!(!dir.0.join("AGENTS.md").exists());

        let cfg = ProjectConfig::load_from_dir(&dir.0)
            .expect("reload cfg")
            .expect("cfg exists");
        assert!(cfg.docs.enabled);
        assert!(cfg.memory.sync_now_md);

        let health = check_project_docs(&dir.0, None).expect("check scaffolded docs");
        assert_eq!(health.page_count, 4);
        assert!(health.broken_links.is_empty());
        assert!(health.orphan_pages.is_empty());
        assert!(health.taxonomy_warnings.is_empty());
    }

    #[test]
    fn the_config_stays_readable_whatever_the_wiki_is_called() {
        let mut names = vec!["docs/wiki", "team's docs/wiki"];
        if cfg!(unix) {
            names.extend(["docs\\wiki", "the \"wiki\""]);
        }
        for name in names {
            let dir = TempDirGuard::new("dingo-docs-name");
            fs::create_dir_all(dir.0.join(".dingo")).expect("create .dingo");
            let config = dir.0.join(".dingo/config.toml");
            fs::write(&config, ProjectConfig::default_toml(&dir.0)).expect("write config");
            init_project_docs(&dir.0, Some(name), false).expect("init docs");
            let cfg = ProjectConfig::load_from_dir(&dir.0).expect("reload config");
            assert_eq!(cfg.expect("config exists").docs.wiki_dir, name);
        }
    }

    #[test]
    fn health_check_detects_broken_links_orphans_and_taxonomy_drift() {
        let dir = TempDirGuard::new("dingo-docs-health");
        init_project_docs(&dir.0, Some("wiki"), false).expect("init wiki");

        fs::write(
            dir.0.join("wiki/modules/auth.md"),
            "# Auth Module\n\nSee [[missing-page]].\nTODO: add refresh token rotation later.\n",
        )
        .expect("write module doc");

        let health = check_project_docs(&dir.0, None).expect("run docs check");
        assert_eq!(health.broken_links.len(), 1);
        assert!(health.broken_links[0].contains("missing-page"));
        assert_eq!(health.orphan_pages, vec!["modules/auth.md".to_owned()]);
        assert_eq!(health.taxonomy_warnings.len(), 1);
        assert!(health.taxonomy_warnings[0].contains("backlog.md"));
    }

    #[test]
    fn installs_post_commit_hook_without_clobbering_existing_hook() {
        let dir = TempDirGuard::new("dingo-docs-hook");
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir.0)
            .status()
            .expect("git init");
        assert!(init.success());

        let hooks_dir = dir.0.join(".git/hooks");
        fs::create_dir_all(&hooks_dir).expect("create hooks dir");
        let hook_path = hooks_dir.join("post-commit");
        fs::write(&hook_path, "#!/usr/bin/env sh\necho USER_HOOK\n").expect("write existing hook");

        let installed = install_post_commit_hook(&dir.0)
            .expect("install hook")
            .expect("hook path");
        assert_eq!(installed, hook_path);

        let installed_again = install_post_commit_hook(&dir.0)
            .expect("idempotent install")
            .expect("hook path");
        assert_eq!(installed_again, hook_path);

        let content = fs::read_to_string(&hook_path).expect("read hook");
        assert!(content.contains("echo USER_HOOK"));
        assert_eq!(content.matches(DOCS_HOOK_START).count(), 1);
        assert!(content.contains("dingo docs hook --trigger post-commit"));
    }

    #[test]
    fn docs_gate_records_stale_code_commit_formats_prompt_and_resolves() {
        let dir = TempDirGuard::new("dingo-docs-gate");
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir.0)
            .status()
            .expect("git init")
            .success());
        assert!(Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&dir.0)
            .status()
            .expect("git email")
            .success());
        assert!(Command::new("git")
            .args(["config", "user.name", "Dingo Test"])
            .current_dir(&dir.0)
            .status()
            .expect("git name")
            .success());

        fs::create_dir_all(dir.0.join(".dingo")).expect("create .dingo");
        fs::write(
            dir.0.join(".dingo/config.toml"),
            ProjectConfig::default_toml(&dir.0),
        )
        .expect("write config");
        let report = init_project_docs(&dir.0, None, false).expect("init docs");
        assert!(report.git_hook_path.is_some());

        assert!(Command::new("git")
            .args(["add", "-A"])
            .current_dir(&dir.0)
            .status()
            .expect("git add docs")
            .success());
        assert!(Command::new("git")
            .args(["commit", "-q", "-m", "initial docs"])
            .current_dir(&dir.0)
            .status()
            .expect("git commit docs")
            .success());

        fs::create_dir_all(dir.0.join("src")).expect("create src");
        fs::write(dir.0.join("src/lib.rs"), "pub fn v1() {}\n").expect("write code");
        assert!(Command::new("git")
            .args(["add", "-A"])
            .current_dir(&dir.0)
            .status()
            .expect("git add code")
            .success());
        assert!(Command::new("git")
            .args(["commit", "-q", "-m", "code change without wiki"])
            .current_dir(&dir.0)
            .status()
            .expect("git commit code")
            .success());

        let gate = evaluate_and_record_docs_gate(&dir.0, "post-commit", None)
            .expect("evaluate gate")
            .expect("pending gate expected");
        assert!(gate.changed_code_files.contains(&"src/lib.rs".to_owned()));

        let prompt = format_docs_gate_prompt(&dir.0).expect("gate prompt emitted");
        assert!(prompt.contains("[DOCS-GATE — Action Required]"));
        assert!(prompt.contains("src/lib.rs"));

        assert!(resolve_docs_gate(&dir.0).expect("resolve gate"));
        assert!(format_docs_gate_prompt(&dir.0).is_none());
    }
}
