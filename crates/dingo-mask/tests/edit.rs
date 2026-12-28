//! Files of the copy that the user changes by hand. All names are invented.

mod common;

use common::{Desk, KEY};
use dingo_mask::chat::{self, Edit};
use dingo_mask::{mask, Error, Existing, Key, KeySource, Rules, Vault};

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Firma" = "company"
"Sicil" = { kind = "Sicil" }
"Yetkili" = "person"
"#;

/// `Öz` is a company and a person, so it has two pseudonyms.
const TABLE: &str = "Firma;Sicil;Yetkili\n\
    LG;42;Ayşe Karaduman\n\
    HP;1250;Kaan Uslu\n\
    Öz;60017;Öz\n";

struct Work {
    desk: Desk,
    lg: String,
    hp: String,
    s42: String,
    s1250: String,
    firm: String,
    person: String,
    ayse: String,
}

impl Work {
    fn new() -> Self {
        let desk = Desk::in_process(RULES);
        desk.write("real/a.csv", TABLE);
        let [real, masked] = ["real", "masked"].map(|folder| desk.path(folder));
        let mut vault = open(&desk);
        mask(&real, &masked, &rules(), &mut vault, Existing::Refuse).unwrap();
        let copy = desk.text("masked/a.csv");
        let cell = |row: usize, column: usize| {
            let line = copy.lines().nth(row).unwrap();
            line.split(';').nth(column).unwrap().to_owned()
        };
        let work = Self {
            lg: cell(1, 0),
            hp: cell(2, 0),
            s42: cell(1, 1),
            s1250: cell(2, 1),
            firm: cell(3, 0),
            person: cell(3, 2),
            ayse: cell(1, 2),
            desk,
        };
        for (code, label) in [
            (&work.lg, "Firma_"),
            (&work.hp, "Firma_"),
            (&work.s42, "Sicil_"),
            (&work.s1250, "Sicil_"),
            (&work.firm, "Firma_"),
            (&work.person, "Kişi_"),
        ] {
            assert!(code.starts_with(label), "{code}");
        }
        work
    }

    fn shown(&self, copy: &str) -> String {
        chat::unmask(copy, &open(&self.desk)).text
    }

    fn try_edit(&self, copy: &str, text: &str) -> Result<String, Error> {
        let edit = Edit {
            copy,
            names_shown: true,
            text,
        };
        let done = chat::mask_edit(&edit, &rules(), &mut open(&self.desk))?.text;
        assert_eq!(self.shown(&done), text, "the user lost something");
        Ok(done)
    }

    fn edit(&self, copy: &str, text: &str) -> String {
        self.try_edit(copy, text)
            .unwrap_or_else(|err| panic!("{text}: {err}"))
    }

    fn lines_unclear(&self, copy: &str, text: &str) -> Vec<usize> {
        match self.try_edit(copy, text) {
            Err(Error::Unclear(lines)) => lines,
            other => panic!("{text}: {other:?}"),
        }
    }
}

fn rules() -> Rules {
    Rules::parse(RULES).unwrap()
}

fn open(desk: &Desk) -> Vault {
    let keys = KeySource::Given(Key::from_hex(KEY).unwrap());
    Vault::open_to_write(&desk.path("safe/vault"), &keys).unwrap()
}

#[test]
fn short_values_stay_hidden_when_something_else_changes() {
    let work = Work::new();
    let Work {
        lg, hp, s42, s1250, ..
    } = &work;
    let copy = format!("# Plan\n{lg}'nin no: {s42}\n{hp} / {s1250}\nson\n");
    let shown = work.shown(&copy);
    assert_eq!(shown, "# Plan\nLG'nin no: 42\nHP / 1250\nson\n");
    assert_eq!(work.edit(&copy, &shown), copy);
    let text = shown
        .replace("# Plan", "# Yeni plan")
        .replace("son", "bitti");
    let wanted = copy
        .replace("# Plan", "# Yeni plan")
        .replace("son", "bitti");
    assert_eq!(work.edit(&copy, &text), wanted);
    // On the same lines.
    let text = "# Plan\nBugün LG'nin yeni no: 42!\nHP / 1250 / tamam\nson\n";
    let wanted = format!("# Plan\nBugün {lg}'nin yeni no: {s42}!\n{hp} / {s1250} / tamam\nson\n");
    assert_eq!(work.edit(&copy, text), wanted);
}

#[test]
fn moved_and_copied_values_keep_their_pseudonyms() {
    let work = Work::new();
    let Work {
        lg, hp, s42, s1250, ..
    } = &work;
    let copy = format!("{lg} {s42}\nara\n{hp} {s1250}\n");
    let text = "HP 1250\nara\n1250 ve 42, LG; HP\nLG 42\nLG 42\n";
    let wanted =
        format!("{hp} {s1250}\nara\n{s1250} ve {s42}, {lg}; {hp}\n{lg} {s42}\n{lg} {s42}\n");
    assert_eq!(work.edit(&copy, text), wanted);
}

#[test]
fn a_value_that_touches_a_word_stays_hidden() {
    let work = Work::new();
    let (hp, s1250) = (&work.hp, &work.s1250);
    let copy = format!("{hp}ler geldi, {s1250}\n");
    assert_eq!(work.shown(&copy), "HPler geldi, 1250\n");
    let text = "Dün geldi: HPler, 1250\n";
    let wanted = format!("Dün geldi: {hp}ler, {s1250}\n");
    assert_eq!(work.edit(&copy, text), wanted);
    // Another digit after `Firma_072` would make it somebody else, so the whole word is hidden.
    let done = work.edit(&copy, "HPler geldi, 1250 ve HP3\n");
    assert!(!done.contains("HP") && !done.contains("1250"), "{done}");
    // A number that the user changes is a new one.
    let done = work.edit(&copy, "HPler geldi, 1260\n");
    assert_eq!(done, format!("{hp}ler geldi, 1260\n"));
}

#[test]
fn a_value_without_a_name_of_its_own_stays_hidden_too() {
    let work = Work::new();
    work.desk.write("real/b.csv", "Alan;Not\nyok;+\n");
    let [real, masked] = ["real", "again"].map(|folder| work.desk.path(folder));
    let mut vault = open(&work.desk);
    mask(&real, &masked, &rules(), &mut vault, Existing::Refuse).unwrap();
    drop(vault);
    let table = work.desk.text("again/b.csv");
    let (none, plus) = table.lines().nth(1).unwrap().split_once(';').unwrap();
    let copy = format!("Sonuç: {none}\nRh: {plus}\n");
    assert_eq!(work.shown(&copy), "Sonuç: yok\nRh: +\n");
    let text = "Rh: + (yeni)\nSonuç: yok\n";
    let wanted = format!("Rh: {plus} (yeni)\nSonuç: {none}\n");
    assert_eq!(work.edit(&copy, text), wanted);
}

#[test]
fn a_number_that_is_also_open_is_refused() {
    let work = Work::new();
    let s42 = &work.s42;
    let copy = format!("bir\nSicil: {s42}\nara\nSayfa: 42\nson\n");
    // The text as it was stays the copy as it was.
    let unchanged = work.shown(&copy);
    assert_eq!(unchanged, "bir\nSicil: 42\nara\nSayfa: 42\nson\n");
    assert_eq!(work.edit(&copy, &unchanged), copy);
    // The file has 42 hidden and open, so its text alone cannot say which one is meant.
    for text in [
        "Sicil: 42\nbir\nSicil: 42 tamam\nara\nSayfa: 42\nson\n",
        "bir\nSicil: 42\nara, yeni\nSayfa: 42\nson, yeni\n",
        "bir\nara\nSayfa: 42\nson\n",
        "bir\nSicil no: 42\nara\nSayfa yok\nson\n",
        "Sayfa: 42\nbir\nSicil: 42\nara\nson\n",
    ] {
        assert!(
            matches!(work.try_edit(&copy, text), Err(Error::Unclear(_))),
            "{text}"
        );
    }
    assert_eq!(work.lines_unclear(&copy, "42\n\n42 adet\n"), [1, 3]);

    let err = work.try_edit(&copy, "bir\n42 Karaduman\n").unwrap_err();
    let said = format!("{err} {err:?}");
    assert!(said.contains("Line 2 has"), "{said}");
    assert!(
        !said.contains("42") && !said.contains("Karaduman"),
        "{said}"
    );
}

/// Deletes the open number, or a column, and leaves the hidden one in a line that looks like an
/// open one.
#[test]
fn what_is_left_of_a_line_is_never_taken_for_the_open_number() {
    let work = Work::new();
    for (code, number) in [(&work.s42, "42"), (&work.s1250, "1250")] {
        for (copy, text) in [
            // In one line.
            ("Sayfa # @\nson\n", "Sayfa #\nson\n"),
            ("Sayfa #, sicil @\nson\n", "Sayfa #\nson\n"),
            ("| Not | # | @ |\nson\n", "| Not | # |\nson\n"),
            ("| Not | @ | # |\nson\n", "| Not | # |\nson\n"),
            ("# @\n", "#\n"),
            // It becomes the same as an open line.
            ("Not #\nara\nNot x @\nson\n", "Not #\nara\nNot #\nson\n"),
            ("Not #\nara\nNot x @\nson\n", "ara\nNot #\nson\n"),
            ("Not #\nNot x @\nson\n", "Not #\nson\n"),
            ("Not #\nNot x @\n", "Not #\nNot #\n"),
            ("Not #\nNot x @", "Not #"),
            ("K\nNot #\nS\nK\nNot x @\nS\n", "K\nNot #\nS\nK\nNot #\nS\n"),
            ("K\nNot #\nS\nK\nNot x @\nS\n", "K\nNot #\nS\n"),
            // It gets the words of an open line.
            ("Sayfa #\nara\n@\n", "Sayfa #\nara\nSayfa #\n"),
            ("Sayfa #\nara\n@\n", "Sayfa # / 9\nara\nSayfa # / 8\n"),
        ] {
            let copy = copy.replace('#', number).replace('@', code);
            let text = text.replace('#', number);
            match work.try_edit(&copy, &text) {
                Err(Error::Unclear(_)) => {}
                other => panic!("{copy}\n{text}\n{other:?}"),
            }
        }
    }
}

/// The open line can be gone and the hidden one joined to the lines after it.
#[test]
fn deleting_line_ends_or_several_lines_never_opens_a_hidden_number() {
    let work = Work::new();
    let s42 = &work.s42;
    let copy = format!("Not 42.Son\nNot x {s42}\n.Son\n");
    assert_eq!(work.shown(&copy), "Not 42.Son\nNot x 42\n.Son\n");
    assert_eq!(work.lines_unclear(&copy, "Not 42.Son\n"), [1]);
    // More than one line between them goes too.
    let copy = format!("Not 42.Son\nNot x {s42}\nara\nbitti\n.Son\n");
    assert_eq!(work.lines_unclear(&copy, "Not 42.Son\n"), [1]);
    // Only the line end between the hidden line and the next one is deleted.
    let copy = format!("Not 42.Son\nNot x {s42}\n.Son\n");
    assert_eq!(work.lines_unclear(&copy, "Not x 42.Son\n"), [1]);
    // A hidden value with one pseudonym stays hidden on its own.
    let copy = format!("Not x {s42}\n.Son\n");
    assert_eq!(work.shown(&copy), "Not x 42\n.Son\n");
    assert_eq!(work.edit(&copy, "Not 42.Son\n"), format!("Not {s42}.Son\n"));
}

#[test]
fn a_name_with_two_pseudonyms_is_refused() {
    let work = Work::new();
    let (firm, person) = (&work.firm, &work.person);
    let copy = format!("Firma: {firm}\nYetkili: {person}\n");
    for text in [
        "Yetkili: Öz\nnot\nFirma: Öz\nFirma: Öz, yeni\n",
        "Firma: Öz\nÖz aradı\n",
    ] {
        assert!(
            matches!(work.try_edit(&copy, text), Err(Error::Unclear(_))),
            "{text}"
        );
    }
}

#[test]
fn equal_lines_with_a_number_hidden_and_open_are_refused() {
    let work = Work::new();
    let s42 = &work.s42;
    let copy = format!("Sicil\n{s42}\nSayfa\n42\nson\n");
    let text = "Not\nSicil\n42\nSayfa\n42\nson\n";
    assert_eq!(work.lines_unclear(&copy, text), [3, 5]);
    // Each of the two can be what is left of the first line.
    let copy = format!("Sicil: {s42}\n\n42\nson\n");
    let text = "Sicil: yok\n42\n\n42\nson\n";
    assert_eq!(work.lines_unclear(&copy, text), [2, 4]);
    // One of the two is gone, and nothing says which.
    let copy = format!("bir\n{s42}\n42\niki\n");
    assert_eq!(work.lines_unclear(&copy, "bir\n42\niki\n"), [2]);
}

#[test]
fn a_name_that_is_also_open_keeps_its_one_pseudonym() {
    let work = Work::new();
    let lg = &work.lg;
    let copy = format!("LG geldi\n{lg} aranacak\n");
    let text = "LG geldi\nLG yarın aranacak\nson\n";
    let wanted = format!("{lg} geldi\n{lg} yarın aranacak\nson\n");
    assert_eq!(work.edit(&copy, text), wanted);
}

#[test]
fn a_short_value_from_another_file_is_hidden() {
    let work = Work::new();
    let (lg, s1250) = (&work.lg, &work.s1250);
    let text = "plan\nLG için 1250, 12.05.2024 ve 3 kişi\n";
    let wanted = format!("plan\n{lg} için {s1250}, 12.05.2024 ve 3 kişi\n");
    assert_eq!(work.edit("plan\n", text), wanted);
    // It is a company and a person.
    assert_eq!(work.lines_unclear("plan\n", "plan\nÖz\n"), [2]);
    // What the agent already reads in this file stays as it is.
    let copy = "LG ve 42 adet\n";
    assert_eq!(
        work.edit(copy, "LG ve 42 adet, LG\n"),
        "LG ve 42 adet, LG\n"
    );
}

#[test]
fn a_message_keeps_its_own_limits() {
    let work = Work::new();
    let mut vault = open(&work.desk);
    let masked = chat::mask("LG, HP, 42 ve 1250", &rules(), &mut vault).unwrap();
    assert_eq!(masked.text, "LG, HP, 42 ve 1250");
}

#[test]
fn long_names_and_line_ends_work_as_before() {
    let work = Work::new();
    let (ayse, lg) = (&work.ayse, &work.lg);
    let copy = format!("{ayse}\r\n{lg}\r\n");
    let text = "Ayşe Karaduman'a sor\nLG\nayşe karaduman\n";
    let done = work.edit(&copy, text);
    assert!(done.starts_with(&format!("{ayse}'a sor\n{lg}\n")), "{done}");
    assert!(!done.to_lowercase().contains("karaduman"), "{done}");
    assert_eq!(work.edit("", "a\n"), "a\n");
}

#[test]
fn pseudonyms_that_the_user_sees_stay_what_they_are() {
    let work = Work::new();
    let (lg, s42) = (&work.lg, &work.s42);
    let copy = format!("{lg}ye {s42}\nKişi_99999\n");
    let mut vault = open(&work.desk);
    let mut edit = |text: &str| {
        let edit = Edit {
            copy: &copy,
            names_shown: false,
            text,
        };
        chat::mask_edit(&edit, &rules(), &mut vault).unwrap().text
    };
    let text = format!("Kişi_99999\n{s42}, {lg}ye\n");
    assert_eq!(edit(&text), text);
    assert_eq!(edit(&format!("{copy}HP\n")), format!("{copy}{}\n", work.hp));
    drop(vault);
    // With the names on the screen only the unknown one is seen, and it stays.
    let done = work.edit(&copy, "LGye 42\nyeni Kişi_99999\n");
    assert_eq!(done, format!("{lg}ye {s42}\nyeni Kişi_99999\n"));
}

/// Every order of the words of a file, with each word up to twice.
#[test]
fn no_shuffle_shows_a_hidden_value() {
    let work = Work::new();
    let hidden = [&work.lg, &work.hp, &work.s1250, &work.s42].map(String::as_str);
    let copy = format!(
        "a {} b\n{}, {}\nc ({})\n",
        hidden[0], hidden[1], hidden[2], hidden[3]
    );
    let words = ["LG", "HP", "1250", "42", "yeni", "a"];
    let signs = [" ", "\n", ", ", "-", "'e "];
    let mut state = 7_usize;
    let mut next = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % below
    };
    let mut vault = open(&work.desk);
    for _ in 0..common::cases(60) {
        let mut text = String::new();
        for _ in 0..8 {
            text.push_str(words[next(words.len())]);
            text.push_str(signs[next(signs.len())]);
        }
        let edit = Edit {
            copy: &copy,
            names_shown: true,
            text: &text,
        };
        let done = chat::mask_edit(&edit, &rules(), &mut vault).unwrap().text;
        assert_eq!(chat::unmask(&done, &vault).text, text);
        let mut rest = done.clone();
        for code in hidden {
            rest = rest.replace(code, "");
        }
        // Something longer, such as a phone number, can take several of them.
        let is_open = |word: &&str| ["LG", "HP", "1250", "42"].contains(word);
        let open = rest
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(is_open);
        assert_eq!(open, None, "{text}\n{done}");
    }
}

/// Words and lines go and new words come. The test knows which numbers were hidden.
#[test]
fn no_deletion_shows_a_hidden_number() {
    let work = Work::new();
    let mut state = 11_usize;
    let mut next = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % below
    };
    let mut vault = open(&work.desk);
    let write = |lines: &[Vec<&str>], hidden: &str| {
        let lines = lines.iter().map(|line| line.join(" "));
        let text = lines.collect::<Vec<_>>().join("\n");
        text.replace('@', hidden).replace('#', "42")
    };
    let (mut open_kept, mut refused) = (0, 0);
    let cases = common::cases(200);
    for _ in 0..cases {
        let words = ["@", "#", "a", "b", "|"];
        let mut lines: Vec<Vec<&str>> = Vec::new();
        for _ in 0..2 + next(5) {
            lines.push((0..1 + next(4)).map(|_| words[next(words.len())]).collect());
        }
        let copy = write(&lines, &work.s42);
        for _ in 0..1 + next(3) {
            let at = next(lines.len());
            match next(4) {
                0 if lines.len() > 1 => drop(lines.remove(at)),
                1 => lines[at].push("yeni"),
                _ if lines[at].len() > 1 => {
                    let word = next(lines[at].len());
                    lines[at].remove(word);
                }
                _ => {}
            }
        }
        let text = write(&lines, "42");
        let edit = Edit {
            copy: &copy,
            names_shown: true,
            text: &text,
        };
        let done = match chat::mask_edit(&edit, &rules(), &mut vault) {
            Ok(done) => done.text,
            Err(Error::Unclear(_)) => {
                refused += 1;
                continue;
            }
            Err(other) => panic!("{other}"),
        };
        let wanted: Vec<_> = lines.iter().flatten().copied().collect();
        let got: Vec<_> = done.split([' ', '\n']).collect();
        assert_eq!(got.len(), wanted.len(), "{copy}\n\n{text}\n\n{done}");
        assert_eq!(
            chat::unmask(&done, &vault).text,
            text,
            "{copy}\n\n{text}\n\n{done}"
        );
        for (word, now) in wanted.iter().zip(got) {
            assert!(*word != "@" || now != "42", "{copy}\n\n{text}\n\n{done}");
            open_kept += usize::from(*word == "#" && now == "42");
        }
    }
    // It must not pass because everything is refused.
    assert!(open_kept > 0 && refused < cases, "{open_kept} {refused}");
}
