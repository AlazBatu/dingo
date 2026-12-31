//! All names are invented.

use std::cell::Cell;

use super::*;

thread_local! {
    /// How many steps are left until the work stops.
    static STEPS: Cell<Option<usize>> = const { Cell::new(None) };
}

pub(super) fn step() {
    STEPS.with(|steps| match steps.get() {
        None => {}
        Some(0) => {
            steps.set(None);
            std::panic::panic_any(Crash);
        }
        Some(left) => steps.set(Some(left - 1)),
    });
}

struct Crash;

#[cfg(not(target_os = "macos"))]
#[test]
fn a_private_session_is_refused_where_no_folder_can_be_closed() {
    let base = std::env::temp_dir().join(format!("dingo-pw-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(base.join("real")).unwrap();
    let all = PrivateWorkspaces::new(&base.join("data"));
    let refused = all.prepare("s1", &base.join("real"));
    assert!(matches!(refused, Err(Error::NotMac)));
    assert!(!base.join("data").exists());
    assert_eq!(all.locked(&base.join("real")).unwrap(), Lock::NotPrivate);
    assert!(all.locked(&base.join("data/private/s1/work")).is_err());
    fs::remove_dir_all(base).unwrap();
}

#[cfg(target_os = "macos")]
mod on_macos {
    use std::collections::BTreeMap;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::process::Command;
    use std::sync::Arc;

    use dingo_mask::columns::{Holds, Place};
    use dingo_mask::names::{Answer, Answered};

    use super::*;
    use crate::clock::{with_time_source, FixedClock};

    const LIST: &str = "Yetkili,Adet\nAyşe Yılmaz,3\nMert Karataş,4\n";
    const NOTE: &str = "Ayşe Yılmaz aradı.\n";
    const FOLDER: &str = "2026-12-28 05.41";

    /// A real folder, a data folder and a key, each apart.
    struct Desk(PathBuf);

    impl Drop for Desk {
        fn drop(&mut self) {
            let _ = files::remove(&self.0);
        }
    }

    impl Desk {
        fn new() -> Self {
            let base = fs::canonicalize(std::env::temp_dir()).unwrap();
            let desk = Self(base.join(format!("dingo-pw-{}", uuid::Uuid::new_v4())));
            desk.write("key/key", "0f".repeat(32));
            let mode = fs::Permissions::from_mode(0o600);
            fs::set_permissions(desk.path("key/key"), mode).unwrap();
            desk.write("Gizem/liste.csv", LIST);
            desk.write("Gizem/alt/notlar.md", NOTE);
            desk
        }

        fn path(&self, path: &str) -> PathBuf {
            self.0.join(path)
        }

        fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
            let path = self.path(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn text(&self, path: &str) -> String {
            fs::read_to_string(self.path(path)).unwrap_or_else(|err| panic!("{path}: {err}"))
        }

        fn all(&self) -> PrivateWorkspaces {
            let keys = KeySource::File(self.path("key/key"));
            PrivateWorkspaces::with_keys(&self.path("data"), keys)
        }

        fn prepare(&self, session: &str) -> Result<Prepared> {
            self.all().prepare(session, &self.path("Gizem"))
        }

        /// Prepares and answers until nothing is open.
        fn ready(&self, session: &str) -> Prepared {
            for _ in 0..5 {
                let prepared = self.prepare(session).unwrap();
                if prepared.ready {
                    return prepared;
                }
                self.answer(&prepared);
            }
            panic!("something stays open");
        }

        /// Confirms the headers first. Then `Yetkili` holds persons, the other columns stay, and
        /// no word is a name.
        fn answer(&self, prepared: &Prepared) {
            let tables = prepared.unconfirmed_tables();
            let tables: Vec<_> = tables.map(|table| table.place.clone()).collect();
            if !tables.is_empty() {
                let folder = self.path("Gizem");
                let done = self.all().confirm_headers(prepared, &folder, &tables);
                return done.unwrap();
            }
            let answers = prepared.open_columns().map(|column| columns::Answer {
                column: column.name.clone(),
                place: None,
                holds: match column.name.as_str() {
                    "Yetkili" => Holds::Person,
                    _ => Holds::Keep,
                },
            });
            let answers: Vec<_> = answers.collect();
            self.all().answer_columns(prepared, &answers).unwrap();
            let answers = prepared.names.open.iter().map(|one| Answered {
                name: one.name.clone(),
                answer: Answer::Harmless,
            });
            let answers: Vec<_> = answers.collect();
            if !answers.is_empty() {
                self.all().answer_names(prepared, &answers).unwrap();
            }
        }

        fn work(&self, path: &str) -> String {
            format!("data/private/s1/work/{path}")
        }

        fn results(&self) -> Result<Results> {
            let clock = Arc::new(FixedClock::new(1_798_425_683_000, 10_800));
            with_time_source(clock, || self.all().results("s1"))
        }

        /// Every file below a folder with its content. Links are named and not followed.
        fn files(&self, folder: &str) -> BTreeMap<String, Vec<u8>> {
            let found = files::walk(&self.path(folder), None).unwrap().into_iter();
            found
                .map(|one| match one.is_file {
                    true => (one.name, fs::read(one.path).unwrap()),
                    false => (one.name, b"no file".to_vec()),
                })
                .collect()
        }

        /// The real folder without the results.
        fn originals(&self) -> BTreeMap<String, Vec<u8>> {
            let mut files = self.files("Gizem");
            files.retain(|name, _| !name.starts_with(RESULTS));
            files
        }

        fn returned(&self) -> BTreeMap<String, String> {
            let all = format!("Gizem/{RESULTS}");
            if !self.path(&all).exists() {
                return BTreeMap::new();
            }
            let files = self.files(&all).into_iter();
            files
                .map(|(name, bytes)| (name, String::from_utf8(bytes).unwrap()))
                .collect()
        }

        /// The pseudonym of the first person in the list.
        fn person(&self) -> String {
            let list = self.text(&self.work("liste.csv"));
            let row = list.lines().nth(1).unwrap();
            let person = row.split(',').next().unwrap().to_owned();
            assert!(person.starts_with("Kişi_"), "{list}");
            person
        }
    }

    /// Runs `work` and stops it at a step, as a crash would. Tells whether it came that far.
    fn crash_at(step: usize, work: impl FnOnce()) -> bool {
        STEPS.with(|steps| steps.set(Some(step)));
        let stopped = catch_unwind(AssertUnwindSafe(work));
        STEPS.with(|steps| steps.set(None));
        match stopped {
            Ok(()) => false,
            Err(cause) if cause.is::<Crash>() => true,
            Err(cause) => std::panic::resume_unwind(cause),
        }
    }

    fn unconfirmed(prepared: &Prepared) -> Vec<&str> {
        let tables = prepared.unconfirmed_tables();
        tables.map(|table| table.place.file.as_str()).collect()
    }

    fn open_columns(prepared: &Prepared) -> Vec<&str> {
        let columns = prepared.open_columns();
        columns.map(|column| column.name.as_str()).collect()
    }

    fn named(files: &[(&str, &str)]) -> BTreeMap<String, String> {
        let files = files.iter();
        files
            .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
            .collect()
    }

    #[test]
    fn a_session_is_ready_when_nothing_is_open_and_the_copy_has_no_name() {
        let desk = Desk::new();
        desk.write("Gizem/ek.txt", "Bunu Zeynep Tuna yazdı.\n");
        let before = desk.originals();
        let first = desk.prepare("s1").unwrap();
        assert!(!first.ready);
        assert_eq!(unconfirmed(&first), ["liste.csv"]);
        let names: Vec<_> = first
            .names
            .open
            .iter()
            .map(|one| one.name.as_str())
            .collect();
        assert_eq!(names, ["Zeynep Tuna"]);
        assert_eq!(desk.all().stage("s1").unwrap(), Some(Stage::Asking));
        assert!(matches!(
            desk.all().locked(&first.work),
            Err(Error::NotReady)
        ));
        assert!(matches!(desk.results(), Err(Error::NotReady)));

        // The headers alone are not enough.
        desk.answer(&first);
        let second = desk.prepare("s1").unwrap();
        assert!(!second.ready);
        assert!(unconfirmed(&second).is_empty());
        assert_eq!(open_columns(&second), ["Yetkili", "Adet"]);

        let ready = desk.ready("s1");
        assert_eq!(ready.work, desk.path("data/private/s1/work"));
        assert_eq!(desk.all().stage("s1").unwrap(), Some(Stage::Ready));
        assert_eq!(ready.report.written, 3);
        // The vault learned the names after the answer, so the agent sees that they are persons.
        let person = desk.person();
        assert_eq!(
            desk.text(&desk.work("alt/notlar.md")),
            format!("{person} aradı.\n")
        );
        assert_eq!(desk.originals(), before);
        // Nothing real is left where a call worked.
        assert!(desk.files("data/private-vault/staging").is_empty());
    }

    #[test]
    fn only_the_user_can_read_what_has_real_names() {
        let desk = Desk::new();
        let secrets = desk.path("data/private-vault");
        fs::create_dir_all(&secrets).unwrap();
        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o755)).unwrap();
        desk.ready("s1");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let mut left = vec![secrets, desk.path("data/private")];
        let mut files = 0;
        while let Some(path) = left.pop() {
            if path.is_dir() {
                assert_eq!(mode(&path), 0o700, "{path:?}");
                let inside = fs::read_dir(&path).unwrap();
                left.extend(inside.map(|entry| entry.unwrap().path()));
            } else {
                files += 1;
                assert_eq!(mode(&path), 0o600, "{path:?}");
            }
        }
        assert!(files >= 5, "{files}");
    }

    #[test]
    fn a_folder_that_cannot_be_private_is_refused_and_nothing_is_made() {
        let desk = Desk::new();
        let all = desk.all();
        let home = user_home_dir().unwrap();
        fs::create_dir_all(&home).unwrap();
        let around = home.parent().unwrap();
        for folder in [&home, around, Path::new("/")] {
            let refused = all.prepare("s1", folder);
            assert!(matches!(refused, Err(Error::HoldsHome)), "{folder:?}");
        }
        for missing in ["nowhere", "Gizem/liste.csv"] {
            let refused = all.prepare("s1", &desk.path(missing));
            assert!(matches!(refused, Err(Error::NoFolder)));
        }
        fs::create_dir_all(desk.path("around/data/inside")).unwrap();
        symlink(desk.path("around/data"), desk.path("link")).unwrap();
        let near = PrivateWorkspaces::new(&desk.path("around/data"));
        for folder in ["around", "around/data", "around/data/inside", "link"] {
            let refused = near.prepare("s1", &desk.path(folder));
            assert!(matches!(refused, Err(Error::HoldsDingo)), "{folder}");
        }
        for name in ["", "..", "a/b", "a.b", "ş"] {
            let refused = all.prepare(name, &desk.path("Gizem"));
            assert!(matches!(refused, Err(Error::BadSession)), "{name}");
        }
        assert!(!desk.path("data").exists());
        assert!(desk.files("around/data").is_empty());
    }

    #[test]
    fn a_folder_that_cannot_be_closed_is_refused_before_the_questions() {
        let desk = Desk::new();
        fs::hard_link(desk.path("Gizem/liste.csv"), desk.path("second.csv")).unwrap();
        assert!(matches!(desk.prepare("s1"), Err(Error::CannotClose)));
        assert!(!desk.path("data/private/s1").exists());
        assert!(desk
            .all()
            .locked(&desk.path("data/private/s1/work"))
            .is_err());
        // The session is free for another folder.
        desk.write("Başka/liste.csv", LIST);
        let other = desk.all().prepare("s1", &desk.path("Başka"));
        assert!(!other.unwrap().ready);
        fs::remove_file(desk.path("second.csv")).unwrap();
        assert!(matches!(desk.prepare("s1"), Err(Error::OtherFolder)));
    }

    #[test]
    fn a_key_near_the_vault_or_the_files_is_refused() {
        let desk = Desk::new();
        for place in [
            "data/private-vault/key",
            "data/private/key",
            "Gizem/alt/key",
        ] {
            desk.write(place, "0f".repeat(32));
            let keys = KeySource::File(desk.path(place));
            let all = PrivateWorkspaces::with_keys(&desk.path("data"), keys);
            let refused = all.prepare("s1", &desk.path("Gizem"));
            assert!(matches!(refused, Err(Error::KeyPlace)), "{place}");
        }
    }

    #[test]
    fn a_ready_copy_is_locked_by_every_path_and_other_folders_are_not() {
        let desk = Desk::new();
        let all = desk.all();
        for path in ["Gizem", "nowhere/at/all", "data", "data/private-other"] {
            let lock = all.locked(&desk.path(path)).unwrap();
            assert_eq!(lock, Lock::NotPrivate, "{path}");
        }
        let work = desk.ready("s1").work;
        fs::create_dir(work.join("yeni")).unwrap();
        symlink(&work, desk.path("link")).unwrap();
        let on_volume = format!("/System/Volumes/Data{}", work.display());
        let paths = [
            work.clone(),
            work.join("yeni"),
            work.join("yeni/not/there"),
            work.join("yeni/.."),
            desk.path("data/private/s1"),
            desk.path("data/PRIVATE/s1/work"),
            desk.path("Gizem/../data/private/s1/work"),
            desk.path("link/yeni"),
            PathBuf::from(on_volume),
        ];
        let private = Lock::Private {
            session: "s1".to_owned(),
            closed: vec![desk.path("Gizem"), desk.path("data/private-vault")],
        };
        for path in paths {
            assert_eq!(all.locked(&path).unwrap(), private, "{path:?}");
        }
        for path in ["Gizem", "data", "key"] {
            let lock = all.locked(&desk.path(path)).unwrap();
            assert_eq!(lock, Lock::NotPrivate, "{path}");
        }
        // What the lock says can be closed.
        let Lock::Private { closed, .. } = all.locked(&work).unwrap() else {
            panic!("it is private");
        };
        let closed = PrivateFolders::close(&closed).unwrap();
        assert!(closed.holds(&desk.path("Gizem/liste.csv")));
        assert!(closed.holds(&desk.path("data/private-vault/sessions/s1.json")));
        closed.check_session(&[&work]).unwrap();
    }

    #[test]
    fn a_path_through_one_session_never_gets_the_lock_of_it_for_another() {
        let desk = Desk::new();
        let all = desk.all();
        let work = desk.ready("s1").work;
        desk.write("Başka/liste.csv", LIST);
        let asking = all.prepare("s2", &desk.path("Başka")).unwrap();
        assert!(!asking.ready);
        symlink(&asking.work, work.join("s2")).unwrap();
        symlink(desk.path("data/private/s2"), desk.path("data/private/link")).unwrap();
        symlink(desk.path("Başka"), work.join("real")).unwrap();
        symlink(&asking.work, desk.path("outside")).unwrap();
        let elsewhere = [
            "data/private/s1/../s2/work",
            "data/private/s1/work/../../s2/work",
            "data/private/s1/../s2/work/not/there",
            "data/private/s1/../s9/work",
            "data/private/s1/missing/../../s2/work",
            "data/private/s1/work/s2",
            "data/private/s1/work/s2/not/there",
            "data/private/link/work",
            "outside",
            // These lead out of the copies.
            "data/private/s1/work/real",
            "data/private/s1/../../../Başka",
            "data/private/../../Başka",
            "data/private-vault/../../Başka",
        ];
        for path in elsewhere {
            let lock = all.locked(&desk.path(path));
            assert!(lock.is_err(), "{path}: {lock:?}");
        }

        // When the other session is ready, the lock is its own or there is none.
        for _ in 0..5 {
            let prepared = all.prepare("s2", &desk.path("Başka")).unwrap();
            if prepared.ready {
                break;
            }
            desk.answer(&prepared);
        }
        let other = Lock::Private {
            session: "s2".to_owned(),
            closed: vec![desk.path("Başka"), desk.path("data/private-vault")],
        };
        for path in ["data/private/s2/work", "data/private/s2/work/..", "outside"] {
            assert_eq!(all.locked(&desk.path(path)).unwrap(), other, "{path}");
        }
        for path in &elsewhere[..8] {
            let lock = all.locked(&desk.path(path));
            assert!(
                matches!(lock, Err(Error::Unclear | Error::Io(_))),
                "{path}: {lock:?}"
            );
        }
    }

    #[test]
    fn without_a_sound_record_nothing_starts() {
        let desk = Desk::new();
        let all = desk.all();
        let work = desk.ready("s1").work;
        let record = desk.path("data/private-vault/sessions/s1.json");
        let sound = fs::read(&record).unwrap();
        let text = String::from_utf8(sound.clone()).unwrap();
        symlink(desk.path("data/private/s9/work"), desk.path("nowhere")).unwrap();
        for path in [
            "data/private",
            "data/private/s2/work",
            "data/private/ş/work",
        ] {
            assert!(all.locked(&desk.path(path)).is_err(), "{path}");
        }
        assert!(all.locked(&desk.path("nowhere")).is_err());
        for path in ["data/private-vault", "data/private-vault/new"] {
            let lock = all.locked(&desk.path(path));
            assert!(matches!(lock, Err(Error::Secret)), "{path}");
        }

        let other_folder = text.replace("Gizem", "Başka");
        assert_ne!(other_folder, text);
        let damaged = [
            "",
            "{}",
            &text[..text.len() / 2],
            &text.replacen("\"version\":1", "\"version\":2", 1),
            &text.replacen("\"session\":\"s1\"", "\"session\":\"s2\"", 1),
            &other_folder,
        ];
        for bytes in damaged {
            fs::write(&record, bytes).unwrap();
            assert!(matches!(all.locked(&work), Err(Error::Damaged)), "{bytes}");
            assert!(matches!(desk.results(), Err(Error::Damaged)));
            assert!(matches!(desk.prepare("s1"), Err(Error::Damaged)));
        }
        fs::write(&record, &sound).unwrap();
        fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(all.locked(&work), Err(Error::Damaged)));
        fs::remove_file(&record).unwrap();
        assert!(matches!(all.locked(&work), Err(Error::NoRecord)));
        // Also when the whole place is gone.
        fs::remove_dir_all(desk.path("data")).unwrap();
        assert!(matches!(all.locked(&work), Err(Error::NoRecord)));
    }

    #[test]
    fn a_real_folder_that_moved_would_be_open_so_nothing_starts() {
        let desk = Desk::new();
        let work = desk.ready("s1").work;
        fs::rename(desk.path("Gizem"), desk.path("Yeni")).unwrap();
        assert!(matches!(desk.all().locked(&work), Err(Error::Moved)));
        // Another folder in its place is not the one with the files.
        desk.write("Gizem/liste.csv", LIST);
        assert!(matches!(desk.all().locked(&work), Err(Error::Moved)));
        assert!(matches!(desk.results(), Err(Error::Moved)));
        fs::remove_dir_all(desk.path("Gizem")).unwrap();
        symlink(desk.path("Yeni"), desk.path("Gizem")).unwrap();
        assert!(matches!(desk.all().locked(&work), Err(Error::Moved)));
        fs::remove_file(desk.path("Gizem")).unwrap();
        fs::rename(desk.path("Yeni"), desk.path("Gizem")).unwrap();
        assert_ne!(desk.all().locked(&work).unwrap(), Lock::NotPrivate);
    }

    #[test]
    fn a_crash_while_preparing_leaves_nothing_usable_and_the_next_try_starts_over() {
        let desk = Desk::new();
        desk.ready("s0");
        let before = desk.originals();
        let work = desk.path("data/private/s1/work");
        let mut steps = 0;
        while crash_at(steps, || drop(desk.prepare("s1").unwrap())) {
            assert!(desk.all().locked(&work).is_err(), "step {steps}");
            assert_eq!(desk.all().stage("s1").unwrap(), Some(Stage::Preparing));
            // What was half done must not get into the new copy.
            let _ = fs::create_dir_all(&work);
            fs::write(work.join("yarım.txt"), "x").unwrap();
            assert!(desk.prepare("s1").unwrap().ready);
            assert_ne!(desk.all().locked(&work).unwrap(), Lock::NotPrivate);
            let copied: Vec<_> = desk.files(&desk.work("")).into_keys().collect();
            assert_eq!(copied, ["alt/notlar.md", "liste.csv"]);
            assert!(desk.files("data/private-vault/staging").is_empty());
            steps += 1;
        }
        assert!(steps >= 6, "{steps}");
        assert_eq!(desk.originals(), before);
    }

    #[test]
    fn a_failure_while_preparing_leaves_no_copy() {
        let desk = Desk::new();
        let work = desk.ready("s1").work;
        let folder = fs::read_dir(desk.path("data/private-vault/folders"));
        let vault = folder
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("vault");
        fs::write(&vault, "damaged").unwrap();
        assert!(matches!(desk.prepare("s1"), Err(Error::Mask(_))));
        assert!(!work.exists());
        assert!(matches!(desk.all().locked(&work), Err(Error::NotReady)));
    }

    #[test]
    fn a_finished_copy_and_the_work_in_it_stay_after_a_restart() {
        let desk = Desk::new();
        let work = desk.ready("s1").work;
        desk.write(&desk.work("rapor.md"), "Bitti.\n");
        // Every call here is made with a new `PrivateWorkspaces`.
        assert_ne!(desk.all().locked(&work).unwrap(), Lock::NotPrivate);
        assert_eq!(desk.results().unwrap().written, ["rapor.md"]);
    }

    #[test]
    fn new_and_changed_files_come_back_with_the_real_names() {
        let desk = Desk::new();
        desk.write("Gizem/kalan.txt", "Aynı.\n");
        desk.write("Gizem/silinen.txt", "Silinecek.\n");
        desk.ready("s1");
        let before = desk.originals();
        let person = desk.person();
        assert_eq!(desk.results().unwrap(), Results::default());
        assert!(!desk.path("Gizem").join(RESULTS).exists());

        desk.write(&desk.work("alt/notlar.md"), format!("{person} geldi.\n"));
        desk.write(
            &desk.work(&format!("yeni/{person} özet.md")),
            format!("# {person}\n"),
        );
        desk.write(&desk.work("yabancı.txt"), "Kişi_999 kim?\n");
        desk.write(&desk.work("rapor.docx"), &person);
        desk.write(&desk.work("grafik.png"), [0u8, 1, 2]);
        desk.write(&desk.work("sayfa.html"), &person);
        desk.write(&desk.work(".gizli/a.txt"), &person);
        desk.write(&desk.work(".DS_Store"), "x");
        symlink(
            desk.path("Gizem/liste.csv"),
            desk.path(&desk.work("link.csv")),
        )
        .unwrap();
        fs::remove_file(desk.path(&desk.work("silinen.txt"))).unwrap();
        desk.write(&desk.work("kapalı.txt"), "x");
        let closed = desk.path(&desk.work("kapalı.txt"));
        fs::set_permissions(closed, fs::Permissions::from_mode(0o000)).unwrap();

        let results = desk.results().unwrap();
        assert_eq!(
            results.folder,
            Some(desk.path(&format!("Gizem/{RESULTS}/{FOLDER}")))
        );
        let expected = named(&[
            (&format!("{FOLDER}/alt/notlar.md"), "Ayşe Yılmaz geldi.\n"),
            (&format!("{FOLDER}/yabancı.txt"), "Kişi_999 kim?\n"),
            (
                &format!("{FOLDER}/yeni/Ayşe Yılmaz özet.md"),
                "# Ayşe Yılmaz\n",
            ),
        ]);
        assert_eq!(desk.returned(), expected);
        assert_eq!(results.written.len(), 3);
        let not_returned: Vec<_> = results
            .not_returned
            .iter()
            .map(|(file, _)| file.as_str())
            .collect();
        assert_eq!(
            not_returned,
            [
                ".gizli",
                "grafik.png",
                "kapalı.txt",
                "link.csv",
                "rapor.docx",
                "sayfa.html"
            ]
        );
        assert!(results.not_returned.iter().all(|(_, why)| !why.is_empty()));
        assert_eq!(
            results.unknown,
            [("yabancı.txt".to_owned(), "Kişi_999".to_owned())]
        );
        assert_eq!(results.deleted, ["silinen.txt"]);
        assert!(results.changed_originals.is_empty());
        assert_eq!(desk.originals(), before);

        // Nothing new: the results stay as they are.
        let again = desk.results().unwrap();
        assert!(again.written.is_empty());
        assert_eq!(again.folder, results.folder);
        assert_eq!(desk.returned(), expected);
    }

    #[test]
    fn a_later_turn_renews_a_result_but_never_one_that_the_user_changed() {
        let desk = Desk::new();
        desk.ready("s1");
        let result = |name: &str| format!("Gizem/{RESULTS}/{FOLDER}/{name}");
        let turn = |text: &str| {
            desk.write(&desk.work("alt/rapor.v1.md"), text);
            desk.results().unwrap().written
        };
        assert_eq!(turn("bir"), ["alt/rapor.v1.md"]);
        assert_eq!(turn("iki"), ["alt/rapor.v1.md"]);
        assert_eq!(desk.text(&result("alt/rapor.v1.md")), "iki");

        desk.write(&result("alt/rapor.v1.md"), "benim");
        assert_eq!(turn("üç"), ["alt/rapor.v1 (2).md"]);
        assert_eq!(turn("dört"), ["alt/rapor.v1 (2).md"]);
        desk.write(&result("alt/rapor.v1 (2).md"), "bu da benim");
        assert_eq!(turn("beş"), ["alt/rapor.v1 (3).md"]);
        let name = |file: &str| format!("{FOLDER}/alt/{file}");
        let expected = named(&[
            (&name("rapor.v1.md"), "benim"),
            (&name("rapor.v1 (2).md"), "bu da benim"),
            (&name("rapor.v1 (3).md"), "beş"),
        ]);
        assert_eq!(desk.returned(), expected);

        // What the user deleted only comes back when it is new.
        fs::remove_file(desk.path(&result("alt/rapor.v1 (3).md"))).unwrap();
        assert!(desk.results().unwrap().written.is_empty());
        assert_eq!(turn("altı"), ["alt/rapor.v1 (3).md"]);
    }

    #[test]
    fn a_crash_while_results_are_written_never_looks_finished() {
        let desk = Desk::new();
        let mut session = 0;
        let mut turn = |number: usize, step: usize| {
            session += 1;
            files::remove(&desk.path("Gizem").join(RESULTS)).unwrap();
            files::remove(&desk.path("data/private/s1")).unwrap();
            desk.ready("s1");
            let person = desk.person();
            let mut finished = BTreeMap::new();
            for turn in 0..=number {
                for file in ["a.md", "b.md", "c/d.md"] {
                    desk.write(&desk.work(file), format!("{person} {turn}"));
                }
                if turn < number {
                    desk.results().unwrap();
                    finished = desk.returned();
                }
            }
            let crashed = crash_at(step, || drop(desk.results().unwrap()));
            let name = |file: &str| format!("{FOLDER}/{file}");
            let text = format!("Ayşe Yılmaz {number}");
            let new = named(&[
                (&name("a.md"), &text),
                (&name("b.md"), &text),
                (&name("c/d.md"), &text),
            ]);
            if crashed {
                let all = desk.path("Gizem").join(RESULTS);
                let looks_finished = all.join(FOLDER).exists();
                let is_whole = desk.returned() == finished || desk.returned() == new;
                assert!(
                    !looks_finished || is_whole,
                    "step {step}: {:?}",
                    desk.returned()
                );
                desk.results().unwrap();
            }
            assert_eq!(desk.returned(), new, "step {step}");
            assert!(desk.files("data/private-vault/staging").is_empty());
            crashed
        };
        for number in [0, 1] {
            let steps = (0..).take_while(|step| turn(number, *step)).count();
            assert!(steps >= 6, "{steps}");
        }
    }

    #[test]
    fn what_stands_in_the_place_of_the_results_is_not_touched() {
        let desk = Desk::new();
        desk.ready("s1");
        let results = desk.path("Gizem").join(RESULTS);
        fs::create_dir(desk.path("elsewhere")).unwrap();
        symlink(desk.path("elsewhere"), &results).unwrap();
        desk.write(&desk.work("rapor.md"), "Bitti.\n");
        assert!(matches!(desk.results(), Err(Error::Place)));
        fs::remove_file(&results).unwrap();
        assert_eq!(desk.results().unwrap().written, ["rapor.md"]);

        // A link inside of the finished results is the user's too.
        let link = results.join(FOLDER).join("alt");
        symlink(desk.path("elsewhere"), &link).unwrap();
        desk.write(&desk.work("alt/yeni.md"), "Yeni.\n");
        let done = desk.results().unwrap();
        assert_eq!(done.not_returned.len(), 1);
        assert_eq!(done.not_returned[0].0, "alt/yeni.md");
        assert!(desk.files("elsewhere").is_empty());
        fs::remove_file(link).unwrap();
        assert_eq!(desk.results().unwrap().written, ["alt/yeni.md"]);
    }

    #[test]
    fn real_files_that_changed_since_are_named() {
        let desk = Desk::new();
        desk.write("Gizem/eski.txt", "Eski.\n");
        desk.write("Gizem/resim.png", "x");
        desk.ready("s1");
        desk.write("Gizem/liste.csv", format!("{LIST}Selin Aksoy,5\n"));
        desk.write("Gizem/resim.png", "y");
        desk.write("Gizem/sonradan.txt", "Yeni.\n");
        fs::remove_file(desk.path("Gizem/eski.txt")).unwrap();
        desk.write(&desk.work("rapor.md"), "Bitti.\n");
        let results = desk.results().unwrap();
        // The picture is in no copy, so its change says nothing about the results.
        assert_eq!(results.changed_originals, ["eski.txt", "liste.csv"]);
        assert_eq!(results.written, ["rapor.md"]);
    }

    #[test]
    fn a_second_session_only_asks_about_what_is_new() {
        let desk = Desk::new();
        desk.ready("s1");
        desk.write(&desk.work("rapor.md"), "Zeynep Tuna\n");
        desk.results().unwrap();
        let person = desk.person();
        let same = desk.prepare("s2").unwrap();
        assert!(same.ready);
        // The results of the first session are no part of the copy.
        let copied = desk.files("data/private/s2/work").into_keys();
        assert_eq!(copied.collect::<Vec<_>>(), ["alt/notlar.md", "liste.csv"]);
        let list = desk.text("data/private/s2/work/liste.csv");
        assert!(list.contains(&person), "{list}");

        desk.write("Gizem/ek.csv", "Yetkili,Tarih\nMert Karataş,2026\n");
        desk.write("Gizem/ek.txt", "Bunu Zeynep Tuna yazdı.\n");
        let more = desk.prepare("s2").unwrap();
        assert!(!more.ready);
        assert_eq!(unconfirmed(&more), ["ek.csv"]);
        let names: Vec<_> = more
            .names
            .open
            .iter()
            .map(|one| one.name.as_str())
            .collect();
        assert_eq!(names, ["Zeynep Tuna"]);
        desk.answer(&more);
        assert_eq!(open_columns(&desk.prepare("s2").unwrap()), ["Tarih"]);
        // The first session goes on with its own rules.
        assert_ne!(
            desk.all().locked(&desk.path(&desk.work(""))).unwrap(),
            Lock::NotPrivate
        );
    }

    #[test]
    fn a_confirmed_name_is_hidden_in_the_next_copy() {
        let desk = Desk::new();
        desk.write("Gizem/ek.txt", "Bunu Zeynep Tuna yazdı.\n");
        let prepared = desk.prepare("s1").unwrap();
        let answer = Answered {
            name: "Zeynep Tuna".to_owned(),
            answer: Answer::Person,
        };
        assert_eq!(desk.all().answer_names(&prepared, &[answer]).unwrap(), 1);
        desk.ready("s1");
        let text = desk.text(&desk.work("ek.txt"));
        assert!(text.starts_with("Bunu Kişi_"), "{text}");
    }

    #[test]
    fn a_table_without_a_header_can_stay_hidden() {
        let desk = Desk::new();
        let table = "Selin Aksoy,Vestel\nDeniz Kaya,Arçelik\n";
        desk.write("Gizem/adsız.csv", table);
        let place = |file: &str| Place {
            file: file.to_owned(),
            sheet: None,
        };
        let prepared = desk.prepare("s1").unwrap();
        assert_eq!(unconfirmed(&prepared), ["adsız.csv", "liste.csv"]);
        let all = desk.all();
        let wrong = all.leave_hidden(&prepared, &[place("yok.csv")]);
        assert!(matches!(wrong, Err(Error::NoTable)));
        all.leave_hidden(&prepared, &[place("adsız.csv")]).unwrap();
        let prepared = desk.prepare("s1").unwrap();
        assert_eq!(unconfirmed(&prepared), ["liste.csv"]);
        assert_eq!(open_columns(&prepared), ["Yetkili", "Adet"]);
        desk.ready("s1");
        let copy = desk.text(&desk.work("adsız.csv"));
        for name in ["Selin", "Vestel", "Deniz", "Arçelik"] {
            assert!(!copy.contains(name), "{copy}");
        }

        // A name that looks like no heading is one when the user says so.
        desk.write("Gizem/bölge.csv", "Zorlu,Adet\nMerkez,3\n");
        let prepared = desk.prepare("s1").unwrap();
        assert_eq!(unconfirmed(&prepared), ["bölge.csv"]);
        let folder = desk.path("Gizem");
        let wrong = [place("bölge.csv"), place("yok.csv")];
        let wrong = all.confirm_headers(&prepared, &folder, &wrong);
        assert!(matches!(wrong, Err(Error::NoTable)));
        assert_eq!(unconfirmed(&desk.prepare("s1").unwrap()), ["bölge.csv"]);
        all.confirm_headers(&prepared, &folder, &[place("bölge.csv")])
            .unwrap();
        desk.ready("s1");
        assert!(desk
            .text(&desk.work("bölge.csv"))
            .starts_with("Zorlu,Adet\n"));
    }

    #[test]
    fn a_header_row_counts_only_as_the_user_saw_it() {
        let desk = Desk::new();
        desk.ready("s1");
        let table = Place {
            file: "ek.csv".to_owned(),
            sheet: None,
        };
        let folder = desk.path("Gizem");
        desk.write("Gizem/ek.csv", "Rapor,Ocak\nBölge,Adet\nMerkez,3\n");
        let prepared = desk.prepare("s1").unwrap();
        assert_eq!(unconfirmed(&prepared), ["ek.csv"]);

        // Another row is asked about again.
        let all = desk.all();
        all.choose_header_row(&prepared, &table, 2).unwrap();
        let prepared = desk.prepare("s1").unwrap();
        assert!(!prepared.ready);
        let shown: Vec<_> = prepared.unconfirmed_tables().collect();
        assert_eq!(shown[0].headings(), ["Bölge", "Adet"]);

        // The file has changed since the user saw it.
        desk.write("Gizem/ek.csv", "Rapor,Ocak\nToni Kalan,3\nMerkez,3\n");
        let late = all.confirm_headers(&prepared, &folder, std::slice::from_ref(&table));
        let said = late.unwrap_err().to_string();
        assert!(!said.contains("Toni"), "{said}");
        let prepared = desk.prepare("s1").unwrap();
        assert_eq!(unconfirmed(&prepared), ["ek.csv"]);
        assert!(!desk.text(&desk.work("ek.csv")).contains("Toni"));

        // A confirmed table that loses its header is not confirmed any more.
        desk.write("Gizem/ek.csv", "Rapor,Ocak\nBölge,Adet\nMerkez,3\n");
        desk.ready("s1");
        desk.write("Gizem/ek.csv", "Rapor,Ocak\nToni Kalan,3\nMerkez,3\n");
        let prepared = desk.prepare("s1").unwrap();
        assert!(!prepared.ready);
        assert_eq!(unconfirmed(&prepared), ["ek.csv"]);
        assert!(!desk.text(&desk.work("ek.csv")).contains("Toni"));
    }

    #[test]
    fn links_hidden_and_locked_files_do_not_stop_the_copy() {
        let desk = Desk::new();
        desk.write("elsewhere/dış.txt", "Dışarıda.\n");
        symlink(desk.path("elsewhere"), desk.path("Gizem/dış")).unwrap();
        symlink(desk.path("elsewhere/dış.txt"), desk.path("Gizem/dış.txt")).unwrap();
        desk.write("Gizem/.saklı/a.txt", "Saklı.\n");
        desk.write("Gizem/kapalı.txt", "Kapalı.\n");
        let locked = desk.path("Gizem/liste.csv");
        let lock = |flag: &str| {
            let done = Command::new("chflags").arg(flag).arg(&locked).status();
            assert!(done.unwrap().success());
        };
        lock("uchg");
        let closed = desk.path("Gizem/kapalı.txt");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let prepared = desk.ready("s1");
        lock("nouchg");
        assert_eq!(
            prepared.report.left_out.len(),
            4,
            "{:?}",
            prepared.report.left_out
        );
        let copied: Vec<_> = desk.files(&desk.work("")).into_keys().collect();
        assert_eq!(copied, ["alt/notlar.md", "liste.csv"]);
    }

    #[test]
    fn deleting_takes_the_copy_and_the_record_and_nothing_else() {
        let desk = Desk::new();
        desk.write("elsewhere/kalır.txt", "Kalır.\n");
        desk.ready("s2");
        desk.ready("s1");
        desk.write(&desk.work("rapor.md"), "Bitti.\n");
        desk.results().unwrap();
        let real = desk.files("Gizem");
        let mut steps = 0;
        loop {
            // An agent can leave links and folders that nobody may write to.
            let work = desk.ready("s1").work;
            symlink(desk.path("elsewhere"), work.join("dış")).unwrap();
            symlink(desk.path("elsewhere/kalır.txt"), work.join("dış.txt")).unwrap();
            desk.write(&desk.work("kapalı/a.txt"), "x");
            let closed = work.join("kapalı");
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o500)).unwrap();
            let crashed = crash_at(steps, || desk.all().delete("s1").unwrap());
            assert!(matches!(desk.all().locked(&work), Err(Error::NoRecord)));
            if crashed {
                desk.all().delete("s1").unwrap();
            }
            assert!(!desk.path("data/private/s1").exists());
            assert_eq!(desk.all().stage("s1").unwrap(), None);
            assert_eq!(desk.text("elsewhere/kalır.txt"), "Kalır.\n");
            assert_eq!(desk.files("Gizem"), real);
            let other = desk.all().locked(&desk.path("data/private/s2/work"));
            assert_ne!(other.unwrap(), Lock::NotPrivate);
            // The answers are still there.
            assert!(desk.prepare("s1").unwrap().ready);
            if !crashed {
                break;
            }
            steps += 1;
        }
        assert!(steps >= 2, "{steps}");

        // A link in the place of the copy goes, not what it leads to.
        desk.all().delete("s1").unwrap();
        symlink(desk.path("elsewhere"), desk.path("data/private/s1")).unwrap();
        desk.all().delete("s1").unwrap();
        assert!(!desk.path("data/private/s1").is_symlink());
        assert_eq!(desk.text("elsewhere/kalır.txt"), "Kalır.\n");
    }

    #[test]
    fn deleting_changes_no_file_that_has_a_second_name_outside() {
        let desk = Desk::new();
        let flags = |flag: &str, path: &Path| {
            let done = Command::new("chflags").arg(flag).arg(path).status();
            assert!(done.unwrap().success());
        };
        let state = |path: &Path| {
            use std::os::macos::fs::MetadataExt;
            let meta = fs::metadata(path).unwrap();
            (meta.permissions().mode() & 0o777, meta.st_flags())
        };
        desk.write("elsewhere/betik.sh", "echo\n");
        desk.write("elsewhere/kilitli.txt", "Kilitli.\n");
        let (script, locked) = (
            desk.path("elsewhere/betik.sh"),
            desk.path("elsewhere/kilitli.txt"),
        );
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        // In a folder that nobody may write to, so that it takes a second try to delete it.
        let fill = |work: &Path| {
            let closed = work.join("kapalı");
            fs::create_dir(&closed).unwrap();
            fs::hard_link(&script, closed.join("betik.sh")).unwrap();
            symlink(desk.path("elsewhere"), closed.join("dış")).unwrap();
            fs::write(closed.join("kendi.txt"), "x").unwrap();
            flags("uchg", &closed.join("kendi.txt"));
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o500)).unwrap();
        };
        let folder = desk.path("elsewhere");
        let before = (state(&script), state(&folder));

        fill(&desk.ready("s1").work);
        let work = desk.prepare("s1").unwrap().work;
        assert!(!work.join("kapalı").exists());
        assert_eq!((state(&script), state(&folder)), before);
        fill(&work);
        desk.all().delete("s1").unwrap();
        assert!(!desk.path("data/private/s1").exists());
        assert_eq!((state(&script), state(&folder)), before);
        assert_eq!(desk.text("elsewhere/betik.sh"), "echo\n");

        // The lock of the Finder belongs to the file under both names, so it stays, and the copy
        // too until the user takes it away.
        let work = desk.ready("s1").work;
        fs::hard_link(&locked, work.join("kilitli.txt")).unwrap();
        flags("uchg", &locked);
        let before = state(&locked);
        let deleted = desk.all().delete("s1");
        let after = state(&locked);
        flags("nouchg", &locked);
        assert!(matches!(deleted, Err(Error::Io(_))), "{deleted:?}");
        assert_eq!(after, before);
        assert!(matches!(desk.all().locked(&work), Err(Error::NoRecord)));
        desk.all().delete("s1").unwrap();
        assert!(!desk.path("data/private/s1").exists());
        assert_eq!(desk.text("elsewhere/kilitli.txt"), "Kilitli.\n");
    }

    #[test]
    fn two_calls_never_work_on_one_session() {
        let desk = Desk::new();
        desk.ready("s1");
        let path = desk.all().record_path("s1").unwrap();
        let busy = Busy::with(&path).unwrap();
        assert!(matches!(desk.prepare("s1"), Err(Error::Busy)));
        assert!(matches!(desk.results(), Err(Error::Busy)));
        assert!(matches!(desk.all().delete("s1"), Err(Error::Busy)));
        drop(busy);
        assert!(desk.prepare("s1").unwrap().ready);
    }

    #[test]
    fn no_debug_output_and_no_error_has_a_name() {
        let desk = Desk::new();
        desk.write("Gizem/Zeynep Tuna.docx", "x");
        desk.write(
            "Gizem/Selin Aksoy.csv",
            "Zorlu Holding,Adet\nDeniz Kaya,1\n",
        );
        let mut said = Vec::new();
        let prepared = desk.prepare("s1").unwrap();
        said.push(format!("{prepared:?}"));
        let wrong = columns::Answer {
            column: "Zorlu Holding".to_owned(),
            place: None,
            holds: Holds::Keep,
        };
        let failed = desk.all().answer_columns(&prepared, &[wrong]).unwrap_err();
        said.push(format!("{failed} {failed:?}"));
        let wrong = Answered {
            name: "Karataş Yok".to_owned(),
            answer: Answer::Person,
        };
        let failed = desk.all().answer_names(&prepared, &[wrong]).unwrap_err();
        said.push(format!("{failed} {failed:?}"));
        let tables: Vec<_> = prepared
            .columns()
            .tables
            .iter()
            .map(|one| one.place.clone())
            .collect();
        desk.all().leave_hidden(&prepared, &tables).unwrap();
        let work = desk.ready("s1").work;
        said.push(format!("{:?}", desk.all().locked(&work).unwrap()));
        desk.write(&desk.work("Selin Aksoy.html"), "x");
        desk.write(&desk.work("Zeynep Tuna.md"), "Kişi_999");
        said.push(format!("{:?}", desk.results().unwrap()));
        fs::hard_link(desk.path("Gizem/Zeynep Tuna.docx"), desk.path("x")).unwrap();
        let failed = desk.prepare("s1").unwrap_err();
        said.push(format!("{failed} {failed:?}"));
        fs::rename(desk.path("Gizem"), desk.path("Yeni")).unwrap();
        let failed = desk.prepare("s1").unwrap_err();
        said.push(format!("{failed} {failed:?}"));
        for name in [
            "Gizem", "Zeynep", "Selin", "Zorlu", "Deniz", "Karataş", "Yetkili",
        ] {
            for said in &said {
                assert!(!said.contains(name), "{name}: {said}");
            }
        }
    }

    #[test]
    fn added_file_is_masked_with_the_same_code_and_second_call_changes_nothing() {
        let desk = Desk::new();
        desk.ready("s1");
        let person = desk.person();
        // Existing result folder must never be treated as a new source file.
        desk.write("Gizem/Dingo sonuçları/eski/rapor.md", "Ayşe Yılmaz\n");
        // Reuse words already known harmless in `Desk::new` so only the added-file flow is tested.
        desk.write("Gizem/notlar.md", "Ayşe Yılmaz aradı.\n");

        let first = desk.all().add_new_files("s1").unwrap();
        assert_eq!(first.state(), AddedState::Ready);
        assert_eq!(first.added, vec!["notlar.md"]);
        assert!(first.waiting.is_empty());
        assert!(first.not_added.is_empty());
        assert!(first.changed_originals.is_empty());
        assert!(first.pending.is_none());
        assert!(first.pending_version.is_none());
        let masked = desk.text(&desk.work("notlar.md"));
        assert!(masked.contains(&person), "{masked}");
        assert!(!masked.contains("Ayşe"), "{masked}");

        let debug = format!("{first:?} | {first}");
        assert!(!debug.contains("notlar.md"), "{debug}");
        assert!(!debug.contains("Ayşe"), "{debug}");

        // Results must not treat the added file as work of the agent.
        let results = desk.results().unwrap();
        assert!(results.written.is_empty(), "{:?}", results.written);
        assert!(results.deleted.is_empty(), "{:?}", results.deleted);

        // Second call sees nothing new and changes nothing.
        let record_path = desk.path("data/private-vault/sessions/s1.json");
        let before = fs::read(&record_path).unwrap();
        let second = desk.all().add_new_files("s1").unwrap();
        assert_eq!(second.state(), AddedState::Ready);
        assert!(second.added.is_empty());
        assert!(second.waiting.is_empty());
        assert!(second.not_added.is_empty());
        assert_eq!(fs::read(&record_path).unwrap(), before);
    }

    #[test]
    fn added_file_with_unknown_name_waits_until_answered() {
        let desk = Desk::new();
        desk.ready("s1");
        desk.write("Gizem/mektup.md", "Mehmet Özkan aradı.\n");

        let waiting = desk.all().add_new_files("s1").unwrap();
        assert_eq!(waiting.state(), AddedState::Waiting);
        assert!(waiting.added.is_empty());
        assert_eq!(waiting.waiting, vec!["mektup.md"]);
        assert!(!desk.path(&desk.work("mektup.md")).exists());
        assert!(waiting.pending_version.is_some());
        let pending = waiting.pending.as_ref().expect("pending questions");
        assert!(
            pending
                .names
                .open
                .iter()
                .any(|one| one.name == "Mehmet Özkan"),
            "{:?}",
            pending.names.open
        );
        let debug = format!("{waiting:?} | {waiting}");
        assert!(!debug.contains("mektup.md"), "{debug}");
        assert!(!debug.contains("Mehmet"), "{debug}");
        assert!(debug.contains("waiting for your answers"), "{debug}");

        // A changed waiting file produces a new `pending_version`.
        let old_version = waiting.pending_version.clone().unwrap();
        desk.write("Gizem/mektup.md", "Mehmet Özkan ve Zeynep Kaya aradı.\n");
        let updated = desk.all().add_new_files("s1").unwrap();
        assert_eq!(updated.state(), AddedState::Waiting);
        assert_ne!(
            updated.pending_version.as_deref(),
            Some(old_version.as_str())
        );

        let pending = updated.pending.as_ref().expect("updated pending questions");
        let answers: Vec<_> = pending
            .names
            .open
            .iter()
            .map(|one| Answered {
                name: one.name.clone(),
                answer: match one.name.as_str() {
                    "Mehmet Özkan" | "Zeynep Kaya" => Answer::Person,
                    _ => Answer::Harmless,
                },
            })
            .collect();
        desk.all().answer_names(pending, &answers).unwrap();

        let added = desk.all().add_new_files("s1").unwrap();
        assert_eq!(added.state(), AddedState::Ready);
        assert_eq!(added.added, vec!["mektup.md"]);
        assert!(added.waiting.is_empty());
        assert!(added.pending.is_none());
        assert!(added.pending_version.is_none());
        let masked = desk.text(&desk.work("mektup.md"));
        assert!(masked.contains("Kişi_"), "{masked}");
        assert!(!masked.contains("Mehmet"), "{masked}");
        assert!(!masked.contains("Zeynep"), "{masked}");
    }

    #[test]
    fn added_table_waits_for_headers_and_columns_until_answered() {
        let desk = Desk::new();
        desk.ready("s1");
        let person = desk.person();
        desk.write("Gizem/ek.csv", "Sorumlu,Puan\nAyşe Yılmaz,9\n");

        let first = desk.all().add_new_files("s1").unwrap();
        assert_eq!(first.state(), AddedState::Waiting);
        assert!(first.added.is_empty());
        assert_eq!(first.waiting, vec!["ek.csv"]);
        assert!(!desk.path(&desk.work("ek.csv")).exists());
        let pending = first.pending.as_ref().expect("unconfirmed table");
        let tables: Vec<_> = pending
            .unconfirmed_tables()
            .map(|one| one.place.clone())
            .collect();
        assert_eq!(tables.len(), 1);
        desk.all()
            .confirm_headers(pending, &desk.path("Gizem"), &tables)
            .unwrap();

        let second = desk.all().add_new_files("s1").unwrap();
        assert_eq!(second.state(), AddedState::Waiting);
        assert!(second.added.is_empty());
        assert_eq!(second.waiting, vec!["ek.csv"]);
        assert!(!desk.path(&desk.work("ek.csv")).exists());
        let pending = second.pending.as_ref().expect("open columns");
        let answers: Vec<_> = pending
            .open_columns()
            .map(|one| columns::Answer {
                column: one.name.clone(),
                place: None,
                holds: match one.name.as_str() {
                    "Sorumlu" => Holds::Person,
                    _ => Holds::Keep,
                },
            })
            .collect();
        assert_eq!(answers.len(), 2);
        desk.all().answer_columns(pending, &answers).unwrap();

        let third = desk.all().add_new_files("s1").unwrap();
        assert_eq!(third.state(), AddedState::Ready);
        assert_eq!(third.added, vec!["ek.csv"]);
        assert!(third.waiting.is_empty());
        assert!(third.pending.is_none());
        let masked = desk.text(&desk.work("ek.csv"));
        assert!(masked.contains(&person), "{masked}");
        assert!(!masked.contains("Ayşe"), "{masked}");
    }

    #[test]
    fn added_file_never_overwrites_a_file_already_in_the_copy() {
        let desk = Desk::new();
        desk.ready("s1");
        desk.write(&desk.work("rapor.md"), "ajanın dosyası\n");
        desk.write("Gizem/rapor.md", "kullanıcının yeni dosyası\n");

        let added = desk.all().add_new_files("s1").unwrap();
        assert_eq!(added.state(), AddedState::Incomplete);
        assert!(added.added.is_empty());
        assert!(added.waiting.is_empty());
        assert_eq!(added.not_added.len(), 1);
        assert_eq!(added.not_added[0].0, "rapor.md");
        assert_eq!(desk.text(&desk.work("rapor.md")), "ajanın dosyası\n");
        let notice = added.to_string();
        assert!(notice.contains("no questions are open"), "{notice}");
        assert!(notice.contains("could not be added"), "{notice}");
        assert!(!notice.contains("rapor.md"), "{notice}");
    }

    #[test]
    fn added_state_distinguishes_ready_waiting_incomplete_and_mixed() {
        let desk = Desk::new();
        desk.ready("s1");

        let ready = desk.all().add_new_files("s1").unwrap();
        assert_eq!(ready.state(), AddedState::Ready);

        // Collision alone is `incomplete`, with a notice that says no questions are open.
        desk.write(&desk.work("dolu.md"), "ajanın dosyası\n");
        desk.write("Gizem/dolu.md", "yeni\n");
        let incomplete = desk.all().add_new_files("s1").unwrap();
        assert_eq!(incomplete.state(), AddedState::Incomplete);
        assert!(incomplete.waiting.is_empty());
        assert_eq!(incomplete.not_added.len(), 1);
        assert_eq!(incomplete.not_added[0].0, "dolu.md");
        let incomplete_notice = incomplete.to_string();
        assert!(
            incomplete_notice.contains("no questions are open"),
            "{incomplete_notice}"
        );
        assert!(
            !incomplete_notice.contains("waiting for your answers"),
            "{incomplete_notice}"
        );

        // Waiting + not_added together is `waiting`, and both lists are filled.
        desk.write("Gizem/mektup.md", "Mehmet Özkan aradı.\n");
        let mixed = desk.all().add_new_files("s1").unwrap();
        assert_eq!(mixed.state(), AddedState::Waiting);
        assert_eq!(mixed.waiting, vec!["mektup.md"]);
        assert_eq!(mixed.not_added.len(), 1);
        assert_eq!(mixed.not_added[0].0, "dolu.md");
        assert!(mixed.pending.is_some());
        assert!(mixed.pending_version.is_some());
        let mixed_notice = mixed.to_string();
        assert!(
            mixed_notice.contains("waiting for your answers"),
            "{mixed_notice}"
        );
        assert!(
            mixed_notice.contains("could not be added"),
            "{mixed_notice}"
        );
        assert!(
            !mixed_notice.contains("no questions are open"),
            "{mixed_notice}"
        );
        assert!(!mixed_notice.contains("dolu.md"), "{mixed_notice}");
        assert!(!mixed_notice.contains("mektup.md"), "{mixed_notice}");
    }

    #[test]
    fn changed_original_is_only_reported_and_not_copied_again() {
        let desk = Desk::new();
        desk.ready("s1");
        let before = desk.text(&desk.work("alt/notlar.md"));
        desk.write("Gizem/alt/notlar.md", "Ayşe Yılmaz yeni satır.\n");

        let added = desk.all().add_new_files("s1").unwrap();
        assert_eq!(added.state(), AddedState::Ready);
        assert!(added.added.is_empty());
        assert!(added.waiting.is_empty());
        assert_eq!(added.changed_originals, vec!["alt/notlar.md"]);
        assert_eq!(desk.text(&desk.work("alt/notlar.md")), before);
    }

    #[test]
    fn a_stop_at_every_step_while_adding_finishes_cleanly() {
        let desk = Desk::new();
        let run_step = |step: usize| {
            files::remove(&desk.path("Gizem").join(RESULTS)).unwrap();
            files::remove(&desk.path("Gizem/notlar.md")).unwrap();
            files::remove(&desk.path("Gizem/alt/liste.md")).unwrap();
            files::remove(&desk.path("Gizem/alt/alt")).unwrap();
            files::remove(&desk.path("data/private/s1")).unwrap();
            desk.ready("s1");
            let person = desk.person();
            desk.write("Gizem/notlar.md", "Ayşe Yılmaz aradı.\n");
            desk.write("Gizem/alt/liste.md", "Mert Karataş aradı.\n");
            desk.write("Gizem/alt/alt/notlar.md", "Ayşe Yılmaz aradı.\n");

            let record_path = desk.path("data/private-vault/sessions/s1.json");
            let crashed = crash_at(step, || drop(desk.all().add_new_files("s1").unwrap()));
            if crashed {
                // `results` clears staging (so no second hard link remains) and treats any
                // file named in `placing` as ours, never as agent work or deletion.
                let results = desk.results().unwrap();
                assert!(
                    results.written.is_empty(),
                    "step {step}: {:?}",
                    results.written
                );
                assert!(
                    results.not_returned.is_empty(),
                    "step {step}: {:?}",
                    results.not_returned
                );
                assert!(
                    results.deleted.is_empty(),
                    "step {step}: {:?}",
                    results.deleted
                );
                desk.all()
                    .check_closing(&desk.path("Gizem"), &desk.path(&desk.work("")))
                    .unwrap();
                assert!(Record::read(&record_path, "s1").unwrap().placing.is_none());

                let next = desk.all().add_new_files("s1").unwrap();
                assert_eq!(next.state(), AddedState::Ready, "step {step}");
                assert!(
                    next.not_added.is_empty(),
                    "step {step}: {:?}",
                    next.not_added
                );
            }

            let record = Record::read(&record_path, "s1").unwrap();
            assert!(record.placing.is_none(), "step {step}");
            for (orig, copy) in [
                ("notlar.md", "notlar.md"),
                ("alt/liste.md", "alt/liste.md"),
                ("alt/alt/notlar.md", "alt/alt/notlar.md"),
            ] {
                assert!(record.originals.contains_key(orig), "step {step}: {orig}");
                let expected_hash = files::hash(&desk.path(&desk.work(copy))).unwrap();
                assert_eq!(
                    record.copy.get(copy).map(String::as_str),
                    Some(expected_hash.as_str()),
                    "step {step}: {copy}"
                );
            }
            let first = desk.text(&desk.work("notlar.md"));
            assert!(first.contains(&person), "step {step}: {first}");
            let second = desk.text(&desk.work("alt/liste.md"));
            assert!(second.contains("Kişi_"), "step {step}: {second}");
            assert!(!second.contains("Mert"), "step {step}: {second}");
            let third = desk.text(&desk.work("alt/alt/notlar.md"));
            assert!(third.contains(&person), "step {step}: {third}");
            assert!(desk.files("data/private-vault/staging").is_empty());

            let before = fs::read(&record_path).unwrap();
            let again = desk.all().add_new_files("s1").unwrap();
            assert_eq!(again.state(), AddedState::Ready);
            assert!(again.added.is_empty());
            assert_eq!(fs::read(&record_path).unwrap(), before, "step {step}");
            crashed
        };
        let steps = (0..).take_while(|step| run_step(*step)).count();
        assert!(steps >= 9, "expected multiple crash steps, got {steps}");
    }

    #[test]
    fn placing_settles_when_agent_changed_or_deleted_the_file_after_crash() {
        let desk = Desk::new();
        desk.ready("s1");
        desk.write("Gizem/notlar.md", "Ayşe Yılmaz aradı.\n");
        let record_path = desk.path("data/private-vault/sessions/s1.json");

        // Case 1: file was placed, then agent deleted it before `placing` settled.
        let mut record = Record::read(&record_path, "s1").unwrap();
        record.placing = Some(record::Placing {
            original: "notlar.md".to_owned(),
            original_hash: files::hash(&desk.path("Gizem/notlar.md")).unwrap(),
            copy: "notlar.md".to_owned(),
            copy_hash: "expected-masked-hash".to_owned(),
            rules: record.rules.clone(),
        });
        record.save(&record_path).unwrap();

        let results = desk.results().unwrap();
        assert!(results.deleted.is_empty(), "{:?}", results.deleted);
        let after = Record::read(&record_path, "s1").unwrap();
        assert!(after.placing.is_none());
        assert!(!after.originals.contains_key("notlar.md"));
        assert!(!after.copy.contains_key("notlar.md"));

        // Next call sees the original as new again and places it cleanly.
        let readded = desk.all().add_new_files("s1").unwrap();
        assert_eq!(readded.state(), AddedState::Ready);
        assert_eq!(readded.added, vec!["notlar.md"]);
        assert!(desk.path(&desk.work("notlar.md")).is_file());

        // Case 2: file was replaced or changed by the agent before `placing` settled.
        desk.write("Gizem/yeni.md", "Ayşe Yılmaz aradı.\n");
        desk.write(&desk.work("yeni.md"), "ajanın metni\n");
        let mut record = Record::read(&record_path, "s1").unwrap();
        record.placing = Some(record::Placing {
            original: "yeni.md".to_owned(),
            original_hash: files::hash(&desk.path("Gizem/yeni.md")).unwrap(),
            copy: "yeni.md".to_owned(),
            copy_hash: "different-masked-hash".to_owned(),
            rules: record.rules.clone(),
        });
        record.save(&record_path).unwrap();

        let next = desk.all().add_new_files("s1").unwrap();
        assert_eq!(next.state(), AddedState::Incomplete);
        assert!(next.added.is_empty());
        assert_eq!(next.not_added.len(), 1);
        assert_eq!(next.not_added[0].0, "yeni.md");
        assert_eq!(desk.text(&desk.work("yeni.md")), "ajanın metni\n");
        let after = Record::read(&record_path, "s1").unwrap();
        assert!(after.placing.is_none());
        assert!(!after.originals.contains_key("yeni.md"));
        assert!(!after.copy.contains_key("yeni.md"));
    }

    #[test]
    fn ordinary_sessions_are_untouched_by_added_file_check() {
        let desk = Desk::new();
        desk.write("plain/a.md", "hello\n");
        let start = crate::private_run::Start {
            run_id: "plain-run",
            data_dir: &desk.path("data"),
            project_root: &desk.path("plain"),
            provider: crate::adapter::ProviderId::CLAUDE,
            parent: None,
            trigger: None,
        };
        let place = crate::private_run::Place::enter(&start).unwrap();
        assert!(!place.is_private());
        assert!(place.added_notice().is_none());
        assert_eq!(desk.text("plain/a.md"), "hello\n");
    }

    #[test]
    fn staging_leftover_hard_link_is_cleared_before_closing_check() {
        let desk = Desk::new();
        desk.ready("s1");
        desk.write("Gizem/notlar.md", "Ayşe Yılmaz aradı.\n");
        let work_file = desk.path(&desk.work("notlar.md"));
        let staging_dir = desk.path("data/private-vault/staging/s1");
        fs::create_dir_all(&staging_dir).unwrap();
        desk.write(&desk.work("notlar.md"), "masked\n");
        fs::hard_link(&work_file, staging_dir.join("leftover")).unwrap();
        let record_path = desk.path("data/private-vault/sessions/s1.json");
        let mut record = Record::read(&record_path, "s1").unwrap();
        record.placing = Some(record::Placing {
            original: "notlar.md".to_owned(),
            original_hash: files::hash(&desk.path("Gizem/notlar.md")).unwrap(),
            copy: "notlar.md".to_owned(),
            copy_hash: files::hash(&work_file).unwrap(),
            rules: record.rules.clone(),
        });
        record.save(&record_path).unwrap();

        // Before clearing staging, closing check would refuse the hard link in `private-vault`.
        assert!(desk
            .all()
            .check_closing(&desk.path("Gizem"), &desk.path(&desk.work("")))
            .is_err());

        let added = desk.all().add_new_files("s1").unwrap();
        assert_eq!(added.state(), AddedState::Ready);
        assert!(desk
            .all()
            .check_closing(&desk.path("Gizem"), &desk.path(&desk.work("")))
            .is_ok());
        assert_eq!(desk.text(&desk.work("notlar.md")), "masked\n");
        assert!(Record::read(&record_path, "s1")
            .unwrap()
            .copy
            .contains_key("notlar.md"));
    }

    #[test]
    fn a_record_with_the_state_of_an_old_batch_opens_and_loses_it() {
        let desk = Desk::new();
        desk.ready("s1");
        let record_path = desk.path("data/private-vault/sessions/s1.json");
        let mut raw: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        raw["adding"] = serde_json::json!({"committed": false, "files": [{"ino": 7}]});
        fs::write(&record_path, serde_json::to_vec(&raw).unwrap()).unwrap();

        desk.write("Gizem/a.md", "not\n");
        assert_eq!(desk.all().add_new_files("s1").unwrap().added, ["a.md"]);
        let after = fs::read_to_string(&record_path).unwrap();
        assert!(!after.contains("adding"), "{after}");
    }

    #[test]
    fn an_error_with_one_file_keeps_the_others_and_names_both() {
        use std::os::unix::fs::PermissionsExt;
        let desk = Desk::new();
        desk.write("Gizem/orta/eski.md", "not\n");
        desk.ready("s1");
        // The folder of the second file in the copy takes no new file.
        let closed = desk.path(&desk.work("orta"));
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o500)).unwrap();
        for name in ["a.md", "orta/b.md", "z.md"] {
            desk.write(&format!("Gizem/{name}"), "not\n");
        }

        let partly = desk.all().add_new_files("s1").unwrap();
        assert_eq!(partly.added, ["a.md", "z.md"]);
        assert_eq!(partly.not_added.len(), 1);
        assert_eq!(partly.not_added[0].0, "orta/b.md");
        assert_eq!(partly.state(), AddedState::Incomplete);
        let notice = partly.to_string();
        assert!(notice.contains("2 new files added"), "{notice}");
        assert!(notice.contains("1 new file could not be added"), "{notice}");

        // Without a change of the file it comes in as soon as the place is free.
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
        let then = desk.all().add_new_files("s1").unwrap();
        assert_eq!(then.added, ["orta/b.md"]);
        assert_eq!(then.state(), AddedState::Ready);
    }

    #[test]
    fn failed_new_file_is_remembered_until_content_changes_or_it_is_deleted() {
        let desk = Desk::new();
        desk.ready("s1");
        let record_path = desk.path("data/private-vault/sessions/s1.json");

        // Old records without `not_added` still open cleanly.
        let mut raw: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        raw.as_object_mut().unwrap().remove("not_added");
        fs::write(&record_path, serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(Record::read(&record_path, "s1")
            .unwrap()
            .not_added
            .is_empty());

        // Collide so the file cannot be added.
        desk.write(&desk.work("cakisan.md"), "ajanın dosyası\n");
        desk.write("Gizem/cakisan.md", "ilk içerik\n");
        let first = desk.all().add_new_files("s1").unwrap();
        assert_eq!(first.state(), AddedState::Incomplete);
        assert!(first.should_notify());
        assert_eq!(first.not_added.len(), 1);
        assert!(Record::read(&record_path, "s1")
            .unwrap()
            .not_added
            .contains_key("cakisan.md"));

        // Even after removing the collision in `work`, the same content is not masked again
        // and the chat notice is not repeated.
        fs::remove_file(desk.path(&desk.work("cakisan.md"))).unwrap();
        let before = fs::read(&record_path).unwrap();
        let second = desk.all().add_new_files("s1").unwrap();
        assert_eq!(second.state(), AddedState::Incomplete);
        assert!(!second.should_notify());
        assert_eq!(second.not_added.len(), 1);
        assert!(!desk.path(&desk.work("cakisan.md")).exists());
        assert_eq!(fs::read(&record_path).unwrap(), before);

        // Changing the content retries it and adds it, clearing the remembered failure.
        let person = desk.person();
        desk.write("Gizem/cakisan.md", "Ayşe Yılmaz aradı.\n");
        let third = desk.all().add_new_files("s1").unwrap();
        assert_eq!(third.state(), AddedState::Ready);
        assert_eq!(third.added, vec!["cakisan.md"]);
        assert!(third.not_added.is_empty());
        assert!(desk.text(&desk.work("cakisan.md")).contains(&person));
        assert!(Record::read(&record_path, "s1")
            .unwrap()
            .not_added
            .is_empty());

        // Deleting a remembered failing file from the real folder removes its entry.
        desk.write(&desk.work("sil.md"), "ajanın dosyası\n");
        desk.write("Gizem/sil.md", "kendi içeriğim\n");
        let failed = desk.all().add_new_files("s1").unwrap();
        assert_eq!(failed.state(), AddedState::Incomplete);
        assert!(Record::read(&record_path, "s1")
            .unwrap()
            .not_added
            .contains_key("sil.md"));
        fs::remove_file(desk.path("Gizem/sil.md")).unwrap();
        let pruned = desk.all().add_new_files("s1").unwrap();
        assert_eq!(pruned.state(), AddedState::Ready);
        assert!(pruned.not_added.is_empty());
        assert!(Record::read(&record_path, "s1")
            .unwrap()
            .not_added
            .is_empty());

        // An unreadable file has no hash, so it is not remembered and is retried next turn.
        desk.write("Gizem/kapali.md", "Ayşe Yılmaz aradı.\n");
        fs::set_permissions(
            desk.path("Gizem/kapali.md"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let unreadable = desk.all().add_new_files("s1").unwrap();
        assert_eq!(unreadable.state(), AddedState::Incomplete);
        assert!(unreadable.should_notify());
        assert!(!Record::read(&record_path, "s1")
            .unwrap()
            .not_added
            .contains_key("kapali.md"));
        fs::set_permissions(
            desk.path("Gizem/kapali.md"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let retried = desk.all().add_new_files("s1").unwrap();
        assert_eq!(retried.state(), AddedState::Ready);
        assert_eq!(retried.added, vec!["kapali.md"]);
    }
}
