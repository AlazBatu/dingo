//! Declared capabilities of every [`CliKind`] adapter and conformance checks.
//!
//! The values here mirror what the adapters actually implement in
//! [`crate::adapter`], [`crate::openai_compat`] and [`crate::providers`].
//! They exist so `dingo doctor` and run headers can tell the operator which
//! requested features (resume, image input, approvals, effort) a backend can
//! honour before a turn is spent discovering it the hard way.

use serde::{Deserialize, Serialize};

use crate::adapter::CliKind;

/// What a single adapter backend can do, independent of configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    /// Backend this record describes.
    pub kind: CliKind,
    /// Wire name used in doctor output and run headers.
    pub name: String,
    /// Continues an existing session instead of starting a fresh transcript.
    pub resume: bool,
    /// Emits incremental output while the turn is still running.
    pub streaming: bool,
    /// Accepts image attachments as model input.
    pub image_input: bool,
    /// Can surface a permission prompt to the operator mid-turn.
    pub interactive_approval: bool,
    /// Reports token usage (and therefore cost) for the turn.
    pub usage_reporting: bool,
    /// Honours a reasoning-effort setting.
    pub effort_control: bool,
    /// Runs its own multi-step tool loop instead of a single one-shot call.
    pub native_tool_loop: bool,
    /// Short operator-facing caveats about how the backend differs.
    pub notes: String,
}

/// Features a caller asks for before choosing a backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestedFeatures {
    /// The caller wants to continue an existing session.
    pub resume: bool,
    /// The caller wants to send image attachments.
    pub image_input: bool,
    /// The caller wants per-action permission prompts.
    pub interactive_approval: bool,
    /// The caller wants to set a reasoning effort.
    pub effort_control: bool,
}

/// Every supported backend in canonical (enum declaration) order.
pub fn all_cli_kinds() -> Vec<CliKind> {
    vec![
        CliKind::Claude,
        CliKind::OpenCode,
        CliKind::ClaudeOauth,
        CliKind::Antigravity,
        CliKind::Agy,
        CliKind::OpenAi,
        CliKind::OpenRouter,
        CliKind::DeepSeek,
        CliKind::Ollama,
        CliKind::Anthropic,
        CliKind::Refuseless,
        CliKind::Codex,
    ]
}

/// Declared capabilities for one backend.
///
/// The match is intentionally exhaustive with no wildcard arm: adding a
/// `CliKind` variant must fail compilation until its capabilities are declared.
pub fn capabilities_for(kind: CliKind) -> AdapterCapabilities {
    match kind {
        CliKind::Claude => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: true,
            image_input: false,
            interactive_approval: true,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "Claude Code CLI: --resume sessions, stream-json output, per-turn usage, \
                    --effort, and --permission-mode gated by the daemon approval handler."
                .to_owned(),
        },
        CliKind::OpenCode => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: true,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "opencode run --format json: --session resume, model#variant effort, \
                    step_finish usage. Permission is chosen up front; no per-action prompt."
                .to_owned(),
        },
        CliKind::ClaudeOauth => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "Anthropic Messages API on the Claude Code OAuth token: native tool_use loop, \
                    output_config.effort, transcript replay on resume; responses are not streamed."
                .to_owned(),
        },
        CliKind::Antigravity => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes:
                "Google Cloud Code endpoint on the Antigravity OAuth token: Gemini thinkingLevel \
                    effort and tool loop; single non-streamed HTTP round trip per step."
                    .to_owned(),
        },
        CliKind::Agy => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: true,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "agy CLI: --conversation resume, stream-json with step usage, --effort. \
                    Permission is plan/accept-edits only, with no approval prompts."
                .to_owned(),
        },
        CliKind::OpenAi => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: false,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "OpenAI Chat Completions: native tool_calls loop and reasoning_effort. \
                    Each call is stateless, so resume restarts from the prompt."
                .to_owned(),
        },
        CliKind::OpenRouter => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: false,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "OpenRouter OpenAI-compatible gateway: tool_calls loop and reasoning_effort. \
                    Stateless calls; no resume, no streaming."
                .to_owned(),
        },
        CliKind::DeepSeek => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: false,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: false,
            native_tool_loop: true,
            notes: "DeepSeek OpenAI-compatible API: tool_calls loop with usage. The preset does \
                    not advertise reasoning_effort, and calls are stateless."
                .to_owned(),
        },
        CliKind::Ollama => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: false,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: false,
            native_tool_loop: true,
            notes: "Local Ollama endpoint (no API key): tool_calls loop with usage. No effort \
                    control, no resume, no streaming."
                .to_owned(),
        },
        CliKind::Anthropic => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "Direct Anthropic Messages API with ANTHROPIC_API_KEY: tool_use loop, \
                    output_config.effort and transcript replay; responses are not streamed."
                .to_owned(),
        },
        CliKind::Refuseless => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: false,
            streaming: false,
            image_input: false,
            interactive_approval: false,
            usage_reporting: true,
            effort_control: false,
            native_tool_loop: true,
            notes: "Refuseless OpenAI-compatible gateway: tool_calls loop with usage. \
                    Stateless calls with no effort control."
                .to_owned(),
        },
        CliKind::Codex => AdapterCapabilities {
            kind,
            name: kind.binary_name().to_owned(),
            resume: true,
            streaming: true,
            image_input: false,
            interactive_approval: true,
            usage_reporting: true,
            effort_control: true,
            native_tool_loop: true,
            notes: "Codex CLI: exec --json or app-server streaming, resume with a session id, \
                    model_reasoning_effort, and approvals_reviewer=\"user\" prompts."
                .to_owned(),
        },
    }
}

/// Declared capabilities for every backend, in canonical order.
pub fn all_adapter_capabilities() -> Vec<AdapterCapabilities> {
    all_cli_kinds().into_iter().map(capabilities_for).collect()
}

/// Warnings for each requested feature the backend cannot honour.
///
/// An empty vector means the request is fully satisfiable.
pub fn check_requested_features(kind: CliKind, req: &RequestedFeatures) -> Vec<String> {
    let caps = capabilities_for(kind);
    let mut warnings = Vec::new();

    if req.resume && !caps.resume {
        warnings.push(format!(
            "adapter '{}' does not support session resume; a fresh session will be started",
            caps.name
        ));
    }
    if req.image_input && !caps.image_input {
        warnings.push(format!(
            "adapter '{}' does not support image input; image attachments will be ignored",
            caps.name
        ));
    }
    if req.interactive_approval && !caps.interactive_approval {
        warnings.push(format!(
            "adapter '{}' does not support interactive approval; permission requests cannot be \
             surfaced to the operator",
            caps.name
        ));
    }
    if req.effort_control && !caps.effort_control {
        warnings.push(format!(
            "adapter '{}' does not support reasoning effort control; the effort setting will be \
             ignored",
            caps.name
        ));
    }

    warnings
}

/// Compact one-line badge summary for doctor and run headers.
pub fn format_capabilities_summary(caps: &AdapterCapabilities) -> String {
    let badge = |enabled: bool, label: &str| {
        if enabled {
            format!("+{label}")
        } else {
            format!("-{label}")
        }
    };

    format!(
        "{}: {} {} {} {} {} {} {}",
        caps.name,
        badge(caps.resume, "resume"),
        badge(caps.streaming, "stream"),
        badge(caps.image_input, "image"),
        badge(caps.interactive_approval, "approve"),
        badge(caps.usage_reporting, "usage"),
        badge(caps.effort_control, "effort"),
        badge(caps.native_tool_loop, "tools"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_true() -> RequestedFeatures {
        RequestedFeatures {
            resume: true,
            image_input: true,
            interactive_approval: true,
            effort_control: true,
        }
    }

    #[test]
    fn every_kind_has_name_and_notes() {
        for kind in all_cli_kinds() {
            let caps = capabilities_for(kind);
            assert_eq!(caps.kind, kind);
            assert!(!caps.name.trim().is_empty(), "empty name for {kind:?}");
            assert_eq!(caps.name, kind.binary_name(), "name mismatch for {kind:?}");
            assert!(!caps.notes.trim().is_empty(), "empty notes for {kind:?}");
        }
    }

    #[test]
    fn all_cli_kinds_has_no_duplicates() {
        let kinds = all_cli_kinds();
        let mut deduped = kinds.clone();
        deduped.sort_by_key(|k| k.binary_name());
        deduped.dedup();
        assert_eq!(deduped.len(), kinds.len(), "duplicate CliKind entries");
    }

    #[test]
    fn all_cli_kinds_covers_every_declared_variant() {
        assert_eq!(all_cli_kinds().len(), 12);
        assert_eq!(all_adapter_capabilities().len(), all_cli_kinds().len());
        for caps in all_adapter_capabilities() {
            assert_eq!(caps, capabilities_for(caps.kind));
        }
    }

    #[test]
    fn unsupported_features_are_flagged() {
        let warnings = check_requested_features(CliKind::Ollama, &all_true());
        assert_eq!(warnings.len(), 4, "warnings: {warnings:?}");
        for needle in ["resume", "image input", "interactive approval", "effort"] {
            assert!(
                warnings.iter().any(|w| w.contains(needle)),
                "missing warning containing {needle:?}: {warnings:?}"
            );
        }
        for w in &warnings {
            assert!(w.contains("ollama"), "warning without adapter name: {w}");
        }
    }

    #[test]
    fn fully_supported_request_is_silent() {
        let req = RequestedFeatures {
            resume: true,
            image_input: false,
            interactive_approval: true,
            effort_control: true,
        };
        assert!(check_requested_features(CliKind::Claude, &req).is_empty());

        let nothing = RequestedFeatures {
            resume: false,
            image_input: false,
            interactive_approval: false,
            effort_control: false,
        };
        for kind in all_cli_kinds() {
            assert!(
                check_requested_features(kind, &nothing).is_empty(),
                "unexpected warning for {kind:?} with empty request"
            );
        }
    }

    #[test]
    fn image_input_is_flagged_for_every_kind() {
        for kind in all_cli_kinds() {
            let mut req = all_true();
            req.resume = false;
            req.interactive_approval = false;
            req.effort_control = false;
            let warnings = check_requested_features(kind, &req);
            assert_eq!(
                warnings.len(),
                1,
                "expected only image warning for {kind:?}"
            );
            assert!(warnings[0].contains("image input"));
        }
    }

    #[test]
    fn summary_is_single_line_with_all_badges() {
        for caps in all_adapter_capabilities() {
            let line = format_capabilities_summary(&caps);
            assert!(!line.contains('\n'), "summary must be one line: {line}");
            assert!(line.starts_with(&format!("{}: ", caps.name)));
            for label in [
                "resume", "stream", "image", "approve", "usage", "effort", "tools",
            ] {
                assert!(line.contains(label), "missing {label} badge: {line}");
            }
            assert_eq!(line.split_whitespace().count(), 8);
        }
    }

    #[test]
    fn capabilities_json_round_trip() {
        for caps in all_adapter_capabilities() {
            let json = serde_json::to_string(&caps).expect("serialize capabilities");
            let back: AdapterCapabilities =
                serde_json::from_str(&json).expect("deserialize capabilities");
            assert_eq!(back, caps);
        }
    }

    #[test]
    fn requested_features_json_round_trip() {
        let req = all_true();
        let json = serde_json::to_string(&req).expect("serialize request");
        let back: RequestedFeatures = serde_json::from_str(&json).expect("deserialize request");
        assert_eq!(back, req);
    }
}
