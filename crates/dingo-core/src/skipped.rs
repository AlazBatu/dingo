//! What Dingo leaves out of a project's files because the user has not approved them or they
//! are broken. The run transcript and `dingo doctor` both report from here.

use std::fs;
use std::path::Path;

use crate::config::ProjectConfig;
use crate::hooks::{HooksConfig, SkippedProjectHooks};
use crate::mcp::discover_runnable_mcp_servers_with;
use crate::permissions::{resolve_permission_policy, PermissionMode, RepoPermissionsIssue};
use crate::trust::{check_trust, printable, TrustDecision, TrustKind};

/// Why a file or MCP server is not used as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    NotApproved,
    ChangedSinceApproval,
    /// It cannot be read or parsed.
    Unusable(String),
}

/// One project file, or one MCP server, that Dingo does not use as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub kind: TrustKind,
    /// The server name for [`TrustKind::Mcp`].
    pub target: Option<String>,
    pub reason: Reason,
    /// What does not apply; empty when the file holds nothing that needs an approval.
    pub effect: String,
}

impl Skipped {
    /// The file or server as messages name it.
    pub fn name(&self) -> String {
        match &self.target {
            Some(server) => format!("the repository's MCP server {server:?}"),
            None => self.kind.project_file().unwrap_or_default().to_owned(),
        }
    }

    /// The message for a run's transcript. Agents read transcripts too, so it leaves the
    /// approve command to `dingo doctor`, which hides it inside a run.
    fn run_notice(&self) -> String {
        let name = self.name();
        let why = match &self.reason {
            Reason::NotApproved => "is not approved",
            Reason::ChangedSinceApproval => "changed since it was approved",
            Reason::Unusable(why) => {
                let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
                return format!(
                    "{name} cannot be used: {}. {}.",
                    self.effect,
                    printable(&why)
                );
            }
        };
        format!(
            "{name} {why}: {}. Only the user can approve it; `dingo doctor` shows how.",
            self.effect
        )
    }
}

/// Everything in `project_root` that is present but not approved, or broken. An entry with an
/// empty `effect` changes nothing until the file gains a setting that needs approval.
pub fn skipped_in(project_root: &Path, home_dir: Option<&Path>, data_dir: &Path) -> Vec<Skipped> {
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
        let reason = match fs::read(project_root.join(rel)) {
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
                kind,
                target: None,
                reason,
                effect,
            });
        }
    }
    let servers = discover_runnable_mcp_servers_with(home_dir, project_root, Some(data_dir));
    found.extend(servers.skipped.into_iter().map(|server| Skipped {
        kind: TrustKind::Mcp,
        target: Some(server.name),
        reason: Reason::NotApproved,
        effect: if server.shadows_user_server {
            "it does not start, and your own server of that name is used".to_owned()
        } else {
            "it does not start".to_owned()
        },
    }));
    found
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
        TrustKind::Mcp | TrustKind::Skill => (None, String::new()),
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
    let mut notices: Vec<String> = skipped_in(project_root, home.as_deref(), data_dir)
        .iter()
        // Schedules and maintenance checks are not part of a run.
        .filter(|s| !matches!(s.kind, TrustKind::Schedules | TrustKind::Maintenance))
        .filter(|s| !s.effect.is_empty())
        .map(Skipped::run_notice)
        .collect();
    let (_, refused) =
        crate::config::role_permission_mode_with(project_root, home.as_deref(), role_name, mode);
    if let Some(role) = refused {
        notices.push(format!(
            "the repository's role {:?} asks for write permission: this run stays in '{mode}' mode, since a repo role cannot raise your permission mode.",
            role.name
        ));
    }
    notices
}
