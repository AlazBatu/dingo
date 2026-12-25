//! How much a vendor CLI may do before it asks, in the CLI's own terms.
//!
//! The CLI judges its calls itself, the way it does in a terminal. What it asks about comes to the
//! user. `permission_mode` of a run only tightens this: `ask` starts the CLI in the mode that asks
//! about everything, `read-only` in its planning mode.
use crate::adapter::CliKind;
use crate::permissions::PermissionMode;
use crate::tools::ToolRunContext;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

const FILE: &str = "provider-modes.json";

/// From the least that an agent may do to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Only for runs that must not change anything. Never a setting.
    #[serde(skip)]
    Plan,
    Ask,
    Edits,
    Auto,
    Full,
}

impl Mode {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::Edits => "edits",
            Self::Auto => "auto",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Offer {
    pub id: Mode,
    pub label: &'static str,
    pub about: &'static str,
}

const fn offer(id: Mode, label: &'static str, about: &'static str) -> Offer {
    Offer { id, label, about }
}

const ASK: Offer = offer(
    Mode::Ask,
    "Ask for approval",
    "Asks before it edits a file or runs a command.",
);

const CLAUDE: &[Offer] = &[
    offer(
        Mode::Auto,
        "Auto",
        "Claude checks each step itself and asks you only when it is unsure.",
    ),
    ASK,
    offer(
        Mode::Edits,
        "Accept edits",
        "Edits files without asking. Asks before most commands.",
    ),
    offer(
        Mode::Full,
        "Full access",
        "Never asks. It can change any file and use the network.",
    ),
];

const CODEX: &[Offer] = &[
            offer(
                Mode::Edits,
                "Work in the project",
                "Edits and runs commands in the project. Asks before it uses the network or another folder.",
            ),
            ASK,
            offer(
                Mode::Auto,
                "Approve for me",
                "Like the first, but Codex reviews its own requests instead of asking you.",
            ),
            offer(
                Mode::Full,
                "Full access",
                "Never asks. It can change any file and use the network.",
            ),
];

const OPENCODE: &[Offer] = &[
    offer(
        Mode::Auto,
        "OpenCode's own rules",
        "Asks only about what your OpenCode settings say. Without such settings it never asks.",
    ),
    ASK,
];

const AGY: &[Offer] = &[
    offer(
        Mode::Auto,
        "Auto",
        "Edits files and runs everyday commands. Asks about the rest.",
    ),
    ASK,
    offer(
        Mode::Full,
        "Full access",
        "Never asks. It can change any file and use the network.",
    ),
];

/// What the user can choose for `cli`, the default first. Empty for backends that Dingo itself
/// gives their tools.
pub const fn offers(cli: CliKind) -> &'static [Offer] {
    match cli {
        CliKind::Claude => CLAUDE,
        CliKind::Codex => CODEX,
        CliKind::OpenCode => OPENCODE,
        CliKind::Agy => AGY,
        _ => &[],
    }
}

/// The user's choices, by the name of the CLI.
pub fn load(data_dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(data_dir.join(FILE))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn chosen(data_dir: &Path, cli: CliKind) -> Option<Mode> {
    let choice = load(data_dir).remove(cli.binary_name());
    let offers = offers(cli);
    offers
        .iter()
        .find(|offer| choice.as_deref() == Some(offer.id.id()))
        .or(offers.first())
        .map(|offer| offer.id)
}

/// Saves the choice for one CLI. `Err` when it does not offer this.
pub fn save(data_dir: &Path, cli: CliKind, id: &str) -> io::Result<()> {
    if !offers(cli).iter().any(|offer| offer.id.id() == id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{cli} has no permission mode '{id}'"),
        ));
    }
    let mut all = load(data_dir);
    all.insert(cli.binary_name().to_owned(), id.to_owned());
    crate::trust::write_atomic(&data_dir.join(FILE), &serde_json::to_vec_pretty(&all)?)
}

/// Every CLI with its choices, for the settings screen.
pub fn overview(data_dir: &Path) -> serde_json::Value {
    let rows = [CliKind::Claude, CliKind::Codex, CliKind::OpenCode, CliKind::Agy].map(|cli| {
        serde_json::json!({"provider": cli.binary_name(), "mode": chosen(data_dir, cli), "modes": offers(cli)})
    });
    rows.to_vec().into()
}

/// Whether nothing may change through this run. A lead that only delegates reads and hands out
/// work.
pub(crate) fn only_reads(ctx: &ToolRunContext) -> bool {
    ctx.read_only
        || ctx.actor.delegate_only
        || ctx.permission_policy.mode == PermissionMode::ReadOnly
}

/// The mode for a turn of `cli` in this run.
pub(crate) fn for_run(ctx: &ToolRunContext, cli: CliKind) -> Mode {
    match ctx.permission_policy.mode {
        _ if only_reads(ctx) => Mode::Plan,
        PermissionMode::ReadOnly => Mode::Plan,
        PermissionMode::Ask => Mode::Ask,
        PermissionMode::Auto => chosen(&ctx.data_dir, cli).unwrap_or(Mode::Ask),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_kept_and_one_that_the_cli_does_not_offer_is_refused() {
        let dir = std::env::temp_dir().join(format!("dingo-modes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(chosen(&dir, CliKind::Claude), Some(Mode::Auto));
        save(&dir, CliKind::Claude, "full").unwrap();
        save(&dir, CliKind::Codex, "ask").unwrap();
        assert_eq!(chosen(&dir, CliKind::Claude), Some(Mode::Full));
        assert_eq!(chosen(&dir, CliKind::Codex), Some(Mode::Ask));
        assert!(save(&dir, CliKind::OpenCode, "full").is_err());
        assert!(save(&dir, CliKind::Ollama, "auto").is_err());
        std::fs::write(dir.join(FILE), r#"{"claude":"gone"}"#).unwrap();
        assert_eq!(chosen(&dir, CliKind::Claude), Some(Mode::Auto));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
