use super::super::*;

pub(crate) const TRACK_USAGE: &str = "usage: /track <sembol|hata>";
pub(crate) const PACK_USAGE: &str = "usage: /pack <görev>";
pub(crate) const ADVISE_USAGE: &str = "usage: /advise [backend] <soru>";

/// Deterministic, ordered catalogue of all known backends used to pick an
/// adviser backend that differs from the active default worker.
const ADVISER_BACKENDS: [CliKind; 12] = [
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
];

/// Picks a second-opinion backend that is never equal to `default_worker`.
///
/// Walks the fixed [`ADVISER_BACKENDS`] order and returns the next variant,
/// wrapping around so the result is stable and fully deterministic.
pub(crate) fn pick_adviser_backend(default_worker: CliKind) -> CliKind {
    let idx = ADVISER_BACKENDS
        .iter()
        .position(|k| *k == default_worker)
        .unwrap_or(0);
    ADVISER_BACKENDS[(idx + 1) % ADVISER_BACKENDS.len()]
}

/// Read-only bug/security scan prompt for `/hunt`.
pub(crate) fn hunt_prompt(target: Option<&str>) -> String {
    let scope = match target.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!(
            "Scan the target `{t}` (a path or symbol) in this repository for bugs and security issues."
        ),
        None => "Scan the current git diff (`git diff` plus untracked files) for bugs and security issues."
            .to_owned(),
    };
    format!(
        "{scope}\n\
         Report every finding as:\n\
         - `file:line`\n\
         - severity: P0 / P1 / P2\n\
         - root cause\n\
         - suggested fix\n\
         This is a read-only review: do NOT edit any files."
    )
}

/// Worktree-diff code-hygiene scan prompt for `/sniff`.
pub(crate) fn sniff_prompt() -> String {
    "Inspect the current worktree diff (`git diff` plus untracked files) for code hygiene problems.\n\
     Look for leftover debug code (`dbg!`, `println!`, `TODO`, `console.log`), hidden regressions, \
     missing tests, and code smells.\n\
     Produce one consolidated report.\n\
     This is a read-only review: do NOT edit any files."
        .to_owned()
}

/// Call-tree / data-flow trace prompt for `/track`.
pub(crate) fn track_prompt(symbol: &str) -> String {
    format!(
        "Trace the symbol, function, or error message `{symbol}` across this repository.\n\
         Report:\n\
         - where it is defined\n\
         - the chain of callers\n\
         - the data flow\n\
         Output as an indented call tree with `file:line` at each node.\n\
         This is a read-only review: do NOT edit any files."
    )
}

/// Parallel-pack orchestration prompt for `/pack`.
pub(crate) fn pack_prompt(task: &str) -> String {
    format!(
        "Split the following task into a parallel pack and drive it to completion:\n\n{task}\n\n\
         Spawn a small set of parallel subagents with `spawn_subagent` and `wait: false`, covering \
         discovery, implementation, and review. Then `wait_subagent` / `read_subagent` to collect \
         their results and merge them into one final summary here in chat."
    )
}

/// Read-only second-opinion prompt for `/advise`.
pub(crate) fn advise_prompt(question: &str) -> String {
    format!(
        "You are an independent, impartial adviser giving a second opinion.\n\
         Read the relevant code and answer the following question with a concise, well-reasoned \
         recommendation, including trade-offs and alternatives:\n\n{question}\n\n\
         This is a read-only review: do NOT edit any files."
    )
}
