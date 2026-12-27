//! Every provider Dingo can work with, in one list.
//!
//! A provider is one entry: how Dingo reaches it, how the user signs in, what it can do and what
//! it costs. The rest of Dingo and every screen ask the entry. The built-in ones are in
//! [`table`], and `~/.dingo/providers.toml` adds more without a new version of Dingo, see
//! [`file`].
pub mod file;
pub mod modes;
mod ready;
mod table;

use crate::cost::ModelPricing;
use crate::trust::TrustKind;
use modes::{Mode, Offer};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;
use thiserror::Error;

pub(crate) use ready::installed;
pub use ready::ProviderAuthState;

/// The name of a provider, as in settings, commands and the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProviderId(&'static str);

/// The providers that code of Dingo names, because they need something of their own.
impl ProviderId {
    pub const CLAUDE: Self = Self("claude");
    pub const CODEX: Self = Self("codex");
    pub const OPENCODE: Self = Self("opencode");
    pub const AGY: Self = Self("agy");
    /// The Messages API with the sign-in of Claude Code.
    pub const CLAUDE_OAUTH: Self = Self("claude-oauth");
    /// Google's Cloud Code endpoint with the sign-in of agy.
    pub const ANTIGRAVITY: Self = Self("antigravity");
    pub const ANTHROPIC: Self = Self("anthropic");
    pub const OPENAI: Self = Self("openai");
    pub const OPENROUTER: Self = Self("openrouter");
    pub const DEEPSEEK: Self = Self("deepseek");
    pub const REFUSELESS: Self = Self("refuseless");
    pub const OLLAMA: Self = Self("ollama");

    pub const fn name(self) -> &'static str {
        self.0
    }

    pub fn provider(self) -> &'static Provider {
        let known = known();
        match known.get(self.0) {
            Some(provider) => provider,
            None => unreachable!("an id exists only for a provider in the list"),
        }
    }

    /// The provider a stored session used, also when the user has removed it since.
    pub fn stored(name: &str) -> Self {
        name.parse().unwrap_or_else(|_| {
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
            let fits = !name.is_empty() && name.len() <= 40 && name.chars().all(plain);
            let name = if fits { name } else { "unknown" };
            let mut known = known();
            if let Some(provider) = known.get(name) {
                return provider.id;
            }
            let provider = table::removed(name);
            known.insert(provider.id.0, provider);
            provider.id
        })
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("unknown provider '{name}'; expected one of: {}", expected.join(", "))]
pub struct UnknownProvider {
    name: String,
    expected: Vec<&'static str>,
}

impl FromStr for ProviderId {
    type Err = UnknownProvider;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let name = text.trim().to_ascii_lowercase();
        let all = all();
        let named = all
            .iter()
            .find(|p| p.id.0 == name || p.aliases.contains(&name.as_str()));
        named.map(|p| p.id).ok_or_else(|| UnknownProvider {
            expected: all.iter().map(|p| p.id.0).collect(),
            name,
        })
    }
}

impl Serialize for ProviderId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for ProviderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        name.parse().map_err(serde::de::Error::custom)
    }
}

/// Reads the provider of something that lies in the store, see [`ProviderId::stored`].
pub(crate) fn read_stored<'de, D: Deserializer<'de>>(from: D) -> Result<ProviderId, D::Error> {
    Ok(ProviderId::stored(&String::deserialize(from)?))
}

/// [`read_stored`] for a choice that can be missing. One provider that is gone must not take the
/// choices for the others away.
pub(crate) fn read_stored_choice<'de, D: Deserializer<'de>>(
    from: D,
) -> Result<Option<ProviderId>, D::Error> {
    let name = Option::<String>::deserialize(from)?;
    Ok(name.map(|name| ProviderId::stored(&name)))
}

/// Everything Dingo knows about a provider.
#[derive(Debug, Clone)]
pub struct Provider {
    pub id: ProviderId,
    pub aliases: &'static [&'static str],
    /// What people call it in a sentence.
    pub name: &'static str,
    /// Its name in a list, where several ways to one vendor stand side by side.
    pub label: &'static str,
    pub about: &'static str,
    pub reach: Reach,
    pub sign_in: SignIn,
    /// The page that says how to install its program.
    pub install_url: Option<&'static str>,
    /// Empty when the provider chooses by itself.
    pub default_model: &'static str,
    /// The models to offer while the provider has not listed its own, best first.
    pub models: &'static [&'static str],
    pub takes_effort: bool,
    pub facts: Facts,
    /// The size of the context, for a provider whose models no catalog knows.
    pub context: Option<u64>,
    /// What a model costs that no price list names.
    pub price: ModelPricing,
}

#[derive(Debug, Clone)]
pub enum Reach {
    Program(Program),
    Api(Api),
}

/// An agent of its own on this computer. It has its own tools, which Dingo watches over.
#[derive(Debug, Clone)]
pub struct Program {
    pub binary: &'static str,
    pub speaks: Protocol,
    /// What the user can allow it, the default first.
    pub modes: &'static [Offer],
    /// Where it keeps its settings and sessions, below the home folder.
    pub state: &'static [&'static str],
    /// The approval that covers what a repository sets for it.
    pub repository: Option<TrustKind>,
}

#[derive(Debug, Clone)]
pub enum Protocol {
    /// The JSON lines of Claude Code's own SDK.
    ClaudeCode,
    /// The app-server of Codex.
    CodexAppServer,
    /// The Agent Client Protocol, <https://agentclientprotocol.com>.
    Acp(Acp),
}

#[derive(Debug, Clone)]
pub struct Acp {
    pub args: &'static [&'static str],
    /// How the program calls each mode. Without a name it stays in the mode it starts in.
    pub modes: &'static [(Mode, &'static str)],
    /// It weighs a call by its own rules before it asks. Otherwise it asks about everything,
    /// and Dingo passes on only what is not harmless.
    pub judges: bool,
}

/// A model behind an address. Dingo gives it its tools and leads the conversation.
#[derive(Debug, Clone)]
pub struct Api {
    pub speaks: Wire,
    pub base_url: &'static str,
    /// Overrides `base_url`.
    pub base_url_env: &'static str,
    pub headers: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    /// OpenAI's Chat Completions, which most providers offer.
    Chat,
    /// Anthropic's Messages.
    Messages,
    /// Google's Cloud Code.
    CloudCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    /// The user signs in with this command of the program `tool`.
    Command {
        run: &'static str,
        tool: &'static str,
    },
    /// An API key, from this variable or the key store.
    Key(&'static str),
    /// A server on this computer that this command starts.
    Server(&'static str),
}

/// Where the window, the efforts and the price of a model are written down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facts {
    Claude,
    Codex,
    /// The catalog of <https://models.dev>, under this name of the vendor. Empty when the model
    /// itself starts with it.
    ModelsDev(&'static str),
    Google,
    /// The provider serves models of others under names of its own, so only the window can be
    /// guessed from the closest name.
    ClosestName,
    Nowhere,
}

impl Api {
    /// The address to use, without a slash at the end.
    pub fn address(&self) -> String {
        let own = Some(self.base_url_env)
            .filter(|env| !env.is_empty())
            .and_then(|env| std::env::var(env).ok());
        let own = own
            .as_deref()
            .map_or("", |url| url.trim().trim_end_matches('/'));
        if own.is_empty() {
            return self.base_url.to_owned();
        }
        // Ollama's own variable has neither a scheme nor the path.
        if self.base_url_env != "OLLAMA_HOST" || own.ends_with("/v1") {
            return own.to_owned();
        }
        let scheme = if own.contains("://") { "" } else { "http://" };
        format!("{scheme}{own}/v1")
    }
}

impl Provider {
    pub fn program(&self) -> Option<&Program> {
        match &self.reach {
            Reach::Program(program) => Some(program),
            Reach::Api(_) => None,
        }
    }

    pub fn api(&self) -> Option<&Api> {
        match &self.reach {
            Reach::Api(api) => Some(api),
            Reach::Program(_) => None,
        }
    }

    /// The variable that holds the API key.
    pub fn key_env(&self) -> Option<&'static str> {
        match self.sign_in {
            SignIn::Key(env) => Some(env),
            _ => None,
        }
    }

    /// The command that signs in or starts the provider.
    pub fn sign_in_command(&self) -> Option<&'static str> {
        match self.sign_in {
            SignIn::Command { run, .. } | SignIn::Server(run) => Some(run),
            SignIn::Key(_) => None,
        }
    }

    /// The program that holds the sign-in.
    pub fn tool(&self) -> Option<&'static str> {
        match self.sign_in {
            SignIn::Command { tool, .. } => Some(tool),
            _ => None,
        }
    }

    /// What the user has to do for a working login, as the end of a sentence.
    pub fn how_to_sign_in(&self) -> String {
        match self.sign_in {
            SignIn::Command { run, .. } => format!("run `{run}`"),
            SignIn::Key(env) => format!("set `{env}`"),
            SignIn::Server(run) => format!("start it with `{run}`"),
        }
    }
}

/// Every provider that this process has seen. An entry stays, so that an id always has one.
fn known() -> std::sync::MutexGuard<'static, BTreeMap<&'static str, &'static Provider>> {
    static KNOWN: std::sync::LazyLock<Mutex<BTreeMap<&'static str, &'static Provider>>> =
        std::sync::LazyLock::new(|| {
            Mutex::new(table::built_in().iter().map(|p| (p.id.0, p)).collect())
        });
    KNOWN.lock().unwrap_or_else(|p| p.into_inner())
}

/// The providers in the order Dingo recommends them, those of the user last.
pub fn all() -> Vec<&'static Provider> {
    let own = file::load();
    let mut known = known();
    let mut all: Vec<&'static Provider> = table::built_in().iter().collect();
    for provider in own {
        known.insert(provider.id.0, provider);
        all.push(provider);
    }
    all
}

/// The agents that run as a program of their own.
pub fn programs() -> impl Iterator<Item = (&'static Provider, &'static Program)> {
    all().into_iter().filter_map(|p| Some((p, p.program()?)))
}

/// The provider whose program is `binary`, a name or a path.
pub fn of_program(binary: &str) -> Option<(&'static Provider, &'static Program)> {
    let name = program_name(binary)?;
    programs().find(|(_, program)| program_name(program.binary).as_ref() == Some(&name))
}

/// The name of a program without its folder and ending.
fn program_name(binary: &str) -> Option<String> {
    let path = std::path::Path::new(binary);
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let plain = [".exe", ".cmd"]
        .iter()
        .find_map(|end| name.strip_suffix(end));
    Some(plain.unwrap_or(&name).to_owned())
}

/// What the program `binary` may write below the home folder to keep its state. Several agents
/// can start through the same one, such as `npx`.
pub(crate) fn state_of_program(binary: &str) -> Vec<&'static str> {
    let name = program_name(binary);
    programs()
        .filter(|(_, program)| program_name(program.binary) == name)
        .flat_map(|(_, program)| program.state.iter().copied())
        .collect()
}

/// The programs of the agents that Dingo knows from the start.
pub(crate) fn built_in_programs() -> impl Iterator<Item = &'static str> {
    let built_in = table::built_in().iter();
    built_in.filter_map(|provider| Some(provider.program()?.binary))
}

/// The providers that need nothing but an API key.
pub fn with_key() -> impl Iterator<Item = (&'static Provider, &'static str)> {
    all().into_iter().filter_map(|p| Some((p, p.key_env()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_name_belongs_to_one_provider() {
        let mut seen = std::collections::HashSet::new();
        for provider in all() {
            for name in provider.aliases.iter().chain([&provider.id.0]) {
                assert!(seen.insert(*name), "{name} is there twice");
                assert_eq!(name.parse(), Ok(provider.id));
            }
            assert!(provider.id.provider().id == provider.id);
        }
        assert_eq!(" Open-Code ".parse(), Ok(ProviderId::OPENCODE));
        let unknown = "nope".parse::<ProviderId>().unwrap_err().to_string();
        assert!(unknown.contains("refuseless"), "{unknown}");
    }

    #[test]
    fn a_provider_that_is_gone_still_has_a_name() {
        let gone = ProviderId::stored("was-here-once");
        assert_eq!(gone.name(), "was-here-once");
        assert_eq!(gone, ProviderId::stored("was-here-once"));
        assert!(!gone.provider().probe().available);
        assert!("was-here-once".parse::<ProviderId>().is_err());
        assert_eq!(ProviderId::stored("codex"), ProviderId::CODEX);
        // The choices for the other roles stay.
        let routes = r#"{"hunter":{"provider":"was-here-once"},"scout":{"provider":"codex"}}"#;
        type Routes = BTreeMap<String, crate::config::RoleModelConfig>;
        let routes: Routes = serde_json::from_str(routes).unwrap();
        assert_eq!(routes["hunter"].provider, Some(gone));
        assert_eq!(routes["scout"].provider, Some(ProviderId::CODEX));
    }
}
