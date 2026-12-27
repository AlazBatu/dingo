//! The vault file, its key, and two programs at once.

mod common;

use std::fs;
use std::process::Command;

use common::{holds, printed, Desk, KEY};
use dingo_mask::{Error, Key, KeySource, Vault};

const RULES: &str = "[[file]]\nmatch = \"*.csv\"\ncolumns = { Ad = \"person\" }\n";

fn with_people(count: usize) -> Desk {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", people("Kişi Adı", count));
    desk.mask();
    desk
}

fn people(name: &str, count: usize) -> String {
    let rows = (0..count).map(|at| format!("{name} {at}\n"));
    "Ad\n".to_owned() + &rows.collect::<String>()
}

#[test]
fn the_vault_opens_with_its_key_only() {
    let desk = with_people(3);
    let vault = desk.path("safe/vault");
    let open = |key: &str| Vault::open(&vault, &KeySource::Given(Key::from_hex(key).unwrap()));
    assert_eq!(open(KEY).unwrap().status().kinds["Kişi"], 3);
    let wrong = open(&KEY.replace("00", "ff")).unwrap_err();
    assert!(matches!(wrong, Error::VaultClosed), "{wrong}");

    desk.write_private("key/key", &KEY.replace("1f", "aa"));
    for command in [
        &["status"][..],
        &["mask", "real", "m2"],
        &["unmask", "masked", "b2"],
    ] {
        let said = printed(&desk.run(command), 1);
        assert!(
            said.contains("does not open") && !said.contains(KEY),
            "{said}"
        );
    }
    assert!(!desk.path("m2").exists() && !desk.path("b2").exists());
    fs::remove_file(desk.path("key/key")).unwrap();
    assert!(printed(&desk.run(&["status"]), 1).contains("no usable key"));
}

#[test]
fn a_damaged_vault_is_refused_and_not_replaced() {
    let desk = with_people(3);
    let whole = desk.read("safe/vault");
    let mut damaged = Vec::new();
    for at in [0, 20, 40, whole.len() / 2, whole.len() - 1] {
        let mut bytes = whole.clone();
        bytes[at] ^= 1;
        damaged.push(bytes);
    }
    damaged.extend([
        Vec::new(),
        whole[..30].to_vec(),
        whole[..whole.len() - 1].to_vec(),
    ]);
    for bytes in damaged {
        desk.write("safe/vault", &bytes);
        let said = printed(&desk.run(&["mask", "real", "masked", "--overwrite"]), 1);
        assert!(said.contains("does not open"), "{said}");
        assert!(printed(&desk.run(&["init"]), 1).contains("already a vault"));
        assert_eq!(desk.read("safe/vault"), bytes);
    }
}

#[test]
fn nothing_readable_is_on_disk_or_in_debug_output() {
    let desk = with_people(5);
    for file in desk.files("safe") {
        let bytes = desk.read(&format!("safe/{file}"));
        assert_eq!(holds(&bytes, &["Kişi Adı", KEY, "label"]), None, "{file}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(desk.path(&format!("safe/{file}")))
                .unwrap()
                .permissions();
            assert_eq!(mode.mode() & 0o777, 0o600, "{file}");
        }
    }
    let key = Key::from_hex(KEY).unwrap();
    let vault = Vault::open(&desk.path("safe/vault"), &KeySource::Given(key.clone())).unwrap();
    let shown = format!("{vault:?} {key:?} {:?}", KeySource::Given(key.clone()));
    assert_eq!(
        holds(shown.as_bytes(), &["Kişi", "0001", "[0, 1"]),
        None,
        "{shown}"
    );
    let said = printed(&desk.run(&["status"]), 0);
    assert!(
        said.contains("Kişi: 5") && !said.contains("Kişi Adı"),
        "{said}"
    );
}

#[test]
fn a_key_file_has_to_be_private_and_apart() {
    let desk = with_people(1);
    desk.write_private("safe/key", KEY);
    let open =
        |path: &str| Vault::open(&desk.path("safe/vault"), &KeySource::File(desk.path(path)));
    assert!(open("safe/key")
        .unwrap_err()
        .to_string()
        .contains("same folder"));
    assert!(open("key/key").is_ok());
    desk.write_private("key/key", "not a key");
    assert!(open("key/key")
        .unwrap_err()
        .to_string()
        .contains("64 hex digits"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        desk.write("key/key", KEY);
        fs::set_permissions(desk.path("key/key"), PermissionsExt::from_mode(0o644)).unwrap();
        assert!(open("key/key")
            .unwrap_err()
            .to_string()
            .contains("other users"));
    }
}

#[test]
fn a_stopped_write_leaves_the_old_vault() {
    let desk = with_people(3);
    // What a program leaves that was stopped before it could rename its new file.
    let whole = desk.read("safe/vault");
    desk.write("safe/.vault.new", &whole[..whole.len() / 2]);
    assert!(printed(&desk.run(&["status"]), 0).contains("Kişi: 3"));
    desk.write("real/b.csv", people("Yeni Ad", 2));
    desk.mask();
    assert!(printed(&desk.run(&["status"]), 0).contains("Kişi: 5"));
    assert_eq!(desk.files("safe"), ["vault", "vault.lock"]);
}

#[test]
fn a_killed_run_loses_no_pseudonym_that_is_in_a_file() {
    let desk = Desk::new(RULES);
    for file in 0..40 {
        desk.write(
            &format!("real/{file}.csv"),
            people(&format!("Ad {file}"), 50),
        );
    }
    for count in [1, 10, 25] {
        let _ = fs::remove_dir_all(desk.path("masked"));
        let mut child = desk
            .command(&["mask", "real", "masked"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        while desk.files("masked").len() < count && child.try_wait().unwrap().is_none() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let _ = child.kill();
        child.wait().unwrap();
        assert!(desk.files("masked").len() >= count);
        desk.unmask();
        for file in desk.files("back") {
            assert_eq!(
                desk.text(&format!("back/{file}")),
                desk.text(&format!("real/{file}"))
            );
        }
    }
}

#[test]
fn two_programs_at_once_lose_nothing() {
    let desk = Desk::new(RULES);
    let runs = 6;
    for run in 0..runs {
        // Half of the people are in every folder.
        let text = people("Ortak Ad", 100) + &people(&format!("Ayrı Ad {run}"), 100)[3..];
        desk.write(&format!("real{run}/a.csv"), text);
    }
    let children: Vec<_> = (0..runs)
        .map(|run| {
            let (real, masked) = (format!("real{run}"), format!("masked{run}"));
            desk.command(&["mask", &real, &masked]).spawn().unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    assert!(printed(&desk.run(&["status"]), 0).contains("Kişi: 700"));
    let first = desk.text("masked0/a.csv");
    let shared: Vec<_> = first.lines().take(101).collect();
    for run in 0..runs {
        let masked = desk.text(&format!("masked{run}/a.csv"));
        assert_eq!(masked.lines().take(101).collect::<Vec<_>>(), shared);
        printed(
            &desk.run(&["unmask", &format!("masked{run}"), &format!("back{run}")]),
            0,
        );
        assert_eq!(
            desk.text(&format!("back{run}/a.csv")),
            desk.text(&format!("real{run}/a.csv"))
        );
    }
}

/// In a home of its own, with a keychain of its own.
#[cfg(target_os = "macos")]
#[test]
fn the_keychain_holds_the_key() {
    let desk = Desk::new(RULES);
    let home = desk.path("home");
    fs::create_dir_all(home.join("Library/Preferences")).unwrap();
    let keychain = home.join("test.keychain-db");
    let security = |args: &[&str]| {
        let mut command = Command::new("/usr/bin/security");
        let status = command
            .args(args)
            .arg(&keychain)
            .env("HOME", &home)
            .status();
        assert!(status.unwrap().success(), "security {args:?}");
    };
    security(&["create-keychain", "-p", "scratch"]);
    security(&["default-keychain", "-s"]);
    security(&["list-keychains", "-s"]);
    security(&["unlock-keychain", "-p", "scratch"]);
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dingo-mask"));
        command
            .args(args)
            .env("HOME", &home)
            .env_remove("XDG_DATA_HOME");
        command.current_dir(&home).output().unwrap()
    };
    let said = printed(&run(&["init"]), 0);
    assert!(said.contains("macOS Keychain"), "{said}");
    assert!(home.join(".local/share/dingo-mask/vault").is_file());
    assert!(printed(&run(&["status"]), 0).contains("Values: 0"));
    security(&["delete-keychain"]);
    assert!(printed(&run(&["status"]), 1).contains("no usable key"));
}

/// GitHub runs this on Windows and Linux, in the store of the runner's account.
#[cfg(not(target_os = "macos"))]
#[test]
fn the_key_store_holds_the_key() {
    let desk = Desk::new(RULES);
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dingo-mask"));
        let home = desk.path("home");
        command
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("config"));
        command.args(["--vault", "own/vault"]);
        command.current_dir(desk.path("")).output().unwrap()
    };
    printed(&run(&["init"]), 0);
    assert!(printed(&run(&["status"]), 0).contains("Values: 0"));
}
