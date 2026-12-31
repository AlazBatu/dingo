//! Whose name it is: random tables of people and companies that share their words, every way to
//! write each of them, and a small reference that says who can be meant. All names are invented.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::Desk;

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"Not" = "text"
"#;

/// Numbers that are the same in every run.
struct Random(u64);

impl Random {
    fn below(&mut self, most: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % most
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    /// `count` different words.
    fn words(&mut self, from: &[&'static str], count: usize) -> Vec<&'static str> {
        let mut words = Vec::new();
        while words.len() < count {
            let word = self.pick(from);
            if !words.contains(&word) {
                words.push(word);
            }
        }
        words
    }

    fn shuffle<T>(&mut self, all: &mut [T]) {
        for at in (1..all.len()).rev() {
            all.swap(at, self.below(at + 1));
        }
    }
}

/// Somebody in a table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Name {
    Person(Vec<&'static str>),
    /// The words, and the kind of its ending if it has one.
    Company(Vec<&'static str>, Option<Kind>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Joint,
    Limited,
}

impl Kind {
    fn endings(self) -> [&'static str; 2] {
        match self {
            Self::Joint => ["A.Ş.", "San. ve Tic. A.Ş."],
            Self::Limited => ["Ltd. Şti.", "Limited Şirketi"],
        }
    }
}

impl Name {
    fn full(&self) -> String {
        match self {
            Self::Person(words) | Self::Company(words, None) => words.join(" "),
            Self::Company(words, Some(kind)) => {
                format!("{} {}", words.join(" "), kind.endings()[0])
            }
        }
    }
}

/// Something that a text can say: its words, `C.` for an initial, and the ending of a company.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Written {
    text: String,
    words: Vec<String>,
    kind: Option<Kind>,
    /// Whether the words stand there as they do in a table.
    is_plain: bool,
}

impl Written {
    fn new(words: &[String]) -> Self {
        Self {
            text: words.join(" "),
            words: words.to_vec(),
            kind: None,
            is_plain: true,
        }
    }

    /// Whether it is one name alone, or nothing but the first names of somebody.
    fn is_alone(&self, names: &[Name]) -> bool {
        let is_first = |name: &Name| match name {
            Name::Person(words) => self.words == words[..words.len() - 1],
            Name::Company(..) => false,
        };
        self.kind.is_none() && (self.words.len() == 1 || names.iter().any(is_first))
    }
}

/// Every way to write `name` that the engine knows.
fn ways(name: &Name) -> Vec<Written> {
    let own = |words: &[&str]| {
        words
            .iter()
            .map(|word| word.to_string())
            .collect::<Vec<_>>()
    };
    let mut all = Vec::new();
    match name {
        Name::Company(words, own_kind) => {
            let words = own(words);
            all.push(Written::new(&words));
            // The other kind is another company.
            for kind in [Kind::Joint, Kind::Limited] {
                if own_kind.is_none() {
                    break;
                }
                for ending in kind.endings() {
                    all.push(Written {
                        text: format!("{} {ending}", words.join(" ")),
                        kind: Some(kind),
                        ..Written::new(&words)
                    });
                }
            }
        }
        Name::Person(words) => {
            let words = own(words);
            let (last, firsts) = words.split_last().unwrap();
            let short = |word: &String| format!("{}.", word.chars().next().unwrap());
            // Each first name is there in full, with its first letter, or not at all.
            for choice in 0..3_usize.pow(firsts.len() as u32) {
                let how = |at: usize| choice / 3_usize.pow(at as u32) % 3;
                let given = firsts
                    .iter()
                    .enumerate()
                    .filter_map(|(at, first)| match how(at) {
                        0 => Some(first.clone()),
                        1 => Some(short(first)),
                        _ => None,
                    });
                let given: Vec<_> = given.collect();
                let last = std::slice::from_ref(last);
                all.push(Written::new(&[&given[..], last].concat()));
                all.push(Written::new(&[last, &given[..]].concat()));
                all.push(Written::new(&given));
                if !given.is_empty() {
                    all.push(Written {
                        text: format!("{}, {}", last[0].to_uppercase(), given.join(" ")),
                        is_plain: false,
                        ..Written::new(&[last, &given[..]].concat())
                    });
                }
            }
        }
    }
    let capitals: Vec<_> = all
        .iter()
        .map(|one| Written {
            // All words here have the same capitals in Turkish and in English.
            text: one.text.to_uppercase(),
            ..one.clone()
        })
        .collect();
    all.extend(capitals);
    all.retain(|one| !one.words.iter().all(|word| word.ends_with('.')));
    // `C. Kaya` is not known for `Ahmet Can Kaya`.
    all.retain(|one| matches!(name, Name::Company(..)) || can_mean(one, name));
    all
}

/// Whether `written` can mean `name`. The engine builds all forms of a name and looks for them;
/// this takes a form apart instead.
fn can_mean(written: &Written, name: &Name) -> bool {
    match name {
        Name::Company(words, kind) => {
            written.words == *words && (written.kind.is_none() || written.kind == *kind)
        }
        Name::Person(_) if written.kind.is_some() => false,
        Name::Person(words) => {
            let (last, firsts) = words.split_last().unwrap();
            let said: Vec<&str> = written.words.iter().map(String::as_str).collect();
            let is_short = |word: &str| word.ends_with('.');
            let is = |said: &str, first: &str| {
                said == first || is_short(said) && first.starts_with(said.trim_end_matches('.'))
            };
            // The last name stands on one side, and what is left has to be the first names.
            let rest_fits = |rest: &[&str], is_after: bool| {
                let all = rest.len() == firsts.len()
                    && rest.iter().zip(firsts).all(|(said, first)| is(said, first));
                // After the last name nobody writes `Kaya Ahmet C.`
                let mixed = rest.iter().any(|said| is_short(said))
                    && !rest.iter().all(|said| is_short(said));
                let one = rest.len() == 1
                    && (firsts.contains(&rest[0]) || is_short(rest[0]) && is(rest[0], firsts[0]));
                all && !(is_after && mixed) || one
            };
            let first_and_last_initial = said
                .last()
                .is_some_and(|one| is_short(one) && is(one, last))
                && (said[..said.len() - 1] == *firsts || said.len() == 2 && said[0] == firsts[0]);
            let alone =
                said == [*last] || said == *firsts || said.len() == 1 && firsts.contains(&said[0]);
            alone
                || first_and_last_initial
                || said.last() == Some(last) && rest_fits(&said[..said.len() - 1], false)
                || said.first() == Some(last) && rest_fits(&said[1..], true)
        }
    }
}

/// Whether nobody can tell its initials from a legal ending: `Aras A. S.` is `Aras A.Ş.` as well.
fn looks_like_a_company(written: &Written) -> bool {
    written.words.ends_with(&["A.".to_owned(), "S.".to_owned()])
}

fn is_whole(written: &Written, name: &Name) -> bool {
    match name {
        Name::Person(words) => written.kind.is_none() && written.words == *words,
        Name::Company(words, kind) => written.words == *words && written.kind == *kind,
    }
}

/// The one pseudonym in `text` between `before` and `after`, or nothing when the text is open.
fn hidden<'a>(text: &'a str, before: &str, after: &str) -> Option<&'a str> {
    let one = text.strip_prefix(before)?.strip_suffix(after)?;
    // The point of `Kaya A.` stays outside.
    let one = one.strip_suffix('.').unwrap_or(one);
    let (label, digits) = one.split_once('_')?;
    let fits = label.chars().all(char::is_alphabetic)
        && digits.starts_with(|c: char| c.is_ascii_digit())
        && digits.chars().all(|c| c.is_ascii_digit() || c == 'v');
    fits.then_some(one)
}

/// `Kişi_014` for `KişiKısa_014v2`.
fn owner(pseudonym: &str) -> String {
    let (label, digits) = pseudonym.split_once('_').unwrap();
    let digits = digits.split('v').next().unwrap();
    let label = ["Soyad", "Ad", "Kısa"]
        .iter()
        .find_map(|part| label.strip_suffix(part))
        .unwrap_or(label);
    format!("{label}_{digits}")
}

fn random_names(random: &mut Random) -> Vec<Name> {
    // Few words, so that most forms fit several names. Some of them are also ordinary words.
    let words = [
        "Ahmet", "Demet", "Kaya", "Selen", "Ozan", "Tuna", "Yaman", "Aras", "Bora",
    ];
    let words = random.words(&words, 5);
    let mut names = BTreeSet::new();
    for _ in 0..4 + random.below(4) {
        let count = 2 + random.below(2);
        names.insert(Name::Person(random.words(&words, count)));
    }
    for _ in 0..2 + random.below(4) {
        let count = 1 + random.below(2);
        let kind = random.pick(&[Some(Kind::Joint), Some(Kind::Limited), None]);
        names.insert(Name::Company(random.words(&words, count), kind));
    }
    let all = names.clone();
    // Without an ending it is a short form of the one that has one, and no company of its own.
    names.retain(|name| match name {
        Name::Company(words, None) => ![Kind::Joint, Kind::Limited]
            .iter()
            .any(|kind| all.contains(&Name::Company(words.clone(), Some(*kind)))),
        _ => true,
    });
    let mut names: Vec<_> = names.into_iter().collect();
    random.shuffle(&mut names);
    names
}

/// The pseudonym of each name, as the tables have it.
fn write_tables(desk: &Desk, names: &[Name]) {
    let list = |heading: &str, of_people: bool| {
        let fits = |name: &&Name| matches!(name, Name::Person(_)) == of_people;
        let rows = names.iter().filter(fits).map(|name| name.full() + "\n");
        format!("{heading}\n{}", rows.collect::<String>())
    };
    desk.write("real/kisiler.csv", list("Yetkili", true));
    desk.write("real/firmalar.csv", list("Müşteri", false));
}

fn owners(desk: &Desk, names: &[Name]) -> BTreeMap<String, Name> {
    let mut owners = BTreeMap::new();
    for (file, of_people) in [("kisiler", true), ("firmalar", false)] {
        let table = desk.text(&format!("masked/{file}.csv"));
        let fits = |name: &&Name| matches!(name, Name::Person(_)) == of_people;
        for (row, name) in table.lines().skip(1).zip(names.iter().filter(fits)) {
            let label = if of_people { "Kişi_" } else { "Firma_" };
            assert!(row.starts_with(label), "{name:?} in its column: {row}");
            let other = owners.insert(owner(row), name.clone());
            assert_eq!(other, None, "{name:?} shares {row}");
        }
    }
    owners
}

/// Goes through the tables in several threads.
fn for_each_table(count: usize, check: impl Fn(u64) + Sync) {
    let threads = 4;
    let count = common::cases(count) as u64;
    std::thread::scope(|scope| {
        for first in 0..threads {
            let check = &check;
            scope.spawn(move || (first as u64..count).step_by(threads).for_each(check));
        }
    });
}

#[test]
fn a_form_that_fits_several_names_is_given_to_none_of_them() {
    let seen = std::sync::Mutex::new([0; 4]);
    for_each_table(12, |table| {
        let mut random = Random(0x9e37_79b9_7f4a_7c15 ^ ((table + 1) * 7919));
        let names = random_names(&mut random);
        let desk = Desk::in_process(RULES);
        write_tables(&desk, &names);
        let forms: BTreeSet<Written> = names.iter().flat_map(ways).collect();
        let forms: Vec<_> = forms.into_iter().collect();
        // A file of its own for each, so that no full name is close to another form.
        for (at, form) in forms.iter().enumerate() {
            desk.write(
                &format!("real/{at}.txt"),
                format!("Bugün {} geldi.", form.text),
            );
        }
        let report = desk.there_and_back();
        let owners = owners(&desk, &names);
        for (at, form) in forms.iter().enumerate() {
            let masked = desk.text(&format!("masked/{at}.txt"));
            let about = format!("{form:?} is {masked} in {names:?}");
            let fits: Vec<_> = names.iter().filter(|name| can_mean(form, name)).collect();
            let whole: Vec<_> = names.iter().filter(|name| is_whole(form, name)).collect();
            let Some(one) = hidden(&masked, "Bugün ", " geldi.") else {
                // `Selen Ozan` can be two companies.
                let is_open =
                    |word: &str| !word.contains('_') && !["Bugün", "geldi."].contains(&word);
                if !masked.split(' ').any(is_open) {
                    continue;
                }
                // One name alone can be anybody, but then the report says so.
                assert!(form.is_alone(&names), "open: {about}");
                let file = format!("{at}.txt");
                let left = report.left.iter().find(|left| left.file == file);
                assert!(left.is_some_and(|left| left.alone > 0), "{about}");
                continue;
            };
            let named = owners.get(&owner(one));
            assert_eq!(named.is_none(), one.starts_with("Belirsiz"), "{about}");
            let may_name = match (&fits[..], &whole[..]) {
                ([one], _) | (_, [one]) => Some(*one),
                _ => None,
            };
            if let Some(named) = named {
                assert_eq!(Some(named), may_name, "a guess: {about}");
            } else if !looks_like_a_company(form)
                && !form.is_alone(&names)
                && form.is_plain
                && form.text != form.text.to_uppercase()
            {
                assert_eq!(None, may_name, "nobody else fits: {about}");
            }
            let mut seen = seen.lock().unwrap();
            seen[usize::from(named.is_some()) * 2 + usize::from(fits.len() > 1)] += 1;
        }
    });
    // The tables have to ask the question.
    let [_, shared, clear, whole] = seen.into_inner().unwrap();
    assert!(
        shared > 100 && clear > 100 && whole > 20,
        "{shared} {clear} {whole}"
    );
}

#[test]
fn the_full_name_of_exactly_one_of_them_close_by_decides() {
    let decided = std::sync::atomic::AtomicU32::new(0);
    for_each_table(6, |table| {
        let mut random = Random(0xd1b5_4a32_d192_ed03 ^ ((table + 1) * 104_729));
        let names = random_names(&mut random);
        let desk = Desk::in_process(RULES);
        write_tables(&desk, &names);
        let mut asked = Vec::new();
        let mut people = String::from("Yetkili;Not\n");
        let mut companies = String::from("Müşteri;Not\n");
        for near in &names {
            let full = near.full();
            for form in ways(near).into_iter().step_by(3) {
                if form.words.len() < 2
                    || !can_mean(&form, near)
                    || names.iter().any(|name| is_whole(&form, name))
                {
                    continue;
                }
                let table = match near {
                    Name::Person(_) => &mut people,
                    Name::Company(..) => &mut companies,
                };
                table.push_str(&format!("{full};\"Bugün {} geldi.\"\n", form.text));
                let text = format!("{full} burada.\n\nBugün {} geldi.", form.text);
                desk.write(&format!("real/{}.txt", asked.len()), text);
                asked.push((near, form));
            }
        }
        desk.write("real/n1.csv", people);
        desk.write("real/n2.csv", companies);
        desk.there_and_back();
        let owners = owners(&desk, &names);
        let right = |text: &str, near: &Name, form: &Written| {
            let one = hidden(text, "Bugün ", " geldi.");
            let one = one.unwrap_or_else(|| panic!("open: {form:?} is {text}"));
            assert_eq!(
                owners.get(&owner(one)),
                Some(near),
                "{form:?}: {text} in {names:?}"
            );
            decided.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        for (at, (near, form)) in asked.iter().enumerate() {
            let masked = desk.text(&format!("masked/{at}.txt"));
            let (full, text) = masked.split_once("\n\n").unwrap();
            // The full name can itself be written like somebody else.
            if owners.contains_key(&owner(full.split(' ').next().unwrap())) {
                right(text, near, form);
            }
        }
        for (file, of_people) in [("n1", true), ("n2", false)] {
            let table = desk.text(&format!("masked/{file}.csv"));
            let fits = |asked: &&(&Name, Written)| matches!(asked.0, Name::Person(_)) == of_people;
            for (row, (near, form)) in table.lines().skip(1).zip(asked.iter().filter(fits)) {
                let text = row.split_once(';').unwrap().1.trim_matches('"');
                right(text, near, form);
            }
        }
    });
    assert!(decided.into_inner() > 200);
}

/// Masks `text` beside `table` and gives the masked rows and the masked text.
fn masked(table: &str, text: &str) -> (Vec<Vec<String>>, String) {
    let desk = Desk::in_process(RULES);
    desk.write("real/a.csv", table);
    desk.write("real/b.txt", text);
    desk.there_and_back();
    let rows = desk.text("masked/a.csv");
    let rows = rows.lines().skip(1);
    let rows = rows.map(|row| row.split(';').map(str::to_owned).collect());
    let rows = rows.collect();
    let text = desk.text("masked/b.txt");
    (rows, text)
}

#[test]
fn what_the_review_proved_names_nobody_any_more() {
    let table = "Yetkili;Müşteri\nAhmet Can Kaya;Ahmet Kaya Ltd. Şti.\n";
    let (_, text) = masked(table, "Ahmet Kaya imzaladı.");
    assert!(text.starts_with("Belirsiz"), "{text}");

    let desk = Desk::in_process(RULES);
    let table = "Yetkili;Not\nDemir Can;yok\nCan Ali Demir;Bugün Can Demir aradı.\n";
    desk.write("real/a.csv", table);
    desk.write("real/b.txt", "Bugün Can Demir aradı.");
    desk.there_and_back();
    let table = desk.text("masked/a.csv");
    let row: Vec<_> = table.lines().nth(2).unwrap().split(';').collect();
    let short = row[1].split(' ').nth(1).unwrap();
    assert_eq!(owner(short), row[0], "{table}");
    let text = desk.text("masked/b.txt");
    assert!(text.starts_with("Bugün BelirsizKişi_"), "{text}");
}

#[test]
fn a_person_and_a_company_with_the_same_name_are_two() {
    let table = "Yetkili;Müşteri\nAhmet Kaya;Ahmet Kaya\n";
    let (rows, text) = masked(table, "Bugün Ahmet Kaya geldi.");
    assert!(rows[0][0].starts_with("Kişi_"), "{rows:?}");
    assert!(rows[0][1].starts_with("Firma_"), "{rows:?}");
    assert!(text.starts_with("Bugün Belirsiz"), "{text}");
}

#[test]
fn a_column_says_whether_a_short_form_is_a_person_or_a_company() {
    let table = "Yetkili;Müşteri\nAhmet Can Kaya;Ahmet Kaya Ltd. Şti.\nA. C. Kaya;Ahmet Kaya\n";
    let (rows, text) = masked(table, "Bugün Ahmet Kaya geldi.");
    assert_eq!(owner(&rows[1][0]), rows[0][0], "{rows:?}");
    assert_eq!(owner(&rows[1][1]), rows[0][1], "{rows:?}");
    // In a text nothing says it.
    assert!(text.starts_with("Bugün Belirsiz"), "{text}");
}

/// A name before a vowel has other letters, and a name inside a word has fewer forms.
#[test]
fn others_are_asked_also_where_their_form_would_not_be_found() {
    let table = "Yetkili;Müşteri\nAhmet Can Kabak;Ahmet Kabak Ltd. Şti.\n";
    for name in ["Ahmet Kabağı", "xAhmetKabakx", "Ahmet | Kabak"] {
        let (_, text) = masked(table, &format!("Bugün {name} aradım."));
        assert!(text.starts_with("Bugün Belirsiz"), "{name}: {text}");
    }
}

#[test]
fn a_comma_or_initials_are_no_company() {
    let table = "Yetkili;Müşteri\nAli Tuna;Tuna Ali\nAhmet Selen Yaman;Yaman A.Ş.\n";
    for (name, wanted) in [
        ("Tuna Ali", "Firma_"),
        ("TUNA, Ali", "Belirsiz"),
        ("Yaman A.Ş.", "Firma_"),
        ("Yaman A. S.", "Belirsiz"),
    ] {
        let (_, text) = masked(table, &format!("Bugün {name} geldi."));
        assert!(
            text.starts_with(&format!("Bugün {wanted}")),
            "{name}: {text}"
        );
    }
}

/// `Kaya Can` can be Can Kaya, or somebody called Kaya beside Can Güven. The last check refused the
/// whole file.
#[test]
fn a_last_name_first_with_another_name_after_it_is_hidden_and_belongs_to_nobody() {
    let table = "Yetkili;Müşteri\nCan Kaya;Güven Ltd. Şti.\n";
    let (_, text) = masked(table, "Bugün Kaya Can Güven Ltd. geldi.");
    let words: Vec<_> = text.split(' ').collect();
    assert_eq!(words.len(), 4, "{text}");
    assert!(words[1].starts_with("BelirsizKişi_"), "{text}");
    assert!(words[2].starts_with("Firma_"), "{text}");
    let (_, text) = masked("Yetkili\nSu Çağrı Şen\n", "Sayın Şen Su Çağrı Tok geldi.");
    assert!(!text.contains("Çağrı") && !text.contains("Su"), "{text}");
}

#[test]
fn one_name_alone_is_hidden_near_a_short_form_or_a_name_that_two_have() {
    let table = "Yetkili;Not\n\"Ayşe Yılmaz (Satış)\";yok\n\"Ayşe Yılmaz (Depo)\";yok\n\
                 DENİZ GÜNEŞ;yok\n";
    for text in [
        "Bugün Ayşe Yılmaz geldi, Ayşe gitti.",
        "Bugün A. Yılmaz geldi, Yılmaz gitti.",
        "Bugün D. Güneş geldi, Deniz gitti.",
        "Bugün Deniz Güneş geldi, Deniz gitti.",
    ] {
        let (_, masked) = masked(table, text);
        let open = ["Ayşe", "Yılmaz", "Deniz", "Güneş"];
        assert!(
            !open.iter().any(|name| masked.contains(name)),
            "{text}: {masked}"
        );
    }
}

/// The longer name takes the shorter ones in it, but not one that starts before it.
#[test]
fn a_name_glued_to_another_leaves_nothing_open() {
    let table = "Yetkili\nElif Karataş\nCan Kaya\n";
    let text = "Can Kaya burada.\n\nBugün Elif KarataşKaya geldi.";
    let (_, masked) = masked(table, text);
    for name in ["Elif", "Karataş", "Kaya"] {
        assert!(!masked.contains(name), "{masked}");
    }
}

/// The ending of a hidden name stays, and is no first letter of the next one.
#[test]
fn an_ending_after_a_hidden_name_does_not_refuse_the_file() {
    let table = "Yetkili\nMehmet Güneş\nI. Kaya\n";
    let (_, masked) = masked(table, "Bugün Güneş Mehmedı Kaya geldi.");
    assert!(masked.starts_with("Bugün Kişi_"), "{masked}");
}

#[test]
fn a_short_form_in_the_same_row_that_several_have_still_hides_a_last_name() {
    let desk = Desk::in_process(RULES);
    let table = "Yetkili;Not\nBarış Nur Nehir;yok\nBarış Can Nehir;yok\nB. Nehir;Nehir geldi\n";
    desk.write("real/a.csv", table);
    desk.there_and_back();
    let table = desk.text("masked/a.csv");
    assert!(!table.contains("Nehir"), "{table}");
}
