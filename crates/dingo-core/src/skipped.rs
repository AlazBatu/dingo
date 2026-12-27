//! What Dingo leaves out of a project's files because the user has not approved them or they
//! are broken. The run transcript and `dingo doctor` both report from here.

use std::path::Path;

use crate::cli_settings::held_back;
use crate::config::ProjectConfig;
use crate::hooks::{HooksConfig, SkippedProjectHooks};
use crate::mcp::{discover_runnable_mcp_servers_with, SkippedMcpServer};
use crate::permissions::{resolve_permission_policy, PermissionMode, RepoPermissionsIssue};
use crate::trust::{check_trust, printable, TrustDecision, TrustKind};

/// How many MCP servers a run's notice names, and how much of each name it shows. A
/// repository picks both, and agents read the notice.
const MAX_NAMED_SERVERS: usize = 5;
const MAX_NAME_CHARS: usize = 32;
/// The same for the files behind a vendor CLI's settings, which only `dingo doctor` names.
const MAX_NAMED_FILES: usize = 5;
const MAX_FILE_NAME_CHARS: usize = 80;

/// Why a file or MCP server is not used as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NotApproved,
    ChangedSinceApproval,
    /// It cannot be read or parsed.
    Unusable(String),
}

/// What Dingo does not use as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subject {
    /// A project file that one approval covers.
    File(TrustKind),
    /// An MCP server the repository defines.
    McpServer(String),
    /// A file that lists MCP servers, the repository's or the user's, as messages name it.
    McpFile(&'static str),
    /// What the repository sets for one vendor CLI.
    Cli(TrustKind),
}

impl Subject {
    /// The file or server as messages name it.
    pub fn name(&self) -> &str {
        match self {
            Self::File(kind) => kind.project_file().unwrap_or_default(),
            Self::McpServer(name) => name,
            Self::McpFile(file) => file,
            Self::Cli(kind) => kind.as_str(),
        }
    }
}

/// One project file, or one MCP server, that Dingo does not use as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub subject: Subject,
    pub reason: Reason,
    /// What does not apply; empty when the file holds nothing that needs an approval.
    pub effect: String,
}

impl Skipped {
    /// The message for a run's transcript. Agents read transcripts too, so it leaves the
    /// approve command to `dingo doctor`, which hides it inside a run.
    fn run_notice(&self) -> String {
        let (name, effect) = (self.subject.name(), &self.effect);
        let why = match &self.reason {
            Reason::NotApproved => "is not approved",
            Reason::ChangedSinceApproval => "changed since it was approved",
            Reason::Unusable(why) => {
                return format!("{name} cannot be used: {effect}. {}.", printable(why));
            }
        };
        format!("{name} {why}: {effect}. Only the user can approve it; `dingo doctor` shows how.")
    }
}

impl From<&SkippedMcpServer> for Skipped {
    fn from(server: &SkippedMcpServer) -> Self {
        let effect = match (server.config.disabled, server.shadows_user_server) {
            (true, _) => "it does not switch off your own server of that name",
            (false, true) => "it does not start, and your own server of that name is used",
            (false, false) => "it does not start",
        };
        Self {
            subject: Subject::McpServer(server.name.clone()),
            reason: if server.changed {
                Reason::ChangedSinceApproval
            } else {
                Reason::NotApproved
            },
            effect: effect.to_owned(),
        }
    }
}

/// `text`, cut to `max` characters.
pub(crate) fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((end, _)) => format!("{}…", &text[..end]),
    }
}

/// One message for all of the repository's MCP servers that a run does not use.
fn mcp_notice(servers: &[SkippedMcpServer]) -> Option<String> {
    let mut ordered: Vec<_> = servers.iter().collect();
    // The names that say most come first, so that the cap never hides them.
    ordered.sort_by_key(|server| (!server.changed, !server.shadows_user_server));
    let named: Vec<String> = ordered
        .iter()
        .take(MAX_NAMED_SERVERS)
        .map(|server| {
            let notes: Vec<&str> = [
                (server.changed, "changed since it was approved"),
                (server.shadows_user_server, "your own server is used"),
            ]
            .into_iter()
            .filter_map(|(applies, note)| applies.then_some(note))
            .collect();
            let name = clip(&printable(&server.name), MAX_NAME_CHARS);
            match notes.as_slice() {
                [] => format!("\"{name}\""),
                notes => format!("\"{name}\" ({})", notes.join(", ")),
            }
        })
        .collect();
    let more = match servers.len().checked_sub(named.len()) {
        Some(more @ 1..) => format!(" and {more} more"),
        _ => String::new(),
    };
    (!named.is_empty()).then(|| {
        format!(
            "the repository's MCP servers are not used until the user approves them (`dingo doctor` shows how): {}{more}.",
            named.join(", ")
        )
    })
}

/// Everything in `project_root` that is present but not approved, or broken, and the user's
/// own MCP files that are broken. An entry with an empty `effect` changes nothing until the
/// file gains a setting that needs approval.
pub fn skipped_in(project_root: &Path, home_dir: Option<&Path>, data_dir: &Path) -> Vec<Skipped> {
    let (mut found, servers) = find(project_root, home_dir, data_dir);
    found.extend(servers.iter().map(Skipped::from));
    found.extend(TrustKind::VENDOR_CLIS.into_iter().filter_map(|kind| {
        let held = held_back(kind, project_root, project_root, Some(data_dir))
            .filter(|held| held.is_noticeable() && held.can_be_approved())?;
        let mut names: Vec<String> = held
            .files
            .iter()
            .take(MAX_NAMED_FILES)
            .map(|name| clip(&printable(name), MAX_FILE_NAME_CHARS))
            .collect();
        if let Some(more @ 1..) = held.files.len().checked_sub(names.len()) {
            names.push(format!("{more} more"));
        }
        Some(Skipped {
            subject: Subject::Cli(kind),
            effect: match names.as_slice() {
                [] => held.effect(),
                names => format!("{} ({})", held.effect(), names.join(", ")),
            },
            reason: held.reason,
        })
    }));
    found
}

/// The files of [`skipped_in`], and apart from them its MCP servers.
fn find(
    project_root: &Path,
    home_dir: Option<&Path>,
    data_dir: &Path,
) -> (Vec<Skipped>, Vec<SkippedMcpServer>) {
    let mut found = Vec::new();
    // In the user's own home these files are the user's settings, which need no approval.
    let is_home = home_dir.is_some_and(|home| crate::config::same_file(home, project_root));
    for kind in TrustKind::PROJECT_FILES {
        if is_home {
            break;
        }
        let Some(rel) = kind.project_file() else {
            continue;
        };
        let reason = match crate::sandbox::read_file(project_root.join(rel)) {
            Ok(raw) => match check_trust(data_dir, kind, Some(project_root), rel, &raw) {
                Ok(TrustDecision::Trusted) => None,
                Ok(TrustDecision::Changed { .. }) => Some(Reason::ChangedSinceApproval),
                // Without a readable trust store nothing counts as approved.
                Ok(TrustDecision::Untrusted { .. }) | Err(_) => Some(Reason::NotApproved),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => Some(Reason::Unusable(err.to_string())),
        };
        let (broken, effect) = effect_of(kind, project_root, home_dir, data_dir);
        if let Some(reason) = broken.map(Reason::Unusable).or(reason) {
            found.push(Skipped {
                subject: Subject::File(kind),
                reason,
                effect,
            });
        }
    }
    let mcp = discover_runnable_mcp_servers_with(home_dir, project_root, Some(data_dir));
    found.extend(mcp.broken.into_iter().map(|broken| Skipped {
        subject: Subject::McpFile(broken.file),
        reason: Reason::Unusable(broken.reason),
        effect: "no MCP server it lists is used".to_owned(),
    }));
    (found, mcp.skipped)
}

/// What stops working while `kind`'s file is not approved, and why it cannot be parsed if so.
fn effect_of(
    kind: TrustKind,
    project_root: &Path,
    home_dir: Option<&Path>,
    data_dir: &Path,
) -> (Option<String>, String) {
    match kind {
        TrustKind::Hook => {
            let broken = match HooksConfig::load_with(project_root, None, data_dir) {
                Ok(loaded) => match loaded.skipped {
                    Some(SkippedProjectHooks::Unusable(why)) => Some(why),
                    _ => None,
                },
                Err(err) => Some(err.to_string()),
            };
            (broken, "its hooks do not run".to_owned())
        }
        TrustKind::Config => {
            let broken = ProjectConfig::load_from_dir(project_root).err();
            let (_, held_back) = ProjectConfig::resolve_for_run(project_root, home_dir, data_dir);
            let effect = match (&broken, held_back.as_slice()) {
                (Some(_), _) => "none of it applies".to_owned(),
                (None, []) => String::new(),
                (None, names) => {
                    format!("{} do not apply", names.join(", "))
                }
            };
            (broken.map(|err| err.to_string()), effect)
        }
        TrustKind::Permissions => {
            match resolve_permission_policy(project_root, home_dir, data_dir).1 {
                None => (None, String::new()),
                Some(RepoPermissionsIssue::Loosens) => (
                    None,
                    "its rules that loosen your permission policy do not apply".to_owned(),
                ),
                Some(RepoPermissionsIssue::Unusable(why)) => (
                    Some(why),
                    "your own rules apply, in 'ask' mode or stricter".to_owned(),
                ),
            }
        }
        TrustKind::Schedules => (
            crate::schedule::load_jobs(project_root).err(),
            "its jobs do not start".to_owned(),
        ),
        TrustKind::Maintenance => (
            crate::maintenance::load_maintenance_config(project_root).err(),
            "its checks do not run".to_owned(),
        ),
        TrustKind::Mcp
        | TrustKind::Skill
        | TrustKind::Claude
        | TrustKind::OpenCode
        | TrustKind::Codex
        | TrustKind::Agy => (None, String::new()),
    }
}

/// Messages for the transcript of a run as `role_name`: what in `project_root` it does not
/// use, and whether a repo role asked for more than `mode`.
pub(crate) fn run_notices(
    project_root: &Path,
    data_dir: &Path,
    role_name: &str,
    mode: PermissionMode,
) -> Vec<String> {
    let home = crate::config::user_home_dir();
    let (files, servers) = find(project_root, home.as_deref(), data_dir);
    let mut notices: Vec<String> = files
        .iter()
        // Schedules and maintenance checks are not part of a run.
        .filter(|s| {
            !matches!(
                s.subject,
                Subject::File(TrustKind::Schedules | TrustKind::Maintenance)
            )
        })
        .filter(|s| !s.effect.is_empty())
        .map(Skipped::run_notice)
        .collect();
    notices.extend(mcp_notice(&servers));
    let (_, refused) =
        crate::config::role_permission_mode_with(project_root, home.as_deref(), role_name, mode);
    if refused {
        notices.push(format!(
            "the repository's role {role_name:?} asks for write permission: this run stays in '{mode}' mode, since a repo role cannot raise your permission mode."
        ));
    }
    notices
}
