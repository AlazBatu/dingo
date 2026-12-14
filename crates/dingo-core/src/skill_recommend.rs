//! Deterministic, zero-API task-based skill recommendation with human-readable justifications.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::skills::{skill_scope, SkillPreferences, SkillSummary};

const DEFAULT_RECOMMEND_LIMIT: usize = 5;

const SCORE_NAME_EXACT: u32 = 30;
const SCORE_NAME_PARTIAL: u32 = 18;
const SCORE_DESC_EXACT: u32 = 12;
const SCORE_DESC_PARTIAL: u32 = 6;
const SCORE_PATH_HINT: u32 = 6;
const SCORE_INTENT_NAME_EXACT: u32 = 16;
const SCORE_INTENT_NAME_PARTIAL: u32 = 10;
const SCORE_INTENT_OTHER: u32 = 8;
const SCORE_FULL_NAME_BONUS: u32 = 10;
const SCORE_PINNED_BOOST: u32 = 8;

const MIN_PREFIX_MATCH_LEN: usize = 3;
const MIN_SUBSTRING_MATCH_LEN: usize = 4;
const MIN_TRIGGER_PREFIX_LEN: usize = 4;

const STOP_WORDS: &[&str] = &[
    // English
    "the", "and", "for", "with", "that", "this", "from", "into", "onto", "your", "our", "are",
    "was", "were", "been", "being", "have", "has", "had", "not", "but", "can", "could", "should",
    "would", "will", "just", "some", "about", "there", "their", "them", "they", "then", "than",
    "when", "where", "what", "which", "who", "how", "why", "all", "any", "its", "out", "off",
    "over", "under", "use", "using", "need", "want", "please",
    "help", // Turkish (diacritic-folded)
    "bir", "ve", "icin", "ile", "bu", "su", "ama", "fakat", "veya", "gibi", "daha", "cok",
    "olarak", "olan", "var", "yok", "da", "de", "mi", "mu", "ne", "her", "hem", "ise", "kadar",
    "sonra", "once", "gore", "nasil", "neden", "bunu", "sunu", "onu",
];

const GENERIC_PATH_TOKENS: &[&str] = &[
    "skill", "skills", "md", "agents", "claude", "dingo", "plugins", "plugin", "cache", "global",
    "project", "users", "home", "tmp", "var", "private", "local", "share",
];

struct IntentGroup {
    triggers: &'static [&'static str],
    targets: &'static [&'static str],
}

const INTENT_GROUPS: &[IntentGroup] = &[
    IntentGroup {
        triggers: &[
            "test",
            "tests",
            "testing",
            "tdd",
            "spec",
            "specs",
            "unit",
            "e2e",
            "coverage",
            "dogrula",
            "dogrulama",
            "sinama",
        ],
        targets: &["testing", "test", "tdd", "spec", "verification", "verify"],
    },
    IntentGroup {
        triggers: &[
            "bug",
            "bugs",
            "hata",
            "fix",
            "duzelt",
            "duzeltme",
            "crash",
            "cokus",
            "coktu",
            "cokuyor",
            "sorun",
            "ariza",
            "bozuk",
            "debug",
            "debugging",
            "diagnose",
            "error",
            "panic",
            "fail",
            "failing",
        ],
        targets: &[
            "debugging",
            "debug",
            "diagnosing",
            "diagnose",
            "error",
            "recovery",
            "fix",
        ],
    },
    IntentGroup {
        triggers: &[
            "review", "incele", "inceleme", "denetle", "denetim", "audit", "kontrol", "kalite",
            "quality", "diff", "refactor",
        ],
        targets: &[
            "code-review",
            "review",
            "audit",
            "quality",
            "simplification",
            "deslop",
        ],
    },
    IntentGroup {
        triggers: &[
            "ui",
            "ux",
            "arayuz",
            "tasarim",
            "css",
            "html",
            "frontend",
            "react",
            "tailwind",
            "component",
            "bilesen",
            "gorunum",
            "stil",
            "animasyon",
            "motion",
        ],
        targets: &[
            "frontend",
            "design",
            "ui",
            "ux",
            "interface",
            "layout",
            "typography",
            "colors",
            "motion",
            "daisyui",
            "shadcn",
        ],
    },
    IntentGroup {
        triggers: &[
            "security",
            "guvenli",
            "guvenlik",
            "guvenlig",
            "auth",
            "yetki",
            "izin",
            "xss",
            "sql",
            "injection",
            "csrf",
            "zafiyet",
            "acik",
            "acigi",
            "hardening",
            "vulnerability",
            "secret",
            "token",
        ],
        targets: &["security", "hardening", "audit", "vulnerability"],
    },
    IntentGroup {
        triggers: &[
            "perf",
            "performance",
            "performans",
            "yavas",
            "hiz",
            "hizli",
            "hizlandir",
            "optimize",
            "optimizasyon",
            "latency",
            "gecikme",
            "benchmark",
            "profile",
            "profiling",
            "bellek",
            "memory",
        ],
        targets: &["performance", "optimization", "benchmark", "profiling"],
    },
    IntentGroup {
        triggers: &[
            "git", "pr", "merge", "conflict", "cakisma", "branch", "dal", "commit", "rebase",
            "cherry", "ci", "pipeline",
        ],
        targets: &[
            "git",
            "pr",
            "merge",
            "conflicts",
            "ci",
            "branch",
            "worktrees",
        ],
    },
    IntentGroup {
        triggers: &[
            "doc",
            "docs",
            "dokuman",
            "belge",
            "belgele",
            "readme",
            "yazim",
            "yazi",
            "writing",
            "changelog",
            "adr",
            "aciklama",
        ],
        targets: &[
            "documentation",
            "writing",
            "docs",
            "technical-writing",
            "adrs",
            "pr",
        ],
    },
    IntentGroup {
        triggers: &[
            "plan",
            "planla",
            "planlama",
            "mimari",
            "architecture",
            "scoping",
            "kapsam",
            "tasarla",
        ],
        targets: &[
            "architect",
            "planning",
            "plans",
            "spec",
            "scoping",
            "brainstorming",
        ],
    },
];

/// Ranked skill recommendation paired with human-readable match justifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRecommendation {
    pub name: String,
    pub description: String,
    pub scope: String,
    pub score: u32,
    pub reasons: Vec<String>,
    pub matched_terms: Vec<String>,
    pub pinned: bool,
}

/// Recommends up to `limit` (defaulting to 5 when `limit == 0`) skills relevant to `task`.
///
/// Disabled skills from `prefs` are excluded; pinned skills receive a score boost when they match.
/// Results are sorted deterministically by score descending, pinned descending, and name ascending.
pub fn recommend_skills(
    task: &str,
    skills: &[SkillSummary],
    prefs: &SkillPreferences,
    project_root: &Path,
    limit: usize,
) -> Vec<SkillRecommendation> {
    let task_tokens = tokenize(task);
    if task_tokens.is_empty() || skills.is_empty() {
        return Vec::new();
    }

    let norm_prefs = prefs.normalized();
    let disabled_keys: HashSet<String> = norm_prefs
        .disabled
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let pinned_keys: HashSet<String> = norm_prefs
        .pinned
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let mut recommendations: Vec<SkillRecommendation> = skills
        .iter()
        .filter(|skill| !disabled_keys.contains(&skill.name.to_ascii_lowercase()))
        .filter_map(|skill| {
            let is_pinned = pinned_keys.contains(&skill.name.to_ascii_lowercase());
            score_skill(&task_tokens, skill, is_pinned, project_root)
        })
        .collect();

    recommendations.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.pinned.cmp(&a.pinned))
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });

    let effective_limit = if limit == 0 {
        DEFAULT_RECOMMEND_LIMIT
    } else {
        limit
    };
    recommendations.truncate(effective_limit);
    recommendations
}

#[derive(Debug, Clone)]
enum TokenMatch {
    Exact(String),
    Partial(String),
}

impl TokenMatch {
    fn term(&self) -> &str {
        match self {
            Self::Exact(s) | Self::Partial(s) => s,
        }
    }
}

fn score_skill(
    task_tokens: &[String],
    skill: &SkillSummary,
    pinned: bool,
    project_root: &Path,
) -> Option<SkillRecommendation> {
    let name_tokens = tokenize(&skill.name);
    let desc_tokens = tokenize(&skill.description);
    let path_tokens = extract_path_tokens(&skill.path, project_root, &name_tokens);

    let mut score = 0u32;
    let mut name_matches = BTreeSet::new();
    let mut exact_name_tokens = HashSet::new();
    let mut desc_matches = BTreeSet::new();
    let mut path_matches = BTreeSet::new();
    let mut matched_terms = BTreeSet::new();

    for task_tok in task_tokens {
        if let Some(m) = match_token_against(task_tok, &name_tokens) {
            score += match &m {
                TokenMatch::Exact(tok) => {
                    exact_name_tokens.insert(tok.clone());
                    SCORE_NAME_EXACT
                }
                TokenMatch::Partial(_) => SCORE_NAME_PARTIAL,
            };
            let term = m.term().to_owned();
            name_matches.insert(term.clone());
            matched_terms.insert(term);
        }

        if let Some(m) = match_token_against(task_tok, &desc_tokens) {
            score += match &m {
                TokenMatch::Exact(_) => SCORE_DESC_EXACT,
                TokenMatch::Partial(_) => SCORE_DESC_PARTIAL,
            };
            let term = m.term().to_owned();
            desc_matches.insert(term.clone());
            matched_terms.insert(term);
        }

        if let Some(m) = match_token_against(task_tok, &path_tokens) {
            score += SCORE_PATH_HINT;
            let term = m.term().to_owned();
            path_matches.insert(term.clone());
            matched_terms.insert(term);
        }
    }

    let mut intent_matches: Vec<(String, String)> = Vec::new();
    let mut seen_intent_targets: HashSet<String> = HashSet::new();

    for task_tok in task_tokens {
        for group in INTENT_GROUPS {
            if !matches_intent_trigger(task_tok, group.triggers) {
                continue;
            }
            if let Some((intent_score, target_term)) = best_intent_target(
                task_tok,
                group.targets,
                &name_tokens,
                &desc_tokens,
                &path_tokens,
                &name_matches,
                &desc_matches,
                &seen_intent_targets,
            ) {
                seen_intent_targets.insert(target_term.clone());
                matched_terms.insert(target_term.clone());
                intent_matches.push((task_tok.clone(), target_term));
                score += intent_score;
            }
        }
    }

    let has_match = !name_matches.is_empty()
        || !desc_matches.is_empty()
        || !path_matches.is_empty()
        || !intent_matches.is_empty();
    if !has_match || score == 0 {
        return None;
    }

    if !name_tokens.is_empty()
        && name_tokens
            .iter()
            .all(|tok| exact_name_tokens.contains(tok))
    {
        score += SCORE_FULL_NAME_BONUS;
    }

    let mut reasons = Vec::new();
    if !name_matches.is_empty() {
        reasons.push(format!("Name matches: {}", join_terms(&name_matches)));
    }
    if !desc_matches.is_empty() {
        reasons.push(format!(
            "Description matches: {}",
            join_terms(&desc_matches)
        ));
    }
    if !path_matches.is_empty() {
        reasons.push(format!("Path matches: {}", join_terms(&path_matches)));
    }
    for (trigger, target) in &intent_matches {
        reasons.push(format!("Intent match: {trigger} -> {target}"));
    }

    if pinned {
        score += SCORE_PINNED_BOOST;
        reasons.push("Pinned for this project".to_owned());
    }

    Some(SkillRecommendation {
        name: skill.name.clone(),
        description: skill.description.clone(),
        scope: skill_scope(&skill.path, project_root).to_owned(),
        score,
        reasons,
        matched_terms: matched_terms.into_iter().collect(),
        pinned,
    })
}

#[allow(clippy::too_many_arguments)]
fn best_intent_target(
    task_tok: &str,
    targets: &[&str],
    name_tokens: &[String],
    desc_tokens: &[String],
    path_tokens: &[String],
    name_matches: &BTreeSet<String>,
    desc_matches: &BTreeSet<String>,
    seen_intent_targets: &HashSet<String>,
) -> Option<(u32, String)> {
    let mut best: Option<(u32, String)> = None;

    for &raw_target in targets {
        for target in tokenize(raw_target) {
            if target == task_tok
                || seen_intent_targets.contains(&target)
                || name_matches.contains(&target)
                || desc_matches.contains(&target)
            {
                continue;
            }

            let candidate = if let Some(m) = match_token_against(&target, name_tokens) {
                let s = match &m {
                    TokenMatch::Exact(_) => SCORE_INTENT_NAME_EXACT,
                    TokenMatch::Partial(_) => SCORE_INTENT_NAME_PARTIAL,
                };
                Some((s, m.term().to_owned()))
            } else if let Some(m) = match_token_against(&target, desc_tokens) {
                Some((SCORE_INTENT_OTHER, m.term().to_owned()))
            } else {
                match_token_against(&target, path_tokens)
                    .map(|m| (SCORE_INTENT_OTHER, m.term().to_owned()))
            };

            if let Some((cand_score, cand_term)) = candidate {
                if seen_intent_targets.contains(&cand_term)
                    || name_matches.contains(&cand_term)
                    || desc_matches.contains(&cand_term)
                {
                    continue;
                }
                let replace = match &best {
                    None => true,
                    Some((best_score, _)) => cand_score > *best_score,
                };
                if replace {
                    best = Some((cand_score, cand_term));
                }
            }
        }
    }

    best
}

fn matches_intent_trigger(task_tok: &str, triggers: &[&str]) -> bool {
    triggers.iter().any(|&trigger| {
        task_tok == trigger
            || (trigger.len() >= MIN_TRIGGER_PREFIX_LEN && task_tok.starts_with(trigger))
    })
}

fn match_token_against(needle: &str, candidates: &[String]) -> Option<TokenMatch> {
    if let Some(exact) = candidates.iter().find(|cand| cand.as_str() == needle) {
        return Some(TokenMatch::Exact(exact.clone()));
    }

    let mut substring_hit: Option<&String> = None;
    for cand in candidates {
        let min_len = needle.len().min(cand.len());
        if min_len >= MIN_PREFIX_MATCH_LEN && (cand.starts_with(needle) || needle.starts_with(cand))
        {
            return Some(TokenMatch::Partial(cand.clone()));
        }
        if substring_hit.is_none()
            && min_len >= MIN_SUBSTRING_MATCH_LEN
            && (cand.contains(needle) || needle.contains(cand))
        {
            substring_hit = Some(cand);
        }
    }

    substring_hit.map(|cand| TokenMatch::Partial(cand.clone()))
}

fn extract_path_tokens(
    skill_path: &Path,
    project_root: &Path,
    name_tokens: &[String],
) -> Vec<String> {
    let relative_or_full = skill_path.strip_prefix(project_root).unwrap_or(skill_path);
    let dir_path = relative_or_full.parent().unwrap_or(relative_or_full);
    let raw = dir_path.to_string_lossy();
    let name_set: HashSet<&str> = name_tokens.iter().map(String::as_str).collect();

    tokenize(&raw)
        .into_iter()
        .filter(|tok| {
            !GENERIC_PATH_TOKENS.contains(&tok.as_str()) && !name_set.contains(tok.as_str())
        })
        .collect()
}

fn tokenize(input: &str) -> Vec<String> {
    let folded = fold_turkish_lowercase(input);
    let mut tokens = Vec::new();
    let mut seen = HashSet::new();

    for part in folded.split(|ch: char| !ch.is_alphanumeric()) {
        if part.chars().count() < 2 || STOP_WORDS.contains(&part) {
            continue;
        }
        if seen.insert(part.to_owned()) {
            tokens.push(part.to_owned());
        }
    }

    tokens
}

fn fold_turkish_lowercase(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'İ' | 'I' | 'ı' => out.push('i'),
            'Ç' | 'ç' => out.push('c'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ö' | 'ö' => out.push('o'),
            'Ş' | 'ş' => out.push('s'),
            'Ü' | 'ü' => out.push('u'),
            // Strip combining dot above produced by Unicode lowercase of 'İ' if already normalized.
            '\u{0307}' => {}
            _ => {
                for lower in ch.to_lowercase() {
                    if lower != '\u{0307}' {
                        out.push(lower);
                    }
                }
            }
        }
    }
    out
}

fn join_terms(terms: &BTreeSet<String>) -> String {
    terms.iter().cloned().collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn skill(name: &str, description: &str, path: &str) -> SkillSummary {
        SkillSummary {
            name: name.to_owned(),
            description: description.to_owned(),
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn empty_or_stopword_only_task_returns_empty_vec() {
        let root = Path::new("/repo");
        let skills = vec![skill(
            "debugging",
            "Find and fix bugs systematically",
            "/global/debugging/SKILL.md",
        )];
        let prefs = SkillPreferences {
            pinned: vec!["debugging".to_owned()],
            disabled: Vec::new(),
        };

        assert!(recommend_skills("", &skills, &prefs, root, 5).is_empty());
        assert!(recommend_skills("   \t\n  ", &skills, &prefs, root, 5).is_empty());
        assert!(recommend_skills("a and the ve bu icin", &skills, &prefs, root, 5).is_empty());
    }

    #[test]
    fn exact_skill_name_match_ranks_highest_with_clear_reason() {
        let root = Path::new("/repo");
        let skills = vec![
            skill(
                "code-review",
                "Review diffs and debugging leftovers",
                "/global/code-review/SKILL.md",
            ),
            skill(
                "debugging",
                "Root cause analysis for runtime errors",
                "/global/debugging/SKILL.md",
            ),
            skill(
                "diagnose-helper",
                "Helps debugging failures in CI",
                "/global/diagnose-helper/SKILL.md",
            ),
        ];

        let recs = recommend_skills(
            "Need debugging help",
            &skills,
            &SkillPreferences::default(),
            root,
            5,
        );

        assert!(!recs.is_empty());
        assert_eq!(recs[0].name, "debugging");
        assert!(recs[0].score > recs[1].score);
        assert!(recs[0]
            .reasons
            .iter()
            .any(|r| r == "Name matches: debugging"));
        assert_eq!(recs[0].scope, "global");
    }

    #[test]
    fn turkish_task_prompt_matches_english_skill_via_intent_map() {
        let root = Path::new("/repo");
        let skills = vec![
            skill(
                "systematic-debugging",
                "Investigate root cause before proposing fixes",
                "/repo/.dingo/skills/systematic-debugging/SKILL.md",
            ),
            skill(
                "frontend-design",
                "Build distinctive web interfaces",
                "/global/frontend-design/SKILL.md",
            ),
            skill(
                "security-audit",
                "Audit codebases for vulnerabilities",
                "/global/security-audit/SKILL.md",
            ),
        ];

        let debug_recs = recommend_skills(
            "Uygulamadaki bu hata icin cozum bul ve duzelt",
            &skills,
            &SkillPreferences::default(),
            root,
            5,
        );
        assert!(!debug_recs.is_empty());
        assert_eq!(debug_recs[0].name, "systematic-debugging");
        assert_eq!(debug_recs[0].scope, "project");
        assert!(debug_recs[0]
            .reasons
            .iter()
            .any(|r| r.starts_with("Intent match: hata -> ")));

        let sec_recs = recommend_skills(
            "API güvenlik açığı kontrolü yap",
            &skills,
            &SkillPreferences::default(),
            root,
            5,
        );
        assert!(!sec_recs.is_empty());
        assert_eq!(sec_recs[0].name, "security-audit");
        assert!(sec_recs[0]
            .reasons
            .iter()
            .any(|r| r.starts_with("Intent match: guvenlik -> security")));

        let ui_recs = recommend_skills(
            "Arayüz tasarımı ve CSS düzeni",
            &skills,
            &SkillPreferences::default(),
            root,
            5,
        );
        assert!(!ui_recs.is_empty());
        assert_eq!(ui_recs[0].name, "frontend-design");
    }

    #[test]
    fn disabled_skills_are_excluded_even_on_exact_match() {
        let root = Path::new("/repo");
        let skills = vec![
            skill(
                "tdd",
                "Test-driven development workflow",
                "/global/tdd/SKILL.md",
            ),
            skill(
                "testing-guide",
                "Write unit and integration tests",
                "/global/testing-guide/SKILL.md",
            ),
        ];
        let prefs = SkillPreferences {
            pinned: Vec::new(),
            disabled: vec!["TDD".to_owned()],
        };

        let recs = recommend_skills("tdd", &skills, &prefs, root, 5);
        assert!(recs.iter().all(|r| r.name != "tdd"));
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].name, "testing-guide");
    }

    #[test]
    fn pinned_skills_receive_boost_and_reason_when_matched() {
        let root = Path::new("/repo");
        let skills = vec![
            skill(
                "alpha-review",
                "Code review checklist",
                "/global/alpha-review/SKILL.md",
            ),
            skill(
                "zeta-review",
                "Code review checklist",
                "/global/zeta-review/SKILL.md",
            ),
            skill(
                "unrelated-skill",
                "Audio rendering pipeline",
                "/global/unrelated-skill/SKILL.md",
            ),
        ];
        let prefs = SkillPreferences {
            pinned: vec!["zeta-review".to_owned(), "unrelated-skill".to_owned()],
            disabled: Vec::new(),
        };

        let recs = recommend_skills("review", &skills, &prefs, root, 5);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].name, "zeta-review");
        assert!(recs[0].pinned);
        assert_eq!(recs[0].score, recs[1].score + SCORE_PINNED_BOOST);
        assert!(recs[0]
            .reasons
            .iter()
            .any(|r| r == "Pinned for this project"));
        assert!(!recs[1].pinned);
    }

    #[test]
    fn limit_is_respected_and_tie_breaking_is_deterministic() {
        let root = Path::new("/repo");
        let skills = vec![
            skill(
                "charlie",
                "Build pipeline helper",
                "/global/charlie/SKILL.md",
            ),
            skill("alpha", "Build pipeline helper", "/global/alpha/SKILL.md"),
            skill("bravo", "Build pipeline helper", "/global/bravo/SKILL.md"),
            skill("delta", "Build pipeline helper", "/global/delta/SKILL.md"),
            skill("echo", "Build pipeline helper", "/global/echo/SKILL.md"),
            skill(
                "foxtrot",
                "Build pipeline helper",
                "/global/foxtrot/SKILL.md",
            ),
        ];
        let prefs = SkillPreferences {
            pinned: vec!["echo".to_owned()],
            disabled: Vec::new(),
        };

        // Explicit limit = 3
        let top3 = recommend_skills("pipeline", &skills, &prefs, root, 3);
        let names3: Vec<&str> = top3.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names3, vec!["echo", "alpha", "bravo"]);

        // limit == 0 defaults to 5
        let top_default = recommend_skills("pipeline", &skills, &prefs, root, 0);
        let names_default: Vec<&str> = top_default.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names_default,
            vec!["echo", "alpha", "bravo", "charlie", "delta"]
        );
    }

    #[test]
    fn matched_terms_are_deduplicated_and_sorted() {
        let root = Path::new("/repo");
        let skills = vec![skill(
            "test-runner",
            "Run regression tests and test suites for test coverage",
            "/global/testing/test-runner/SKILL.md",
        )];

        let recs = recommend_skills(
            "test regression test coverage regression",
            &skills,
            &SkillPreferences::default(),
            root,
            5,
        );

        assert_eq!(recs.len(), 1);
        let terms = &recs[0].matched_terms;
        assert!(!terms.is_empty());
        let mut expected = terms.clone();
        expected.sort();
        expected.dedup();
        assert_eq!(terms, &expected);
        assert!(terms.contains(&"test".to_owned()));
        assert!(terms.contains(&"regression".to_owned()));
    }

    #[test]
    fn path_group_hint_matches_without_leaking_project_root_segments() {
        let root = Path::new("/workspace/security-portal");
        let skills = vec![
            skill(
                "formatter",
                "Formats source code",
                "/workspace/security-portal/.dingo/skills/formatter/SKILL.md",
            ),
            skill(
                "audit-helper",
                "Checks project files",
                "/global/packs/security/audit-helper/SKILL.md",
            ),
        ];

        let recs = recommend_skills("security", &skills, &SkillPreferences::default(), root, 5);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].name, "audit-helper");
        assert!(recs[0]
            .reasons
            .iter()
            .any(|r| r == "Path matches: security"));
    }

    #[test]
    fn recommendation_serializes_cleanly_to_json() {
        let rec = SkillRecommendation {
            name: "tdd".to_owned(),
            description: "Test-driven development".to_owned(),
            scope: "project".to_owned(),
            score: 42,
            reasons: vec!["Name matches: tdd".to_owned()],
            matched_terms: vec!["tdd".to_owned()],
            pinned: true,
        };
        let json = serde_json::to_string(&rec).expect("serialize");
        let decoded: SkillRecommendation = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, rec);
    }
}
