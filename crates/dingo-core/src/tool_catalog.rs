//! Deferred tool catalogue and skill budget accounting for Dingo prompts.
//!
//! Large tool sets and skill lists do not fit next to the conversation. This module keeps the
//! prompt small: tools are rendered as inline schemas, one-line summaries, or bare names, and a
//! query-driven [`ToolCatalog::search_and_activate`] promotes a deferred tool back to a full
//! schema on demand. [`apply_skill_budget`] caps skill descriptions and downgrades the remainder
//! to name-only entries once the character budget is spent.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much of a tool's schema is sent to the model by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTier {
    /// Always rendered with its full schema.
    Inline,
    /// Rendered as a single `name: description` line.
    Summary,
    /// Rendered as a name only, until a search activates it.
    Deferred,
}

/// One tool exposed to the prompt, with the schema that the model needs to call it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCatalogEntry {
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub tier: ToolTier,
    pub source: String,
}

impl PartialEq for ToolCatalogEntry {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.schema == other.schema
            && self.tier == other.tier
            && self.source == other.source
    }
}

impl Eq for ToolCatalogEntry {}

/// Prompt-ready projection of a [`ToolCatalog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCatalogPromptView {
    /// Tools whose full schema goes into the prompt.
    pub inline_schemas: Vec<ToolCatalogEntry>,
    /// One line per summary-tier tool, formatted as `name: <first 12 words>`.
    pub summary_lines: Vec<String>,
    /// Names of deferred tools that are not activated yet.
    pub deferred_names: Vec<String>,
    /// Number of catalog tools activated by a search.
    pub activated_count: usize,
}

/// One skill as it enters the budget calculation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillBudgetInput {
    pub name: String,
    pub description: String,
}

/// Result of [`apply_skill_budget`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillBudgetReport {
    /// Skills that keep a truncated description.
    pub full_entries: Vec<(String, String)>,
    /// Skills downgraded to their name only.
    pub name_only_entries: Vec<String>,
    /// Characters emitted across all entries.
    pub total_chars: usize,
    /// Rough token estimate, four characters per token.
    pub estimated_tokens: usize,
    /// Number of skills downgraded to name-only entries.
    pub downgraded_count: usize,
}

/// Number of description words kept for a summary-tier render.
const SUMMARY_WORDS: usize = 12;

/// Tool entries plus the set of names promoted by [`ToolCatalog::search_and_activate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCatalog {
    entries: Vec<ToolCatalogEntry>,
    activated: BTreeSet<String>,
}

impl ToolCatalog {
    /// Build a catalogue from its entries; nothing is activated yet.
    pub fn new(entries: Vec<ToolCatalogEntry>) -> Self {
        Self {
            entries,
            activated: BTreeSet::new(),
        }
    }

    /// Project the catalogue into the three prompt tiers.
    ///
    /// Inline tools and activated tools carry their full schema, summary-tier tools collapse to
    /// `name: <first 12 words>`, and every remaining deferred tool becomes a bare name.
    pub fn render_prompt_view(&self) -> ToolCatalogPromptView {
        let mut inline_schemas = Vec::new();
        let mut summary_lines = Vec::new();
        let mut deferred_names = Vec::new();
        let mut activated_count = 0;

        for entry in &self.entries {
            let activated = self.activated.contains(&entry.name);
            if activated {
                activated_count += 1;
            }

            match entry.tier {
                ToolTier::Inline => inline_schemas.push(entry.clone()),
                ToolTier::Summary => {
                    if activated {
                        inline_schemas.push(entry.clone());
                    } else {
                        summary_lines.push(format!(
                            "{}: {}",
                            entry.name,
                            first_words(&entry.description, SUMMARY_WORDS)
                        ));
                    }
                }
                ToolTier::Deferred => {
                    if activated {
                        inline_schemas.push(entry.clone());
                    } else {
                        deferred_names.push(entry.name.clone());
                    }
                }
            }
        }

        ToolCatalogPromptView {
            inline_schemas,
            summary_lines,
            deferred_names,
            activated_count,
        }
    }

    /// Find tools matching every query token and activate the non-inline hits.
    ///
    /// Matching is case-insensitive and covers name, description, and source. Higher-scoring hits
    /// come first, ties break on name order, and `limit == 0` means no truncation. Matched tools
    /// return with their full schema regardless of tier.
    pub fn search_and_activate(&mut self, query: &str, limit: usize) -> Vec<ToolCatalogEntry> {
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|token| token.to_lowercase())
            .filter(|token| !token.is_empty())
            .collect();
        if tokens.is_empty() {
            return Vec::new();
        }

        let mut scored: Vec<(usize, &ToolCatalogEntry)> = Vec::new();
        for entry in &self.entries {
            let haystack =
                format!("{} {} {}", entry.name, entry.description, entry.source).to_lowercase();
            let score = tokens
                .iter()
                .filter(|token| haystack.contains(token.as_str()))
                .count();
            if score == tokens.len() {
                scored.push((score, entry));
            }
        }

        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.name.cmp(&right.1.name))
        });

        let take = if limit == 0 {
            scored.len()
        } else {
            limit.min(scored.len())
        };

        let matched: Vec<ToolCatalogEntry> = scored
            .into_iter()
            .take(take)
            .map(|(_, entry)| entry.clone())
            .collect();

        for entry in &matched {
            if entry.tier != ToolTier::Inline {
                self.activated.insert(entry.name.clone());
            }
        }

        matched
    }

    /// Whether a tool was activated by a search.
    pub fn is_activated(&self, name: &str) -> bool {
        self.activated.contains(name)
    }
}

/// Cap skill descriptions and downgrade the tail to name-only entries once the budget is spent.
///
/// Each description is truncated to at most `max_desc_chars` characters on a UTF-8 boundary. Every
/// entry costs its name plus its kept description; the first entry that would push `total_chars`
/// past `total_char_budget` and every entry after it drop to `name_only_entries` and raise
/// `downgraded_count`.
pub fn apply_skill_budget(
    skills: &[SkillBudgetInput],
    max_desc_chars: usize,
    total_char_budget: usize,
) -> SkillBudgetReport {
    let mut full_entries: Vec<(String, String)> = Vec::new();
    let mut name_only_entries: Vec<String> = Vec::new();
    let mut total_chars = 0;
    let mut downgraded_count = 0;
    let mut budget_spent = false;

    for skill in skills {
        let name_cost = skill.name.chars().count();
        let capped = cap_chars(&skill.description, max_desc_chars);
        let full_cost = name_cost + capped.chars().count();

        if budget_spent || total_chars + full_cost > total_char_budget {
            budget_spent = true;
            downgraded_count += 1;
            total_chars += name_cost;
            name_only_entries.push(skill.name.clone());
        } else {
            total_chars += full_cost;
            full_entries.push((skill.name.clone(), capped));
        }
    }

    SkillBudgetReport {
        full_entries,
        name_only_entries,
        total_chars,
        estimated_tokens: total_chars.div_ceil(4),
        downgraded_count,
    }
}

/// Keep at most `max` characters, cutting on a UTF-8 boundary.
fn cap_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// First `count` whitespace-separated words, joined with single spaces.
fn first_words(text: &str, count: usize) -> String {
    text.split_whitespace()
        .take(count)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(name: &str, description: &str, tier: ToolTier, source: &str) -> ToolCatalogEntry {
        ToolCatalogEntry {
            name: name.to_string(),
            description: description.to_string(),
            schema: json!({ "name": name, "type": "object" }),
            tier,
            source: source.to_string(),
        }
    }

    fn three_tier_catalog() -> ToolCatalog {
        ToolCatalog::new(vec![
            entry(
                "read_file",
                "Read a file from disk",
                ToolTier::Inline,
                "core",
            ),
            entry(
                "web_search",
                "Search the web and return ranked results for a query",
                ToolTier::Summary,
                "core",
            ),
            entry(
                "deploy_stack",
                "Deploy a container stack to the cluster",
                ToolTier::Deferred,
                "ops",
            ),
        ])
    }

    #[test]
    fn renders_three_tiers() {
        let catalog = three_tier_catalog();
        let view = catalog.render_prompt_view();

        assert_eq!(view.inline_schemas.len(), 1);
        assert_eq!(view.inline_schemas[0].name, "read_file");
        assert_eq!(
            view.summary_lines,
            vec!["web_search: Search the web and return ranked results for a query".to_string()]
        );
        assert_eq!(view.deferred_names, vec!["deploy_stack".to_string()]);
        assert_eq!(view.activated_count, 0);
    }

    #[test]
    fn search_activates_deferred_tool_into_inline_schemas() {
        let mut catalog = three_tier_catalog();

        let matched = catalog.search_and_activate("container cluster", 5);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "deploy_stack");
        assert_eq!(
            matched[0].schema,
            json!({ "name": "deploy_stack", "type": "object" })
        );
        assert!(catalog.is_activated("deploy_stack"));

        let view = catalog.render_prompt_view();
        assert!(view.deferred_names.is_empty());
        assert_eq!(view.activated_count, 1);
        assert_eq!(view.inline_schemas.len(), 2);
        assert_eq!(view.inline_schemas[1].name, "deploy_stack");
    }

    #[test]
    fn search_activates_summary_tool_and_clears_its_line() {
        let mut catalog = three_tier_catalog();

        let matched = catalog.search_and_activate("ranked results", 0);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "web_search");

        let view = catalog.render_prompt_view();
        assert!(view.summary_lines.is_empty());
        assert_eq!(view.inline_schemas.len(), 2);
        assert_eq!(view.activated_count, 1);
    }

    #[test]
    fn search_is_case_insensitive_and_matches_source() {
        let mut catalog = three_tier_catalog();

        let matched = catalog.search_and_activate("OPS", 0);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "deploy_stack");

        let matched = catalog.search_and_activate("Web_SeArCh", 0);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "web_search");
    }

    #[test]
    fn search_requires_all_tokens_and_respects_limit() {
        let mut catalog = three_tier_catalog();

        assert!(catalog
            .search_and_activate("container nonexistenttoken", 0)
            .is_empty());

        let mut many = ToolCatalog::new(vec![
            entry("alpha_tool", "shared keyword", ToolTier::Deferred, "core"),
            entry("beta_tool", "shared keyword", ToolTier::Deferred, "core"),
            entry("gamma_tool", "shared keyword", ToolTier::Deferred, "core"),
        ]);
        let matched = many.search_and_activate("shared keyword", 2);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].name, "alpha_tool");
        assert_eq!(matched[1].name, "beta_tool");
        assert!(!many.is_activated("gamma_tool"));
    }

    #[test]
    fn search_with_blank_query_matches_nothing() {
        let mut catalog = three_tier_catalog();
        assert!(catalog.search_and_activate("   ", 0).is_empty());
        assert_eq!(catalog.render_prompt_view().activated_count, 0);
    }

    #[test]
    fn summary_line_caps_at_twelve_words() {
        let long =
            "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";
        let catalog = ToolCatalog::new(vec![entry("long_tool", long, ToolTier::Summary, "core")]);

        let view = catalog.render_prompt_view();
        assert_eq!(
            view.summary_lines,
            vec![
                "long_tool: one two three four five six seven eight nine ten eleven twelve"
                    .to_string()
            ]
        );
    }

    #[test]
    fn skill_budget_counts_downgraded_skills() {
        let skills = vec![
            SkillBudgetInput {
                name: "alpha".to_string(),
                description: "first".to_string(),
            },
            SkillBudgetInput {
                name: "beta".to_string(),
                description: "second".to_string(),
            },
            SkillBudgetInput {
                name: "gamma".to_string(),
                description: "third".to_string(),
            },
        ];

        // alpha costs 5 + 5 = 10 chars, beta would push past 10, so everything after downgrades.
        let report = apply_skill_budget(&skills, 64, 10);

        assert_eq!(
            report.full_entries,
            vec![("alpha".to_string(), "first".to_string())]
        );
        assert_eq!(
            report.name_only_entries,
            vec!["beta".to_string(), "gamma".to_string()]
        );
        assert_eq!(report.downgraded_count, 2);
        assert_eq!(report.total_chars, 10 + 4 + 5);
        assert_eq!(report.estimated_tokens, 19_usize.div_ceil(4));
    }

    #[test]
    fn skill_budget_truncates_descriptions_on_char_boundary() {
        let skills = vec![SkillBudgetInput {
            name: "unicode".to_string(),
            description: "çğıöşü çğıöşü".to_string(),
        }];

        let report = apply_skill_budget(&skills, 3, 1_000);
        assert_eq!(
            report.full_entries,
            vec![("unicode".to_string(), "çğı".to_string())]
        );
        assert_eq!(report.downgraded_count, 0);
        assert_eq!(report.total_chars, 7 + 3);
        assert_eq!(report.estimated_tokens, 10_usize.div_ceil(4));
    }

    #[test]
    fn skill_budget_zero_desc_chars_keeps_names_only_payloads() {
        let skills = vec![SkillBudgetInput {
            name: "bare".to_string(),
            description: "dropped".to_string(),
        }];

        let report = apply_skill_budget(&skills, 0, 1_000);
        assert_eq!(
            report.full_entries,
            vec![("bare".to_string(), String::new())]
        );
        assert_eq!(report.total_chars, 4);
        assert_eq!(report.estimated_tokens, 1);
    }

    #[test]
    fn skips_empty_inputs() {
        let catalog = ToolCatalog::new(Vec::new());
        let view = catalog.render_prompt_view();
        assert!(view.inline_schemas.is_empty());
        assert!(view.summary_lines.is_empty());
        assert!(view.deferred_names.is_empty());
        assert_eq!(view.activated_count, 0);

        let report = apply_skill_budget(&[], 40, 100);
        assert!(report.full_entries.is_empty());
        assert!(report.name_only_entries.is_empty());
        assert_eq!(report.total_chars, 0);
        assert_eq!(report.estimated_tokens, 0);
        assert_eq!(report.downgraded_count, 0);
    }

    #[test]
    fn entry_round_trips_through_json_with_snake_case_tiers() {
        let catalog = three_tier_catalog();
        let encoded = serde_json::to_string(&catalog).expect("catalog serializes");
        assert!(encoded.contains("\"inline\""));
        assert!(encoded.contains("\"summary\""));
        assert!(encoded.contains("\"deferred\""));

        let decoded: ToolCatalog = serde_json::from_str(&encoded).expect("catalog deserializes");
        assert_eq!(decoded, catalog);
    }
}
