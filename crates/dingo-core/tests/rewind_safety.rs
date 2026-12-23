//! What undoing a turn with its files may and may not touch, driven through real runs.
//!
//! The rule under test: an undo puts back the files the run's turns changed and nothing else.
//! When one of those files was changed again since, it is refused and changes nothing.

use std::fs;
use std::path::Path;
use std::time::Duration;

use dingo_core::rewind::rewind_run_with_options;
use dingo_core::store::SqliteStore;

#[path = "common/isolated_home.rs"]
mod isolated_home;
#[path = "common/rewind_project.rs"]
mod rewind_project;

use rewind_project::{commit_all, everything, files, git, read, status, write, Project};

fn no_op(_: &Path) {}

fn head(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"])
}

#[track_caller]
fn assert_contains(text: &str, part: &str) {
    assert!(text.contains(part), "{part:?} is missing in: {text}");
}

// Files the agent hid from git during the turn.

#[test]
fn files_the_agent_ignored_keep_what_the_user_put_in_them() {
    let project = Project::new();
    write(&project.repo, ".gitignore", "target\n");
    commit_all(&project.repo, "ignore");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, ".gitignore", "target\n.env\nlocal.db\n");
        write(dir, "app.txt", "agent\n");
    });
    write(&project.repo, ".env", "KEY=real\n");
    write(&project.repo, "local.db", "rows\n");

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, ".env"), "KEY=real\n");
    assert_eq!(read(&project.repo, "local.db"), "rows\n");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(read(&project.repo, ".gitignore"), "target\n");
}

#[test]
fn files_ignored_by_a_committed_worktree_turn_survive() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, ".gitignore", ".env\n")
    });
    let worktree = project.worktree(&run);
    write(&worktree, ".env", "KEY=real\n");

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&worktree, ".env"), "KEY=real\n");
    assert!(!worktree.join(".gitignore").exists());
}

#[test]
fn an_untracked_file_the_agent_ignored_keeps_the_users_later_edit() {
    let project = Project::new();
    write(&project.repo, ".env", "KEY=old\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, ".gitignore", ".env\n")
    });
    write(&project.repo, ".env", "KEY=new\n");

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, ".env"), "KEY=new\n");
}

#[test]
fn an_untracked_file_the_agent_ignored_and_changed_is_put_back() {
    let project = Project::new();
    write(&project.repo, "notes.txt", "mine\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, ".gitignore", "notes.txt\n");
        write(dir, "notes.txt", "agent\n");
    });
    write(&project.repo, "notes.txt", "agent, then me\n");
    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "notes.txt");

    write(&project.repo, "notes.txt", "agent\n");
    project.rewind(&run, 1).expect("undo");
    assert_eq!(read(&project.repo, "notes.txt"), "mine\n");
}

#[test]
fn a_file_that_stopped_being_ignored_is_not_mistaken_for_a_new_one() {
    let project = Project::new();
    write(&project.repo, ".gitignore", ".env\nout/\n");
    commit_all(&project.repo, "ignore");
    write(&project.repo, ".env", "KEY=real\n");
    fs::create_dir(project.repo.join("out")).expect("mkdir");
    write(&project.repo, "out/data.bin", "user\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, ".gitignore", "nothing\n");
        write(dir, "new.txt", "agent\n");
    });

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, ".env"), "KEY=real\n");
    assert_eq!(read(&project.repo, "out/data.bin"), "user\n");
    assert_eq!(read(&project.repo, ".gitignore"), ".env\nout/\n");
    assert!(!project.repo.join("new.txt").exists());
}

// Files git was told not to look at.

#[test]
fn local_edits_hidden_with_assume_unchanged_survive() {
    let project = Project::new();
    write(&project.repo, "config", "committed\n");
    write(&project.repo, "skipped", "committed\n");
    commit_all(&project.repo, "config");
    git(
        &project.repo,
        &["update-index", "--assume-unchanged", "config"],
    );
    git(
        &project.repo,
        &["update-index", "--skip-worktree", "skipped"],
    );
    write(&project.repo, "config", "LOCAL\n");
    write(&project.repo, "skipped", "LOCAL\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(read(&project.repo, "config"), "LOCAL\n");
    assert_eq!(read(&project.repo, "skipped"), "LOCAL\n");
}

#[test]
fn untracked_files_hidden_from_git_status_survive() {
    let project = Project::new();
    git(
        &project.repo,
        &["config", "status.showUntrackedFiles", "no"],
    );
    write(&project.repo, "notes.txt", "user\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "agent.txt", "agent\n")
    });

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, "notes.txt"), "user\n");
    assert!(!project.repo.join("agent.txt").exists());
}

#[test]
fn edits_inside_a_submodule_survive() {
    let project = Project::new();
    let library = project.root.join("library");
    fs::create_dir(&library).expect("mkdir");
    git(&library, &["init", "-q", "-b", "main"]);
    write(&library, "lib.c", "one\n");
    commit_all(&library, "library");
    let url = library.to_string_lossy().replace('\\', "/");
    git(&project.repo, &["submodule", "--quiet", "add", &url, "sub"]);
    git(&project.repo, &["commit", "-q", "-m", "add submodule"]);
    git(&project.repo, &["config", "submodule.recurse", "true"]);
    write(&project.repo.join("sub"), "lib.c", "edited by hand\n");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n");
        write(&dir.join("sub"), "new.c", "agent\n");
        commit_all(&dir.join("sub"), "agent commit in the submodule");
    });
    let sub_head = head(&project.repo.join("sub"));

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(read(&project.repo, "sub/lib.c"), "edited by hand\n");
    assert_eq!(head(&project.repo.join("sub")), sub_head);
}

#[test]
fn nested_repositories_are_left_alone() {
    let project = Project::new();
    for name in ["empty-repo", "full-repo", "converted"] {
        fs::create_dir(project.repo.join(name)).expect("mkdir");
        git(&project.repo.join(name), &["init", "-q"]);
        write(&project.repo.join(name), "mine.txt", "user\n");
    }
    commit_all(&project.repo.join("full-repo"), "nested");
    commit_all(&project.repo.join("converted"), "nested");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n");
        write(&dir.join("full-repo"), "mine.txt", "agent\n");
        commit_all(&dir.join("full-repo"), "agent");
        // The files of a repository become plain files of the outer one.
        fs::remove_dir_all(dir.join("converted/.git")).expect("remove .git");
    });

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(read(&project.repo, "empty-repo/mine.txt"), "user\n");
    assert_eq!(read(&project.repo, "full-repo/mine.txt"), "agent\n");
    assert_eq!(read(&project.repo, "converted/mine.txt"), "user\n");
}

// Other sessions in the same directory.

#[test]
fn another_sessions_kept_edits_survive_when_its_history_is_gone() {
    let project = Project::new();
    let first = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "first.txt", "first\n")
    });
    let second = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "second session\n")
    });
    project.store.delete_run(&second.id).expect("delete run");

    project.rewind(&first, 1).expect("undo");

    assert_eq!(read(&project.repo, "app.txt"), "second session\n");
    assert!(!project.repo.join("first.txt").exists());
}

#[test]
fn a_later_session_that_only_answered_a_question_blocks_nothing() {
    let project = Project::new();
    let first = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "first\n")
    });
    project.start(&project.repo, "alpha", None, no_op);

    project.rewind(&first, 1).expect("undo");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

#[test]
fn a_later_session_blocks_an_undo_only_where_it_changed_the_same_file() {
    let project = Project::new();
    let first = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "first\n")
    });
    let editor = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "first, then second\n");
    });
    let err = project.rewind_refused(&project.repo, &first, 1);
    assert_contains(&err, "app.txt");
    assert_contains(&err, "--keep-files");

    project.rewind(&editor, 1).expect("undo the newest edit");
    project
        .rewind(&first, 1)
        .expect("nothing newer is left in the file");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

#[test]
fn sessions_that_worked_at_the_same_time_are_not_told_apart() {
    let project = Project::new();
    let inner = std::sync::Mutex::new(None);
    let outer = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "outer.txt", "outer\n");
        *inner.lock().unwrap() = Some(project.start(&project.repo, "alpha", None, |dir| {
            write(dir, "inner.txt", "inner\n")
        }));
    });
    let inner = inner.into_inner().unwrap().expect("inner run");

    for run in [&outer, &inner] {
        let err = project.rewind_refused(&project.repo, run, 1);
        assert_contains(&err, "another session");
    }
    // The next turn runs alone again.
    project.follow_up(&outer, "more", |dir| write(dir, "alone.txt", "alone\n"));
    project.rewind(&outer, 1).expect("undo");
    assert!(!project.repo.join("alone.txt").exists());
}

#[test]
fn a_run_cannot_be_undone_while_it_works() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "one\n")
    });
    let check = |dir: &Path| {
        write(dir, "app.txt", "two\n");
        for with_files in [true, false] {
            let err = rewind_run_with_options(&project.store, &run.id, 1, with_files)
                .expect_err("the run is active");
            assert_contains(&err.to_string(), "is working");
        }
        assert_eq!(read(dir, "app.txt"), "two\n");
    };
    project.follow_up(&run, "again", check);

    project.rewind(&run, 2).expect("undo once it is done");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

#[test]
fn an_undo_waits_for_a_sibling_that_is_about_to_finish() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    let git_dir = git(&worktree, &["rev-parse", "--absolute-git-dir"]);
    let lock = Path::new(&git_dir).join("dingo-writer.lock");
    let writer = fs::File::open(lock).expect("lock file");
    dingo_core::process::lock_file_exclusive(&writer).expect("hold the writer lock");

    std::thread::scope(|scope| {
        let undo = scope.spawn(|| project.rewind(&run, 1));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(read(&worktree, "one.txt"), "one\n");
        drop(writer);
        undo.join().unwrap().expect("undo once it is free");
    });
    assert!(!worktree.join("one.txt").exists());
}

#[test]
fn an_undo_does_not_run_during_a_merge() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    let lock = fs::File::create(project.repo.join(".git/dingo-merge.lock")).expect("lock file");
    dingo_core::process::lock_file_exclusive(&lock).expect("hold the merge lock");

    let before = everything(&project.repo);
    let err = std::thread::scope(|scope| {
        let undo = scope.spawn(|| project.rewind(&run, 1));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!undo.is_finished(), "it waits a moment");
        assert_eq!(read(&project.repo, "app.txt"), "agent\n");
        undo.join().expect("undo thread")
    })
    .expect_err("the merge goes on");
    assert_contains(&err, "merge");
    assert_eq!(everything(&project.repo), before);

    drop(lock);
    project.rewind(&run, 1).expect("undo after the merge");
}

#[test]
fn a_recreated_worktree_keeps_the_next_childs_work() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    let parent = Some(alpha.id.as_str());
    let first = project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "first.txt", "first\n")
    });
    let old_path = project.worktree(&alpha);
    project.merge(&alpha);
    project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "second.txt", "second\n")
    });
    let shared = project.worktree(&alpha);
    assert_eq!(shared, old_path, "the scenario needs a reused path");
    write(&shared, "scratch.txt", "untracked\n");

    project.rewind_refused(&shared, &first, 1);
}

/// The directory of a gone worktree must not resolve to a repository around it.
#[test]
fn a_directory_that_is_no_work_tree_any_more_is_refused() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    fs::remove_dir_all(&worktree).expect("delete worktree");
    fs::create_dir(&worktree).expect("mkdir");
    write(&worktree, "one.txt", "one\n");
    git(&project.root, &["init", "-q"]);

    let err = project.rewind(&run, 1).expect_err("not a work tree");
    assert_contains(&err, "no longer a git work tree");
    assert_eq!(read(&worktree, "one.txt"), "one\n");
}

#[test]
fn a_shared_worktree_keeps_a_siblings_work() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    let parent = Some(alpha.id.as_str());
    let first = project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "first.txt", "first\n")
    });
    let second = project.start(&project.repo, "worker", parent, |dir| {
        write(dir, "second.txt", "second\n")
    });
    let shared = project.worktree(&alpha);
    let second_commit = head(&shared);

    project.rewind(&first, 1).expect("undo the older sibling");

    assert!(!shared.join("first.txt").exists());
    assert_eq!(read(&shared, "second.txt"), "second\n");
    assert_eq!(status(&shared), "", "the branch stays ready to merge");
    assert_eq!(
        git(&shared, &["rev-parse", "HEAD^"]),
        second_commit,
        "the sibling's commit stays"
    );

    project.rewind(&second, 1).expect("undo the newer sibling");
    assert!(!shared.join("second.txt").exists());
    assert_eq!(status(&shared), "");
}

#[test]
fn a_parents_checkpoints_survive_the_merge_of_a_childs_work() {
    let project = Project::new();
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    let child = project.start(&project.repo, "worker", Some(&alpha.id), |dir| {
        write(dir, "child.txt", "child\n")
    });
    project.merge(&alpha);
    assert_eq!(project.store.list_checkpoints(&alpha.id).unwrap().len(), 1);
    assert!(project
        .store
        .list_checkpoints(&child.id)
        .unwrap()
        .is_empty());

    project.follow_up(&alpha, "edit", |dir| write(dir, "app.txt", "agent\n"));
    project.rewind(&alpha, 2).expect("undo across the merge");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(read(&project.repo, "child.txt"), "child\n");
    assert_eq!(status(&project.repo), "");
}

// Commits and branches in the user's checkout.

#[test]
fn an_undo_on_another_branch_leaves_that_branch_alone() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "agent.txt", "agent\n")
    });
    git(&project.repo, &["switch", "-q", "-c", "feature"]);
    write(&project.repo, "feature.txt", "feature\n");
    git(&project.repo, &["add", "feature.txt"]);
    git(&project.repo, &["commit", "-q", "-m", "feature work"]);
    write(&project.repo, "app.txt", "still editing\n");
    let refs = git(&project.repo, &["for-each-ref", "refs/heads"]);

    project.rewind(&run, 1).expect("undo");

    assert_eq!(git(&project.repo, &["for-each-ref", "refs/heads"]), refs);
    assert_eq!(status(&project.repo), " M app.txt");
    assert_eq!(read(&project.repo, "app.txt"), "still editing\n");
    assert_eq!(read(&project.repo, "feature.txt"), "feature\n");
    assert!(!project.repo.join("agent.txt").exists());
}

#[test]
fn a_users_commit_of_the_agents_edit_stays_and_the_undo_is_uncommitted() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    commit_all(&project.repo, "user keeps the agent's edit");
    let commit = head(&project.repo);

    project.rewind(&run, 1).expect("undo");

    assert_eq!(head(&project.repo), commit);
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert_eq!(status(&project.repo), " M app.txt");
}

#[test]
fn commits_made_in_the_users_checkout_during_the_turn_refuse_the_undo() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n");
        commit_all(dir, "agent commits on main");
    });

    let err = project.rewind_refused(&project.repo, &run, 1);

    assert_contains(&err, "agent commits on main");
    assert_contains(&err, "never moves your branch");
}

#[test]
fn a_history_moved_back_by_the_user_is_left_alone() {
    let project = Project::new();
    write(&project.repo, "app.txt", "second\n");
    commit_all(&project.repo, "second");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "agent.txt", "agent\n")
    });
    git(&project.repo, &["reset", "-q", "--hard", "HEAD~1"]);
    let moved = head(&project.repo);

    project.rewind(&run, 1).expect("undo");

    assert_eq!(head(&project.repo), moved);
    assert_eq!(status(&project.repo), "");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

#[test]
fn a_merge_in_progress_stays_in_progress() {
    let project = Project::new();
    git(&project.repo, &["switch", "-q", "-c", "other"]);
    write(&project.repo, "app.txt", "theirs\n");
    commit_all(&project.repo, "theirs");
    git(&project.repo, &["switch", "-q", "main"]);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "agent.txt", "agent\n")
    });
    git(
        &project.repo,
        &["merge", "-q", "--no-ff", "--no-commit", "other"],
    );

    project.rewind(&run, 1).expect("undo");

    assert!(project.repo.join(".git/MERGE_HEAD").exists());
    assert_eq!(status(&project.repo), "M  app.txt");
    assert!(!project.repo.join("agent.txt").exists());
}

#[test]
fn staged_changes_of_the_user_stay_staged_and_the_agents_do_not() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "agent.txt", "agent\n");
        write(dir, "app.txt", "agent\n");
        git(dir, &["add", "-A"]);
    });
    write(&project.repo, "mine.txt", "user\n");
    git(&project.repo, &["add", "mine.txt"]);

    project.rewind(&run, 1).expect("undo");

    assert_eq!(status(&project.repo), "A  mine.txt");
}

// Commits and branches in a worktree Dingo created.

#[test]
fn a_runs_own_worktree_commits_are_undone() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    let after_first_turn = head(&worktree);
    project.follow_up(&run, "more", |dir| {
        write(dir, "two.txt", "two\n");
        commit_all(dir, "the agent commits");
        write(dir, "three.txt", "three\n");
    });
    // A finished child wakes the run without a user turn; that counts to the turn before.
    project.follow_up(&run, "", |dir| write(dir, "four.txt", "four\n"));
    assert_eq!(read(&worktree, "four.txt"), "four\n");

    project.rewind(&run, 1).expect("undo the second turn");
    assert_eq!(head(&worktree), after_first_turn);
    assert_eq!(status(&worktree), "");
    assert_eq!(read(&worktree, "one.txt"), "one\n");
    assert!(!worktree.join("two.txt").exists() && !worktree.join("four.txt").exists());

    project.rewind(&run, 1).expect("undo the first turn");
    assert!(!worktree.join("one.txt").exists());
    assert_eq!(
        head(&worktree),
        git(&project.repo, &["rev-parse", "main"]),
        "no commit of the run is left"
    );
}

#[test]
fn a_users_commit_in_a_worktree_is_never_dropped() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    write(&worktree, "by-hand.txt", "user\n");
    commit_all(&worktree, "user fix");
    let users_commit = head(&worktree);
    project.follow_up(&run, "more", |dir| write(dir, "two.txt", "two\n"));

    project.rewind(&run, 2).expect("undo both turns");

    assert_eq!(read(&worktree, "by-hand.txt"), "user\n");
    assert!(!worktree.join("one.txt").exists() && !worktree.join("two.txt").exists());
    assert_eq!(status(&worktree), "");
    git(
        &worktree,
        &["merge-base", "--is-ancestor", &users_commit, "HEAD"],
    );
}

#[test]
fn uncommitted_edits_in_a_worktree_survive() {
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    let worktree = project.worktree(&run);
    write(&worktree, "app.txt", "by hand\n");
    write(&worktree, "scratch.txt", "by hand\n");

    project.rewind(&run, 1).expect("undo");

    assert_eq!(status(&worktree), " M app.txt\n?? scratch.txt");
    assert_eq!(read(&worktree, "app.txt"), "by hand\n");
    assert_eq!(read(&worktree, "scratch.txt"), "by hand\n");
}

/// Git refuses the branch update after the files were already swapped.
#[cfg(unix)]
#[test]
fn a_branch_that_cannot_move_puts_every_file_back() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "one.txt", "one\n");
        write(dir, "app.txt", "agent\n");
    });
    let worktree = project.worktree(&run);
    let hook = project.repo.join(".git/hooks/reference-transaction");
    fs::create_dir_all(hook.parent().unwrap()).expect("hooks dir");
    let refuse_branches = "#!/bin/sh\n! grep -q refs/heads/\n";
    fs::write(&hook, refuse_branches).expect("write hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");

    project.rewind_refused(&worktree, &run, 1);

    fs::remove_file(&hook).expect("remove hook");
    project.rewind(&run, 1).expect("undo");
    assert_eq!(read(&worktree, "app.txt"), "initial\n");
}

// Edits between and after turns.

#[test]
fn a_file_the_user_changed_after_the_turn_refuses_the_undo_by_name() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n");
        write(dir, "new.txt", "agent\n");
    });
    write(&project.repo, "new.txt", "agent, then me\n");

    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "new.txt");
    assert!(!err.contains("app.txt"), "{err}");

    fs::remove_file(project.repo.join("new.txt")).expect("remove");
    project
        .rewind(&run, 1)
        .expect("a file already back to its old state is fine");
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

#[test]
fn an_edit_between_two_turns_blocks_only_an_undo_that_crosses_it() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "one\n")
    });
    write(&project.repo, "app.txt", "one, then me\n");
    write(&project.repo, "mine.txt", "user\n");
    project.follow_up(&run, "more", |dir| write(dir, "app.txt", "two\n"));

    let err = project.rewind_refused(&project.repo, &run, 2);
    assert_contains(&err, "app.txt");
    project.rewind(&run, 1).expect("undo the last turn");
    assert_eq!(read(&project.repo, "app.txt"), "one, then me\n");
    assert_eq!(read(&project.repo, "mine.txt"), "user\n");
}

#[test]
fn a_directory_the_user_put_in_the_place_of_a_file_between_turns_is_named() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "one\n")
    });
    fs::remove_file(project.repo.join("app.txt")).expect("remove");
    fs::create_dir(project.repo.join("app.txt")).expect("mkdir");
    write(&project.repo, "app.txt/mine.txt", "user\n");
    project.follow_up(&run, "more", |dir| write(dir, "app.txt/mine.txt", "two\n"));

    let err = project.rewind_refused(&project.repo, &run, 2);
    assert_contains(&err, "changed since the turn ended: app.txt");
    project.rewind(&run, 1).expect("undo the last turn");
    assert_eq!(read(&project.repo, "app.txt/mine.txt"), "user\n");
}

#[test]
fn an_edit_before_a_wake_up_is_not_counted_to_the_run() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "one.txt", "one\n")
    });
    write(&project.repo, "mine.txt", "user\n");
    project.follow_up(&run, "", |dir| write(dir, "two.txt", "two\n"));

    project.rewind(&run, 1).expect("undo");

    assert_eq!(status(&project.repo), "?? mine.txt");
}

#[test]
fn a_delegate_only_alpha_never_reverts_the_users_edits() {
    let project = Project::new();
    fs::create_dir(project.repo.join(".dingo")).expect("mkdir");
    let config = "[defaults]\nalpha_solo = false\n";
    write(&project.repo, ".dingo/config.toml", config);
    commit_all(&project.repo, "no solo mode");
    // Such a run cannot write, so what changes meanwhile is someone else's.
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "typed by the user\n");
        commit_all(dir, "by the user");
        write(dir, "mine.txt", "user\n");
    });

    project.rewind(&run, 1).expect("undo");

    assert_eq!(read(&project.repo, "app.txt"), "typed by the user\n");
    assert_eq!(read(&project.repo, "mine.txt"), "user\n");
}

// Kinds of changes.

#[test]
fn renames_deletions_and_binary_files_are_undone_exactly() {
    let project = Project::new();
    let bytes: Vec<u8> = (0..=255).cycle().take(5000).collect();
    write(&project.repo, "image.bin", &bytes);
    // Windows allows no quotes in a file name.
    let odd_name = if cfg!(windows) {
        "with spaces and ü.txt"
    } else {
        "with \"quotes\" and ü.txt"
    };
    write(&project.repo, odd_name, "odd name\n");
    write(&project.repo, "gone.txt", "gone\n");
    let before = files(&project.repo);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        fs::rename(dir.join("app.txt"), dir.join("renamed.txt")).expect("rename");
        fs::remove_file(dir.join("gone.txt")).expect("remove");
        write(dir, "image.bin", [0u8, 255, 0, 13, 10]);
        write(dir, odd_name, "agent\n");
        fs::create_dir_all(dir.join("deep/new/dir")).expect("mkdir");
        write(dir, "deep/new/dir/file.txt", "agent\n");
    });

    project.rewind(&run, 1).expect("undo");

    assert_eq!(files(&project.repo), before);
    assert!(!project.repo.join("deep").exists(), "no empty dirs stay");
}

#[test]
fn a_file_replaced_by_a_directory_comes_back() {
    let project = Project::new();
    let before = files(&project.repo);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        fs::remove_file(dir.join("app.txt")).expect("remove");
        fs::create_dir(dir.join("app.txt")).expect("mkdir");
        write(dir, "app.txt/inner.txt", "agent\n");
        fs::remove_dir_all(dir.join("packages")).expect("remove dir");
        write(dir, "packages", "now a file\n");
    });
    write(&project.repo, "app.txt/mine.txt", "user\n");
    let err = project.rewind_refused(&project.repo, &run, 1);
    assert_contains(&err, "app.txt/mine.txt");

    fs::remove_file(project.repo.join("app.txt/mine.txt")).expect("remove");
    project.rewind(&run, 1).expect("undo");
    assert_eq!(files(&project.repo), before);
}

#[cfg(unix)]
#[test]
fn symlinks_and_file_modes_are_undone() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let project = Project::new();
    let mode = |name: &str| {
        let meta = fs::metadata(project.repo.join(name)).expect("metadata");
        meta.permissions().mode() & 0o777
    };
    let set_mode = |name: &str, mode: u32| {
        fs::set_permissions(project.repo.join(name), fs::Permissions::from_mode(mode))
            .expect("chmod")
    };
    symlink("app.txt", project.repo.join("link")).expect("symlink");
    write(&project.repo, "tool.sh", "#!/bin/sh\n");
    set_mode("tool.sh", 0o755);
    write(&project.repo, "secret.txt", "secret\n");
    set_mode("secret.txt", 0o600);
    let run = project.start(&project.repo, "alpha", None, |dir| {
        fs::remove_file(dir.join("link")).expect("remove link");
        symlink("packages", dir.join("link")).expect("symlink");
        fs::remove_file(dir.join("app.txt")).expect("remove file");
        symlink("tool.sh", dir.join("app.txt")).expect("symlink");
        write(dir, "secret.txt", "agent\n");
        fs::set_permissions(dir.join("tool.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    });

    project.rewind(&run, 1).expect("undo");

    let link = fs::read_link(project.repo.join("link")).expect("still a link");
    assert_eq!(link, Path::new("app.txt"));
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
    assert!(!project.repo.join("app.txt").is_symlink());
    assert_eq!(mode("tool.sh"), 0o755);
    assert_eq!(read(&project.repo, "secret.txt"), "secret\n");
    assert_eq!(mode("secret.txt"), 0o600, "a private file stays private");
}

#[cfg(unix)]
#[test]
fn a_file_mode_git_does_not_record_is_kept() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    git(&project.repo, &["config", "core.fileMode", "false"]);
    let script = project.repo.join("app.txt");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o750)).expect("chmod");
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });

    project.rewind(&run, 1).expect("undo");

    let mode = fs::metadata(&script).expect("metadata").permissions();
    assert_eq!(mode.mode() & 0o777, 0o750);
    assert_eq!(read(&project.repo, "app.txt"), "initial\n");
}

/// The path of a changed file now leads out of the work tree.
#[cfg(unix)]
#[test]
fn an_undo_never_writes_through_a_symlinked_directory() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "packages/app/lib.txt", "agent\n")
    });
    let outside = project.root.join("outside");
    fs::rename(project.repo.join("packages/app"), &outside).expect("move out");
    std::os::unix::fs::symlink(&outside, project.repo.join("packages/app")).expect("symlink");

    project.rewind_refused(&project.repo, &run, 1);
    assert_eq!(read(&outside, "lib.txt"), "agent\n");
}

#[test]
fn line_endings_and_content_filters_round_trip() {
    let project = Project::new();
    // `pointer` stores an upper-case copy, as Git LFS stores a pointer.
    git(
        &project.repo,
        &["config", "filter.pointer.clean", "tr a-z A-Z"],
    );
    git(
        &project.repo,
        &["config", "filter.pointer.smudge", "tr A-Z a-z"],
    );
    git(
        &project.repo,
        &["config", "filter.pointer.required", "true"],
    );
    write(
        &project.repo,
        ".gitattributes",
        "*.dos eol=crlf\n*.big filter=pointer\n",
    );
    write(&project.repo, "a.dos", "one\r\ntwo\r\n");
    write(&project.repo, "asset.big", "large file\n");
    commit_all(&project.repo, "filters");
    let before = files(&project.repo);
    let edit = |dir: &Path| {
        // The old attributes decide how the old files are written back.
        write(dir, ".gitattributes", "");
        write(dir, "a.dos", "agent\r\n");
        write(dir, "asset.big", "agent file\n");
    };
    let run = project.start(&project.repo, "alpha", None, edit);

    write(&project.repo, "a.dos", "agent\n");
    project.rewind_refused(&project.repo, &run, 1);
    write(&project.repo, "a.dos", "agent\r\n");

    project.rewind(&run, 1).expect("undo");
    assert_eq!(files(&project.repo), before);
    assert_eq!(status(&project.repo), "");

    // The old bytes do not come from the filter.
    let run = project.start(&project.repo, "alpha", None, edit);
    git(
        &project.repo,
        &["config", "filter.pointer.smudge", "exit 1"],
    );
    project.rewind(&run, 1).expect("undo");
    assert_eq!(files(&project.repo), before);
}

#[test]
fn a_project_in_a_subdirectory_rewinds() {
    let project = Project::new();
    let run = project.start(&project.repo.join("packages/app"), "alpha", None, |dir| {
        write(dir, "lib.txt", "changed\n");
        write(dir, "new.txt", "new\n");
        write(dir, "../../app.txt", "changed\n");
    });

    project.rewind(&run, 1).expect("undo from a subdirectory");
    assert_eq!(status(&project.repo), "");
}

// Failures and records.

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_replaced_leaves_everything_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    let run = project.start(&project.repo, "worker", None, |dir| {
        write(dir, "app.txt", "agent\n");
        fs::create_dir(dir.join("locked")).expect("mkdir");
        write(dir, "locked/file.txt", "stuck\n");
    });
    let worktree = project.worktree(&run);
    let locked = worktree.join("locked");
    let set_mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode));
    set_mode(0o555).expect("lock dir");
    let err = project.rewind_refused(&worktree, &run, 1);
    set_mode(0o755).expect("unlock dir");
    assert_contains(&err, "locked/file.txt");

    project.rewind(&run, 1).expect("a retry works");
    assert!(!locked.exists());
    assert_eq!(read(&worktree, "app.txt"), "initial\n");
}

#[test]
fn what_an_undo_replaces_can_be_recovered_and_old_copies_are_pruned() {
    let project = Project::new();
    let trash = || {
        let refs = ["for-each-ref", "--format=%(refname)", "refs/dingo/trash"];
        git(&project.repo, &refs)
    };
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\r\n");
        write(dir, "notes.txt", "agent notes\n");
    });
    project.rewind(&run, 1).expect("undo");
    let saved = trash();
    let show = |file: &str| git(&project.repo, &["show", &format!("{saved}:{file}")]);
    assert_eq!(show("app.txt"), "agent");
    let size = git(
        &project.repo,
        &["cat-file", "-s", &format!("{saved}:app.txt")],
    );
    assert_eq!(size, "7", "the line ending is kept");
    assert_eq!(show("notes.txt"), "agent notes");
    let listed = git(&project.repo, &["ls-tree", "-r", "--name-only", &saved]);
    assert_eq!(listed, "app.txt\nnotes.txt");

    let old = git(&project.repo, &["rev-parse", &saved]);
    for n in 0..60 {
        let name = format!("refs/dingo/trash/undo-{n:013}-old");
        git(&project.repo, &["update-ref", &name, &old]);
    }
    git(
        &project.repo,
        &["update-ref", "refs/dingo/trash/a-branch", &old],
    );
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    project.rewind(&run, 1).expect("undo");
    let kept = trash();
    assert_eq!(kept.lines().count(), 51, "50 undo copies and the branch");
    assert_contains(&kept, &saved);
}

#[test]
fn checkpoint_refs_are_deleted_with_their_rows() {
    let project = Project::new();
    let refs = || {
        let refs = git(&project.repo, &["for-each-ref", "refs/dingo/checkpoints"]);
        refs.lines().count()
    };
    let alpha = project.start(&project.repo, "alpha", None, no_op);
    project.start(&project.repo, "worker", Some(&alpha.id), |dir| {
        write(dir, "child.txt", "child\n")
    });
    assert_eq!(refs(), 2);
    project.merge(&alpha);
    assert_eq!(refs(), 1);

    project.follow_up(&alpha, "again", no_op);
    assert_eq!(refs(), 2);
    project.rewind(&alpha, 1).expect("undo");
    assert_eq!(refs(), 1);

    project.store.delete_run(&alpha.id).expect("delete run");
    assert_eq!(refs(), 0);
}

#[test]
fn a_turn_without_a_recorded_end_keeps_the_files() {
    let project = Project::new();
    let run = project.start(&project.repo, "alpha", None, |dir| {
        write(dir, "app.txt", "agent\n")
    });
    // What a crash in the middle of the turn leaves behind.
    let conn = rusqlite::Connection::open(project.data.join("state.db")).expect("open db");
    conn.execute("UPDATE checkpoints SET end_sha = NULL", [])
        .expect("forget the end");

    let err = project.rewind_refused(&project.repo, &run, 1);

    let start = &project.store.list_checkpoints(&run.id).unwrap()[0].commit_sha;
    assert_contains(&err, &start[..8]);
    assert_contains(&err, "--keep-files");
    project.follow_up(&run, "carry on", |dir| write(dir, "app.txt", "later\n"));
    project
        .rewind(&run, 1)
        .expect("undo the turn after the crash");
    assert_eq!(read(&project.repo, "app.txt"), "agent\n");
}

#[test]
fn databases_of_older_versions_upgrade_and_never_restore_files() {
    // Version 18 is the released beta. Builds of the unreleased version 19 had one or both of
    // these columns.
    for (version, columns) in [
        (18, &[][..]),
        (19, &["exec_dir"][..]),
        (19, &["exec_dir", "head_after"][..]),
    ] {
        let project = Project::new();
        let run = project.start(&project.repo, "alpha", None, |dir| {
            write(dir, "app.txt", "agent\n")
        });
        let db = project.data.join("state.db");
        let conn = rusqlite::Connection::open(&db).expect("open db");
        for column in ["exec_dir", "end_sha", "head_after"] {
            let _ = conn.execute(&format!("ALTER TABLE checkpoints DROP COLUMN {column}"), []);
        }
        for column in columns {
            conn.execute(
                &format!("ALTER TABLE checkpoints ADD COLUMN {column} TEXT"),
                [],
            )
            .expect("add column");
        }
        conn.execute_batch(&format!("PRAGMA user_version = {version}"))
            .expect("set version");
        drop(conn);

        let store = SqliteStore::open(&db).expect("migrate");
        let checkpoints = store.list_checkpoints(&run.id).expect("list");
        assert_eq!(checkpoints.len(), 1, "the migration keeps the row");
        let err = rewind_run_with_options(&store, &run.id, 1, true).expect_err("no record");
        assert_contains(&err.to_string(), "--keep-files");
        rewind_run_with_options(&store, &run.id, 1, false).expect("conversation-only undo");
        assert_eq!(read(&project.repo, "app.txt"), "agent\n");
    }
}

#[test]
fn a_project_outside_git_rewinds_only_the_conversation() {
    let project = Project::new();
    let plain = project.root.join("plain");
    fs::create_dir(&plain).expect("mkdir");
    let run = project.start(&plain, "alpha", None, |dir| write(dir, "a.txt", "agent\n"));

    let err = project.rewind(&run, 1).expect_err("nothing was recorded");
    assert_contains(&err, "--keep-files");
    assert_eq!(read(&plain, "a.txt"), "agent\n");
    rewind_run_with_options(&project.store, &run.id, 1, false).expect("conversation-only undo");
}
