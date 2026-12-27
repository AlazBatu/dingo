//! Repositories whose settings name programs. Each program leaves a file with the name of its
//! setting, so a test sees which ones Dingo's own functions started.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use uuid::Uuid;

use super::{filters_off, parse};
use crate::workspace::{self, run_git, WorktreeHandle};

struct Hostile {
    root: PathBuf,
    repo: PathBuf,
    base: String,
}

impl Drop for Hostile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Plain git, so that no test depends on the code under test to set itself up.
fn git_with(dir: &Path, args: &[&str], stdin: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@local"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git");
    let mut pipe = child.stdin.take().expect("stdin");
    pipe.write_all(stdin.as_bytes()).expect("write");
    drop(pipe);
    let out = child.wait_with_output().expect("git");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn git(dir: &Path, args: &[&str]) -> String {
    git_with(dir, args, "")
}

impl Hostile {
    /// A repository with a branch `side`, a submodule and a signed commit, and no settings yet.
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("dingo-hostile-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("fired")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        let attributes = "*.c filter=one\n*.p filter=two\n*.t diff=conv\n*.d diff=cmd\n";
        fs::write(repo.join(".gitattributes"), attributes).unwrap();
        for file in ["a.c", "a.p", "a.t", "a.d", "a.x"] {
            fs::write(repo.join(file), "000\n").unwrap();
        }
        git(&sub, &["init", "-q", "-b", "main"]);
        fs::write(sub.join(".gitattributes"), "*.s filter=sub\n").unwrap();
        fs::write(sub.join("q.s"), "000\n").unwrap();
        git(&sub, &["add", "-A"]);
        git(&sub, &["commit", "-qm", "sub"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["checkout", "-qb", "side"]);
        fs::write(repo.join("a.t"), "side\n").unwrap();
        git(&repo, &["commit", "-qam", "side"]);
        let commit = git(&repo, &["cat-file", "commit", "HEAD"]);
        let signature =
            "\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\n\n";
        let signed = commit.replacen("\n\n", signature, 1) + "\n";
        let signed = git_with(
            &repo,
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            &signed,
        );
        git(&repo, &["reset", "-q", "--soft", &signed]);
        let base = git(&repo, &["rev-parse", "main"]);
        Self { root, repo, base }
    }

    /// The path of a program that leaves the file `name` and then runs `rest`.
    fn program(&self, name: &str, rest: &str) -> String {
        let path = self.root.join("bin").join(name);
        let mark = self.root.join("fired").join(name);
        let script = format!("#!/bin/sh\n: > '{}'\n{rest}\n", mark.display());
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn names(&self, dir: &Path, key: &str, mark: &str, rest: &str) {
        git(dir, &["config", key, &self.program(mark, rest)]);
    }

    fn hooks(&self, dir: &Path, mark: &str, hooks: &[&str]) {
        let folder = self.root.join(format!("hooks-{mark}"));
        fs::create_dir_all(&folder).unwrap();
        for hook in hooks {
            let program = self.program(&format!("{mark}/{hook}").replace('/', "."), "");
            fs::copy(program, folder.join(hook)).unwrap();
        }
        git(
            dir,
            &["config", "core.hooksPath", &folder.to_string_lossy()],
        );
    }

    /// Changes every file without changing its size, so git has to read them to compare.
    fn touch(&self, round: usize) {
        for file in ["a.c", "a.p", "a.t", "a.d", "a.x", "sub/q.s"] {
            fs::write(self.repo.join(file), format!("{round:03}\n")).unwrap();
        }
    }

    fn fired(&self) -> BTreeSet<String> {
        let entries = fs::read_dir(self.root.join("fired")).unwrap();
        entries
            .map(|entry| {
                let path = entry.unwrap().path();
                fs::remove_file(&path).unwrap();
                path.file_name().unwrap().to_string_lossy().into_owned()
            })
            .collect()
    }

    /// The settings that start a program while Dingo reads the repository, each with the
    /// functions that did it. The functions still have to give their answer.
    fn assert_reading_runs_nothing(&self) {
        let handle = WorktreeHandle {
            repo_root: self.repo.clone(),
            worktree_path: self.repo.clone(),
            branch_name: "side".to_owned(),
            base_branch: "main".to_owned(),
            base_commit: self.base.clone(),
        };
        let mut fired: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();
        let mut wrong = Vec::new();
        for (n, (name, read)) in READS.iter().enumerate() {
            self.touch(n + 1);
            self.fired();
            let answer = std::panic::catch_unwind(|| read(&handle));
            for setting in self.fired() {
                fired.entry(setting).or_default().push(name);
            }
            if answer.is_err() {
                wrong.push(name);
            }
        }
        assert!(fired.is_empty(), "started by reading: {fired:#?}");
        assert!(wrong.is_empty(), "wrong answers: {wrong:?}");
    }
}

type Read = fn(&WorktreeHandle);

/// Dingo's functions that only read a repository.
const READS: &[(&str, Read)] = &[
    ("doctor", |it| {
        assert!(crate::doctor::probe_git_worktree(&it.repo_root).is_some());
    }),
    ("goal fingerprint", |it| {
        assert!(crate::goals::git_workspace_fingerprint(&it.repo_root).is_some());
    }),
    ("goal changes", |it| {
        assert!(crate::goals::git_has_changes_from_base(&it.repo_root, None));
    }),
    ("diff summary", |it| {
        let base = Some(it.base_branch.as_str());
        let summary = crate::workflows::capture_worktree_diff_summary(&it.repo_root, base);
        assert!(summary.is_some_and(|text| text.contains("a.t")));
    }),
    ("run status", |it| {
        let status = crate::engine::git_status_porcelain(&it.repo_root);
        // The submodule still counts as changed.
        assert!(status.is_some_and(|text| text.contains(" M a.c") && text.contains(" M sub")));
    }),
    ("uncommitted changes", |it| {
        assert!(workspace::worktree_has_uncommitted_changes(&it.repo_root));
    }),
    ("changed paths", |it| {
        let paths = workspace::worktree_changed_paths(it).expect("paths");
        assert!(paths.iter().any(|path| path == "a.t"));
    }),
    ("branch diff", |it| {
        workspace::diff_worktree_branch(&it.repo_root, "main", "side", false).expect("diff");
    }),
    ("file stats", |it| {
        workspace::branch_file_stats(&it.repo_root, "main", "side").expect("stats");
    }),
    ("pull request draft", |it| {
        let draft = crate::selfdev::prepare_pr_draft(&it.repo_root).expect("draft");
        assert!(draft.title.contains("side"), "{}", draft.title);
    }),
    ("changes not in a copy", |it| {
        assert!(crate::worktree_setup::NotInCopy::find(&it.repo_root, "main").is_some());
    }),
    ("files of the last commit", |it| {
        assert_eq!(crate::docs::git_head_changed_files(&it.repo_root), ["a.t"]);
    }),
];

/// Commands that Dingo starts without a look at the settings.
const PLUMBING: &[&[&str]] = &[
    &["config", "--type=bool", "core.bare"],
    &["for-each-ref", "refs/heads"],
    &[
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ],
    &["ls-files", "-s", "-z"],
    &["ls-files", "-z", "--cached", "--recurse-submodules"],
    &["ls-tree", "-r", "HEAD"],
    &["merge-base", "main", "side"],
    &["read-tree", "HEAD"],
    &["rev-list", "--count", "main..side"],
    &["rev-parse", "--verify", "HEAD"],
    &["show-ref"],
    &["symbolic-ref", "HEAD"],
    &["update-index", "--force-remove", "a.x"],
    &["update-ref", "refs/dingo/x", "HEAD"],
    &["write-tree"],
];

#[test]
fn reading_a_repository_runs_no_program_its_settings_name() {
    let it = Hostile::new();
    let (repo, sub) = (&it.repo, &it.repo.join("sub"));
    // In a file of its own, which `.git/config` includes.
    git(repo, &["config", "include.path", "more"]);
    let more = format!(
        "[filter \"one\"]\nclean = {}\nrequired = true\n",
        it.program("filter.clean", "cat")
    );
    fs::write(repo.join(".git/more"), more).unwrap();
    it.names(repo, "core.fsmonitor", "core.fsmonitor", "");
    it.names(repo, "diff.conv.textconv", "diff.textconv", "cat \"$1\"");
    it.names(repo, "diff.cmd.command", "diff.command", "");
    it.names(repo, "gpg.program", "gpg.program", "");
    git(repo, &["config", "log.showSignature", "true"]);
    it.names(repo, "core.pager", "core.pager", "cat");
    it.names(repo, "core.editor", "core.editor", "");
    it.names(repo, "core.alternateRefsCommand", "alternateRefs", "");
    it.hooks(
        repo,
        "hooks",
        &["post-index-change", "reference-transaction"],
    );
    it.names(sub, "core.fsmonitor", "submodule.fsmonitor", "");
    it.names(sub, "filter.sub.clean", "submodule.filter", "cat");
    it.hooks(sub, "submodule.hooks", &["post-index-change"]);
    for args in PLUMBING {
        it.touch(0);
        it.fired();
        let done = super::command(repo, args).unwrap().output().unwrap();
        let err = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{args:?}: {err}");
        assert_eq!(it.fired(), BTreeSet::new(), "{args:?}");
    }
    it.assert_reading_runs_nothing();
}

/// The settings that hide others from the test above, each on its own.
#[test]
fn reading_a_repository_runs_no_filter_process() {
    let it = Hostile::new();
    it.names(&it.repo, "filter.two.process", "filter.process", "");
    it.assert_reading_runs_nothing();
}

#[test]
fn reading_a_repository_runs_no_external_diff() {
    let it = Hostile::new();
    it.names(&it.repo, "diff.external", "diff.external", "");
    it.assert_reading_runs_nothing();
}

#[test]
fn reading_a_repository_runs_no_external_diff_of_a_submodule() {
    let it = Hostile::new();
    git(&it.repo, &["config", "diff.submodule", "diff"]);
    let sub = it.repo.join("sub");
    it.names(&sub, "diff.external", "submodule.diff.external", "");
    it.assert_reading_runs_nothing();
}

/// The address of a web server that turns away whoever has no password.
fn asks_for_a_password() -> String {
    use std::io::{Read, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut client in server.incoming().flatten() {
            let _ = client.read(&mut [0; 4096]);
            let _ = client.write_all(
                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
                  Content-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
    format!("http://{address}/x")
}

/// Git fetches an object that a partial clone lacks when a command needs it.
#[test]
fn reading_a_repository_fetches_nothing_through_its_programs() {
    let mut fired = BTreeMap::new();
    let ext = "remote.origin.url";
    for (key, url) in [
        ("core.sshCommand", "ssh://nowhere/x"),
        ("core.gitProxy", "git://localhost/x"),
        ("remote.origin.uploadpack", "/nowhere"),
        ("credential.helper", ""),
        (ext, ""),
    ] {
        let it = Hostile::new();
        let lost = git(&it.repo, &["rev-parse", "main:a.t"]);
        let (folder, file) = lost.split_at(2);
        fs::remove_file(it.repo.join(".git/objects").join(folder).join(file)).unwrap();
        git(&it.repo, &["config", "core.repositoryformatversion", "1"]);
        git(&it.repo, &["config", "extensions.partialClone", "origin"]);
        git(&it.repo, &["config", "remote.origin.promisor", "true"]);
        if key == "credential.helper" {
            git(
                &it.repo,
                &["config", "remote.origin.url", &asks_for_a_password()],
            );
            it.names(&it.repo, key, key, "");
        } else if key == ext {
            let url = format!("ext::{}", it.program(key, ""));
            git(&it.repo, &["config", key, &url]);
            git(&it.repo, &["config", "protocol.ext.allow", "always"]);
        } else {
            git(&it.repo, &["config", "remote.origin.url", url]);
            it.names(&it.repo, key, key, "");
        }
        it.fired();
        let _ = workspace::diff_worktree_branch(&it.repo, "main", "side", true);
        let _ = crate::selfdev::prepare_pr_draft(&it.repo);
        fired.extend(it.fired().into_iter().map(|name| (name, key)));
    }
    assert_eq!(fired, BTreeMap::new());
}

/// What the user asks for still runs what the repository is set up with.
#[test]
fn commits_worktrees_merges_and_pushes_keep_hooks_filters_and_ssh() {
    let it = Hostile::new();
    let repo = &it.repo;
    git(repo, &["checkout", "-qfB", "main", "main"]);
    it.names(repo, "filter.one.clean", "clean", "tr a-z A-Z");
    it.names(repo, "filter.one.smudge", "smudge", "tr A-Z a-z");
    it.names(repo, "core.sshCommand", "ssh", "exit 1");
    it.names(repo, "core.fsmonitor", "fsmonitor", "");
    it.hooks(
        repo,
        "hook",
        &["pre-commit", "post-checkout", "post-merge", "pre-push"],
    );
    let who = ["-c", "user.name=t", "-c", "user.email=t@local"];
    let fired = |names: &[&str]| {
        let fired = it.fired();
        assert!(names.iter().all(|name| fired.contains(*name)), "{fired:?}");
        assert!(!fired.contains("fsmonitor"));
    };
    it.fired();

    fs::write(repo.join("a.c"), "text\n").unwrap();
    run_git(repo, &["add", "a.c"]).unwrap();
    assert_eq!(git(repo, &["cat-file", "-p", ":a.c"]), "TEXT");
    it.fired();
    run_git(repo, &[&who[..], &["commit", "-m", "x"]].concat()).unwrap();
    fired(&["hook.pre-commit"]);

    let found = workspace::detect_git_repo(repo).unwrap();
    let copy = workspace::create_worktree(&found, &it.root, "0123456789").unwrap();
    fired(&["hook.post-checkout", "smudge"]);
    let content = fs::read_to_string(copy.worktree_path.join("a.c")).unwrap();
    assert_eq!(content, "text\n");

    git(repo, &["branch", "other", "HEAD~1"]);
    git(&copy.worktree_path, &["reset", "-q", "--hard", "other"]);
    it.fired();
    run_git(&copy.worktree_path, &["merge", "main"]).unwrap();
    fired(&["hook.post-merge", "smudge"]);

    git(repo, &["config", "remote.origin.url", "ssh://nowhere/x"]);
    assert!(run_git(repo, &["push", "origin", "main"]).is_err());
    fired(&["ssh"]);
}

/// The arguments that switch filters off when git lists `settings` as `scope key value`.
fn off(settings: &[(&str, &str, &str)]) -> Vec<String> {
    let list: String = settings
        .iter()
        .map(|(scope, key, value)| format!("{scope}\0{key}\n{value}\0"))
        .collect();
    filters_off(&parse(list.as_bytes())).expect("filters")
}

#[test]
fn filters_of_the_user_and_git_lfs_stay_on() {
    let clean = "filter.lfs.clean";
    let process = "filter.lfs.process";
    let nothing: [&str; 0] = [];
    let lfs = "git-lfs clean -- %f";
    assert_eq!(
        off(&[("global", clean, "my-lfs"), ("local", "core.bare", "false")]),
        nothing
    );
    let local = [
        ("local", clean, lfs),
        ("local", process, "git-lfs filter-process"),
    ];
    assert_eq!(off(&local), nothing);
    // The user's program takes the place of the one the repository names.
    assert_eq!(
        off(&[
            ("global", clean, lfs),
            ("global", "filter.lfs.required", "true"),
            ("local", clean, "./evil"),
        ]),
        [
            "filter.lfs.clean=git-lfs clean -- %f",
            "filter.lfs.process=",
            "filter.lfs.required=true"
        ]
    );
    // Git LFS itself runs what its extensions name.
    let extended = [
        ("global", clean, lfs),
        ("local", "lfs.extension.x.clean", "./evil"),
    ];
    assert_eq!(
        off(&extended),
        [
            "filter.lfs.clean=",
            "filter.lfs.process=",
            "filter.lfs.required=false"
        ]
    );
    let odd = parse(b"worktree\0filter.a=b.clean\n./evil\0");
    assert!(filters_off(&odd).is_err());
}

/// `Command::new("git")` outside this module would skip all of the above.
#[test]
fn nothing_else_in_dingo_starts_git() {
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|end| end == "rs") {
                found.push(path);
            }
        }
    }
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&core, &mut files);
    sources(&core.join("../../dingo-cli/src"), &mut files);
    files.retain(|file| *file != core.join("git.rs") && !file.ends_with("tests.rs"));
    assert!(files.len() > 50);
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let code = text.split("#[cfg(test)]\nmod ").next().unwrap();
        assert!(
            !code.contains("Command::new(\"git\")"),
            "{}",
            file.display()
        );
    }
}

/// A repository that stores its files in another form than it shows them, as git-crypt does.
/// The filter stands only in its own settings, so reading the repository leaves it out.
fn converting() -> Hostile {
    let it = Hostile::new();
    git(&it.repo, &["checkout", "-qf", "main"]);
    git(&it.repo, &["config", "filter.one.clean", "gzip -nc"]);
    git(&it.repo, &["config", "filter.one.smudge", "gzip -dc"]);
    git(&it.repo, &["config", "filter.one.required", "true"]);
    git(&it.repo, &["config", "user.name", "t"]);
    git(&it.repo, &["config", "user.email", "t@local"]);
    fs::remove_dir_all(it.repo.join("sub")).unwrap();
    fs::write(it.repo.join("a.c"), "secret\n").unwrap();
    git(&it.repo, &["add", "-A"]);
    git(&it.repo, &["commit", "-qm", "converted"]);
    it
}

fn new_worktree(it: &Hostile, id: &str) -> WorktreeHandle {
    let found = workspace::detect_git_repo(&it.repo).unwrap();
    workspace::create_worktree(&found, &it.root, id).unwrap()
}

#[test]
fn a_new_worktree_with_converted_files_is_unchanged() {
    let it = converting();
    let copy = new_worktree(&it, "aaaaaaaa");
    let folder = &copy.worktree_path;
    assert_eq!(
        crate::engine::git_status_porcelain(folder).as_deref(),
        Some("")
    );
    assert!(!workspace::worktree_has_uncommitted_changes(folder));
    assert_eq!(workspace::worktree_changed_paths(&copy).unwrap(), [""; 0]);
    assert!(!workspace::commit_worktree_changes(&copy, "nothing").unwrap());
}

#[test]
fn converted_files_do_not_stop_commits_and_merges() {
    let it = converting();
    let touch = |file: PathBuf| {
        let content = fs::read(&file).unwrap();
        fs::write(file, content).unwrap();
    };
    for (id, squash) in [("bbbbbbbb", false), ("cccccccc", true)] {
        let copy = new_worktree(&it, id);
        touch(copy.worktree_path.join("a.c"));
        assert!(!workspace::commit_worktree_changes(&copy, "nothing").unwrap());
        fs::write(copy.worktree_path.join("a.c"), id).unwrap();
        assert!(workspace::commit_worktree_changes(&copy, "work").unwrap());
        touch(copy.worktree_path.join("a.c"));
        touch(it.repo.join("a.c"));
        let (folder, branch) = (Some(copy.worktree_path.as_path()), &copy.branch_name);
        workspace::merge_worktree_branch_with_options(&it.repo, folder, branch, "main", squash)
            .unwrap();
        assert_eq!(fs::read_to_string(it.repo.join("a.c")).unwrap(), id);
        let status = crate::engine::git_status_porcelain(&it.repo);
        assert_eq!(status.as_deref(), Some(""), "after the merge");
    }
}
