//! Who started this process. An agent can unset `DINGO_RUN_ID` for a command, but it cannot
//! change which programs stand above that command.
//!
//! Limits: a process whose parent has ended belongs to the system, and one below a program of
//! another user cannot be followed further. Neither shows where it came from, so for both only
//! the variable counts. The same holds where the parents cannot be read at all: refusing there
//! would leave the user no terminal in which to approve anything.

use std::collections::HashSet;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// One program on the way up, reduced to what the question needs.
struct Program {
    parent: Option<u32>,
    started: u64,
    /// The names it was started by, without folder and extension.
    names: Vec<String>,
    args: Vec<String>,
    names_a_run: bool,
}

impl Program {
    fn is_dingo(&self) -> bool {
        self.names.iter().any(|name| name == "dingo")
    }

    /// The first word after the options that go before a subcommand.
    fn subcommand(&self) -> Option<&str> {
        let mut args = self.args.iter().skip(1).map(String::as_str);
        while let Some(arg) = args.next() {
            match arg {
                "-p" | "--profile" => drop(args.next()),
                option if option.starts_with('-') => {}
                word => return Some(word),
            }
        }
        None
    }

    /// Whether agents, or commands of a repository, run below this one. The screens of Dingo only
    /// start what the user asks for, such as the window for a sign-in.
    fn works_on_runs(&self) -> bool {
        self.is_dingo()
            && (self.args.is_empty() || !matches!(self.subcommand(), None | Some("attach" | "web")))
    }

    /// Whether it answers everybody, whoever happened to start it. The pages of `dingo web` do not
    /// count: they show real names, so an agent that starts it must not get them.
    fn is_shared(&self) -> bool {
        self.is_dingo() && self.subcommand() == Some("serve")
    }

    /// In a debug build a test program, `name-<hash>`, stands for the user's terminal. Without
    /// this no test could act as the user when an agent runs the tests.
    fn is_test(&self) -> bool {
        let has_hash = |name: &String| {
            name.rsplit_once('-').is_some_and(|(_, hash)| {
                hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        };
        cfg!(debug_assertions) && self.names.iter().any(has_hash)
    }
}

/// Whether a run of Dingo stands above this process.
pub(crate) fn below_a_run() -> bool {
    let Ok(mut system) = System::new() else {
        return false;
    };
    leads_to_a_run(std::process::id(), |pid| read(&mut system, pid))
}

fn leads_to_a_run(me: u32, mut read: impl FnMut(u32) -> Option<Program>) -> bool {
    let Some(mut at) = read(me) else {
        return false;
    };
    if at.is_shared() || at.is_test() {
        return false;
    }
    let mut seen = HashSet::from([me]);
    while let Some(pid) = at.parent.filter(|pid| seen.insert(*pid)) {
        let Some(above) = read(pid) else {
            return false;
        };
        // Windows keeps the number of a parent that has ended, and a later program can get it.
        if above.started > at.started || above.is_test() {
            return false;
        }
        if above.names_a_run || above.works_on_runs() {
            return true;
        }
        at = above;
    }
    false
}

fn read(system: &mut System, pid: u32) -> Option<Program> {
    let pid = Pid::from_u32(pid);
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing()
            .with_exe(UpdateKind::Always)
            .with_cmd(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );
    let process = system.process(pid)?;
    let args: Vec<String> = process
        .cmd()
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let exe = process.exe().map(|exe| exe.to_string_lossy().into_owned());
    Some(Program {
        parent: process.parent().map(Pid::as_u32),
        started: process.start_time(),
        names: exe
            .iter()
            .chain(args.first())
            .map(|path| name_of(path))
            .collect(),
        names_a_run: process.environ().iter().any(|entry| {
            let entry = entry.to_string_lossy();
            entry
                .strip_prefix("DINGO_RUN_ID=")
                .is_some_and(|id| !id.is_empty())
        }),
        args,
    })
}

/// The file name in `path`. Linux adds ` (deleted)` once an update has replaced the program.
fn name_of(path: &str) -> String {
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let name = name.to_ascii_lowercase();
    name.strip_suffix(".exe")
        .map_or(name.clone(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of command lines, this process first. Each is the parent of the one before it.
    fn inside(chain: &[&str]) -> bool {
        leads_to_a_run(0, |pid| {
            let line = chain.get(pid as usize)?;
            let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
            Some(Program {
                parent: Some(pid + 1),
                started: 1000 - u64::from(pid),
                names: vec![name_of(&args[0])],
                args,
                names_a_run: false,
            })
        })
    }

    #[test]
    fn a_command_below_a_run_is_inside_whatever_stands_between() {
        let approve = "/usr/local/bin/dingo trust approve config";
        let serve = "/Applications/Dingo.app/Contents/MacOS/dingo serve";
        assert!(inside(&[
            approve,
            "/bin/zsh",
            "claude -p",
            serve,
            "launchd"
        ]));
        assert!(inside(&[
            approve,
            "env",
            "sh",
            "sh",
            "node",
            "dingo -p work serve"
        ]));
        assert!(inside(&[
            approve,
            "sh",
            "codex app-server",
            "dingo run task"
        ]));
        assert!(inside(&[
            approve,
            "cmd",
            r"C:\Program/Dingo\DINGO.EXE dispatch x"
        ]));
        // After an update on Linux, while the old daemon still runs.
        assert_eq!(name_of("/usr/bin/dingo (deleted)"), "dingo");
        let deep = [&[approve][..], &["sh"; 500], &[serve]].concat();
        assert!(inside(&deep));
    }

    #[test]
    fn a_terminal_of_the_user_is_outside_also_with_the_app_open() {
        let approve = "dingo trust approve config";
        assert!(!inside(&[approve, "-zsh", "login", "Terminal", "launchd"]));
        // The window for a sign-in, which on Windows belongs to the page's server.
        for screen in [
            "dingo",
            "dingo web --port 0",
            "dingo -p serve",
            "dingo attach",
        ] {
            assert!(
                !inside(&[approve, "cmd /K", screen, "dingo-desktop"]),
                "{screen}"
            );
        }
        // A daemon serves everybody, also when a command that works on a run started it.
        assert!(!inside(&["dingo serve", "dingo dispatch task", "-zsh"]));
        assert!(!inside(&[approve, "dingo-helper serve", "launchd"]));
    }

    /// Its pages show the real names of private sessions to whoever opens them.
    #[test]
    fn a_page_that_an_agent_serves_is_inside() {
        let serve = "/Applications/Dingo.app/Contents/MacOS/dingo serve";
        for web in ["dingo web", "dingo -p work web --port 0"] {
            assert!(inside(&[web, "env", "sh", "claude -p", serve, "launchd"]));
            assert!(inside(&[web, "sh", "codex app-server", "dingo run task"]));
            assert!(!inside(&[web, "-zsh", "login", "Terminal", "launchd"]));
            assert!(!inside(&[web, "dingo-desktop", "launchd"]));
        }
    }

    #[test]
    fn an_older_run_shows_in_the_environment_of_a_parent() {
        let program = |parent, started, names_a_run| Program {
            parent,
            started,
            names: vec!["sh".to_owned()],
            args: Vec::new(),
            names_a_run,
        };
        // Its Dingo has ended, but the CLI still works.
        assert!(leads_to_a_run(1, |pid| match pid {
            1 => Some(program(Some(2), 9, false)),
            2 => Some(program(Some(3), 8, false)),
            3 => Some(program(None, 7, true)),
            _ => None,
        }));
        // A later program with the number of the parent.
        assert!(!leads_to_a_run(1, |pid| match pid {
            1 => Some(program(Some(2), 9, false)),
            2 => Some(program(None, 10, true)),
            _ => None,
        }));
        // Two that name each other must not hang.
        assert!(!leads_to_a_run(1, |pid| Some(program(
            Some(3 - pid),
            9,
            false
        ))));
        assert!(!leads_to_a_run(1, |_| None));
    }

    #[test]
    fn the_parents_of_a_process_can_be_read() {
        let mut system = System::new().expect("read processes");
        let me = read(&mut system, std::process::id()).expect("this process");
        assert!(me.is_test(), "{:?}", me.names);
        let above = me.parent.expect("a parent");
        assert!(read(&mut system, above).is_some_and(|above| above.started <= me.started));
    }
}
