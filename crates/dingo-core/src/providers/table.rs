//! The providers that Dingo knows from the start, in the order it recommends them.
use super::modes::{Mode, Offer, ACCEPT_EDITS, ASK, FULL};
use super::{Acp, Api, Facts, Program, Protocol, Provider, ProviderId, Reach, SignIn, Wire};
use crate::cost;
use crate::trust::TrustKind;
use std::sync::LazyLock;

pub(super) fn built_in() -> &'static [Provider] {
    static TABLE: LazyLock<Vec<Provider>> = LazyLock::new(table);
    &TABLE
}

const CLAUDE_MODES: &[Offer] = &[
    Offer::new(
        Mode::Auto,
        "Auto",
        "Claude checks each step itself and asks you only when it is unsure.",
    ),
    ASK,
    ACCEPT_EDITS,
    FULL,
];

const CODEX_MODES: &[Offer] = &[
                    Offer::new(
                        Mode::Edits,
                        "Work in the project",
                        "Edits and runs commands in the project. Asks before it uses the network or another folder.",
                    ),
                    ASK,
                    Offer::new(
                        Mode::Auto,
                        "Approve for me",
                        "Like the first, but Codex reviews its own requests instead of asking you.",
                    ),
                    FULL,
];

const OPENCODE_MODES: &[Offer] = &[
    Offer::new(
        Mode::Auto,
        "OpenCode's own rules",
        "Asks only about what your OpenCode settings say. Without such settings it never asks.",
    ),
    ASK,
];

const AGY_MODES: &[Offer] = &[
    Offer::new(
        Mode::Auto,
        "Auto",
        "Edits files and runs everyday commands. Asks about the rest.",
    ),
    ASK,
    FULL,
];

/// The ids and prices of new models change often. They are written down here and nowhere else.
fn table() -> Vec<Provider> {
    let claude_sign_in = SignIn::Command {
        run: "claude auth login",
        tool: "claude",
    };
    let agy_sign_in = SignIn::Command {
        run: "agy login",
        tool: "agy",
    };
    let claude_page = Some("https://code.claude.com/docs/en/setup");
    let agy_page = Some("https://antigravity.google/docs/install/?tab=cli");
    let api = |speaks, base_url, base_url_env| {
        Reach::Api(Api {
            speaks,
            base_url,
            base_url_env,
            headers: &[],
        })
    };
    let anthropic = |env| api(Wire::Messages, "https://api.anthropic.com", env);
    vec![
        Provider {
            id: ProviderId::CLAUDE,
            aliases: &[],
            name: "Claude",
            label: "Claude Code CLI",
            about: "Claude Code on this computer",
            reach: Reach::Program(Program {
                binary: "claude",
                speaks: Protocol::ClaudeCode,
                modes: CLAUDE_MODES,
                state: &[".claude", ".claude.json", ".config/claude", ".cache/claude"],
                repository: Some(TrustKind::Claude),
            }),
            sign_in: claude_sign_in,
            install_url: claude_page,
            default_model: "",
            models: &[],
            takes_effort: true,
            facts: Facts::Claude,
            context: None,
            price: cost::PRICING_CLAUDE_SONNET,
        },
        Provider {
            id: ProviderId::CODEX,
            aliases: &["codex-cli"],
            name: "Codex",
            label: "Codex CLI",
            about: "OpenAI's Codex on this computer",
            reach: Reach::Program(Program {
                binary: "codex",
                speaks: Protocol::CodexAppServer,
                modes: CODEX_MODES,
                state: &[".codex", ".config/codex"],
                repository: Some(TrustKind::Codex),
            }),
            sign_in: SignIn::Command {
                run: "codex login",
                tool: "codex",
            },
            install_url: Some("https://developers.openai.com/codex/cli"),
            default_model: "",
            models: &["gpt-6.3-astra", "gpt-6-luna", "gpt-5.4", "o3", "o4-mini"],
            takes_effort: true,
            facts: Facts::Codex,
            context: None,
            price: cost::PRICING_CODEX,
        },
        Provider {
            id: ProviderId::OPENCODE,
            aliases: &["open-code"],
            name: "OpenCode",
            label: "OpenCode CLI",
            about: "OpenCode on this computer, with the models of many vendors",
            reach: Reach::Program(Program {
                binary: "opencode",
                speaks: Protocol::Acp(Acp {
                    args: &["acp"],
                    modes: &[(Mode::Plan, "plan")],
                    judges: true,
                }),
                modes: OPENCODE_MODES,
                state: &[
                    ".local/share/opencode",
                    ".local/state/opencode",
                    ".config/opencode",
                    ".cache/opencode",
                ],
                repository: Some(TrustKind::OpenCode),
            }),
            sign_in: SignIn::Command {
                run: "opencode auth login",
                tool: "opencode",
            },
            install_url: Some("https://opencode.ai/docs/"),
            default_model: "",
            models: &[
                "opencode-go/claude-haiku-5-5",
                "opencode-go/gpt-6-luna",
                "opencode-go/gemini-4-argon",
                "opencode-go/deepseek-v4-pro",
            ],
            takes_effort: true,
            facts: Facts::ModelsDev(""),
            context: None,
            price: cost::PRICING_GENERIC_GATEWAY,
        },
        Provider {
            id: ProviderId::AGY,
            aliases: &["antigravity-cli"],
            name: "Antigravity",
            label: "Antigravity CLI",
            about: "Google's Antigravity on this computer",
            reach: Reach::Program(Program {
                binary: "agy",
                speaks: Protocol::Acp(Acp {
                    args: &["acp"],
                    modes: &[
                        (Mode::Plan, "plan"),
                        (Mode::Ask, "default"),
                        (Mode::Edits, "accept-edits"),
                        (Mode::Auto, "accept-edits"),
                        (Mode::Full, "default"),
                    ],
                    judges: false,
                }),
                modes: AGY_MODES,
                state: &[
                    ".gemini",
                    ".config/antigravity",
                    ".cache/antigravity",
                    "Library/Application Support/Antigravity",
                ],
                repository: Some(TrustKind::Agy),
            }),
            sign_in: agy_sign_in,
            install_url: agy_page,
            default_model: "",
            models: &[
                "gemini-4-neon-high",
                "gemini-4-neon-xhigh",
                "gemini-4-carbon-high",
                "gemini-4-hydrogen-high",
                "claude-opus-5-5-high",
            ],
            takes_effort: true,
            facts: Facts::Google,
            context: None,
            price: cost::PRICING_GEMINI_NEON,
        },
        Provider {
            id: ProviderId::CLAUDE_OAUTH,
            aliases: &["claude_oauth", "claude-subscription"],
            name: "Claude",
            label: "Claude OAuth",
            about: "Claude with the sign-in of Claude Code, led by Dingo",
            reach: anthropic("DINGO_CLAUDE_BASE_URL"),
            sign_in: claude_sign_in,
            install_url: claude_page,
            default_model: "claude-sonnet-5-5",
            models: &[],
            takes_effort: true,
            facts: Facts::Claude,
            context: None,
            price: cost::PRICING_CLAUDE_SONNET,
        },
        Provider {
            id: ProviderId::ANTIGRAVITY,
            aliases: &["antigravity-oauth", "gemini"],
            name: "Antigravity",
            label: "Antigravity OAuth",
            about: "Gemini with the sign-in of agy, led by Dingo",
            reach: api(
                Wire::CloudCode,
                crate::antigravity_client::DEFAULT_BASE_URL,
                "ANTIGRAVITY_BASE_URL",
            ),
            sign_in: agy_sign_in,
            install_url: agy_page,
            default_model: "",
            models: &[
                "gemini-3.8-flash-tiered",
                "gemini-3.5-flash-lite",
                "gemini-3-pro-high",
            ],
            takes_effort: true,
            facts: Facts::Google,
            context: None,
            price: cost::PRICING_GEMINI_PRO,
        },
        Provider {
            id: ProviderId::ANTHROPIC,
            aliases: &["claude-api"],
            name: "Anthropic",
            label: "Anthropic API",
            about: "Claude with an API key",
            // Not the variable of Claude Code: a stored key would go to an address meant for that.
            reach: anthropic("DINGO_ANTHROPIC_BASE_URL"),
            sign_in: SignIn::Key("ANTHROPIC_API_KEY"),
            install_url: None,
            default_model: "claude-sonnet-5-5",
            models: &[],
            takes_effort: true,
            facts: Facts::Claude,
            context: None,
            price: cost::PRICING_CLAUDE_SONNET,
        },
        Provider {
            id: ProviderId::OPENAI,
            aliases: &[],
            name: "OpenAI",
            label: "OpenAI API",
            about: "OpenAI's models with an API key",
            reach: api(Wire::Chat, "https://api.openai.com/v1", "OPENAI_BASE_URL"),
            sign_in: SignIn::Key("OPENAI_API_KEY"),
            install_url: None,
            default_model: "gpt-5.4",
            models: &["gpt-6.3-astra", "gpt-6-luna", "gpt-5.4", "o3", "o4-mini"],
            takes_effort: true,
            facts: Facts::ModelsDev("openai"),
            context: None,
            price: cost::PRICING_GPT_4_1,
        },
        Provider {
            id: ProviderId::OPENROUTER,
            aliases: &["open-router"],
            name: "OpenRouter",
            label: "OpenRouter",
            about: "Models of many vendors with one API key",
            reach: Reach::Api(Api {
                speaks: Wire::Chat,
                base_url: "https://openrouter.ai/api/v1",
                base_url_env: "OPENROUTER_BASE_URL",
                headers: &[("x-title", "Dingo")],
            }),
            sign_in: SignIn::Key("OPENROUTER_API_KEY"),
            install_url: None,
            default_model: "anthropic/claude-sonnet-4.5",
            models: &[
                "anthropic/claude-sonnet-5-5",
                "openai/gpt-6.3-astra",
                "google/gemini-3-pro",
                "deepseek/deepseek-v4-pro",
            ],
            takes_effort: true,
            facts: Facts::ModelsDev("openrouter"),
            context: None,
            price: cost::PRICING_GENERIC_GATEWAY,
        },
        Provider {
            id: ProviderId::DEEPSEEK,
            aliases: &["deep-seek"],
            name: "DeepSeek",
            label: "DeepSeek API",
            about: "DeepSeek's models with an API key",
            reach: api(
                Wire::Chat,
                "https://api.deepseek.com/v1",
                "DEEPSEEK_BASE_URL",
            ),
            sign_in: SignIn::Key("DEEPSEEK_API_KEY"),
            install_url: None,
            default_model: "deepseek-chat",
            models: &["deepseek-reasoner", "deepseek-chat"],
            takes_effort: false,
            facts: Facts::ModelsDev("deepseek"),
            context: None,
            price: cost::PRICING_DEEPSEEK,
        },
        Provider {
            id: ProviderId::REFUSELESS,
            aliases: &["refuse-less"],
            name: "Refuseless",
            label: "Refuseless",
            about: "Open models with one API key",
            reach: api(
                Wire::Chat,
                "https://api.refuseless.com/v1",
                "REFUSELESS_BASE_URL",
            ),
            sign_in: SignIn::Key("REFUSELESS_API_KEY"),
            install_url: None,
            default_model: "deepseek-v4.1-flash-abliterated-fast",
            models: &[
                "deepseek-v4.1-flash-abliterated-fast",
                "deepseek-v4.1-flash-abliterated",
                "deepseek-v4.1-flash-fast",
                "kimi-k3.1-pro-abliterated",
                "kimi-k3.1-pro",
                "kimi-3.1-pro-fast",
                "glm-5.3-abliterated",
                "glm-5.3-flash-abliterated",
                "qwen4-35b-abliterated",
                "qwen4-35b",
                "minimax-m3.1-flash",
                "ergo-1.0",
            ],
            takes_effort: false,
            facts: Facts::ClosestName,
            context: None,
            price: cost::PRICING_GENERIC_GATEWAY,
        },
        Provider {
            id: ProviderId::OLLAMA,
            aliases: &[],
            name: "Ollama",
            label: "Ollama Local",
            about: "Models on this computer, without a network",
            reach: api(Wire::Chat, "http://127.0.0.1:11434/v1", "OLLAMA_HOST"),
            sign_in: SignIn::Server("ollama serve"),
            install_url: Some("https://ollama.com/download"),
            // Which models exist depends on the computer.
            default_model: "",
            models: &[],
            takes_effort: false,
            // The window of a local model is a setting of the server.
            facts: Facts::Nowhere,
            context: None,
            price: cost::ModelPricing::ZERO,
        },
    ]
}

/// Stands for a provider that an old session used and that is no longer set up.
pub(super) fn removed(name: &str) -> &'static Provider {
    let name: &'static str = Box::leak(name.to_owned().into_boxed_str());
    Box::leak(Box::new(Provider {
        id: ProviderId(name),
        aliases: &[],
        name,
        label: name,
        about: "No longer set up",
        reach: Reach::Api(Api {
            speaks: Wire::Chat,
            base_url: "",
            base_url_env: "",
            headers: &[],
        }),
        sign_in: SignIn::Key(""),
        install_url: None,
        default_model: "",
        models: &[],
        takes_effort: false,
        facts: Facts::Nowhere,
        context: None,
        price: cost::ModelPricing::ZERO,
    }))
}
