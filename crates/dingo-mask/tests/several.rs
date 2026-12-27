//! Cells with more than one name: each part is searched for, or the report counts the cell. All
//! names are invented.

mod common;

use common::Desk;

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"#;

/// Masks a table with one cell, and each of `names` in a text of its own. Gives the texts that
/// stayed open without a word in the report about them, and whether the cell was counted.
fn passed_over(column: &str, cell: &str, names: &[&str]) -> (Vec<String>, bool) {
    let desk = Desk::in_process(RULES);
    desk.write("real/a.csv", format!("{column}\n\"{cell}\"\n"));
    for (at, name) in names.iter().enumerate() {
        desk.write(&format!("real/{at}.txt"), format!("Bugün {name} geldi."));
    }
    let report = desk.there_and_back();
    let open = |at: &usize| {
        let file = format!("{at}.txt");
        let text = desk.text(&format!("masked/{file}"));
        text.contains(names[*at]) && !report.left.iter().any(|left| left.file == file)
    };
    let open = (0..names.len()).filter(open);
    let open = open.map(|at| names[at].to_owned()).collect();
    (open, report.not_searched > 0)
}

#[test]
fn every_company_in_a_cell_is_hidden_in_a_text() {
    for (cell, names) in [
        (
            "ABC / Deniz Lojistik A.Ş.",
            &["ABC", "Deniz Lojistik A.Ş.", "Deniz Lojistik"][..],
        ),
        ("Vestel / Arçelik", &["Vestel", "Arçelik"]),
        ("Vestel/Arçelik/Beko", &["Vestel", "Arçelik", "Beko"]),
        ("Vestel; Arçelik", &["Vestel", "Arçelik"]),
        ("Vestel, Arçelik", &["Vestel", "Arçelik"]),
        ("Vestel - Arçelik", &["Vestel", "Arçelik"]),
        ("Vestel (Arçelik)", &["Vestel", "Arçelik"]),
        ("Vestel + Arçelik", &["Vestel", "Arçelik"]),
        ("Vestel\nArçelik", &["Vestel", "Arçelik"]),
        ("Örnek Gıda / Satış", &["Örnek Gıda"]),
        ("Örnek Gıda San. / Tic. A.Ş.", &["Örnek Gıda"]),
    ] {
        let desk = Desk::new(RULES);
        desk.write("real/a.csv", format!("Müşteri\n\"{cell}\"\n"));
        let lines: Vec<_> = names
            .iter()
            .map(|name| format!("Bugün {name} geldi."))
            .collect();
        desk.write("real/b.txt", lines.join("\n\n"));
        desk.mask();
        let masked = desk.text("masked/b.txt");
        for (line, name) in masked.split("\n\n").zip(names) {
            assert!(line.starts_with("Bugün Firma"), "{name} of {cell}: {line}");
        }
    }
}

#[test]
fn a_part_of_a_cell_is_the_short_form_of_a_company_that_is_known_in_full() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Müşteri\nVestel / Arçelik\nVestel A.Ş.\n");
    desk.write("real/b.txt", "Bugün Vestel geldi.");
    for run in 0..2 {
        desk.mask();
        let table = desk.text("masked/a.csv");
        let digits = table.lines().nth(2).unwrap().split('_').nth(1).unwrap();
        let text = desk.text("masked/b.txt");
        assert_eq!(
            text,
            format!("Bugün FirmaKısa_{digits} geldi."),
            "run {run}"
        );
    }
}

/// One word beside a person can be a department, so it is searched for like a first name alone:
/// hidden near the cell or with a title, and counted elsewhere.
#[test]
fn one_word_beside_a_person_is_searched_for_like_a_first_name_alone() {
    let desk = Desk::new(&RULES.replace(
        "\"Yetkili\" = \"person\"",
        "\"Yetkili\" = \"person\"\n\"Not\" = \"text\"",
    ));
    desk.write("real/a.csv", "Yetkili;Not\nCan Öz / Elif;Elif aradı\n");
    desk.write("real/b.txt", "Bugün Elif geldi.");
    desk.write("real/c.txt", "Bugün Elif Hanım geldi.");
    desk.write("real/d.txt", "Bugün Can Öz geldi.");
    let said = desk.mask();
    let table = desk.text("masked/a.csv");
    let (cell, note) = table.lines().nth(1).unwrap().split_once(';').unwrap();
    let digits = cell.strip_prefix("Kişi_").unwrap();
    assert_eq!(note, format!("KişiAd_{digits} aradı"));
    assert_eq!(desk.text("masked/b.txt"), "Bugün Elif geldi.");
    assert!(said.contains("  b.txt: 1 one name alone"), "{said}");
    assert!(desk.text("masked/c.txt").starts_with("Bugün Belirsiz"));
    assert!(desk.text("masked/d.txt").starts_with("Bugün Kişi_"));
}

#[test]
fn no_part_of_a_cell_is_passed_over_without_a_word() {
    let signs = [
        " / ", "/", "; ", " | ", ", ", " + ", " & ", " ve ", " - ", " – ", "\n", " VE ", " Ve ",
        " ile ", " İLE ", " veya ", " and ",
    ];
    let people = [
        "Can Öz",
        "Elif",
        "Su",
        "Ece Su",
        "ŞAHİN, Ece",
        "Dr. Emre Polat",
        "Ege",
        "Asya Ege",
        "E.",
        "Ayşe Nur Yılmaz Kaya",
        "elif",
    ];
    let companies = [
        "Vestel",
        "ABC",
        "LG",
        "X",
        "Deniz Lojistik",
        "Deniz Lojistik A.Ş.",
        "Ege",
        "Kaya Yapı",
        "arkas",
        "Lojistik",
        "Örnek Gıda San. ve Tic. Ltd. Şti.",
    ];
    let mut checks = Vec::new();
    for (column, parts) in [("Yetkili", people), ("Müşteri", companies)] {
        for (at, sign) in signs.iter().enumerate() {
            for one in 0..parts.len() {
                // Every pair of parts with some of the signs, and every sign with some of the pairs.
                let two = (one + at + 1) % parts.len();
                let three = (one + 2 * at + 5) % parts.len();
                for (more, all) in [&[one, two][..], &[one, two, three]]
                    .into_iter()
                    .enumerate()
                {
                    if (one + at + more) % 3 >= common::cases(1) {
                        continue;
                    }
                    // `Kaya, Ali` is one person with the last name first.
                    let is_word = |at: usize| !parts[at].contains(' ');
                    let is_one = column == "Yetkili" && all.len() == 2 && is_word(one);
                    if is_one && [", ", "\n"].contains(sign) {
                        continue;
                    }
                    let all: Vec<_> = all.iter().map(|at| parts[*at]).collect();
                    checks.push((column, all.join(sign), all));
                }
            }
        }
    }
    for (column, cell, parts) in [
        ("Yetkili", "Can Öz (Elif)", vec!["Can Öz", "Elif"]),
        (
            "Yetkili",
            "1. Can Öz / 2. Ece Polat",
            vec!["Can Öz", "Ece Polat"],
        ),
        ("Yetkili", "Elif Tok 0532 123 45 67", vec!["Elif Tok"]),
        (
            "Yetkili",
            "Elif, Can, Ece, Selin, Bora",
            vec!["Elif", "Can", "Ece", "Selin", "Bora"],
        ),
        (
            "Müşteri",
            "Arçelik, Vestel A.Ş.",
            vec!["Arçelik", "Vestel A.Ş."],
        ),
    ] {
        checks.push((column, cell.to_owned(), parts));
    }
    let threads = 4;
    let wrong: Vec<String> = std::thread::scope(|scope| {
        let work = (0..threads).map(|first| {
            let checks = &checks;
            scope.spawn(move || {
                let mut wrong = Vec::new();
                for (column, cell, parts) in checks.iter().skip(first).step_by(threads) {
                    let (open, counted) = passed_over(column, cell, parts);
                    if !open.is_empty() && !counted {
                        wrong.push(format!("{column} {cell:?}: {open:?}"));
                    }
                }
                wrong
            })
        });
        let work: Vec<_> = work.collect();
        work.into_iter()
            .flat_map(|one| one.join().unwrap())
            .collect()
    });
    assert!(
        wrong.is_empty(),
        "{} of {}: {wrong:#?}",
        wrong.len(),
        checks.len()
    );
}

#[test]
fn one_company_with_a_sign_in_its_name_stays_one() {
    for name in [
        "Kaya ve Oğulları Ltd. Şti.",
        "Örnek Gıda, Tekstil ve İnşaat San. ve Tic. A.Ş.",
        "Örnek Gıda San. ve Tic. A.Ş.",
    ] {
        let desk = Desk::new(RULES);
        desk.write("real/a.csv", format!("Müşteri\n\"{name}\"\n"));
        desk.write("real/b.txt", format!("Bugün {name} geldi."));
        desk.write("real/c.txt", "Tekstil ve İnşaat işleri, Oğulları geldi.");
        desk.mask();
        let table = desk.text("masked/a.csv");
        let company = table.lines().nth(1).unwrap().trim_matches('"');
        assert_eq!(desk.text("masked/b.txt"), format!("Bugün {company} geldi."));
        assert_eq!(desk.text("masked/c.txt"), desk.text("real/c.txt"));
    }
}

/// Nothing tells `Kaya ve Oğulları` from two companies, and `Satış` from a last name.
#[test]
fn the_report_counts_cells_with_a_part_that_is_not_searched_for() {
    let desk = Desk::new(RULES);
    let table = "Yetkili;Müşteri\nCan Öz (Satış);Kaya ve Oğulları\nEce Su;Kaya Yapı A.Ş.\n";
    desk.write("real/a.csv", table);
    let said = desk.mask();
    assert!(
        said.contains("Cells that can hold several names: 2."),
        "{said}"
    );
    desk.write("real/a.csv", "Yetkili;Müşteri\nEce Su;Kaya Yapı A.Ş.\n");
    let said = desk.mask();
    assert!(
        !said.contains("Cells that can hold several names"),
        "{said}"
    );
}

/// In capitals `ve` holds two names apart as well.
#[test]
fn names_joined_in_capitals_are_found_or_counted() {
    let desk = Desk::new(RULES);
    let table = "Yetkili;Müşteri\nCAN ÖZ VE ECE POLAT;VESTEL VE ARÇELİK\n\
                 AYŞE TOK İLE ELİF;ÖRNEK GIDA SAN. VE TİC. A.Ş.\n";
    desk.write("real/a.csv", table);
    let people = ["Can Öz", "Ece Polat", "Ayşe Tok", "ECE POLAT"];
    let text = people.map(|name| format!("Bugün {name} geldi."));
    desk.write("real/b.txt", text.join("\n\n"));
    let said = desk.mask();
    for line in desk.text("masked/b.txt").split("\n\n") {
        assert!(line.starts_with("Bugün Kişi_"), "{line}");
    }
    // Two companies or one: only the cell with both is counted.
    assert!(
        said.contains("Cells that can hold several names: 1."),
        "{said}"
    );
}
