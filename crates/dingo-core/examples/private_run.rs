//! Makes a private session and lets a program in place of `claude` do one turn in it, through the
//! same engine as every session. `probe_private_folders.py` looks with it what such a program can
//! reach. Not a part of Dingo.
//!
//!     private_run <data folder> <real folder> <key file> <program> [name text]
//!
//! A file with this name and text is written into the real folder when the copy is made, so that the copy lacks it.

use std::path::Path;

use dingo_core::actor::ActorContext;
use dingo_core::adapter::{ProgramAgent, ProviderId};
use dingo_core::engine::{execute_run, RunOptions};
use dingo_core::private_workspace::names::{Answer, Answered};
use dingo_core::private_workspace::{KeySource, PrivateWorkspaces};
use dingo_core::store::SqliteStore;
use dingo_core::workspace::MergePolicy;

fn main() {
    if let Err(text) = run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        eprintln!("{text}");
        std::process::exit(1);
    }
}

fn run(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let [data, real, key, program, later @ ..] = args else {
        return Err("see the top of examples/private_run.rs".into());
    };
    let (data, real) = (Path::new(data), Path::new(real));
    let all = PrivateWorkspaces::with_keys(data, KeySource::File(key.into()));
    let mut made = all.prepare("s1", real)?;
    if !made.ready {
        let names = made.names.open.iter().map(|one| Answered {
            name: one.name.clone(),
            answer: Answer::Harmless,
        });
        all.answer_names(&made, &names.collect::<Vec<_>>())?;
        made = all.prepare("s1", real)?;
    }
    if !made.ready {
        return Err("the copy has open questions".into());
    }
    if let [name, text] = later {
        std::fs::write(real.join(name), text)?;
    }
    let store = SqliteStore::open(&data.join("state.db"))?;
    let options = RunOptions {
        actor: ActorContext::user(),
        project_root: made.work,
        data_dir: data.to_owned(),
        parent_run_id: None,
        role_name: "alpha".to_owned(),
        prompt: "Go".to_owned(),
        provider: ProviderId::CLAUDE,
        watchdog: None,
        merge_policy: MergePolicy::ManualApproval,
        isolated_worktree: false,
        max_retries: 0,
        max_tool_calls: 80,
        verify: Vec::new().into(),
        role_instructions: None,
        watchdog_instructions: None,
        cancel_flag: None,
        permission_policy: Default::default(),
        approval_handler: None,
    };
    let claude = ProgramAgent::with_binary(ProviderId::CLAUDE, program);
    let run = execute_run(&store, &claude, None, &options, &mut |_| {})?;
    println!("{} {}", run.status.as_str(), run.error.unwrap_or_default());
    Ok(())
}
