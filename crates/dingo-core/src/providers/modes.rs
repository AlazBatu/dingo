//! How much a vendor CLI may do before it asks, in the CLI's own terms.
//!
//! The CLI judges its calls itself, the way it does in a terminal. What it asks about comes to the
//! user. `permission_mode` of a run only tightens this: `ask` starts the CLI in the mode that asks
//! about everything, `read-only` in its planning mode.
use super::ProviderId;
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

impl Offer {
    pub(super) const fn new(id: Mode, label: &'static str, about: &'static str) -> Self {
        Self { id, label, about }
    }
}

pub(super) const ASK: Offer = Offer::new(
    Mode::Ask,
    "Ask for approval",
    "Asks before it edits a file or runs a command.",
);

pub(super) const ACCEPT_EDITS: Offer = Offer::new(
    Mode::Edits,
    "Accept edits",
    "Edits files without asking. Asks before most commands.",
);

pub(super) const FULL: Offer = Offer::new(
    Mode::Full,
    "Full access",
    "Never asks. It can change any file and use the network.",
);

/// What the user can choose for `cli`, the default first. Empty for providers whose tools are
/// Dingo's own.
pub fn offers(cli: ProviderId) -> &'static [Offer] {
    cli.provider()
        .program()
        .map_or(&[], |program| program.modes)
}

/// The user's choices, by the name of the CLI.
pub fn load(data_dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(data_dir.join(FILE))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn chosen(data_dir: &Path, cli: ProviderId) -> Option<Mode> {
    let choice = load(data_dir).remove(cli.name());
    let offers = offers(cli);
    offers
        .iter()
        .find(|offer| choice.as_deref() == Some(offer.id.id()))
        .or(offers.first())
        .map(|offer| offer.id)
}

/// Saves the choice for one CLI. `Err` when it does not offer this.
pub fn save(data_dir: &Path, cli: ProviderId, id: &str) -> io::Result<()> {
    if !offers(cli).iter().any(|offer| offer.id.id() == id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{cli} has no permission mode '{id}'"),
        ));
    }
    let mut all = load(data_dir);
    all.insert(cli.name().to_owned(), id.to_owned());
    crate::trust::write_atomic(&data_dir.join(FILE), &serde_json::to_vec_pretty(&all)?)
}

/// Every CLI with its choices, for the settings screen.
pub fn overview(data_dir: &Path) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = super::programs()
        .map(|(provider, program)| {
            serde_json::json!({
                "provider": provider.id,
                "label": provider.name,
                "mode": chosen(data_dir, provider.id),
                "modes": program.modes,
            })
        })
        .collect();
    rows.into()
}

/// Whether nothing may change through this run. A lead that only delegates reads and hands out
/// work.
pub(crate) fn only_reads(ctx: &ToolRunContext) -> bool {
    ctx.read_only
        || ctx.actor.delegate_only
        || ctx.permission_policy.mode == PermissionMode::ReadOnly
}

/// The mode for a turn of `cli` in this run.
pub(crate) fn for_run(ctx: &ToolRunContext, cli: ProviderId) -> Mode {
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
        assert_eq!(chosen(&dir, ProviderId::CLAUDE), Some(Mode::Auto));
        save(&dir, ProviderId::CLAUDE, "full").unwrap();
        save(&dir, ProviderId::CODEX, "ask").unwrap();
        assert_eq!(chosen(&dir, ProviderId::CLAUDE), Some(Mode::Full));
        assert_eq!(chosen(&dir, ProviderId::CODEX), Some(Mode::Ask));
        assert!(save(&dir, ProviderId::OPENCODE, "full").is_err());
        assert!(save(&dir, ProviderId::OLLAMA, "auto").is_err());
        std::fs::write(dir.join(FILE), r#"{"claude":"gone"}"#).unwrap();
        assert_eq!(chosen(&dir, ProviderId::CLAUDE), Some(Mode::Auto));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
