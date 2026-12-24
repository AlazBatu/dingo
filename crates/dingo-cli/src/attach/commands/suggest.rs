use super::super::*;

/// Live slash-command / model autocomplete item displayed above the TUI input box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashSuggestion {
    pub label: String,
    pub insert_text: String,
    pub description: String,
}

const SLASH_COMMANDS: &[(&str, &str, &str)] = &[
    ("/new", "/new ", "Start a session"),
    ("/model", "/model ", "Choose the model"),
    ("/effort", "/effort ", "How long the model thinks"),
    ("/plan", "/plan ", "Ask for a plan, change nothing"),
    ("/diff", "/diff", "Look at the changed files"),
    ("/merge", "/merge", "Merge the changes into your branch"),
    ("/agents", "/agents", "Agents and the plan of this session"),
    ("/fork", "/fork", "Go on in a copy of this session"),
    ("/rename", "/rename ", "Give this session a name"),
    ("/rewind", "/rewind ", "Go back some turns, with the files"),
    ("/compact", "/compact", "Shorten what the model remembers"),
    ("/retry", "/retry", "Run the first message again"),
    ("/cancel", "/cancel", "Stop the agent"),
    ("/delete", "/delete", "Delete this session"),
    ("/copy", "/copy", "Copy the last answer"),
    ("/copy all", "/copy all", "Copy the whole conversation"),
    ("/export", "/export ", "Save the conversation to a file"),
    ("/search", "/search ", "Search all sessions, also old ones"),
    ("/goal", "/goal ", "Work until a check passes"),
    ("/pack", "/pack ", "Split a task between several agents"),
    ("/spawn", "/spawn ", "Start one agent for this session"),
    ("/advise", "/advise ", "Ask another model for its opinion"),
    ("/compare", "/compare ", "Give one task to several models"),
    ("/hunt", "/hunt ", "Look for bugs, change nothing"),
    ("/sniff", "/sniff", "Look for weak spots in the code"),
    (
        "/track",
        "/track ",
        "Find where a name or an error comes from",
    ),
    ("/workflow", "/workflow ", "Run a workflow"),
    ("/workflows", "/workflows", "Tasks with fixed steps"),
    (
        "/pages",
        "/pages",
        "Routines, bots, rooms, notes, costs, settings",
    ),
    ("/routines", "/routines", "Tasks that start by themselves"),
    ("/bots", "/bots", "Agents with a name and a role"),
    ("/rooms", "/rooms", "Several bots discuss one question"),
    ("/board", "/board", "Notes the agents share"),
    ("/meetings", "/meetings", "Transcripts of recorded meetings"),
    ("/costs", "/costs", "What the models cost"),
    (
        "/settings",
        "/settings",
        "Permissions, models and connections",
    ),
    ("/roles", "/roles", "List the roles of the pack"),
    ("/skill", "/skill ", "Read or use a skill"),
    ("/skills", "/skills", "List the skills"),
    ("/learn", "/learn", "Turn this session into a skill"),
    (
        "/learn explore",
        "/learn explore",
        "Suggest skills, write nothing",
    ),
    ("/memory", "/memory", "Notes about this project"),
    ("/remember", "/remember ", "Add a note about this project"),
    ("/handoff", "/handoff", "Write a hand-over note"),
    ("/usage", "/usage ", "Tokens used by this session"),
    ("/quota", "/quota", "What is left of your plans"),
    (
        "/quota refresh",
        "/quota refresh",
        "Ask the providers again",
    ),
    ("/context", "/context", "What fills the model's memory"),
    (
        "/compact-threshold",
        "/compact-threshold ",
        "When to shorten the memory by itself",
    ),
    (
        "/permissions",
        "/permissions ",
        "What agents may do without asking",
    ),
    ("/reviewer", "/reviewer ", "Turn the review on or off"),
    ("/tools", "/tools ", "Choose the tools agents may use"),
    ("/login", "/login", "Sign in and API keys"),
    ("/key", "/key ", "Save or remove an API key"),
    ("/mcp", "/mcp ", "MCP servers"),
    (
        "/merge-queue",
        "/merge-queue",
        "Merge all finished sessions in turn",
    ),
    ("/commits", "/commits", "Commits of this session"),
    (
        "/docs check",
        "/docs check",
        "Check the links in the project's docs",
    ),
    (
        "/docs resolve",
        "/docs resolve",
        "Mark the docs as up to date",
    ),
    ("/web", "/web", "Open Dingo in the browser"),
    ("/web stop", "/web stop", "Stop the browser page"),
    ("/theme", "/theme ", "Dark, light or like the terminal"),
    ("/paste", "/paste", "Add a picture from the clipboard"),
    ("/replay", "/replay", "Show the timeline of this session"),
    ("/reload", "/reload", "Read the project settings again"),
    (
        "/doctor",
        "/doctor",
        "Find out what is wrong with the setup",
    ),
    ("/help", "/help", "Every key"),
    ("/quit", "/quit", "Close. Sessions keep working."),
];

/// Every command with what it does.
pub(crate) fn all_commands() -> impl Iterator<Item = SlashSuggestion> {
    SLASH_COMMANDS
        .iter()
        .map(|&(label, insert_text, description)| SlashSuggestion {
            label: label.to_owned(),
            insert_text: insert_text.to_owned(),
            description: description.to_owned(),
        })
}

const BACKEND_CHOICES: &[(&str, &str)] = &[
    (
        "antigravity",
        "Google Cloud Code endpoint (Gemini 3 / Neon OAuth)",
    ),
    (
        "gemini",
        "Alias for antigravity (Gemini subscription OAuth)",
    ),
    ("claude-oauth", "Claude Code subscription OAuth endpoint"),
    ("claude", "Claude Code CLI subprocess"),
    ("opencode", "OpenCode CLI subprocess"),
    (
        "agy",
        "Antigravity CLI subprocess (Gemini 4 Neon/Carbon/Hydrogen)",
    ),
    ("openai", "OpenAI Chat Completions API (OPENAI_API_KEY)"),
    ("openrouter", "OpenRouter API gateway (OPENROUTER_API_KEY)"),
    ("deepseek", "DeepSeek API (DEEPSEEK_API_KEY)"),
    (
        "ollama",
        "Local Ollama OpenAI-compatible endpoint (offline)",
    ),
    ("anthropic", "Anthropic Messages API (ANTHROPIC_API_KEY)"),
    (
        "refuseless",
        "Refuseless OpenAI-compatible gateway (REFUSELESS_API_KEY)",
    ),
    ("codex", "OpenAI Codex CLI subprocess (codex exec --json)"),
];

const ROLE_CHOICES: &[(&str, &str)] = &[
    ("alpha", "Alpha — main chat & delegation role (default)"),
    ("hunter", "Hunter — implementation role"),
    ("scout", "Scout — read-only architect role"),
    ("watchdog", "Watchdog — independent diff review role"),
];

fn model_choices_for_backend(kind: CliKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        CliKind::Antigravity => &[
            ("gemini-3.8-flash-tiered", "Gemini Neon / 3.8 Flash Tiered"),
            ("gemini-3.5-flash-lite", "Gemini 3.5 Flash Lite"),
            ("gemini-3.1-flash-lite", "Gemini 3.1 Flash Lite"),
            ("gemini-3-pro-high", "Gemini 3 Pro High"),
        ],
        CliKind::ClaudeOauth | CliKind::Claude => &[
            ("claude-sonnet-5-5", "Claude Sonnet 5.5 (default)"),
            ("claude-opus-5-5", "Claude Opus 5.5"),
            ("claude-sonnet-4-5", "Claude Sonnet 4.5"),
            ("claude-opus-4-5", "Claude Opus 4.5"),
        ],
        CliKind::OpenCode => &[
            (
                "anthropic/claude-sonnet-4-5",
                "Anthropic Sonnet 4.5 via OpenCode",
            ),
            ("openai/gpt-5", "OpenAI GPT-5 via OpenCode"),
        ],
        CliKind::Agy => &[
            ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
            ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
            ("gemini-4-carbon-high", "Gemini 4 Carbon (High)"),
            ("gemini-4-hydrogen-high", "Gemini 4 Hydrogen (High)"),
            (
                "claude-opus-5-5-high",
                "Claude Opus 5.5 (High) via Antigravity",
            ),
        ],
        CliKind::OpenAi => &[
            ("gpt-5.4", "OpenAI GPT-5.4 (default)"),
            ("gpt-4.1", "OpenAI GPT-4.1"),
            ("o3", "OpenAI o3 reasoning"),
            ("o4-mini", "OpenAI o4-mini"),
        ],
        CliKind::OpenRouter => &[
            (
                "anthropic/claude-sonnet-4.5",
                "Claude Sonnet 4.5 via OpenRouter",
            ),
            ("openai/gpt-5.4", "GPT-5.4 via OpenRouter"),
            ("google/gemini-2.5-pro", "Gemini 2.5 Pro via OpenRouter"),
            ("deepseek/deepseek-r1", "DeepSeek R1 via OpenRouter"),
        ],
        CliKind::DeepSeek => &[
            ("deepseek-chat", "DeepSeek V3 Chat (default)"),
            ("deepseek-reasoner", "DeepSeek R1 Reasoner"),
        ],
        CliKind::Ollama => &[
            ("qwen2.5-coder:14b", "Qwen 2.5 Coder 14B (default)"),
            ("qwen2.5-coder:32b", "Qwen 2.5 Coder 32B"),
            ("deepseek-r1:14b", "DeepSeek R1 14B"),
            ("llama3.3", "Llama 3.3"),
        ],
        CliKind::Anthropic => &[
            ("claude-sonnet-5-5", "Claude Sonnet 5.5 (default)"),
            ("claude-opus-5-5", "Claude Opus 5.5"),
            ("claude-sonnet-4-5", "Claude Sonnet 4.5"),
        ],
        CliKind::Refuseless => &[
            (
                "deepseek-v4.1-flash-abliterated-fast",
                "DeepSeek V4.1 Flash Abliterated Fast (default)",
            ),
            (
                "deepseek-v4.1-flash-abliterated",
                "DeepSeek V4.1 Flash Abliterated",
            ),
            ("deepseek-v4.1-flash-fast", "DeepSeek V4.1 Flash Fast"),
            ("kimi-k3.1-pro-abliterated", "Kimi K3.1 Pro Abliterated"),
            ("kimi-k3.1-pro", "Kimi K3.1 Pro"),
            ("kimi-3.1-pro-fast", "Kimi 3.1 Pro Fast"),
            ("glm-5.3-abliterated", "GLM 5.3 Abliterated"),
            ("glm-5.3-flash-abliterated", "GLM 5.3 Flash Abliterated"),
            ("qwen4-35b-abliterated", "Qwen 4 35B Abliterated"),
            ("qwen4-35b", "Qwen 4 35B"),
            ("minimax-m3.1-flash", "MiniMax M3.1 Flash"),
            ("ergo-1.0", "Ergo 1.0"),
        ],
        CliKind::Codex => &[
            ("gpt-5.4", "GPT-5.4 via Codex CLI"),
            ("o3", "o3 via Codex CLI"),
            ("o4-mini", "o4-mini via Codex CLI"),
        ],
    }
}

fn suggest_models_for_backend(
    kind: CliKind,
    query: &str,
    trailing_space: bool,
    cmd_prefix: &str,
    quota: Option<&QuotaSnapshot>,
) -> Vec<SlashSuggestion> {
    let q = query.trim().to_ascii_lowercase();
    let live_entries: Vec<(String, String)> = match kind {
        CliKind::Antigravity => quota
            .and_then(|snap| snap.provider("antigravity"))
            .map(|p| {
                p.models
                    .iter()
                    .map(|m| {
                        let mut desc = m
                            .display_name
                            .clone()
                            .unwrap_or_else(|| "Antigravity live model".to_owned());
                        if let Some(rem) = m.remaining_pct {
                            desc.push_str(&format!(" ({rem}% left)"));
                        }
                        (m.id.clone(), desc)
                    })
                    .collect()
            })
            .unwrap_or_default(),
        CliKind::OpenCode => quota
            .and_then(|snap| snap.provider("opencode"))
            .map(|p| {
                p.models
                    .iter()
                    .map(|m| (m.id.clone(), "OpenCode model".to_owned()))
                    .collect()
            })
            .unwrap_or_default(),
        CliKind::Agy => quota
            .and_then(|snap| snap.provider("agy"))
            .map(|p| {
                p.models
                    .iter()
                    .map(|m| {
                        let desc = m
                            .display_name
                            .clone()
                            .unwrap_or_else(|| "Antigravity CLI model".to_owned());
                        (m.id.clone(), desc)
                    })
                    .collect()
            })
            .unwrap_or_default(),
        CliKind::ClaudeOauth
        | CliKind::Claude
        | CliKind::OpenAi
        | CliKind::OpenRouter
        | CliKind::DeepSeek
        | CliKind::Ollama
        | CliKind::Anthropic
        | CliKind::Refuseless
        | CliKind::Codex => Vec::new(),
    };

    let candidates: Vec<(String, String)> = if !live_entries.is_empty() {
        live_entries
    } else {
        model_choices_for_backend(kind)
            .iter()
            .map(|(m, desc)| ((*m).to_owned(), (*desc).to_owned()))
            .collect()
    };

    if candidates.iter().any(|(m, _)| m.eq_ignore_ascii_case(&q)) && !trailing_space {
        return Vec::new();
    }

    candidates
        .into_iter()
        .filter(|(m, d)| {
            q.is_empty()
                || m.to_ascii_lowercase().contains(&q)
                || d.to_ascii_lowercase().contains(&q)
        })
        .take(12)
        .map(|(m, description)| SlashSuggestion {
            insert_text: format!("{cmd_prefix} {m}"),
            label: m,
            description,
        })
        .collect()
}

/// Computes live autocomplete suggestions for `/` commands, `/worker`, and `/model`.
#[cfg(test)]
pub fn compute_slash_suggestions(input: &str) -> Vec<SlashSuggestion> {
    compute_slash_suggestions_with_quota(input, None)
}

/// Same as [`compute_slash_suggestions`] with optional live provider catalogs from `quota`.
#[cfg(test)]
pub fn compute_slash_suggestions_with_quota(
    input: &str,
    quota: Option<&QuotaSnapshot>,
) -> Vec<SlashSuggestion> {
    compute_input_suggestions(input, quota, &[])
}

fn truncate_skill_desc(desc: &str) -> String {
    const MAX_CHARS: usize = 60;
    let trimmed = desc.trim();
    if trimmed.is_empty() {
        return "SKILL.md".to_owned();
    }
    let mut chars = trimmed.chars();
    let short: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn filter_skill_suggestions(
    skills: &[dingo_core::skills::SkillSummary],
    query: &str,
    label_prefix: &str,
    insert_prefix: &str,
    insert_suffix: &str,
) -> Vec<SlashSuggestion> {
    let q = query.trim().to_ascii_lowercase();
    let mut prefix_hits = Vec::new();
    let mut substr_hits = Vec::new();
    for s in skills {
        let name_lc = s.name.to_ascii_lowercase();
        let desc_lc = s.description.to_ascii_lowercase();
        let item = SlashSuggestion {
            label: format!("{label_prefix}{}", s.name),
            insert_text: format!("{insert_prefix}{}{insert_suffix}", s.name),
            description: truncate_skill_desc(&s.description),
        };
        if q.is_empty() || name_lc.starts_with(&q) {
            prefix_hits.push(item);
        } else if name_lc.contains(&q) || desc_lc.contains(&q) {
            substr_hits.push(item);
        }
    }
    prefix_hits.extend(substr_hits);
    prefix_hits.truncate(12);
    prefix_hits
}

/// Computes live autocomplete suggestions for `/` commands, `/skill <name>`, and inline `$skill`.
pub fn compute_input_suggestions(
    input: &str,
    quota: Option<&QuotaSnapshot>,
    skills: &[dingo_core::skills::SkillSummary],
) -> Vec<SlashSuggestion> {
    // Inline `$skill` autocomplete anywhere in the prompt (at the active trailing token).
    if !skills.is_empty() && !input.ends_with(char::is_whitespace) {
        let token_start = input
            .rfind(char::is_whitespace)
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let token = &input[token_start..];
        if let Some(query) = token.strip_prefix('$') {
            let prefix = &input[..token_start];
            return filter_skill_suggestions(skills, query, "$", &format!("{prefix}$"), " ");
        }
    }

    if !input.starts_with('/') {
        return Vec::new();
    }

    // `/skill` and `/skill <prefix>` open the live discovered skill catalog.
    if input == "/skill" && !skills.is_empty() {
        return filter_skill_suggestions(skills, "", "", "/skill ", " ");
    }
    if let Some(after) = input.strip_prefix("/skill ") {
        let trailing_space = after.ends_with(char::is_whitespace);
        let parts: Vec<&str> = after.split_whitespace().collect();
        if parts.is_empty() {
            return filter_skill_suggestions(skills, "", "", "/skill ", " ");
        }
        if parts.len() == 1 && !trailing_space {
            return filter_skill_suggestions(skills, parts[0], "", "/skill ", " ");
        }
        return Vec::new();
    }

    // `/model` and `/alpha` open their backend list right away, without a trailing space.
    // `/key` without a trailing space executes ShowApiKeys on Enter; `/key ` lists providers.
    if input == "/model" || input == "/alpha" || input == "/worker" {
        let normalized = if input == "/worker" { "/alpha" } else { input };
        return compute_input_suggestions(&format!("{normalized} "), quota, skills);
    }

    if let Some(after) = input.strip_prefix("/key ") {
        const KEY_PROVIDERS: &[(&str, &str)] = &[
            ("anthropic", "Anthropic API (ANTHROPIC_API_KEY)"),
            ("refuseless", "Refuseless gateway (REFUSELESS_API_KEY)"),
            ("openai", "OpenAI API (OPENAI_API_KEY)"),
            ("openrouter", "OpenRouter API (OPENROUTER_API_KEY)"),
            ("deepseek", "DeepSeek API (DEEPSEEK_API_KEY)"),
        ];
        let trailing_space = after.ends_with(char::is_whitespace);
        let parts: Vec<&str> = after.split_whitespace().collect();
        if parts.is_empty() {
            return KEY_PROVIDERS
                .iter()
                .map(|(p, desc)| SlashSuggestion {
                    label: (*p).to_owned(),
                    insert_text: format!("/key {p} "),
                    description: (*desc).to_owned(),
                })
                .collect();
        }
        if parts.len() == 1 && !trailing_space {
            let q = parts[0].to_ascii_lowercase();
            return KEY_PROVIDERS
                .iter()
                .filter(|(p, _)| p.starts_with(&q))
                .map(|(p, desc)| SlashSuggestion {
                    label: (*p).to_owned(),
                    insert_text: format!("/key {p} "),
                    description: (*desc).to_owned(),
                })
                .collect();
        }
        let provider = parts[0].to_ascii_lowercase();
        let valid_provider = KEY_PROVIDERS.iter().any(|(p, _)| *p == provider);
        if valid_provider
            && parts.len() == 2
            && !trailing_space
            && parts[1].len() >= 2
            && "clear".starts_with(&parts[1].to_ascii_lowercase())
        {
            return vec![SlashSuggestion {
                label: "clear".to_owned(),
                insert_text: format!("/key {provider} clear"),
                description: format!("Remove the stored {provider} API key"),
            }];
        }
        return Vec::new();
    }

    if let Some(after) = input.strip_prefix("/mcp ") {
        const MCP_SUBCOMMANDS: &[(&str, &str, &str)] = &[
            (
                "enable",
                "/mcp enable ",
                "Enable an MCP server in .mcp.json",
            ),
            (
                "disable",
                "/mcp disable ",
                "Disable an MCP server in .mcp.json",
            ),
            (
                "test",
                "/mcp test ",
                "Connect to an MCP server and list its tools",
            ),
            (
                "add",
                "/mcp add ",
                "Add/update a stdio MCP server (<name> <command> [args...])",
            ),
            (
                "remove",
                "/mcp remove ",
                "Remove an MCP server from .mcp.json",
            ),
        ];
        let trailing_space = after.ends_with(char::is_whitespace);
        let parts: Vec<&str> = after.split_whitespace().collect();
        let query = if parts.is_empty() {
            String::new()
        } else if parts.len() == 1 && !trailing_space {
            parts[0].to_ascii_lowercase()
        } else {
            return Vec::new();
        };
        return MCP_SUBCOMMANDS
            .iter()
            .filter(|(sub, _, _)| query.is_empty() || sub.starts_with(&query))
            .map(|(sub, insert, desc)| SlashSuggestion {
                label: (*sub).to_owned(),
                insert_text: (*insert).to_owned(),
                description: (*desc).to_owned(),
            })
            .collect();
    }

    if let Some(after) = input.strip_prefix("/learn ") {
        let after = after.trim();
        if after.is_empty() || "explore".starts_with(&after.to_ascii_lowercase()) {
            return vec![SlashSuggestion {
                label: "explore".to_owned(),
                insert_text: "/learn explore".to_owned(),
                description: "Suggest candidate skills without writing files".to_owned(),
            }];
        }
        return Vec::new();
    }

    if let Some(after) = input.strip_prefix("/alpha ") {
        let query = after.trim().to_ascii_lowercase();
        let exact_match = BACKEND_CHOICES
            .iter()
            .any(|(b, _)| b.eq_ignore_ascii_case(&query));
        if exact_match && !after.ends_with(char::is_whitespace) {
            return Vec::new();
        }
        return BACKEND_CHOICES
            .iter()
            .filter(|(b, _)| query.is_empty() || b.starts_with(&query))
            .map(|(b, desc)| SlashSuggestion {
                label: (*b).to_owned(),
                insert_text: format!("/alpha {b}"),
                description: (*desc).to_owned(),
            })
            .collect();
    }

    for prefix in ["/theme ", "/color "] {
        if let Some(after) = input.strip_prefix(prefix) {
            let query = after.trim().to_ascii_lowercase();
            let exact = super::super::theme::Theme::parse(&query).is_some();
            if exact && !after.ends_with(char::is_whitespace) {
                return Vec::new();
            }
            return super::super::theme::Theme::ALL
                .into_iter()
                .filter(|t| query.is_empty() || t.name().starts_with(&query))
                .map(|t| SlashSuggestion {
                    label: t.name().to_owned(),
                    insert_text: format!("{prefix}{}", t.name()),
                    description: t.description().to_owned(),
                })
                .collect();
        }
    }

    if let Some(after) = input.strip_prefix("/model ") {
        let trailing_space = after.ends_with(char::is_whitespace);
        let parts: Vec<&str> = after.split_whitespace().collect();

        if parts.is_empty() {
            let mut items: Vec<SlashSuggestion> = BACKEND_CHOICES
                .iter()
                .map(|(b, desc)| SlashSuggestion {
                    label: (*b).to_owned(),
                    insert_text: format!("/model {b} "),
                    description: (*desc).to_owned(),
                })
                .collect();
            for (r, desc) in ROLE_CHOICES.iter().take(3) {
                let display = dingo_core::role_display_name(r);
                items.push(SlashSuggestion {
                    label: format!("role:{display}"),
                    insert_text: format!("/model {display} "),
                    description: (*desc).to_owned(),
                });
            }
            return items;
        }

        if parts.len() == 1 && !trailing_space {
            let q = parts[0].to_ascii_lowercase();
            let mut items: Vec<SlashSuggestion> = BACKEND_CHOICES
                .iter()
                .filter(|(b, _)| b.starts_with(&q))
                .map(|(b, desc)| SlashSuggestion {
                    label: (*b).to_owned(),
                    insert_text: format!("/model {b} "),
                    description: (*desc).to_owned(),
                })
                .collect();
            for (r, desc) in ROLE_CHOICES {
                let display = dingo_core::role_display_name(r);
                if r.starts_with(&q) || display.to_ascii_lowercase().starts_with(&q) {
                    items.push(SlashSuggestion {
                        label: format!("role:{display}"),
                        insert_text: format!("/model {display} "),
                        description: (*desc).to_owned(),
                    });
                }
            }
            items.truncate(8);
            return items;
        }

        if let Ok(kind) = parts[0].parse::<CliKind>() {
            if (parts.len() == 1 && trailing_space) || (parts.len() == 2 && !trailing_space) {
                let q = parts.get(1).copied().unwrap_or("");
                return suggest_models_for_backend(
                    kind,
                    q,
                    trailing_space,
                    &format!("/model {}", parts[0]),
                    quota,
                );
            }
            return Vec::new();
        }

        if (parts.len() == 1 && trailing_space) || (parts.len() == 2 && !trailing_space) {
            let q = parts.get(1).copied().unwrap_or("").to_ascii_lowercase();
            return BACKEND_CHOICES
                .iter()
                .filter(|(b, _)| q.is_empty() || b.starts_with(&q))
                .map(|(b, desc)| SlashSuggestion {
                    label: (*b).to_owned(),
                    insert_text: format!("/model {} {b} ", parts[0]),
                    description: (*desc).to_owned(),
                })
                .collect();
        }

        if let Ok(kind) = parts[1].parse::<CliKind>() {
            if (parts.len() == 2 && trailing_space) || (parts.len() == 3 && !trailing_space) {
                let q = parts.get(2).copied().unwrap_or("");
                return suggest_models_for_backend(
                    kind,
                    q,
                    trailing_space,
                    &format!("/model {} {}", parts[0], parts[1]),
                    quota,
                );
            }
        }

        return Vec::new();
    }

    let show_top_level = !input.contains(' ')
        || input.starts_with("/docs")
        || input.starts_with("/merge")
        || input.starts_with("/quota")
        || input.starts_with("/usage")
        || input.starts_with("/copy");
    if !show_top_level {
        return Vec::new();
    }

    let query = input.trim_start().to_ascii_lowercase();
    if SLASH_COMMANDS
        .iter()
        .any(|(cmd, insert, _)| *cmd == query && *cmd == *insert)
    {
        return Vec::new();
    }

    let mut prefix_hits = Vec::new();
    let mut substr_hits = Vec::new();
    for &(cmd, insert, desc) in SLASH_COMMANDS {
        if cmd.starts_with(&query) {
            prefix_hits.push(SlashSuggestion {
                label: cmd.to_owned(),
                insert_text: insert.to_owned(),
                description: desc.to_owned(),
            });
        } else if cmd.contains(&query) {
            substr_hits.push(SlashSuggestion {
                label: cmd.to_owned(),
                insert_text: insert.to_owned(),
                description: desc.to_owned(),
            });
        }
    }
    prefix_hits.extend(substr_hits);
    prefix_hits.truncate(8);
    prefix_hits
}

/// Returns the selected suggestion's text when Enter should accept it instead of submitting.
///
/// Enter accepts only when the list is open and the suggestion would change the input.
/// The caller keeps editing when the result ends with a space, and submits it otherwise.
pub(crate) fn accept_slash_suggestion(
    input: &str,
    suggestions: &[SlashSuggestion],
    selected_idx: usize,
) -> Option<String> {
    if suggestions.is_empty() {
        return None;
    }
    let pick = &suggestions[selected_idx.min(suggestions.len() - 1)];
    if pick.insert_text.trim_end() == input.trim_end() {
        return None;
    }
    Some(pick.insert_text.clone())
}
