//! Where `cargo` builds in a worktree.
//!
//! Cargo gives a package of a workspace the same name in every checkout, and goes by file times to
//! tell whether its build is up to date. Two checkouts that build in one folder therefore run each
//! other's code. So every worktree has a folder of its own. By itself Cargo builds in `target` of
//! the checkout, which is one. Only a setting that names one folder for all checkouts is changed.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::permissions::clean_lexical_path;

/// In a folder that the user chose for all builds: holds one folder per worktree.
const WORKTREES: &str = "dingo-worktrees";
const TARGET: &str = "target";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// What `cargo` calls a folder it builds in.
struct Setting {
    /// In the `[build]` table of its config files.
    key: &'static str,
    /// The first one set counts, and before every file.
    variables: &'static [&'static str],
}

const SETTINGS: [Setting; 2] = [
    Setting {
        key: "target-dir",
        variables: &["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"],
    },
    Setting {
        key: "build-dir",
        variables: &["CARGO_BUILD_BUILD_DIR"],
    },
];

/// What Dingo does about the builds of a worktree. Nothing for the project folder itself, where the
/// user's own settings hold.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BuildDirs {
    /// Variables that keep `cargo` out of a folder which other checkouts use.
    variables: Vec<(&'static str, PathBuf)>,
    own: Vec<OwnFolder>,
}

/// A folder that is only for the builds of one worktree. Its name comes from Dingo or the user, and
/// never from a file in the worktree: an agent can write those, and a sandbox opens this folder.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnFolder {
    /// The worktree, or the folder that the user chose for all builds.
    base: PathBuf,
    folder: PathBuf,
}

impl OwnFolder {
    /// Whether a link below `base` leads elsewhere. An agent can have put one there.
    fn is_led_away(&self) -> bool {
        let mut below = self.folder.ancestors().take_while(|dir| *dir != self.base);
        below.any(Path::is_symlink)
    }
}

impl BuildDirs {
    pub fn of(project_root: &Path, exec_dir: &Path) -> Self {
        if exec_dir == project_root {
            return Self::default();
        }
        Self::of_worktree(exec_dir)
    }

    fn of_worktree(worktree: &Path) -> Self {
        let mut dirs = Self::default();
        if worktree.join("Cargo.toml").is_file() {
            dirs.own.push(OwnFolder {
                base: worktree.to_owned(),
                folder: worktree.join(TARGET),
            });
        }
        for setting in &SETTINGS {
            let Some(chosen) = Chosen::find(setting, worktree) else {
                continue;
            };
            if chosen.folder.starts_with(worktree) {
                continue;
            }
            // A repository does not decide where on this computer an agent may write.
            if chosen.by_repository {
                let folder = worktree.join(TARGET);
                dirs.variables.push((setting.variables[0], folder));
                continue;
            }
            let name = worktree.file_name().unwrap_or_default();
            let folder = chosen.folder.join(WORKTREES).join(name);
            dirs.variables.push((setting.variables[0], folder.clone()));
            dirs.own.push(OwnFolder {
                base: chosen.folder,
                folder,
            });
        }
        dirs
    }

    pub fn set_on(&self, cmd: &mut Command) {
        cmd.envs(self.variables.iter().map(|(name, folder)| (name, folder)));
    }

    /// Lets a sandboxed command write to the folders of its own.
    pub fn allow_in(&self, writable: &mut Vec<PathBuf>) {
        for own in self.own.iter().filter(|own| !own.is_led_away()) {
            if cfg!(target_os = "linux") {
                // Landlock grants only what exists.
                let _ = fs::create_dir_all(&own.folder);
            }
            if !writable.contains(&own.folder) {
                writable.push(own.folder.clone());
            }
        }
    }
}

/// What the user or the repository set.
struct Chosen {
    folder: PathBuf,
    by_repository: bool,
}

impl Chosen {
    /// Looks where `cargo` does when it starts in `worktree`.
    fn find(setting: &Setting, worktree: &Path) -> Option<Self> {
        let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        if let Some(value) = setting.variables.iter().find_map(set) {
            return Some(Self::new(&value, worktree, worktree, false));
        }
        let of_folder = |folder: &Path| {
            let value = read_setting(&folder.join(".cargo"), setting.key)?;
            Some(Self::new(&value, folder, worktree, folder == worktree))
        };
        worktree.ancestors().find_map(of_folder).or_else(|| {
            let home = cargo_home();
            let value = read_setting(&home, setting.key)?;
            Some(Self::new(&value, home.parent()?, worktree, false))
        })
    }

    fn new(value: &str, base: &Path, worktree: &Path, by_repository: bool) -> Self {
        // The hash is another one for each checkout. A folder named after the worktree is as good,
        // and Dingo finds it again when the worktree goes.
        let value = value
            .replace("{workspace-root}", &worktree.to_string_lossy())
            .replace("{cargo-cache-home}", &cargo_home().to_string_lossy())
            .replace("{workspace-path-hash}", "");
        Self {
            folder: clean_lexical_path(&base.join(value)),
            by_repository,
        }
    }
}

fn cargo_home() -> PathBuf {
    crate::sandbox::cargo_home(&crate::config::user_home_dir().unwrap_or_default())
}

/// `build.<key>` in the config file of `folder`.
fn read_setting(folder: &Path, key: &str) -> Option<String> {
    let files = ["config", "config.toml"].map(|name| folder.join(name));
    let file = files.iter().find(|file| file.is_file())?;
    let mut text = String::new();
    let file = fs::File::open(file).ok()?;
    file.take(MAX_CONFIG_BYTES).read_to_string(&mut text).ok()?;
    let config: toml::Table = text.parse().ok()?;
    let value = config.get("build")?.get(key)?.as_str()?;
    Some(value.to_owned())
}

/// Keeps what `cargo` builds in a new worktree out of its commits, also when the repository does
/// not ignore `target`.
pub(crate) fn prepare(worktree: &Path) {
    let target = worktree.join(TARGET);
    if worktree.join("Cargo.toml").is_file() && fs::create_dir(&target).is_ok() {
        let _ = fs::write(target.join(".gitignore"), "*\n");
    }
}

/// Deletes what was built for `worktree` outside of it.
pub(crate) fn remove(worktree: &Path) {
    let dirs = BuildDirs::of_worktree(worktree);
    let outside = dirs.own.iter().filter(|own| own.base != worktree);
    for own in outside.filter(|own| !own.is_led_away()) {
        match fs::remove_dir_all(&own.folder) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("dingo: could not delete {}: {err}", own.folder.display());
            }
            // The one around it goes with the last worktree.
            _ => drop(own.folder.parent().map(fs::remove_dir)),
        }
    }
}
