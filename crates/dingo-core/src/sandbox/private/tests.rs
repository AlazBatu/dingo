use super::*;
use crate::sandbox::{
    enter_private_folders, enter_sandbox, set_global_sandbox, SandboxMode, SandboxNetwork,
};
use serde_json::json;

const SECRET: &str = "Ayşe Yılmaz 4711";

/// A project with a private folder in it, and a masked copy of its file beside.
struct Place(PathBuf);

impl Place {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("dingo-private-{}", uuid::Uuid::new_v4()));
        let base = base.join("Çalışma \"alanı\"");
        fs::create_dir_all(base.join("Müşteri/alt")).unwrap();
        fs::write(base.join("Müşteri/liste.csv"), SECRET).unwrap();
        fs::write(base.join("maskeli.csv"), "Kişi_014").unwrap();
        Self(fs::canonicalize(base).unwrap())
    }

    fn private(&self) -> PathBuf {
        self.0.join("Müşteri")
    }

    fn closed(&self) -> PrivateFolders {
        PrivateFolders::find(&[self.private()]).unwrap()
    }

    fn git(&self, dir: &str, args: &[&str]) {
        fs::create_dir_all(self.0.join(dir)).unwrap();
        let mut git = Command::new("git");
        git.current_dir(self.0.join(dir))
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args);
        let out = git.output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    /// Puts the private folder into a repository of its own.
    fn commit_private(&self) {
        self.git("Müşteri", &["init", "-q"]);
        self.git("Müşteri", &["add", "."]);
        self.git("Müşteri", &["commit", "-qm", "a"]);
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn without_private_folders_nothing_changes() {
    let none = PrivateFolders::close(&[]).unwrap();
    assert!(none.is_empty() && !none.holds(Path::new("/")));
    assert_eq!(none.rules().unwrap(), "");
    none.check_tool("spawn_subagent", &[]).unwrap();
    none.check_session(&[Path::new("/does/not/exist")]).unwrap();
    let same = confined(Command::new("true")).unwrap();
    assert_eq!(same.get_program(), "true");
}

#[test]
fn a_private_folder_is_closed_by_every_name_it_has() {
    let place = Place::new();
    let (base, private) = (&place.0, place.private());
    let closed = place.closed();
    std::os::unix::fs::symlink(&private, base.join("link")).unwrap();
    std::os::unix::fs::symlink(base, base.join("around")).unwrap();
    let mut inside = vec![
        private.clone(),
        private.join("liste.csv"),
        private.join("new/file.txt"),
        base.join("link/liste.csv"),
        base.join("around/Müşteri/liste.csv"),
        base.join("link/alt/../liste.csv"),
        base.join("Müşteri/../Müşteri/alt"),
    ];
    if cfg!(target_os = "macos") {
        let text = private.to_str().unwrap();
        let decomposed = text.replace('ü', "u\u{308}").replace('ş', "s\u{327}");
        assert_ne!(decomposed, text);
        inside.push(PathBuf::from(decomposed).join("liste.csv"));
        inside.push(base.join("MÜŞTERİ").with_file_name("MÜŞTERi/LISTE.CSV"));
        inside.push(PathBuf::from(format!("/System/Volumes/Data{text}")));
        inside.push(PathBuf::from(text.replacen("/private/var/", "/var/", 1)));
        let (volume, number) = id_of(&fs::metadata(private.join("liste.csv")).unwrap());
        // Opened by its number, a file has its real path again.
        let file = fs::File::open(format!("/.vol/{volume}/{number}")).unwrap();
        assert!(closed.check_open(&file).is_err());
    }
    for path in inside {
        assert!(closed.holds(&path), "{}", path.display());
    }
    for path in [
        "",
        "maskeli.csv",
        "Müşteri2",
        "Müşteri2/liste.csv",
        "around",
    ] {
        assert!(!closed.holds(&base.join(path)), "{path}");
    }
    assert!(closed
        .check_open(&fs::File::open(private.join("liste.csv")).unwrap())
        .is_err());
    closed
        .check_open(&fs::File::open(base.join("maskeli.csv")).unwrap())
        .unwrap();

    // Dingo's own tools know it in its new place too.
    fs::rename(&private, base.join("moved")).unwrap();
    assert!(closed.holds(&base.join("moved/liste.csv")));
}

#[cfg(target_os = "linux")]
#[test]
fn a_private_folder_is_closed_through_proc() {
    let place = Place::new();
    let link = Path::new("/proc/self/root").join(place.private().strip_prefix("/").unwrap());
    assert!(place.closed().holds(&link.join("liste.csv")));
}

#[test]
fn a_second_name_outside_is_refused() {
    let place = Place::new();
    let file = place.private().join("liste.csv");
    fs::hard_link(&file, place.private().join("alt/same.csv")).unwrap();
    place.closed();
    fs::hard_link(&file, place.0.join("outside.csv")).unwrap();
    let refused = PrivateFolders::find(&[place.private()]).unwrap_err();
    assert!(refused.contains("hard link"), "{refused}");
}

#[test]
fn a_folder_that_is_not_there_is_refused() {
    let place = Place::new();
    for path in ["missing", "maskeli.csv"] {
        let refused = PrivateFolders::find(&[place.0.join(path)]).unwrap_err();
        assert!(refused.contains("cannot look into"), "{refused}");
    }
}

#[test]
fn a_session_shares_no_git_history_with_a_private_folder() {
    let place = Place::new();
    place.commit_private();
    place.git("Müşteri", &["worktree", "add", "-q", "../copy"]);
    place.git(
        "Müşteri",
        &["worktree", "add", "-q", "-b", "other", "../other copy"],
    );
    place.git("", &["clone", "-q", "--shared", "Müşteri", "borrows"]);
    place.git("own", &["init", "-q"]);
    let closed = place.closed();
    let start = |folder: &str| closed.check_session(&[&place.0.join(folder)]);
    start("own").unwrap();
    assert!(start("borrows").unwrap_err().contains("Git history"));
    // Dingo works in worktrees, and each has the real files.
    for copy in ["copy", "other copy"] {
        assert!(closed.holds(&place.0.join(copy)), "{copy}");
        assert!(start(copy).is_err());
    }

    // The private folder is a part of a repository, or a worktree of one.
    let closed = PrivateFolders::find(&[place.0.join("copy")]).unwrap();
    assert!(closed.holds(&place.private().join(".git/objects")));
    let place = Place::new();
    place.git("", &["init", "-q"]);
    let closed = place.closed();
    assert!(closed.holds(&place.0.join(".git/objects")));
    assert!(!closed.holds(&place.0.join("maskeli.csv")));
    let refused = closed.check_session(&[&place.0]).unwrap_err();
    assert!(refused.contains("Git history"), "{refused}");
}

#[test]
fn a_session_does_not_start_in_or_with_a_link_into_a_private_folder() {
    let place = Place::new();
    let closed = place.closed();
    let work = place.0.join("work/deep");
    fs::create_dir_all(&work).unwrap();
    closed.check_session(&[&place.0]).unwrap();
    assert!(closed
        .check_session(&[&place.private().join("alt")])
        .is_err());
    // Dingo itself reads the instructions of a project.
    let link = work.join("AGENTS.md");
    std::os::unix::fs::symlink(place.private().join("liste.csv"), &link).unwrap();
    let refused = closed.check_session(&[&place.0]).unwrap_err();
    assert!(refused.contains("AGENTS.md"), "{refused}");
    assert!(closed.check_tool("load_skill", &[&place.0]).is_err());
    closed.check_tool("read", &[&place.0]).unwrap();
    for name in WORK_OF_OTHERS {
        assert!(closed.check_tool(name, &[]).is_err(), "{name}");
    }
}

#[test]
fn a_nested_or_new_setting_reopens_nothing() {
    let place = Place::new();
    let now = || !crate::sandbox::global_sandbox().private.is_empty();
    {
        let _closed = enter_private_folders(place.closed());
        set_global_sandbox(SandboxMode::Off, Vec::new(), SandboxNetwork::Allow);
        assert!(now());
        {
            let _inner = enter_sandbox(SandboxMode::ReadOnly, Vec::new(), SandboxNetwork::Allow);
            assert!(now());
        }
        assert!(now());
    }
    assert!(!now());
}

/// Runs in a sandbox too, where macOS starts no second one: then the program does not start.
#[test]
fn records_are_closed_by_their_path_except_for_what_is_open_in_them() {
    let place = Place::new();
    let (base, records) = (&place.0, place.0.join("kayıtlar"));
    let (own, note) = (records.join("a/own"), base.join("history.jsonl"));
    fs::create_dir_all(&own).unwrap();
    fs::write(records.join("a/old"), SECRET).unwrap();
    std::os::unix::fs::symlink(&records, base.join("link")).unwrap();
    let closed = place.closed();
    let before = closed.rules().unwrap().to_owned();
    let closed = closed
        .with_records(&[records.clone(), note.clone()], std::slice::from_ref(&own))
        .unwrap();
    let mut inside = vec![
        place.private().join("liste.csv"),
        records.clone(),
        records.join("a"),
        records.join("a/old"),
        records.join("a/own/../old"),
        records.join("not/there/yet"),
        base.join("link/a/old"),
        // It is not there either.
        note.clone(),
    ];
    if base.join("KAYITLAR").exists() || base.join("MASKELI.CSV").exists() {
        inside.push(base.join("kayıtlar/A/OLD"));
    }
    for path in inside {
        assert!(closed.holds(&path), "{}", path.display());
    }
    for path in [own.clone(), own.join("new/x"), base.join("link/a/own/x")] {
        assert!(!closed.holds(&path), "{}", path.display());
    }
    assert!(!closed.holds(&base.join("maskeli.csv")));
    closed.check_session(&[&own]).unwrap();

    let rules = closed.rules().unwrap();
    let rest = rules.strip_prefix(&before).unwrap();
    let name = |path: &Path| quoted(path).unwrap();
    assert!(rest.contains(&format!("(subpath {})", name(&note))));
    assert!(rest.contains(&format!("(require-not (subpath {}))", name(&own))));
    assert!(!rest.contains("(allow"));
    // A new file in the place of a record changes nothing, unlike a new private folder.
    fs::write(&note, "x").unwrap();
    fs::remove_file(&note).unwrap();
    closed.rules().unwrap();
}

#[test]
fn no_tool_of_dingo_shows_what_is_private() {
    let place = Place::new();
    let base = &place.0;
    fs::create_dir_all(base.join(".dingo")).unwrap();
    let print = "cat Müşteri/liste.csv";
    let calls = [
        ("read", json!({"path": "Müşteri/liste.csv"})),
        (
            "read",
            json!({"path": "Müşteri/liste.csv", "offset": 1, "limit": 1}),
        ),
        ("grep", json!({"pattern": "Ayşe"})),
        ("grep", json!({"pattern": "Ayşe", "path": "Müşteri"})),
        (
            "grep",
            json!({"pattern": "Ayşe", "path": "Müşteri/liste.csv"}),
        ),
        ("glob", json!({"pattern": "**/*.csv"})),
        ("list_dir", json!({"path": "Müşteri"})),
        ("repo_map", json!({})),
        ("repo_map", json!({"path": "Müşteri"})),
        ("bash", json!({"command": print})),
        ("diagnostics", json!({})),
    ];
    for tool in crate::tools::tool_schemas() {
        let name = tool["name"].as_str().unwrap();
        let tried = calls.iter().any(|(tried, _)| *tried == name);
        let takes_path = tool["input_schema"]["properties"]["path"].is_object();
        assert!(
            tried || !takes_path || matches!(name, "write" | "edit" | crate::browser::TOOL),
            "Try '{name}' here too: it takes a path."
        );
    }
    let code = "def ayse_yilmaz_4711():\n    pass\n";
    fs::write(place.private().join("kaynak.py"), code).unwrap();
    // Whoever checks a Python project compiles it.
    fs::write(base.join("setup.py"), "").unwrap();
    let shows = |output: &str| {
        let shown = [SECRET, "liste.csv:", "kaynak.py:", "ayse_yilmaz"];
        shown.iter().any(|text| output.contains(text))
    };
    let run = |name: &str, input: &serde_json::Value| {
        crate::tools::execute_tool(base, name, input).output
    };
    let lists = |output: &str| {
        output
            .lines()
            .any(|line| line.trim() == "Müşteri/liste.csv")
    };
    for (name, input) in &calls {
        let open = run(name, input);
        let expected = match *name {
            "glob" | "list_dir" => lists(&open),
            "diagnostics" => open.contains("exit_code: 0"),
            _ => shows(&open),
        };
        assert!(expected, "the call itself fails: {name}: {open}");
    }
    let _closed = enter_private_folders(place.closed());
    for (name, input) in &calls {
        let output = run(name, input);
        assert!(!output.contains(SECRET), "{name}: {output}");
        // `cat` names the file that it was refused.
        let refused = |line: &&str| line.starts_with("cat: Müşteri/liste.csv: ");
        let rest: Vec<&str> = output.lines().filter(|line| !refused(line)).collect();
        let rest = rest.join("\n");
        assert!(!shows(&rest) && !lists(&rest), "{name}: {output}");
    }
    let written = run("write", &json!({"path": "Müşteri/new.txt", "content": "x"}));
    assert!(written.contains("private folder"), "{written}");
    assert!(!place.private().join("new.txt").exists());
    let change = json!({"path": "Müşteri/liste.csv", "old_string": SECRET, "new_string": "x"});
    assert!(run("edit", &change).contains("private folder"));
    assert!(run("read", &json!({"path": "maskeli.csv"})).contains("Kişi_014"));
    assert!(run("list_dir", &json!({})).contains("maskeli.csv"));
    let verified = crate::workspace::run_verification_commands(base, &[print.to_owned()]).unwrap();
    assert!(!verified[0].passed && !shows(&verified[0].stdout));
}

#[test]
fn dingo_reads_and_writes_no_file_through_a_link() {
    use crate::sandbox::{read_file, read_text, write_file};
    let place = Place::new();
    let (file, new) = (
        place.private().join("liste.csv"),
        place.private().join("new"),
    );
    let (link, dangling) = (place.0.join("link"), place.0.join("dangling"));
    std::os::unix::fs::symlink(&file, &link).unwrap();
    std::os::unix::fs::symlink(&new, &dangling).unwrap();
    assert_eq!(read_text(&link).unwrap(), SECRET);
    let _closed = enter_private_folders(place.closed());
    for path in [&file, &link] {
        assert!(read_file(path).is_err() && read_text(path).is_err());
        assert!(write_file(path, "x").is_err());
    }
    for path in [&new, &dangling] {
        assert!(write_file(path, "x").is_err());
        assert!(!new.exists(), "{}", path.display());
    }
    let open = place.0.join("maskeli.csv");
    write_file(&open, "kısa").unwrap();
    assert_eq!(read_text(&open).unwrap(), "kısa");
    write_file(place.0.join("fresh"), "x").unwrap();
    drop(_closed);
    assert_eq!(fs::read_to_string(file).unwrap(), SECRET);
}

#[cfg(target_os = "macos")]
#[test]
fn dingo_reads_no_role_skill_or_workflow_through_a_link() {
    let place = Place::new();
    let secret = place.private().join("gizli.md");
    let text = format!("---\nname: gizli\ndescription: {SECRET}\n---\n{SECRET}\n");
    fs::write(&secret, text).unwrap();
    let links = [
        ".dingo/roles/gizli.md",
        ".dingo/skills/gizli/SKILL.md",
        "CLAUDE.md",
    ];
    for link in links {
        let link = place.0.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&secret, link).unwrap();
    }
    let read = || {
        let role = crate::config::load_role_instructions(&place.0, "gizli");
        let skill = crate::skills::load_skill(&place.0, "gizli").map(|skill| skill.body);
        [role, skill, crate::config::load_project_context(&place.0)]
    };
    for (link, text) in links.iter().zip(read()) {
        assert!(text.is_some_and(|text| text.contains(SECRET)), "{link}");
    }
    let _closed = enter_private_folders(place.closed());
    for (link, text) in links.iter().zip(read()) {
        assert!(!text.is_some_and(|text| text.contains(SECRET)), "{link}");
    }
}

/// These read files of the project, which an agent can turn into links at any time.
#[test]
fn files_of_the_project_are_read_in_one_way() {
    const FILES: [&str; 20] = [
        "adapter/kept.rs",
        "adapter/live.rs",
        "cli_settings.rs",
        "cli_settings/rules.rs",
        "config.rs",
        "docs.rs",
        "goals.rs",
        "hooks.rs",
        "maintenance.rs",
        "mcp.rs",
        "memory.rs",
        "permissions.rs",
        "repomap.rs",
        "skills.rs",
        "skipped.rs",
        "souls.rs",
        "tools.rs",
        "trust.rs",
        "workflows.rs",
        "worktree_setup.rs",
    ];
    let direct = [
        "fs::read(",
        "fs::read_to_string(",
        "fs::write(",
        "fs::copy(",
    ];
    for name in FILES {
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(name);
        let text = fs::read_to_string(file).unwrap();
        let code = text.split("mod tests {").next().unwrap();
        for (at, line) in code.lines().enumerate() {
            let known = line.contains("/proc/");
            assert!(
                known || !direct.iter().any(|call| line.contains(call)),
                "{name}:{}: use sandbox::read_file, read_text or write_file: {line}",
                at + 1
            );
        }
    }
}

#[test]
fn a_command_that_nobody_confined_does_not_start() {
    let place = Place::new();
    let _closed = enter_private_folders(place.closed());
    let refused = crate::process::command_output(Command::new("true")).unwrap_err();
    assert!(refused.to_string().contains("private folders"), "{refused}");
}

/// Every program that Dingo starts passes the one place that closes the folders, or is on this
/// list because no agent decides what it does.
#[test]
fn every_start_of_a_program_is_known() {
    const KNOWN: [(&str, usize, &str); 15] = [
        ("adapter.rs", 1, "confined in sandbox_external_cli_command"),
        ("adapter/kept.rs", 1, "ps"),
        ("browser.rs", 2, "not available with private folders; ps"),
        ("cli_shims.rs", 1, "asks a CLI for its version or login"),
        ("git.rs", 1, "confined"),
        ("key_store.rs", 2, "the keychain of the user"),
        ("mcp.rs", 1, "confined"),
        ("notify.rs", 3, "notifications"),
        ("process.rs", 5, "builds what the caller confines; ps"),
        ("sandbox.rs", 1, "the sandbox"),
        ("sandbox/private.rs", 1, "the sandbox"),
        ("selfdev.rs", 1, "a release of Dingo"),
        (
            "session_tools.rs",
            1,
            "a process of its own, not offered with private folders",
        ),
        ("test_home.rs", 1, "tests"),
        ("workspace.rs", 1, "xcode-select"),
    ];
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|end| end == "rs") && !path.ends_with("tests.rs")
            {
                found.push(path);
            }
        }
    }
    let core = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&core, &mut files);
    let mut found = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        let code = text.split("mod tests {").next().unwrap();
        let starts = code.matches("Command::new(").count();
        if starts > 0 {
            let name = file
                .strip_prefix(&core)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            found.push((name, starts));
        }
    }
    found.sort();
    let known: Vec<_> = KNOWN
        .iter()
        .map(|(name, count, _)| ((*name).to_owned(), *count))
        .collect();
    assert_eq!(
        found, known,
        "Use sandbox::confined for a new one, then add it here."
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn another_system_refuses_and_says_why() {
    let place = Place::new();
    let refused = PrivateFolders::close(&[place.private()]).unwrap_err();
    assert!(refused.contains("Nothing was started"), "{refused}");
}

#[cfg(target_os = "macos")]
mod seatbelt {
    use super::*;
    use crate::sandbox::{
        sandbox_external_cli_command, wrap_shell_command, CODEX_PROFILE, SANDBOX_EXEC,
    };

    fn profile_of(program: &std::ffi::OsStr, args: &[&std::ffi::OsStr]) -> String {
        assert_eq!(program, SANDBOX_EXEC);
        assert_eq!(args[0], "-p");
        args[1].to_str().unwrap().to_owned()
    }

    #[test]
    fn the_rules_name_the_folder_and_what_is_around_it_and_compile() {
        let place = Place::new();
        place.commit_private();
        let closed = place.closed();
        let rules = closed.rules().unwrap();
        let path = quoted(&place.private()).unwrap();
        assert!(rules.contains(&format!("(deny file* process-exec* (subpath {path}))")));
        for folder in place
            .private()
            .ancestors()
            .skip(1)
            .filter(|dir| dir.parent().is_some())
        {
            let path = quoted(folder).unwrap();
            let rule = format!("(deny file-write-unlink file-clone (literal {path}))");
            assert!(rules.contains(&rule), "{rule}");
        }
        assert!(!rules.contains("(allow"));
        // 65 is a profile that does not compile. Inside another sandbox a good one ends with 71.
        let _closed = enter_private_folders(place.closed());
        let tried = confined(Command::new("/usr/bin/true"))
            .unwrap()
            .output()
            .unwrap();
        assert!(matches!(tried.status.code(), Some(0 | 71)), "{tried:?}");
    }

    #[test]
    fn a_moved_folder_stops_every_start() {
        let place = Place::new();
        let _closed = enter_private_folders(place.closed());
        fs::rename(place.private(), place.0.join("moved")).unwrap();
        for replaced in [false, true] {
            if replaced {
                fs::create_dir(place.private()).unwrap();
            }
            let refused = confined(Command::new("true")).unwrap_err().to_string();
            assert!(refused.contains("moved or replaced"), "{refused}");
        }
    }

    #[test]
    fn the_rules_end_the_profile_of_every_start() {
        let place = Place::new();
        let closed = place.closed();
        let rules = closed.rules().unwrap();
        let _closed = enter_private_folders(closed.clone());
        for mode in [
            SandboxMode::Off,
            SandboxMode::WorkspaceWrite,
            SandboxMode::ReadOnly,
        ] {
            let _mode = enter_sandbox(mode, vec![place.private()], SandboxNetwork::Allow);
            let (program, args) = wrap_shell_command(
                mode,
                SandboxNetwork::Allow,
                &place.0,
                &[place.private()],
                "sh",
                &[],
            )
            .unwrap();
            let args: Vec<_> = args.iter().map(std::ffi::OsStr::new).collect();
            assert!(profile_of(program.as_ref(), &args).ends_with(rules));
            for cli in ["claude", "opencode", "agy", "codex"] {
                let cmd = sandbox_external_cli_command(Command::new(cli), cli, &place.0).unwrap();
                let args: Vec<_> = cmd.get_args().collect();
                let profile = profile_of(cmd.get_program(), &args);
                // Only more that is forbidden may follow.
                let after = profile.split_once(rules).map(|(_, after)| after);
                let after = after.unwrap_or_else(|| panic!("{cli} {mode:?}: {profile}"));
                assert!(!after.contains("(allow"), "{cli} {mode:?}: {after}");
            }
        }
    }

    #[test]
    fn codex_with_a_sandbox_of_its_own_is_refused() {
        let place = Place::new();
        let codex = || {
            let mut cmd = Command::new("codex");
            cmd.arg("-c")
                .arg(format!("default_permissions=\"{CODEX_PROFILE}\""));
            sandbox_external_cli_command(cmd, "codex", &place.0)
        };
        assert!(codex().is_ok());
        let _closed = enter_private_folders(place.closed());
        assert!(codex().unwrap_err().contains("full access"));
    }
}
