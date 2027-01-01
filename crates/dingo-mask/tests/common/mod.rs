//! A folder of its own for each test, with a vault whose key is in a file.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

use dingo_mask::{Existing, Key, KeySource, Report, Rules, Vault};

pub const KEY: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

/// How many random cases a test goes through. `MASK_CASES=10` makes it ten times as many, for a
/// wider search by hand.
pub fn cases(usual: usize) -> usize {
    let times = std::env::var("MASK_CASES").ok();
    usual * times.and_then(|times| times.parse().ok()).unwrap_or(1)
}

pub struct Desk(PathBuf);

impl Desk {
    pub fn new(rules: &str) -> Self {
        let desk = Self::without_vault(rules);
        let out = desk.run(&["init"]);
        assert!(out.status.success(), "{out:?}");
        desk
    }

    /// The same without a new process, for [`Desk::there_and_back`].
    pub fn in_process(rules: &str) -> Self {
        let desk = Self::without_vault(rules);
        let keys = KeySource::Given(Key::from_hex(KEY).unwrap());
        Vault::create(&desk.path("safe/vault"), &keys).unwrap();
        desk
    }

    fn without_vault(rules: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "dingo-mask-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let desk = Self(fs::canonicalize(std::env::temp_dir()).unwrap().join(name));
        desk.write_private("key/key", KEY);
        desk.write("rules.toml", rules);
        desk
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    pub fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    pub fn write_private(&self, path: &str, text: &str) {
        self.write(path, text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(self.path(path), PermissionsExt::from_mode(0o600)).unwrap();
        }
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.path(path)).unwrap_or_else(|err| panic!("{path}: {err}"))
    }

    pub fn text(&self, path: &str) -> String {
        String::from_utf8(self.read(path)).unwrap()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dingo-mask"));
        command
            .args(args)
            .args(["--vault", "safe/vault", "--key-file", "key/key"])
            .args(["--rules", "rules.toml"])
            .current_dir(&self.0);
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Masks `real` to `masked` and gives what was printed.
    pub fn mask(&self) -> String {
        printed(&self.run(&["mask", "real", "masked", "--overwrite"]), 0)
    }

    /// Turns `masked` back to `back`.
    pub fn unmask(&self) -> String {
        printed(&self.run(&["unmask", "masked", "back", "--overwrite"]), 0)
    }

    /// Masks `real` to `masked` and that back to `back` without a new process, for tests with many
    /// tables. The vault stays in `safe/vault`.
    pub fn there_and_back(&self) -> Report {
        let keys = || KeySource::Given(Key::from_hex(KEY).unwrap());
        let rules = Rules::parse(&self.text("rules.toml")).unwrap();
        let [real, masked, back] = ["real", "masked", "back"].map(|folder| self.path(folder));
        let mut vault = Vault::open_to_write(&self.path("safe/vault"), &keys()).unwrap();
        let over = Existing::Overwrite;
        let report = dingo_mask::mask(&real, &masked, &rules, &mut vault, over).unwrap();
        assert!(report.refused.is_empty(), "{:?}", report.refused);
        drop(vault);
        let vault = Vault::open(&self.path("safe/vault"), &keys()).unwrap();
        dingo_mask::unmask(&masked, &back, &rules, &vault, over).unwrap();
        let files = self.files("real");
        assert_eq!(self.files("back"), files);
        for file in files {
            let path = |folder: &str| self.read(&format!("{folder}/{file}"));
            assert_eq!(path("back"), path("real"), "{file}");
        }
        report
    }

    /// Every file below `folder`, by its path inside it.
    pub fn files(&self, folder: &str) -> Vec<String> {
        fn add(folder: &Path, inside: &str, files: &mut Vec<String>) {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                let name = format!("{inside}{}", entry.file_name().to_string_lossy());
                if entry.path().is_dir() {
                    add(&entry.path(), &format!("{name}/"), files);
                } else {
                    files.push(name);
                }
            }
        }
        let mut files = Vec::new();
        add(&self.path(folder), "", &mut files);
        files.sort();
        files
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What the program printed, after its exit code was checked.
pub fn printed(out: &Output, code: i32) -> String {
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{text}");
    text.into_owned()
}

/// The first of `values` that is in `bytes`, whatever its capitals. A number counts only as a
/// whole, because the digits of the others are random. For the same reason it does not count as the
/// number of a pseudonym, such as `Kişi_250`.
pub fn holds(bytes: &[u8], values: &[&str]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes).to_lowercase();
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit() || c == '.');
    let mut values = values.iter().map(|value| value.to_lowercase());
    values.find(|value| {
        text.match_indices(value.as_str()).any(|(at, _)| {
            let (before, after) = (&text[..at], &text[at + value.len()..]);
            let drawn = (3..=5).contains(&value.len())
                && value.bytes().all(|byte| byte.is_ascii_digit())
                && before
                    .strip_suffix('_')
                    .is_some_and(|label| label.ends_with(char::is_alphabetic));
            !(drawn
                || digit(value.chars().next()) && digit(before.chars().next_back())
                || digit(value.chars().next_back()) && digit(after.chars().next()))
        })
    })
}
