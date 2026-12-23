//! Random sequences of agent turns, user edits, git commands, and undos.
//!
//! The model is one map per work tree: who changed each path last. After every undo:
//! - a file last changed by the user or by a turn that is not undone is as it was;
//! - a path last changed by an undone turn is back to what it held before those turns, unless
//!   somebody edited it between two of them;
//! - no branch the user works on has moved, and no commit of the user is lost;
//! - after a refused undo, files, index, `HEAD`, and refs are byte-identical;
//! - after an undo that died halfway, a retry or the next start of Dingo ends in one of the
//!   two states above.
//!
//! Filters and line-ending rules come and go in between, and bytes are compared as they are
//! on disk.
//!
//! `DINGO_REWIND_CASES` raises the number of cases and `DINGO_REWIND_SEED` sets the first one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

#[path = "common/isolated_home.rs"]
mod isolated_home;
#[path = "common/rewind_project.rs"]
#[allow(dead_code)]
mod rewind_project;

use dingo_core::store::RunRecord;
use rewind_project::{commit_all, everything, files, git, write, Project};

type Files = BTreeMap<PathBuf, Vec<u8>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Who {
    User,
    /// Turn number, unique in the case.
    Turn(usize),
}

/// SplitMix64: small, seeded, and the same on every platform.
struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as usize
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

/// Windows allows no quotes in a file name.
const ODD_NAME: &str = if cfg!(windows) {
    "new dir/ü q.txt"
} else {
    "new dir/ü \"q\".txt"
};
const PATHS: [&str; 9] = [
    "app.txt",
    "b.txt",
    "x.log",
    ".env",
    "d",
    "d/one.txt",
    "d/two.log",
    "packages/app/lib.txt",
    ODD_NAME,
];
const IGNORES: [&str; 5] = ["", "*.log\n", ".env\n", "d/\n", "*.log\n.env\nnew dir/\n"];

/// Rules that let git store something else than what is on disk.
const ATTRIBUTES: [&str; 6] = [
    "",
    "* text=auto\n",
    "* text eol=crlf\n",
    "*.txt filter=strip\n",
    "*.txt filter=shout\n*.log ident\n",
    "* -text\n",
];

/// Changes a few files of `dir`, each time with content nothing else has.
fn change_files(rng: &mut Rng, dir: &Path, tag: &str, log: &mut Vec<String>) {
    for n in 0..=rng.below(3) {
        let name = *rng.pick(&PATHS);
        let path = dir.join(name);
        let what = rng.below(100);
        if what < 55 {
            // The path may be a directory, or lead through a file; make room first.
            for above in path.ancestors().skip(1).take_while(|above| *above != dir) {
                if above.symlink_metadata().is_ok_and(|meta| !meta.is_dir()) {
                    fs::remove_file(above).expect("remove file in the way");
                }
            }
            if path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                fs::remove_dir_all(&path).expect("remove dir in the way");
            }
            fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
            let _ = fs::remove_file(&path);
            let ending = *rng.pick(&["\r\n", "\n", "\r\nmixed\n", "\n$Id$\n"]);
            let output = *rng.pick(&["", "OUTPUT 1\n"]);
            fs::write(&path, format!("{tag}.{n}{ending}{output}")).expect("write");
            log.push(format!("{tag} writes {name}"));
        } else if what < 70 {
            let _ = fs::remove_file(&path).or_else(|_| fs::remove_dir_all(&path));
            log.push(format!("{tag} removes {name}"));
        } else if what < 77 {
            let to = dir.join(format!("moved-{}.txt", rng.below(3)));
            if path.is_file() {
                fs::rename(&path, &to).expect("rename");
            }
            log.push(format!("{tag} renames {name} to {}", to.display()));
        } else if what < 84 {
            let rules = format!("# {tag}.{n}\n{}", rng.pick(&ATTRIBUTES));
            write(dir, ".gitattributes", rules);
            log.push(format!("{tag} changes the attributes"));
        } else if what < 90 {
            // The comment keeps two authors from writing the same bytes.
            let rules = format!("# {tag}.{n}\n{}", rng.pick(&IGNORES));
            write(dir, ".gitignore", rules);
            log.push(format!("{tag} changes the ignore rules"));
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{symlink, PermissionsExt};
                if what < 95 && path.is_file() {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o755));
                } else if path.symlink_metadata().is_err() && path.parent().unwrap().is_dir() {
                    symlink(format!("{tag}.{n}"), &path).expect("symlink");
                }
                log.push(format!("{tag} changes the mode of or links {name}"));
            }
        }
    }
}

/// A turn that ran in a tree: files and owners before it, and files after it.
struct Ran {
    before: Files,
    owner_before: BTreeMap<PathBuf, Who>,
    after: Files,
}

/// A work tree and who changed what in it.
struct Tree {
    dir: PathBuf,
    /// Who changed a path last, removals included. Paths never touched have no entry.
    owner: BTreeMap<PathBuf, Who>,
    turns: BTreeMap<usize, Ran>,
    user_commits: Vec<String>,
}

impl Tree {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            owner: BTreeMap::new(),
            turns: BTreeMap::new(),
            user_commits: Vec::new(),
        }
    }

    fn note(&mut self, who: Who, before: &Files, after: &Files) {
        for path in changed(before, after) {
            self.owner.insert(path, who);
        }
    }
}

fn changed(before: &Files, after: &Files) -> Vec<PathBuf> {
    let paths: BTreeSet<&PathBuf> = before.keys().chain(after.keys()).collect();
    let differs = |path: &&&PathBuf| before.get(**path) != after.get(**path);
    paths.iter().filter(differs).map(|p| (*p).clone()).collect()
}

struct Session {
    run: RunRecord,
    is_child: bool,
    /// Its turns that are not undone, oldest first.
    turns: Vec<Turn>,
}

#[derive(Debug, Clone)]
struct Turn {
    in_worktree: bool,
    /// Its number, and those of the wake-ups that belong to it.
    numbers: Vec<usize>,
    /// A wake-up in the other directory, which the record cannot hold.
    split: bool,
}

#[derive(Default)]
struct Totals {
    undone: AtomicU64,
    died: AtomicU64,
    changed_files: AtomicU64,
    refused: AtomicU64,
    reasons: Mutex<BTreeMap<String, u64>>,
}

struct Case<'a> {
    rng: Rng,
    project: Project,
    checkout: Tree,
    worktree: Option<Tree>,
    sessions: Vec<Session>,
    next_turn: usize,
    /// Nothing was ever ignored or hidden, so an undo is complete, not only harmless.
    everything_visible: bool,
    log: Vec<String>,
    totals: &'a Totals,
}

impl Case<'_> {
    fn tree(&mut self, in_worktree: bool) -> &mut Tree {
        match (&mut self.worktree, in_worktree) {
            (Some(tree), true) => tree,
            _ => &mut self.checkout,
        }
    }

    fn note_ignores(&mut self) {
        for tree in [Some(&self.checkout), self.worktree.as_ref()]
            .into_iter()
            .flatten()
        {
            let rules = fs::read_to_string(tree.dir.join(".gitignore")).unwrap_or_default();
            self.everything_visible &= rules.lines().all(|rule| rule.starts_with('#'));
        }
    }

    /// Runs a turn of a new or known session.
    fn turn(&mut self) {
        let turn = self.next_turn;
        self.next_turn += 1;
        let who = Who::Turn(turn);
        let tag = format!("turn{turn}");
        let seed = self.rng.below(usize::MAX) as u64;
        let known = (!self.sessions.is_empty() && self.rng.chance(55))
            .then(|| self.rng.below(self.sessions.len()));
        let is_child = match known {
            Some(at) => self.sessions[at].is_child,
            None => self.rng.chance(45),
        };
        let wakes = known.is_some() && self.rng.chance(20);
        let commits = is_child && self.rng.chance(30) || self.rng.chance(5);
        let states = Mutex::new(None);
        let log = Mutex::new(Vec::new());
        let work = |dir: &Path| {
            let before = files(dir);
            let mut rng = Rng(seed);
            let mut log = log.lock().unwrap();
            if rng.chance(85) {
                change_files(&mut rng, dir, &tag, &mut log);
            }
            if commits {
                git(dir, &["add", "-A"]);
                git(dir, &["commit", "-q", "--allow-empty", "-m", &tag]);
                log.push(format!("{tag} commits"));
            }
            *states.lock().unwrap() = Some((dir.to_path_buf(), before, files(dir)));
        };
        match known {
            Some(at) => {
                let run = &self.sessions[at].run;
                let prompt = if wakes { "" } else { "more" };
                self.project.follow_up(run, prompt, work);
            }
            None => {
                let role = if is_child { "worker" } else { "alpha" };
                // Children of one session share a worktree.
                let parent = self.sessions.iter().find(|s| !s.is_child);
                let parent = parent.map(|s| s.run.id.clone());
                if is_child && parent.is_none() {
                    return;
                }
                let parent = parent.as_deref().filter(|_| is_child);
                let run = self
                    .project
                    .start(&self.project.repo.clone(), role, parent, work);
                self.sessions.push(Session {
                    run,
                    is_child,
                    turns: Vec::new(),
                });
            }
        }
        let at = known.unwrap_or(self.sessions.len() - 1);
        let (dir, before, after) = states.into_inner().unwrap().expect("the agent ran");
        // The parent of a child with a worktree works there too.
        let in_worktree = dir != self.checkout.dir;
        self.log
            .push(format!("session {at} worktree={in_worktree} wake={wakes}"));
        self.log.append(&mut log.into_inner().unwrap());
        if in_worktree && self.worktree.is_none() {
            self.worktree = Some(Tree::new(dir));
        }
        let tree = self.tree(in_worktree);
        assert_eq!(files(&tree.dir), after, "the turn's end is not the agent's");
        let owner_before = tree.owner.clone();
        tree.note(who, &before, &after);
        let ran = Ran {
            before,
            owner_before,
            after,
        };
        tree.turns.insert(turn, ran);
        let turns = &mut self.sessions[at].turns;
        match turns.last_mut().filter(|_| wakes) {
            Some(last) => {
                last.numbers.push(turn);
                last.split |= last.in_worktree != in_worktree;
            }
            None if wakes => {}
            None => turns.push(Turn {
                in_worktree,
                numbers: vec![turn],
                split: false,
            }),
        }
        self.note_ignores();
    }

    /// The user works in one of the trees by hand.
    fn user(&mut self) {
        let in_worktree = self.worktree.is_some() && self.rng.chance(40);
        let dir = self.tree(in_worktree).dir.clone();
        let before = files(&dir);
        let tag = format!("user{}", self.log.len());
        match self.rng.below(100) {
            0..=54 => change_files(&mut self.rng, &dir, &tag, &mut self.log),
            55..=69 => {
                git(&dir, &["add", "-A"]);
                git(&dir, &["commit", "-q", "--allow-empty", "-m", &tag]);
                let commit = git(&dir, &["rev-parse", "HEAD"]);
                self.tree(in_worktree).user_commits.push(commit);
                self.log.push(format!("{tag} commits in {in_worktree}"));
            }
            70..=79 => {
                let path = *self.rng.pick(&PATHS);
                let _ = Command::new("git")
                    .args(["add", path])
                    .current_dir(&dir)
                    .output();
                self.log.push(format!("{tag} stages {path}"));
            }
            80..=91 if !in_worktree => {
                let branch = ["main", "other"][self.rng.below(2)];
                let exists = Command::new("git")
                    .args(["rev-parse", "--verify", "-q", branch])
                    .current_dir(&dir)
                    .output()
                    .is_ok_and(|out| out.status.success());
                let args: &[&str] = if exists {
                    &["switch", "-q"]
                } else {
                    &["switch", "-q", "-c"]
                };
                // Git refuses when local edits are in the way.
                let _ = Command::new("git")
                    .args(args)
                    .arg(branch)
                    .current_dir(&dir)
                    .output();
                self.log.push(format!("{tag} switches to {branch}"));
            }
            _ => {
                let path = *self.rng.pick(&PATHS[..4]);
                let flag = ["--assume-unchanged", "--no-assume-unchanged"][self.rng.below(2)];
                let hidden = Command::new("git")
                    .args(["update-index", flag, path])
                    .current_dir(&dir)
                    .output()
                    .is_ok_and(|out| out.status.success());
                self.everything_visible &= !hidden;
                self.log.push(format!("{tag} sets {flag} on {path}"));
            }
        }
        let after = files(&dir);
        self.tree(in_worktree).note(Who::User, &before, &after);
        self.note_ignores();
    }

    fn undo(&mut self) {
        let at = self.rng.below(self.sessions.len());
        let session = &self.sessions[at];
        if session.turns.is_empty() {
            return;
        }
        let steps = 1 + self.rng.below(session.turns.len().min(3));
        let turns = &session.turns[session.turns.len() - steps..];
        let in_worktree = turns[0].in_worktree;
        let one_place = turns
            .iter()
            .all(|turn| turn.in_worktree == in_worktree && !turn.split);
        let undone: BTreeSet<usize> = turns.iter().flat_map(|t| t.numbers.clone()).collect();
        self.log.push(format!("undo {steps} of session {at}"));
        let run = session.run.clone();
        let dir = self.tree(in_worktree).dir.clone();
        let repo = self.project.repo.clone();
        let (state, repo_state) = (everything(&dir), everything(&repo));
        let mut settled = None;
        let mut done = false;
        if self.rng.chance(50) {
            let dies_at = 1 + self.rng.below(24);
            match undo_that_dies(&self.project, &run, steps, dies_at) {
                Some(0) => done = true,
                Some(9) => {
                    self.totals.died.fetch_add(1, Ordering::Relaxed);
                    self.log.push(format!("which died at step {dies_at}"));
                    if self.rng.chance(50) {
                        dingo_core::rewind::settle_interrupted_undos(&self.project.store);
                        settled = Some(files(&dir));
                    }
                }
                // Refused, and a second try tells why.
                _ => {}
            }
        }
        let result = match done {
            true => Ok(()),
            false => self.project.rewind(&run, steps),
        };
        if let Some(settled) = settled {
            let is_whole = settled == state.0 || settled == files(&dir);
            assert!(is_whole, "a mix of old and new files: {settled:?}");
        }
        if let Err(err) = result {
            assert_eq!(everything(&dir), state, "a refused undo changed something");
            assert_eq!(everything(&repo), repo_state, "in the user's checkout");
            assert!(err.contains("cannot restore files"), "unexpected: {err}");
            self.totals.refused.fetch_add(1, Ordering::Relaxed);
            let reasons = [
                "changed since",
                "another commit",
                "are not known",
                "another directory",
            ];
            let reason = reasons.iter().find(|reason| err.contains(**reason));
            let reason = reason.map_or(err.clone(), |reason| (*reason).to_owned());
            *self
                .totals
                .reasons
                .lock()
                .unwrap()
                .entry(reason)
                .or_default() += 1;
            return;
        }
        assert!(one_place, "the turns worked in two directories");
        self.totals.undone.fetch_add(1, Ordering::Relaxed);

        let visible = self.everything_visible;
        let tree = self.tree(in_worktree);
        let (before, after) = (&state.0, files(&dir));
        let paths: BTreeSet<PathBuf> = before.keys().chain(after.keys()).cloned().collect();
        for path in &paths {
            let (was, is) = (before.get(path), after.get(path));
            let owner = tree.owner.get(path).copied();
            let Some(Who::Turn(turn)) =
                owner.filter(|who| matches!(who, Who::Turn(turn) if undone.contains(turn)))
            else {
                // A path both of them removed looks the same to both: nothing is there to lose.
                let mut newest_first = undone.iter().rev().map(|turn| &tree.turns[turn]);
                let removed = newest_first
                    .find(|ran| ran.before.get(path) != ran.after.get(path))
                    .is_some_and(|ran| !ran.after.contains_key(path));
                assert!(
                    is == was || (was.is_none() && removed),
                    "{path:?} belongs to {owner:?}, not to {undone:?}: {was:?} -> {is:?}"
                );
                if is != was {
                    tree.owner.remove(path);
                }
                continue;
            };
            // The oldest undone turn that changed the path, with nobody else in between.
            let ran: Vec<&Ran> = undone
                .iter()
                .map(|turn| &tree.turns[turn])
                .filter(|ran| ran.before.get(path) != ran.after.get(path))
                .collect();
            // How far back the undo went: to before turn `ran[at]`, provided nobody edited the
            // path between two of the turns from there on. Such an edit would be lost.
            let unbroken = |pair: &[&Ran]| pair[0].after.get(path) == pair[1].before.get(path);
            let went_back_to =
                |at: &usize| ran[*at].before.get(path) == is && ran[*at..].windows(2).all(unbroken);
            let complete = went_back_to(&0) || (is == was && ran[0].before.get(path) == is);
            // While git ignored the path no turn recorded it, so the undo may stop there.
            let partial = is == was || (0..ran.len()).any(|at| went_back_to(&at));
            assert!(
                complete || (!visible && partial),
                "{path:?}, last changed by turn {turn}: {was:?} -> {is:?}"
            );
            if let Some(origin) = ran.iter().find(|ran| ran.before.get(path) == is) {
                match origin.owner_before.get(path).copied() {
                    Some(who) => tree.owner.insert(path.clone(), who),
                    None => tree.owner.remove(path),
                };
            }
        }
        let moved = changed(before, &after);
        self.totals
            .changed_files
            .fetch_add(moved.len() as u64, Ordering::Relaxed);
        if in_worktree {
            for commit in &self.tree(true).user_commits.clone() {
                git(&dir, &["merge-base", "--is-ancestor", commit, "HEAD"]);
            }
            let now = everything(&repo);
            assert_eq!((&now.0, &now.1), (&repo_state.0, &repo_state.1));
        } else {
            let branches = |refs: &str| -> Vec<String> {
                let own = |line: &&str| line.contains("refs/heads/");
                refs.lines().filter(own).map(str::to_owned).collect()
            };
            let now = everything(&repo);
            assert_eq!(now.2, repo_state.2, "HEAD moved");
            assert_eq!(branches(&now.3), branches(&repo_state.3));
        }
        let turns = &mut self.sessions[at].turns;
        turns.truncate(turns.len() - steps);
    }
}

fn commit_anyway(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
}

/// Undoes in a process of its own that dies with code 9 at step `dies_at`, if it gets there.
fn undo_that_dies(project: &Project, run: &RunRecord, steps: usize, dies_at: usize) -> Option<i32> {
    let out = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "child_process", "--ignored"])
        .env("CHILD_DB", project.data.join("state.db"))
        .env("CHILD_RUN", &run.id)
        .env("CHILD_STEPS", steps.to_string())
        .env("DINGO_TEST_UNDO_DIES_AT", dies_at.to_string())
        .output()
        .expect("start child");
    out.status.code()
}

#[test]
#[ignore = "started by the other test"]
fn child_process() {
    let var = |name: &str| std::env::var(name).expect("set by the parent");
    let store = dingo_core::store::SqliteStore::open(Path::new(&var("CHILD_DB"))).expect("open");
    let steps = var("CHILD_STEPS").parse().expect("a number");
    dingo_core::rewind::rewind_run_with_options(&store, &var("CHILD_RUN"), steps, true)
        .expect("undo");
}

fn run_case(seed: u64, totals: &Totals) {
    let project = Project::new();
    write(&project.repo, "b.txt", "b\n");
    write(&project.repo, "x.log", "x\n");
    commit_all(&project.repo, "more files");
    let mut rng = Rng(seed);
    for (name, clean, smudge) in [
        ("strip", "sed /OUTPUT/d", "cat"),
        ("shout", "tr a-z A-Z", "tr A-Z a-z"),
    ] {
        git(
            &project.repo,
            &["config", &format!("filter.{name}.clean"), clean],
        );
        git(
            &project.repo,
            &["config", &format!("filter.{name}.smudge"), smudge],
        );
    }
    let endings = *rng.pick(&["false", "false", "true", "input"]);
    git(&project.repo, &["config", "core.autocrlf", endings]);
    if rng.chance(50) {
        write(&project.repo, ".gitattributes", rng.pick(&ATTRIBUTES));
        commit_anyway(&project.repo, "attributes");
    }
    if rng.chance(40) {
        write(&project.repo, ".gitignore", rng.pick(&IGNORES[1..]));
        commit_all(&project.repo, "ignore rules");
        for name in [".env", "local.log"] {
            write(&project.repo, name, format!("user's {name}\n"));
        }
    }
    let mut case = Case {
        rng,
        checkout: Tree::new(project.repo.clone()),
        project,
        worktree: None,
        sessions: Vec::new(),
        next_turn: 0,
        everything_visible: true,
        log: Vec::new(),
        totals,
    };
    case.note_ignores();
    let steps = 6 + case.rng.below(10);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case.turn();
        for _ in 0..steps {
            match case.rng.below(100) {
                0..=39 => case.turn(),
                40..=69 => case.user(),
                _ if case.sessions.is_empty() => case.turn(),
                _ => case.undo(),
            }
        }
    }));
    if let Err(panic) = result {
        eprintln!("seed {seed} failed after:\n  {}", case.log.join("\n  "));
        std::panic::resume_unwind(panic);
    }
}

fn from_env(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(value) => value.parse().expect("a number"),
        Err(_) => default,
    }
}

#[test]
fn random_undos_lose_no_ones_work() {
    let cases = from_env("DINGO_REWIND_CASES", 24);
    let first = from_env("DINGO_REWIND_SEED", 1);
    let next = AtomicU64::new(first);
    let totals = Totals::default();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= first + cases {
                    return;
                }
                run_case(seed, &totals);
            });
        }
    });
    println!(
        "{cases} cases: {:?} undos done, {:?} died before, {:?} files put back, {:?} refused {:?}",
        totals.undone,
        totals.died,
        totals.changed_files,
        totals.refused,
        totals.reasons.lock().unwrap()
    );
    assert!(
        totals.undone.into_inner() > 0 && totals.refused.into_inner() > 0,
        "the cases must reach both outcomes"
    );
}
