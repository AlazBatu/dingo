//! Providers that the user adds in `~/.dingo/providers.toml`, such as:
//!
//! ```toml
//! [groq]
//! name = "Groq"
//! base_url = "https://api.groq.com/openai/v1"
//! key_env = "GROQ_API_KEY"
//! models = ["qwen/qwen3-32b"]
//!
//! [gemini-cli]
//! name = "Gemini CLI"
//! command = ["gemini", "--acp"]
//! login = "gemini"
//! modes = { read = "plan", ask = "default", auto = "autoEdit", full = "yolo" }
//! ```
//!
//! The first kind is a model behind an address, the second an agent that speaks the Agent Client
//! Protocol. The file is only read from the user's own folder, never from a repository.
use super::modes::{Mode, Offer, ACCEPT_EDITS, ASK, FULL};
use super::{table, Acp, Api, Facts, Program, Protocol, Provider, ProviderId, Reach, SignIn, Wire};
use crate::cost::ModelPricing;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub const FILE: &str = "providers.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: Option<String>,
    base_url: Option<String>,
    key_env: Option<String>,
    #[serde(default)]
    speaks: Speaks,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    effort: bool,
    command: Option<Vec<String>>,
    login: Option<String>,
    #[serde(default)]
    modes: Modes,
    /// More folders below the home folder in which the program keeps its state.
    #[serde(default)]
    state: Vec<String>,
    #[serde(default)]
    models: Vec<String>,
    default_model: Option<String>,
    context: Option<u64>,
    price: Option<ModelPricing>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Speaks {
    #[default]
    Chat,
    Messages,
}

/// What the program calls its modes.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Modes {
    read: Option<String>,
    ask: Option<String>,
    edits: Option<String>,
    auto: Option<String>,
    full: Option<String>,
}

const OWN_JUDGMENT: Offer = Offer::new(
    Mode::Auto,
    "Its own rules",
    "Asks what the program itself asks about.",
);

fn path() -> Option<PathBuf> {
    Some(crate::config::user_home_dir()?.join(".dingo").join(FILE))
}

struct Read {
    looked: Instant,
    path: Option<PathBuf>,
    changed: Option<SystemTime>,
    providers: Vec<&'static Provider>,
    problems: Vec<String>,
}

fn read<T>(take: impl FnOnce(&Read) -> T) -> T {
    static LAST: Mutex<Option<Read>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let path = path();
    let same_file = |read: &&mut Read| read.path == path;
    if let Some(read) = last.as_mut().filter(same_file) {
        if read.looked.elapsed() < Duration::from_secs(1) {
            return take(read);
        }
        read.looked = Instant::now();
    }
    let changed = path
        .as_ref()
        .and_then(|path| std::fs::metadata(path).and_then(|m| m.modified()).ok());
    if let Some(read) = last
        .as_ref()
        .filter(|read| read.path == path && read.changed == changed)
    {
        return take(read);
    }
    let text = changed.and(path.as_ref()).map(std::fs::read_to_string);
    let (providers, problems) = match text {
        None => (Vec::new(), Vec::new()),
        Some(Err(err)) => (Vec::new(), vec![err.to_string()]),
        Some(Ok(text)) => parse(&text),
    };
    take(last.insert(Read {
        looked: Instant::now(),
        path,
        changed,
        providers,
        problems,
    }))
}

pub(super) fn load() -> Vec<&'static Provider> {
    read(|read| read.providers.clone())
}

/// What is wrong with the file, for the user.
pub fn problems() -> Vec<String> {
    read(|read| read.problems.clone())
}

fn parse(text: &str) -> (Vec<&'static Provider>, Vec<String>) {
    let entries: toml::Table = match toml::from_str(text) {
        Ok(entries) => entries,
        Err(err) => return (Vec::new(), vec![err.message().to_owned()]),
    };
    let mut providers = Vec::new();
    let mut problems = Vec::new();
    for (id, entry) in entries {
        // One that is wrong does not take the others away.
        let entry = entry
            .try_into()
            .map_err(|e: toml::de::Error| e.message().to_owned());
        match entry.and_then(|entry| provider(&id, entry)) {
            Ok(provider) => providers.push(&*Box::leak(Box::new(provider))),
            Err(problem) => problems.push(format!("[{id}] {problem}")),
        }
    }
    (providers, problems)
}

/// An entry lives as long as Dingo does, and is only made anew when the file changes.
fn keep(text: impl Into<String>) -> &'static str {
    Box::leak(text.into().into_boxed_str())
}

fn keep_all<T>(list: impl IntoIterator<Item = T>) -> &'static [T] {
    Box::leak(list.into_iter().collect::<Vec<_>>().into_boxed_slice())
}

fn provider(id: &str, entry: Entry) -> Result<Provider, String> {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if id.is_empty() || id.len() > 40 || !id.chars().all(plain) {
        return Err("the name may only have small letters, digits and '-'".to_owned());
    }
    let taken = |p: &Provider| p.id.name() == id || p.aliases.contains(&id);
    if table::built_in().iter().any(taken) {
        return Err("Dingo has a provider of this name already".to_owned());
    }
    let id = keep(id);
    let name = entry.name.as_deref().map_or(id, keep);
    let (reach, sign_in, about) = match (&entry.command, &entry.base_url) {
        (Some(command), None) => {
            let (program, sign_in) = program(id, command, &entry)?;
            (
                Reach::Program(program),
                sign_in,
                "An agent on this computer",
            )
        }
        (None, Some(base_url)) => {
            let (api, sign_in) = api(base_url, &entry)?;
            (Reach::Api(api), sign_in, "Added in providers.toml")
        }
        _ => return Err("needs either a `base_url` or a `command`".to_owned()),
    };
    let models = keep_all(entry.models.iter().map(|model| keep(model.as_str())));
    let is_program = matches!(reach, Reach::Program(_));
    Ok(Provider {
        id: ProviderId(id),
        aliases: &[],
        name,
        label: name,
        about,
        reach,
        sign_in,
        install_url: None,
        default_model: match entry.default_model {
            Some(model) => keep(model),
            // A program knows its own.
            None if is_program => "",
            None => models.first().copied().unwrap_or(""),
        },
        models,
        takes_effort: entry.effort,
        facts: Facts::ClosestName,
        context: entry.context,
        price: entry.price.unwrap_or(crate::cost::PRICING_GENERIC_GATEWAY),
    })
}

fn api(base_url: &str, entry: &Entry) -> Result<(Api, SignIn), String> {
    let url = url::Url::parse(base_url).map_err(|err| format!("base_url: {err}"))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() != "https" && !local {
        return Err("base_url has to begin with https:// unless it is on this computer".to_owned());
    }
    let sign_in = match (&entry.key_env, &entry.login) {
        (Some(env), _) => SignIn::Key(keep(env.as_str())),
        (None, login) if local => SignIn::Server(login.as_deref().map_or("the server", keep)),
        _ => return Err("needs a `key_env`, the variable that holds the API key".to_owned()),
    };
    let headers = entry.headers.iter();
    let api = Api {
        speaks: match entry.speaks {
            Speaks::Chat => Wire::Chat,
            Speaks::Messages => Wire::Messages,
        },
        base_url: keep(base_url.trim_end_matches('/')),
        base_url_env: "",
        headers: keep_all(headers.map(|(k, v)| (keep(k.as_str()), keep(v.as_str())))),
    };
    Ok((api, sign_in))
}

fn program(id: &str, command: &[String], entry: &Entry) -> Result<(Program, SignIn), String> {
    let (binary, args) = command
        .split_first()
        .filter(|(binary, _)| !binary.trim().is_empty())
        .ok_or("`command` is empty")?;
    let binary = keep(binary.as_str());
    let names = &entry.modes;
    let named = [
        (Mode::Plan, &names.read),
        (Mode::Ask, &names.ask),
        (Mode::Edits, &names.edits),
        (Mode::Auto, &names.auto),
        (Mode::Full, &names.full),
    ];
    let named = named.map(|(mode, name)| Some((mode, keep(name.as_deref()?))));
    let mut offers = vec![OWN_JUDGMENT, ASK];
    offers.extend(names.edits.as_ref().map(|_| ACCEPT_EDITS));
    offers.push(FULL);
    let mut state: Vec<String> = entry.state.clone();
    let file_name = std::path::Path::new(binary).file_name();
    let file_name = file_name.and_then(|name| name.to_str()).unwrap_or(id);
    for name in [id, file_name] {
        state.push(format!(".{name}"));
        state.extend(
            [".config", ".cache", ".local/share", ".local/state"].map(|d| format!("{d}/{name}")),
        );
    }
    let outside =
        |path: &String| path.starts_with(['/', '~']) || path.split('/').any(|p| p == "..");
    if entry.state.iter().any(outside) {
        return Err("`state` names folders below your home folder, such as \".gemini\"".to_owned());
    }
    let program = Program {
        binary,
        speaks: Protocol::Acp(Acp {
            args: keep_all(args.iter().map(|arg| keep(arg.as_str()))),
            modes: keep_all(named.into_iter().flatten()),
            judges: true,
        }),
        modes: keep_all(offers),
        state: keep_all(state.into_iter().map(keep)),
        repository: None,
    };
    let sign_in = SignIn::Command {
        run: entry.login.as_deref().map_or(binary, keep),
        tool: binary,
    };
    Ok((program, sign_in))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_api_and_an_agent_come_from_the_file() {
        let (providers, problems) = parse(
            r#"
            [groq]
            name = "Groq"
            base_url = "https://api.groq.com/openai/v1/"
            key_env = "GROQ_API_KEY"
            models = ["qwen/qwen3-32b", "other"]
            context = 131072

            [gemini-cli]
            command = ["gemini", "--acp"]
            modes = { read = "plan", full = "yolo" }
            state = [".gemini"]
            "#,
        );
        assert_eq!(problems, Vec::<String>::new());
        let agent = providers
            .iter()
            .find(|p| p.id.name() == "gemini-cli")
            .unwrap();
        let program = agent.program().unwrap();
        assert_eq!(program.binary, "gemini");
        assert!(program.state.contains(&".gemini"));
        let Protocol::Acp(acp) = &program.speaks else {
            panic!("{program:?}");
        };
        assert_eq!(acp.args, ["--acp"]);
        assert_eq!(acp.modes, [(Mode::Plan, "plan"), (Mode::Full, "yolo")]);
        let groq = providers.iter().find(|p| p.id.name() == "groq").unwrap();
        assert_eq!(
            groq.api().unwrap().base_url,
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(groq.key_env(), Some("GROQ_API_KEY"));
        assert_eq!(
            (groq.default_model, groq.context),
            ("qwen/qwen3-32b", Some(131_072))
        );
    }

    #[test]
    fn one_wrong_entry_is_named_and_leaves_the_others() {
        let (providers, problems) = parse(
            r#"
            [claude]
            command = ["other"]
            [plain]
            base_url = "http://example.com/v1"
            key_env = "X"
            [neither]
            name = "x"
            [typo]
            base_ulr = "https://example.com"
            [reaches-out]
            command = ["x"]
            state = ["../.ssh"]
            [local]
            base_url = "http://localhost:8080/v1"
            "#,
        );
        assert_eq!(
            providers.iter().map(|p| p.id.name()).collect::<Vec<_>>(),
            ["local"]
        );
        assert_eq!(problems.len(), 5, "{problems:?}");
        assert!(parse("[x").1.len() == 1);
    }
}
