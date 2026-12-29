//! Core orchestration domain models, configuration, and adapter contracts for Dingo.

pub mod actor;
pub mod adapter;
pub mod agent_commands;
mod ancestry;
pub mod antigravity_client;
pub mod bots;
pub mod browser;
pub mod build_dirs;
pub mod cli_settings;
pub mod cli_shims;
pub mod clock;
pub mod commit_message;
pub mod config;
pub mod conflicts;
pub mod context_guardian;
pub mod cost;
pub mod credentials;
pub mod degeneration;
pub mod diff_review;
pub mod disk;
pub mod docs;
pub mod doctor;
pub mod download;
pub mod draft_parts;
pub mod engine;
pub mod eval;
pub mod features;
pub mod git;
pub mod goals;
pub mod hooks;
pub mod http;
pub mod inbox;
pub mod key_store;
pub mod maintenance;
pub mod mcp;
pub mod memory;
pub mod model_catalog;
pub mod native;
pub mod notify;
pub mod ollama;
mod orphans;
pub mod output_spill;
pub mod parent_notify;
mod parse_error;
pub mod perf_score;
pub mod perm_store;
pub mod permissions;
pub mod private_chat;
mod private_run;
pub mod private_view;
pub mod private_workspace;
pub mod process;
pub mod prompt_guard;
pub mod providers;
pub mod quota;
pub mod read_proof;
pub mod replay;
pub mod repomap;
pub mod retrospective;
pub mod rewind;
pub mod role_names;
pub mod sandbox;
pub mod schedule;
pub mod security;
pub mod selfdev;
pub mod server;
pub mod session_tools;
pub mod skill_learning;
pub mod skill_recommend;
pub mod skill_usage;
pub mod skills;
pub mod skipped;
pub mod souls;
pub mod stacked;
pub mod store;
pub mod tool_catalog;
pub mod tools;
pub mod transport;
pub mod trust;
mod turn_context;
pub mod version;
mod web_fetch;
pub mod workflows;
pub mod workspace;
mod worktree_setup;

pub use role_names::{role_display_name, role_id_for_name};

#[cfg(test)]
#[path = "../tests/common/isolated_home.rs"]
mod isolated_home;
pub mod task_kind;
#[cfg(all(test, unix))]
mod test_home;

/// Serializes tests that mutate the process-global `CARGO_TARGET_DIR` environment variable.
#[cfg(test)]
pub(crate) static CARGO_TARGET_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
