//! The models of the Ollama server on this computer.
use crate::adapter::AdapterError;
use crate::providers::ProviderId;
use serde_json::Value;

fn address() -> String {
    let api = ProviderId::OLLAMA.provider().api();
    api.map_or(String::new(), |api| api.address())
}

/// Model that Dingo names when it asks the user to install one.
pub const OLLAMA_PULL_COMMAND: &str = "ollama pull qwen2.5-coder";

/// What a run uses that names no model. Dingo always used the first name before it asked the
/// server, so bots and routines that count on it keep it. Otherwise the newest one.
fn pick_ollama_model(models: Vec<String>) -> Option<String> {
    const BEFORE: &str = "qwen2.5-coder:14b";
    match models.iter().any(|name| name == BEFORE) {
        true => Some(BEFORE.to_owned()),
        false => models.into_iter().next(),
    }
}

/// Models installed in the Ollama server at `base_url`, newest first. `None` when no server answers.
fn ollama_models_at(base_url: &str, connect: std::time::Duration) -> Option<Vec<String>> {
    let root = base_url.strip_suffix("/v1").unwrap_or(base_url);
    let list: Value = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(connect)
        .timeout_read(std::time::Duration::from_secs(2))
        .build()
        .get(&format!("{root}/api/tags"))
        .call()
        .ok()?
        .into_json()
        .ok()?;
    let models = list["models"].as_array()?;
    Some(
        models
            .iter()
            .filter_map(|model| {
                let name = model["name"].as_str().filter(|name| !name.is_empty())?;
                let family = model["details"]["family"].as_str().unwrap_or("");
                // An embedding model cannot answer a message.
                (!name.contains("embed") && !family.contains("bert")).then(|| name.to_owned())
            })
            .collect(),
    )
}

/// Models installed in the local Ollama server. `None` when it does not run.
pub fn installed_ollama_models() -> Option<Vec<String>> {
    // Short, because a screen waits for the answer.
    ollama_models_at(&address(), std::time::Duration::from_millis(200))
}

/// The first installed model, for a run that names none.
pub(crate) fn first_model(
    address: &str,
    connect: std::time::Duration,
) -> Result<String, AdapterError> {
    let models = ollama_models_at(address, connect).ok_or_else(|| {
        AdapterError::Transient("ollama does not answer; start it with `ollama serve`".to_owned())
    })?;
    pick_ollama_model(models).ok_or_else(|| AdapterError::ProcessFailed {
        binary: ProviderId::OLLAMA.name().to_owned(),
        exit_code: None,
        signal: None,
        stderr: format!("no model is installed; run `{OLLAMA_PULL_COMMAND}`"),
    })
}
