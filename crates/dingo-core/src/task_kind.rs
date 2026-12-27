//! Heuristic classification of a prompt into the kind of task it asks for.

use serde::{Deserialize, Serialize};

/// Shape of the work a prompt asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Plan,
    Implement,
    Review,
    Debug,
    QuickFix,
}

impl TaskKind {
    /// Stable label used in reasons, logs, and serialized payloads.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Implement => "implement",
            Self::Review => "review",
            Self::Debug => "debug",
            Self::QuickFix => "quick_fix",
        }
    }
}

impl std::fmt::Display for TaskKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
/// Classifies a prompt into a coarse task kind using Turkish + English keyword heuristics.
///
/// The classifier is deliberately simple and deterministic. It normalizes case and
/// punctuation, then checks keyword groups in priority order: quick fix, review,
/// debug, plan, and finally `Implement` as the default. Matching is prefix-based on
/// words so inflected forms ("planla", "reviewing") still hit; multi-word phrases
/// must appear contiguously.
pub fn classify_task_kind(prompt: &str) -> TaskKind {
    let hay = normalize(prompt);
    if hay.is_empty() {
        return TaskKind::Implement;
    }
    if matches_any(&hay, QUICK_FIX_PATTERNS) {
        return TaskKind::QuickFix;
    }
    if matches_any(&hay, REVIEW_PATTERNS) {
        return TaskKind::Review;
    }
    if matches_any(&hay, DEBUG_PATTERNS) {
        return TaskKind::Debug;
    }
    if matches_any(&hay, PLAN_PATTERNS) {
        return TaskKind::Plan;
    }
    TaskKind::Implement
}
fn normalize(prompt: &str) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut pending_space = false;
    for ch in prompt.chars() {
        // Rust lowercases the Turkish capital dotted I into "i" plus a combining
        // dot, which would break keyword matching, so fold it explicitly.
        let mapped = if ch == 'İ' { 'i' } else { ch };
        for lower in mapped.to_lowercase() {
            if lower.is_alphanumeric() {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                }
                pending_space = false;
                out.push(lower);
            } else {
                pending_space = true;
            }
        }
    }
    out
}

/// Prefix-matches single words; matches multi-word phrases verbatim.
fn matches_any(haystack: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| {
        if pattern.contains(' ') {
            haystack.contains(pattern)
        } else {
            haystack
                .split_whitespace()
                .any(|word| word.starts_with(pattern))
        }
    })
}

const QUICK_FIX_PATTERNS: &[&str] = &[
    "typo",
    "typos",
    "rename",
    "renaming",
    "lint",
    "fmt",
    "format",
    "formatting",
    "whitespace",
    "one-liner",
    "oneliner",
    "readme",
    "cosmetic",
    "trivial",
    "indentation",
    "tek satır",
    "tek satir",
    "küçük düzeltme",
    "kucuk duzeltme",
    "ufak düzeltme",
    "yazım hatası",
    "yazim hatasi",
    "yeniden adlandır",
    "yeniden adlandir",
    "biçimlendir",
    "bicimlendir",
    "girinti",
];

const REVIEW_PATTERNS: &[&str] = &[
    "review",
    "reviewing",
    "audit",
    "inspect",
    "critique",
    "feedback",
    "code review",
    "diff review",
    "security review",
    "incele",
    "inceleme",
    "denetle",
    "gözden geçir",
    "gozden gecir",
    "değerlendir",
    "degerlendir",
    "eleştir",
    "elestir",
    "kontrol et",
    "vet",
];

const DEBUG_PATTERNS: &[&str] = &[
    "bug",
    "error",
    "panic",
    "crash",
    "exception",
    "traceback",
    "stack trace",
    "debug",
    "failing",
    "failure",
    "broken",
    "regression",
    "flaky",
    "reproduce",
    "hang",
    "hangs",
    "assert",
    "hata",
    "hatayı",
    "hatayi",
    "çök",
    "cokuyor",
    "bozuk",
    "düzelt",
    "duzelt",
    "başarısız",
    "basarisiz",
    "çalışmıyor",
    "calismiyor",
    "ayıkla",
    "ayikla",
    "sorun gider",
    "regresyon",
];

const PLAN_PATTERNS: &[&str] = &[
    "plan",
    "planning",
    "planla",
    "design",
    "architecture",
    "architect",
    "spec",
    "specification",
    "roadmap",
    "strategy",
    "approach",
    "proposal",
    "break down",
    "task breakdown",
    "tasarım",
    "tasarim",
    "tasarla",
    "mimari",
    "strateji",
    "yaklaşım",
    "yaklasim",
    "öneri",
    "oneri",
    "nasıl yap",
    "nasil yap",
    "görevlere böl",
    "gorevlere bol",
];
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_plan_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Plan the routing module and break it into tasks"),
            TaskKind::Plan
        );
        assert_eq!(
            classify_task_kind("Bu işi planla ve görevlere böl"),
            TaskKind::Plan
        );
        assert_eq!(
            classify_task_kind("Mimari yaklaşımı tasarla"),
            TaskKind::Plan
        );
    }

    #[test]
    fn classifies_review_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Review this diff for security issues"),
            TaskKind::Review
        );
        assert_eq!(
            classify_task_kind("Bu değişikliği gözden geçir"),
            TaskKind::Review
        );
        assert_eq!(
            classify_task_kind("İncele: hata yönetimi doğru mu?"),
            TaskKind::Review
        );
    }

    #[test]
    fn classifies_debug_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Tests are failing with a panic in the provider loop"),
            TaskKind::Debug
        );
        assert_eq!(
            classify_task_kind("Uygulama çöküyor, hatayı ayıkla"),
            TaskKind::Debug
        );
        assert_eq!(
            classify_task_kind("The build is broken after the refactor"),
            TaskKind::Debug
        );
    }

    #[test]
    fn classifies_quick_fix_prompts_in_turkish_and_english() {
        assert_eq!(
            classify_task_kind("Fix the typo in README"),
            TaskKind::QuickFix
        );
        assert_eq!(
            classify_task_kind("README'deki yazım hatasını düzelt"),
            TaskKind::QuickFix
        );
        assert_eq!(
            classify_task_kind("Rename the variable and run the linter"),
            TaskKind::QuickFix
        );
    }

    #[test]
    fn classifies_implementation_as_the_default() {
        assert_eq!(
            classify_task_kind("Add a retry loop to the HTTP client"),
            TaskKind::Implement
        );
        assert_eq!(
            classify_task_kind("HTTP istemcisine yeniden deneme döngüsü ekle"),
            TaskKind::Implement
        );
        assert_eq!(classify_task_kind("   "), TaskKind::Implement);
        assert_eq!(classify_task_kind(""), TaskKind::Implement);
    }
}
