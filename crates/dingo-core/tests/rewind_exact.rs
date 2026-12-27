//! An undo puts back exactly the bytes the user had, or it is refused by name.
//!
//! These tests cover what git itself does not keep: bytes a filter or line-ending rule
//! changes, permissions, large files, and work that ended halfway because a process died.

// Filters are shell commands, and several tests are about permissions.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};

use dingo_core::adapter::{AdapterError, AdapterRequest, AgentEvent, CliAdapter, ProviderId};
use dingo_core::engine::{execute_run, RunOptions, RunProgress, RunStatus};
use dingo_core::store::{RunRecord, SqliteStore};
use dingo_core::workspace::MergePolicy;

#[path = "common/isolated_home.rs"]
mod isolated_home;
#[path = "common/rewind_project.rs"]
#[allow(dead_code)]
mod rewind_project;

use rewind_project::{commit_all, everything, files, git, read, status, write, Project};

fn no_op(_: &Path) {}

#[track_caller]
fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{part:?} is missing in: {text}");
}

/// A project whose `on_finish` hook runs the script `finish.sh` of the project, if any.
fn project() -> Project {
    static HOOK: Once = Once::new();
    let project = Project::new();
    HOOK.call_once(|| {
        let home = PathBuf::from(std::env::var_os("HOME").expect("isolated home"));
        std::fs::create_dir_all(home.join(".dingo")).expect("create user config dir");
        write(
            &home,
            ".dingo/config.toml",
            "[hooks]\non_finish = [\"if test -f finish.sh; then sh finish.sh; fi\"]\n",
        );
    });
    project
}

fn filter(repo: &Path, name: &str, clean: &str, smudge: &str) {
    git(repo, &["config", &format!("filter.{name}.clean"), clean]);
    git(repo, &["config", &format!("filter.{name}.smudge"), smudge]);
}

/// Every event a run stored, as text.
fn notices(store: &SqliteStore, run: &RunRecord) -> String {
    let events = store.list_events(&run.id).expect("events");
    let text = |event| match event {
        AgentEvent::TextDelta { text } => Some(text),
        _ => None,
    };
    let texts: Vec<String> = events.into_iter().filter_map(|e| text(e.event)).collect();
    texts.join("\n")
}

// Bytes git does not keep.

#[test]
fn a_filter_that_drops_content_does_not_drop_it_from_an_undo() {
    let project = project();
    filter(&project.repo, "strip", "grep -v ^OUTPUT || true", "cat");
    write(&project.repo, ".gitattributes", "*.nb filter=strip\n");
    write(&project.repo, "a.nb", "code1\nOUTPUT 3 hours\n");
    write(&project.repo, "b.nb", "code2\nOUTPUT 5 hours\n");
    commit_all(&project.repo, "notebooks");
    let before = files(&project.repo);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "a.nb", "changed\nOUTPUT 3 hours\n");
        // Git sees no change here.
        write(dir, "b.nb", "code2\n");
    });

    project.rewind(&run, 1).expect("undo");
    assert_eq!(files(&project.repo), before);
}

#[test]
fn line_endings_come_back_whatever_rule_git_applies() {
    for (config, attributes) in [
        ("input", ""),
        ("true", ""),
        ("false", "* text=auto\n"),
        ("false", "* text eol=lf\n"),
    ] {
        let project = project();
        git(&project.repo, &["config", "core.autocrlf", config]);
        write(&project.repo, ".gitattributes", attributes);
        write(&project.repo, "dos.txt", "x\r\ny\r\n");
        write(&project.repo, "mixed.txt", "x\r\ny\n");
        commit_all(&project.repo, "files");
        write(&project.repo, "new.txt", "n\r\n");
        let before = files(&project.repo);
        let run = project.start(&project.repo, "alpha", None, |dir| {
            write(dir, "dos.txt", "x\r\nchanged\r\n");
            // The same text to git.
            write(dir, "mixed.txt", "x\ny\n");
            fs::remove_file(dir.join("new.txt")).expect("remove");
        });

        project.rewind(&run, 1).expect("undo");
        assert_eq!(files(&project.repo), before, "autocrlf={config}");
    }
}

/// Git for Windows sets `core.autocrlf=true`, which would write these LF files back as CRLF
/// and make the older session's file look changed.
#[test]
fn sessions_can_be_undone_one_after_the_other_whatever_autocrlf_says() {
    for config in ["true", "input"] {
        let project = project();
        git(&project.repo, &["config", "core.autocrlf", config]);
        write(&project.repo, "lf.txt", "one\ntwo\n");
        write(&project.repo, "crlf.txt", "one\r\ntwo\r\n");
        commit_all(&project.repo, "files");
        let before = files(&project.repo);
        let edit = |tag: &'static str| {
            move |dir: &Path| {
                write(dir, "lf.txt", format!("{tag}\ntwo\n"));
                write(dir, "crlf.txt", format!("{tag}\r\ntwo\r\n"));
            }
        };
        let older = project.start(&project.repo, "alpha", None, edit("older"));
        let between = files(&project.repo);
        let newer = project.start(&project.repo, "alpha", None, edit("newer"));

        project.rewind(&newer, 1).expect("undo the newer session");
        assert_eq!(files(&project.repo), between, "autocrlf={config}");
        project.rewind(&older, 1).expect("undo the older session");
        assert_eq!(files(&project.repo), before, "autocrlf={config}");
    }
}

/// The index still holds the filtered content, and git considers the file unchanged.
#[test]
fn a_file_whose_filter_was_just_removed_comes_back_whole() {
    // The second filter keeps the size, so comparing sizes would not notice.
    for clean in ["sed s/.*/pointer/", "tr a-z A-Z"] {
        let project = project();
        filter(&project.repo, "store", clean, "cat");
        write(&project.repo, ".gitattributes", "*.big filter=store\n");
        write(&project.repo, "asset.big", "real content\n");
        // Git looks again at files as young as its index.
        let asset = fs::File::options()
            .write(true)
            .open(project.repo.join("asset.big"));
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        asset
            .expect("open")
            .set_modified(earlier)
            .expect("set time");
        commit_all(&project.repo, "asset");
        write(&project.repo, ".gitattributes", "");
        let before = files(&project.repo);
        let run = project.start(&project.repo, "alpha", None, |dir| {
            write(dir, "asset.big", "agent content\n")
        });

        project.rewind(&run, 1).expect("undo");
        assert_eq!(files(&project.repo), before, "{clean}");
    }
}

#[test]
fn a_rule_the_agent_adds_does_not_change_what_an_undo_restores() {
    let project = project();
    filter(&project.repo, "store", "sed s/.*/pointer/", "cat");
    write(&project.repo, "asset.big", "real content\n");
    let before = files(&project.repo);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, ".gitattributes", "*.big filter=store\n")
    });
    project.follow_up(&run, "more", |dir| {
        write(dir, "asset.big", "agent content\n")
    });

    project.rewind(&run, 2).expect("undo");
    assert_eq!(files(&project.repo), before);
}

#[test]
fn encodings_and_keywords_come_back() {
    let project = project();
    write(
        &project.repo,
        ".gitattributes",
        "*.u16 working-tree-encoding=UTF-16LE\n*.id ident\n",
    );
    write(&project.repo, "a.u16", b"a\0b\0\n\0");
    write(&project.repo, "b.id", "$Id$ hand written $Id: old $\n");
    commit_all(&project.repo, "files");
    let before = files(&project.repo);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "a.u16", b"c\0\n\0");
        write(dir, "b.id", "agent\n");
    });

    project.rewind(&run, 1).expect("undo");
    assert_eq!(files(&project.repo), before);
}

/// The content a turn starts from may have been looked at in an earlier turn.
#[test]
fn an_edit_between_turns_is_never_taken_for_the_old_content() {
    let project = project();
    write(&project.repo, "app.txt", "one\n");
    let run = project.start(&project.repo, "alpha", None, no_op);
    let path = project.repo.join("app.txt");
    let old_time = fs::metadata(&path).expect("stat").modified().expect("time");
    // Same size, same time.
    write(&project.repo, "app.txt", "two\n");
    let file = fs::File::options().write(true).open(&path).expect("open");
    file.set_modified(old_time).expect("set time");
    project.follow_up(&run, "more", |dir| write(dir, "app.txt", "agent\n"));

    project.rewind(&run, 1).expect("undo");
    assert_eq!(read(&project.repo, "app.txt"), "two\n");
}

#[test]
fn a_private_file_comes_back_private() {
    let project = project();
    let mode = |name: &str| {
        let meta = fs::metadata(project.repo.join(name)).expect("stat");
        meta.permissions().mode() & 0o777
    };
    let set = |dir: &Path, name: &str, mode| {
        fs::set_permissions(dir.join(name), fs::Permissions::from_mode(mode)).expect("chmod")
    };
    for name in ["deleted.key", "replaced.key", "user.key"] {
        write(&project.repo, name, "secret\n");
        set(&project.repo, name, 0o600);
    }
    let run = project.start(&project.repo, "alpha", None, |dir| {
        fs::remove_file(dir.join("deleted.key")).expect("remove");
        // Many tools write a new file and rename it.
        write(dir, "tmp", "agent\n");
        set(dir, "tmp", 0o644);
        fs::rename(dir.join("tmp"), dir.join("replaced.key")).expect("rename");
        write(dir, "user.key", "agent\n");
    });
    set(&project.repo, "user.key", 0o640);

    project.rewind(&run, 1).expect("undo");
    assert_eq!(mode("deleted.key"), 0o600);
    assert_eq!(mode("replaced.key"), 0o600);
    assert_eq!(
        mode("user.key"),
        0o640,
        "the user changed it after the turn"
    );
}

// Files Dingo does not keep a copy of.

const LARGE: u64 = 60 * 1024 * 1024;

fn write_large(dir: &Path, name: &str, start: &str) {
    write(dir, name, start);
    let file = fs::File::options().write(true).open(dir.join(name));
    file.expect("open").set_len(LARGE).expect("set size");
}

/// Whether git stores the content of a large file.
fn holds_a_large_object(repo: &Path) -> bool {
    let sizes = [
        "cat-file",
        "--batch-all-objects",
        "--batch-check=%(objectsize)",
    ];
    let sizes = git(repo, &sizes);
    let mut sizes = sizes
        .lines()
        .map(|size| size.parse::<u64>().expect("a size"));
    sizes.any(|size| size >= LARGE)
}

#[test]
fn a_large_untracked_file_refuses_an_undo_only_when_the_turn_changed_it() {
    let project = project();
    write_large(&project.repo, "data.bin", "user\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    project
        .rewind(&run, 1)
        .expect("the turn left the file alone");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert!(!notices(&project.store, &run).contains("data.bin"));

    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n");
        write_large(dir, "data.bin", "agent\n");
    });
    assert_contains(&notices(&project.store, &run), "data.bin");
    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "data.bin");
    assert_contains(&err, "too large");
    assert!(!holds_a_large_object(&project.repo));
}

#[test]
fn a_large_file_the_agent_made_is_the_users_to_delete() {
    let project = project();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n");
        write_large(dir, "build.bin", "agent\n");
    });
    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "build.bin");

    fs::remove_file(project.repo.join("build.bin")).expect("remove");
    project.rewind(&run, 1).expect("undo the rest");
    assert_eq!(status(&project.repo), "");
}

#[test]
fn a_large_file_git_holds_already_is_undone() {
    let project = project();
    write_large(&project.repo, "data.bin", "user\n");
    commit_all(&project.repo, "data");
    let before = fs::read(project.repo.join("data.bin")).expect("read");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        fs::remove_file(dir.join("data.bin")).expect("remove")
    });
    project.rewind(&run, 1).expect("undo");
    assert!(fs::read(project.repo.join("data.bin")).expect("read") == before);
}

#[test]
fn a_large_file_behind_a_filter_is_refused_by_name() {
    let project = project();
    filter(&project.repo, "store", "sed 1q", "cat");
    write(&project.repo, ".gitattributes", "*.big filter=store\n");
    write_large(&project.repo, "asset.big", "pointer\n");
    commit_all(&project.repo, "asset");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "asset.big", "agent\n")
    });
    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "asset.big");
}

#[test]
fn files_outside_the_sparse_checkout_are_undone_too() {
    let project = project();
    fs::create_dir(project.repo.join("other")).expect("mkdir");
    write(&project.repo, "other/known.txt", "known\n");
    commit_all(&project.repo, "other");
    git(
        &project.repo,
        &["sparse-checkout", "set", "--cone", "packages"],
    );
    assert!(!project.repo.join("other").exists(), "not checked out");
    let before = files(&project.repo);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        fs::create_dir(dir.join("other")).expect("mkdir");
        write(dir, "other/new.txt", "agent\n");
        write(dir, "other/known.txt", "agent\n");
        write(dir, "packages/app/lib.txt", "agent\n");
    });

    project.rewind(&run, 1).expect("undo");
    assert_eq!(files(&project.repo), before);
    assert_eq!(status(&project.repo), "");
}

// Where a turn ends.

/// An agent turn that does `work`, then ends as `end` says.
struct Agent<'a> {
    work: &'a (dyn Fn(&Path) + Sync),
    end: RunStatus,
    cancel: Arc<AtomicBool>,
}

impl CliAdapter for Agent<'_> {
    fn kind(&self) -> ProviderId {
        ProviderId::OPENCODE
    }

    fn run(
        &self,
        request: &AdapterRequest,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), AdapterError> {
        (self.work)(&request.working_dir);
        match self.end {
            RunStatus::Cancelled => self.cancel.store(true, Ordering::Relaxed),
            RunStatus::Failed => on_event(AgentEvent::Failed {
                message: "the agent gave up".to_owned(),
            }),
            _ => on_event(AgentEvent::TextDelta {
                text: "done".to_owned(),
            }),
        }
        Ok(())
    }
}

/// Runs a turn and calls `on_status` for every status it shows.
fn run_turn(
    project: &Project,
    role: &str,
    end: RunStatus,
    merge_policy: MergePolicy,
    work: impl Fn(&Path) + Sync,
    mut on_status: impl FnMut(RunStatus),
) -> RunRecord {
    let cancel = Arc::new(AtomicBool::new(false));
    let options = RunOptions {
        actor: dingo_core::actor::ActorContext::user(),
        project_root: project.repo.clone(),
        data_dir: project.data.clone(),
        parent_run_id: None,
        role_name: role.to_owned(),
        prompt: "work".to_owned(),
        provider: ProviderId::OPENCODE,
        watchdog: None,
        merge_policy,
        isolated_worktree: false,
        max_retries: 0,
        max_tool_calls: 80,
        verify: Default::default(),
        role_instructions: None,
        watchdog_instructions: None,
        cancel_flag: Some(cancel.clone()),
        permission_policy: Default::default(),
        approval_handler: None,
    };
    let agent = Agent {
        work: &work,
        end,
        cancel,
    };
    execute_run(&project.store, &agent, None, &options, &mut |progress| {
        if let RunProgress::StatusChanged { status, .. } = progress {
            on_status(status);
        }
    })
    .expect("run turn")
}

#[test]
fn an_edit_after_the_run_shows_its_end_is_the_users() {
    for (role, end) in [
        ("alpha", RunStatus::Completed),
        ("alpha", RunStatus::Failed),
        ("alpha", RunStatus::Cancelled),
        ("hunter", RunStatus::ReadyForMerge),
    ] {
        let project = project();
        let place = std::sync::Mutex::new(PathBuf::new());
        let run = run_turn(
            &project,
            role,
            end,
            MergePolicy::ManualApproval,
            |dir| {
                *place.lock().unwrap() = dir.to_path_buf();
                write(dir, "app.txt", "agent\n");
            },
            |status| {
                if status == end {
                    // However long the record took, the run was shown as working.
                    let runs = project.store.list_runs(1).expect("runs");
                    let turns = project.store.list_checkpoints(&runs[0].id).expect("list");
                    assert!(turns[0].end_sha.is_some(), "{end:?}: still recording");
                    write(&place.lock().unwrap(), "notes.txt", "user\n");
                }
            },
        );
        assert_eq!(run.status, end);
        let dir = place.into_inner().unwrap();

        project.rewind(&run, 1).expect("undo");
        assert_eq!(read(&dir, "app.txt"), "initial\n", "{end:?}");
        assert_eq!(read(&dir, "notes.txt"), "user\n", "{end:?}");
    }
}

#[test]
fn what_an_on_finish_hook_writes_belongs_to_the_turn() {
    for (role, policy) in [
        ("alpha", MergePolicy::ManualApproval),
        ("hunter", MergePolicy::ManualApproval),
        // The checkout is dirty, so the merge fails after the run was ready for it.
        ("hunter", MergePolicy::AutoMerge),
    ] {
        let project = project();
        let script = "printf 'formatted\\n' > app.txt\nprintf 'report\\n' > report.txt\n";
        write(&project.repo, "finish.sh", script);
        commit_all(&project.repo, "hook");
        if policy == MergePolicy::AutoMerge {
            write(&project.repo, "app.txt", "user\n");
        }
        let place = std::sync::Mutex::new(PathBuf::new());
        let work = |dir: &Path| {
            *place.lock().unwrap() = dir.to_path_buf();
            write(dir, "app.txt", "agent\n");
        };
        let run = run_turn(&project, role, RunStatus::Completed, policy, work, |_| {});
        let dir = place.into_inner().unwrap();
        assert_eq!(read(&dir, "app.txt"), "formatted\n", "{role}: the hook ran");

        project.rewind(&run, 1).expect("undo");
        assert_eq!(read(&dir, "app.txt"), "initial\n", "{role}");
        assert!(!dir.join("report.txt").exists(), "{role}");
    }
}

// Turns without a record.

#[test]
fn a_turn_that_could_not_be_recorded_is_not_skipped() {
    let project = project();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "first\n")
    });
    filter(&project.repo, "gone", "/no/such/program", "cat");
    git(&project.repo, &["config", "filter.gone.required", "true"]);
    write(&project.repo, ".gitattributes", "*.txt filter=gone\n");
    project.follow_up(&run, "more", |dir| write(dir, "b.txt", "second\n"));
    git(&project.repo, &["config", "filter.gone.clean", "cat"]);

    let events = project.store.list_events(&run.id).expect("events").len();
    for steps in [1, 2] {
        let err = project.rewind_refused(&project.repo, &run, steps);
        assert_contains(&err, "turn 2");
        assert_contains(&err, "/no/such/program");
    }
    assert_eq!(project.store.list_events(&run.id).unwrap().len(), events);
    assert_contains(&notices(&project.store, &run), "cannot be undone");
}

#[test]
fn a_wake_up_without_a_turn_of_its_own_is_recorded() {
    let project = project();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    project.rewind(&run, 1).expect("undo");
    project.follow_up(&run, "", |dir| write(dir, "app.txt", "woken\n"));

    project.rewind(&run, 1).expect("undo the wake-up");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

// Processes that died, and other versions of Dingo.

/// The job of a child process that a test starts with [`child`].
#[test]
#[ignore = "started by other tests"]
fn child_process() {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let store = SqliteStore::open(Path::new(&var("CHILD_DB"))).expect("open store");
    let run = store.get_run(&var("CHILD_RUN")).expect("run").expect("run");
    match var("CHILD_JOB").as_str() {
        // Dies in the middle of a turn.
        "turn" => {
            let _recorder = dingo_core::rewind::TurnRecorder::start(
                &store,
                &run.project_root,
                &run.id,
                Some(2),
                dingo_core::rewind::Writes::UserCheckout,
            );
            write(&run.project_root, "app.txt", "half\n");
            std::process::exit(9);
        }
        "undo" => {
            let result = dingo_core::rewind::rewind_run_with_options(&store, &run.id, 1, true);
            assert!(result.is_ok(), "{result:?}");
        }
        job => panic!("unknown job {job}"),
    }
}

/// Runs `job` for `run` in a process of its own and returns its exit code.
fn child(project: &Project, run: &RunRecord, job: &str) -> Option<i32> {
    child_that_dies(project, run, job, 0)
}

/// [`child`], which dies at step `dies_at` of an undo, counted from 1.
fn child_that_dies(project: &Project, run: &RunRecord, job: &str, dies_at: usize) -> Option<i32> {
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "child_process", "--ignored", "--nocapture"])
        .env("DINGO_TEST_UNDO_DIES_AT", dies_at.to_string())
        .env("CHILD_DB", project.data.join("state.db"))
        .env("CHILD_RUN", &run.id)
        .env("CHILD_JOB", job)
        .output()
        .expect("start child");
    out.status.code()
}

#[test]
fn a_turn_whose_process_died_blocks_no_later_turn() {
    let project = project();
    let run = project.start(&project.repo, "alpha", None, no_op);
    assert_eq!(child(&project, &run, "turn"), Some(9));
    // The operating system gave its number to a process that runs forever.
    let list = project.repo.join(".git/dingo-turns");
    if list.is_file() {
        let rows = fs::read_to_string(&list).expect("read list");
        let rows = rows.lines().map(|row| {
            let id = row.split(' ').next().unwrap_or_default();
            format!("{id} 1 alone\n")
        });
        fs::write(&list, rows.collect::<String>()).expect("write list");
    }

    let later = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    project.rewind(&later, 1).expect("undo the later turn");
    assert_eq!(read(&project.repo, "app.txt"), "half\n");

    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "interrupted");
}

/// The released beta restores files with these two commands, `commit_sha` as it is stored.
#[test]
fn the_released_beta_fails_on_new_rows_before_it_changes_anything() {
    let project = project();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    write(&project.repo, "untracked.txt", "user\n");
    let conn = rusqlite::Connection::open(project.data.join("state.db")).expect("open db");
    let stored: String = conn
        .query_row("SELECT commit_sha FROM checkpoints", [], |row| row.get(0))
        .expect("row");
    let before = everything(&project.repo);
    let reset = Command::new("git")
        .args(["reset", "--hard", &stored])
        .current_dir(&project.repo)
        .output()
        .expect("git");
    assert!(
        !reset.status.success(),
        "the beta would go on to delete files"
    );
    assert_contains(&String::from_utf8_lossy(&reset.stderr), "newer Dingo");
    assert_eq!(everything(&project.repo), before);

    project.rewind(&run, 1).expect("this version can");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

/// Unreleased versions 20 and 21 recorded turns in another form.
#[test]
fn development_databases_upgrade_and_refuse_their_own_turns() {
    for version in [19, 20, 21] {
        let project = project();
        let run = project.start(&project.repo, "alpha", None, |dir| {
            write(dir, "app.txt", "agent\n")
        });
        let start = project.store.list_checkpoints(&run.id).unwrap()[0]
            .commit_sha
            .clone();
        let db = project.data.join("state.db");
        let conn = rusqlite::Connection::open(&db).expect("open db");
        conn.execute_batch(&format!(
            "UPDATE checkpoints SET commit_sha = start_sha;
             ALTER TABLE checkpoints DROP COLUMN start_sha;
             ALTER TABLE checkpoints DROP COLUMN problem;
             DROP TABLE schema_writer;
             PRAGMA user_version = {version};"
        ))
        .expect("as the development version left it");

        let store = SqliteStore::open(&db).expect("upgrade");
        let checkpoint = &store.list_checkpoints(&run.id).expect("list")[0];
        assert_eq!(checkpoint.commit_sha, start, "still there to compare with");
        let stored: String = conn
            .query_row("SELECT commit_sha FROM checkpoints", [], |row| row.get(0))
            .expect("row");
        assert_contains(&stored, "newer Dingo");
        let err = project.rewind_refused(&project.repo, &run, 1);
        assert_contains(&err, "not known");

        let later = project.start(&project.repo, "alpha", None, |dir| {
            write(dir, "app.txt", "later\n")
        });
        project.rewind(&later, 1).expect("undo a new turn");
        assert_eq!(read(&project.repo, "app.txt"), "agent\n");
    }
}

#[test]
fn a_database_of_a_newer_dingo_is_not_opened() {
    let project = project();
    let db = project.data.join("state.db");
    let conn = rusqlite::Connection::open(&db).expect("open db");
    conn.execute_batch(
        "UPDATE schema_writer SET dingo_version = '9.8.7'; PRAGMA user_version = 9999;",
    )
    .expect("a newer version upgraded it");
    // For a process that opens it for the first time.
    let copy = project.data.join("copy.db");
    conn.execute("VACUUM INTO ?1", [copy.to_str().expect("path")])
        .expect("copy");
    let err = SqliteStore::open(&copy).expect_err("too new").to_string();
    assert_contains(&err, "9.8.7");
    // A daemon that ran before the upgrade goes on.
    SqliteStore::open(&db).expect("open again");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    project.rewind(&run, 1).expect("undo");
}

/// The files of a worktree without those of git and Dingo.
fn files_in(worktree: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut files = files(worktree);
    files.retain(|path, _| {
        let path = path.to_string_lossy();
        path != ".git" && !path.starts_with(".dingo-rewind-")
    });
    files
}

/// What Dingo left in the git directory of `dir`, by name.
fn leftovers(dir: &Path) -> Vec<String> {
    let git_dir = PathBuf::from(git(dir, &["rev-parse", "--absolute-git-dir"]));
    let names = [git_dir, dir.to_path_buf()].map(|dir| {
        let entries = fs::read_dir(dir).expect("read dir").flatten();
        entries.map(|entry| entry.file_name().to_string_lossy().into_owned())
    });
    let is_left = |name: &String| {
        name == "index.lock"
            || ["rewind-", "kept-", "undo-"]
                .iter()
                .any(|part| name.contains(part))
    };
    names.into_iter().flatten().filter(is_left).collect()
}

/// A run in a worktree whose undo moves the branch and replaces, creates, and deletes files,
/// with a file and a directory changing places both ways.
fn a_turn_of_every_kind(project: &Project) -> (RunRecord, PathBuf) {
    write(&project.repo, "dir-to-be", "a file\n");
    fs::create_dir(project.repo.join("file-to-be")).expect("mkdir");
    write(&project.repo, "file-to-be/one.txt", "one\r\n");
    write(&project.repo, "gone.txt", "gone\n");
    commit_all(&project.repo, "files");
    let run = project.start(&project.repo, "hunter", None, |dir| {
        write(dir, "app.txt", "agent\n");
        write(dir, "packages/app/lib.txt", "agent\n");
        fs::remove_file(dir.join("gone.txt")).expect("remove");
        fs::remove_file(dir.join("dir-to-be")).expect("remove");
        fs::create_dir_all(dir.join("dir-to-be/deep")).expect("mkdir");
        write(dir, "dir-to-be/deep/new.txt", "agent\n");
        fs::remove_dir_all(dir.join("file-to-be")).expect("remove");
        write(dir, "file-to-be", "agent\n");
    });
    let worktree = project.worktree(&run);
    (run, worktree)
}

/// Dies at every step of an undo in turn, and lets `then` go on.
fn with_undos_that_die(then: impl Fn(&Project, &RunRecord, &Path, usize)) {
    for dies_at in 1.. {
        let project = project();
        let (run, worktree) = a_turn_of_every_kind(&project);
        let before = files(&project.repo);
        let after = files_in(&worktree);
        let code = child_that_dies(&project, &run, "undo", dies_at);
        if code == Some(0) {
            assert!(dies_at > 15, "only {dies_at} steps");
            return;
        }
        assert_eq!(code, Some(9), "step {dies_at}");
        // Every path holds its old or its new content; only a path that changes between a
        // file and a directory may be missing for a moment.
        for (path, content) in files_in(&worktree) {
            let known = [before.get(&path), after.get(&path)];
            assert!(known.contains(&Some(&content)), "step {dies_at}: {path:?}");
        }
        for path in ["app.txt", "packages/app/lib.txt"] {
            assert!(worktree.join(path).exists(), "step {dies_at}: {path}");
        }
        then(&project, &run, &worktree, dies_at);
        assert_eq!(leftovers(&worktree), [""; 0], "step {dies_at}");
        let fsck = Command::new("git")
            .args(["fsck", "--no-dangling"])
            .current_dir(&worktree)
            .output()
            .expect("git fsck");
        assert!(fsck.status.success(), "step {dies_at}: {fsck:?}");
    }
}

#[test]
fn an_undo_that_died_is_completed_by_a_retry() {
    with_undos_that_die(|project, run, worktree, step| {
        if let Err(err) = project.rewind(run, 1) {
            panic!("step {step}: {err}");
        }
        assert_eq!(files_in(worktree), files(&project.repo), "step {step}");
        assert_eq!(status(worktree), "", "step {step}");
        let heads = [worktree, &project.repo].map(|dir| git(dir, &["rev-parse", "HEAD"]));
        assert_eq!(heads[0], heads[1], "step {step}: the branch");
    });
}

/// The files are those of before or after the undo, never a mix.
#[test]
fn an_undo_that_died_is_settled_by_the_next_turn_and_the_daemon() {
    with_undos_that_die(|project, run, worktree, step| {
        let undone = files(&project.repo);
        let mixed = files_in(worktree);
        if step % 2 == 0 {
            dingo_core::rewind::settle_interrupted_undos(&project.store);
        } else {
            project.follow_up(run, "more", no_op);
        }
        let now = files_in(worktree);
        if now != undone {
            assert_eq!(read(worktree, "app.txt"), "agent\n", "step {step}");
            assert_eq!(read(worktree, "file-to-be"), "agent\n", "step {step}");
            assert_eq!(read(worktree, "dir-to-be/deep/new.txt"), "agent\n");
            assert_eq!(now.len(), 4, "step {step}: {mixed:?} became {now:?}");
        }
        assert_eq!(
            status(worktree),
            "",
            "step {step}: the index and branch agree"
        );
    });
}

#[test]
fn what_the_user_does_after_an_undo_died_stays() {
    with_undos_that_die(|project, run, worktree, step| {
        write(worktree, "app.txt", "user\n");
        let _ = fs::remove_file(worktree.join("packages/app/lib.txt"));
        let result = project.rewind(run, 1);
        assert_eq!(
            read(worktree, "app.txt"),
            "user\n",
            "step {step}: {result:?}"
        );
        assert!(!worktree.join("packages/app/lib.txt").exists(), "{step}");
        let _ = project.rewind(run, 1);
        // Nothing the undo took away is lost.
        let refs = git(worktree, &["for-each-ref", "--format=%(refname)"]);
        for name in ["app.txt", "packages/app/lib.txt"] {
            let is_kept = |name: &str| {
                refs.lines().any(|tip| {
                    let show = Command::new("git")
                        .args(["show", &format!("{tip}:{name}")])
                        .current_dir(worktree)
                        .output();
                    show.is_ok_and(|out| out.stdout == b"agent\n")
                })
            };
            assert!(is_kept(name), "step {step}: {name}");
        }
    });
}

#[test]
fn a_lock_of_git_itself_is_never_removed() {
    let project = project();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    let lock = project.repo.join(".git/index.lock");
    fs::write(&lock, "").expect("write lock");
    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "index.lock");
    assert!(lock.exists());

    fs::remove_file(&lock).expect("remove lock");
    project.rewind(&run, 1).expect("undo");
    assert_eq!(leftovers(&project.repo), [""; 0]);
}
