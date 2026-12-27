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

/// For the agents that Dingo leads itself. They all have the same tools and one setting.
const LED_BY_DINGO: &[Offer] = &[
    Offer::new(
        Mode::Auto,
        "Auto",
        "Edits files and runs everyday commands. Asks about the rest.",
    ),
    ASK,
    FULL,
];

/// The name of that setting.
const API: &str = "api";

/// What the user can choose for `id`, the default first.
fn offers(id: ProviderId) -> &'static [Offer] {
    let program = id.provider().program();
    program.map_or(LED_BY_DINGO, |program| program.modes)
}

fn setting(id: ProviderId) -> &'static str {
    match id.provider().program() {
        Some(_) => id.name(),
        None => API,
    }
}

/// The user's choices, by the name of the program or [`API`].
pub fn load(data_dir: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(data_dir.join(FILE))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub(crate) fn chosen(data_dir: &Path, cli: ProviderId) -> Option<Mode> {
    let choice = load(data_dir).remove(setting(cli));
    let offers = offers(cli);
    offers
        .iter()
        .find(|offer| choice.as_deref() == Some(offer.id.id()))
        .or(offers.first())
        .map(|offer| offer.id)
}

/// Every setting: its name, what people call it and what it offers.
fn settings() -> Vec<(&'static str, &'static str, &'static [Offer])> {
    super::programs()
        .map(|(provider, program)| (provider.id.name(), provider.name, program.modes))
        .chain([(API, "API models", LED_BY_DINGO)])
        .collect()
}

/// Saves a choice of the user. `Err` when there is no such setting or it does not offer this.
pub fn save(data_dir: &Path, name: &str, id: &str) -> io::Result<()> {
    let offered = |offers: &[Offer]| offers.iter().any(|offer| offer.id.id() == id);
    let known = settings().into_iter().find(|setting| setting.0 == name);
    if !known.is_some_and(|(_, _, offers)| offered(offers)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} has no permission mode '{id}'"),
        ));
    }
    let mut all = load(data_dir);
    all.insert(name.to_owned(), id.to_owned());
    crate::trust::write_atomic(&data_dir.join(FILE), &serde_json::to_vec_pretty(&all)?)
}

/// Every setting with its choices, for the settings screen.
pub fn overview(data_dir: &Path) -> serde_json::Value {
    let choices = load(data_dir);
    let row = |(name, label, offers): (&str, &str, &[Offer])| {
        let chosen = offers
            .iter()
            .find(|offer| choices.get(name).is_some_and(|id| id == offer.id.id()));
        let chosen = chosen.or(offers.first()).map(|offer| offer.id);
        serde_json::json!({"provider": name, "label": label, "mode": chosen, "modes": offers})
    };
    settings().into_iter().map(row).collect::<Vec<_>>().into()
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

/// `ctx` with the user's choice for `cli` applied to the tools that Dingo itself gives it.
pub(crate) fn with_choice(mut ctx: ToolRunContext, cli: ProviderId) -> ToolRunContext {
    ctx.permission_policy.never_asks = for_run(&ctx, cli) == Mode::Full;
    ctx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_is_kept_and_one_that_the_cli_does_not_offer_is_refused() {
        let dir = std::env::temp_dir().join(format!("dingo-modes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(chosen(&dir, ProviderId::CLAUDE), Some(Mode::Auto));
        save(&dir, "claude", "full").unwrap();
        save(&dir, "codex", "ask").unwrap();
        assert_eq!(chosen(&dir, ProviderId::CLAUDE), Some(Mode::Full));
        assert_eq!(chosen(&dir, ProviderId::CODEX), Some(Mode::Ask));
        assert!(save(&dir, "opencode", "full").is_err());
        assert!(save(&dir, "nobody", "auto").is_err());
        save(&dir, "api", "full").unwrap();
        assert_eq!(chosen(&dir, ProviderId::REFUSELESS), Some(Mode::Full));
        std::fs::write(dir.join(FILE), r#"{"claude":"gone"}"#).unwrap();
        assert_eq!(chosen(&dir, ProviderId::CLAUDE), Some(Mode::Auto));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
