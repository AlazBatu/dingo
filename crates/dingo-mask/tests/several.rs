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

/// Every sign with every way to set spaces and lines around it, and every word in small letters and
/// in capitals. Some of them are in no list of the engine.
fn joins() -> Vec<String> {
    let signs = [
        "/", "\\", ";", "|", ",", "+", "&", "-", "–", "—", "•", "·", "*", "=", ">", "→", ":", "~",
        "#", "@", "%", "!", "?", "_", "^", "…", "..", ". ", "\t", "\n", " \n\n", "()", "->", "//",
        "; ve", "/ ya da", ",\nve",
    ];
    let words = [
        "ve", "veya", "ile", "and", "or", "ya da", "yahut", "veyahut", "hem", "und",
    ];
    let mut joins = Vec::new();
    for sign in signs {
        joins.extend([
            format!(" {sign} "),
            format!("{sign} "),
            format!("\n{sign}\n"),
        ]);
        joins.extend([
            format!("{sign}\n"),
            format!("\n{sign} "),
            format!(" {sign}\n"),
        ]);
        // No word goes on after `ve`.
        if !sign.ends_with(char::is_alphabetic) {
            joins.push(sign.to_owned());
        }
    }
    for word in words {
        let large = word.replace('i', "İ").to_uppercase();
        for word in [word.to_owned(), large] {
            joins.extend([
                format!(" {word} "),
                format!(" {word}\n"),
                format!("\n{word} "),
            ]);
            joins.extend([
                format!("  {word}  "),
                format!("; {word} "),
                format!(" {word}: "),
            ]);
        }
    }
    // No list has these, but they are small between capitals.
    joins.extend([" artı ", " ayrıca ", " bir de ", " sonra "].map(str::to_owned));
    joins
}

#[test]
fn no_part_of_a_cell_is_passed_over_without_a_word() {
    let people = [
        "Can Öz",
        "Ece Su",
        "Dr. Emre Polat",
        "Asya Ege",
        "Ayşe Nur Yılmaz Kaya",
        "Elif",
        "Ege",
        "Su",
        "E.",
        "ŞAHİN, Ece",
    ];
    let companies = [
        "Vestel",
        "ABC",
        "Deniz Lojistik",
        "Deniz Lojistik A.Ş.",
        "Kaya Yapı",
        "LG",
        "Ege",
        "Lojistik",
        "Örnek Gıda San. ve Tic. Ltd. Şti.",
        "X",
    ];
    let mut checks = Vec::new();
    for (column, parts) in [("Yetkili", people), ("Müşteri", companies)] {
        for (at, join) in joins().iter().enumerate() {
            // The first parts are full names, so that each join is tried between two of them.
            let pairs = [
                (at % 5, (at + 1 + at / 5 % 4) % 5),
                (at % 10, (at * 7 + 3) % 10),
            ];
            for (more, (one, two)) in pairs.into_iter().enumerate() {
                if (at + more) % 4 >= common::cases(1) || one == two {
                    continue;
                }
                // `Kaya, Ali` and `Ali-Can` are one person.
                let is_word = |at: usize| !parts[at].contains(' ');
                if column == "Yetkili" && is_word(one) && is_word(two) {
                    continue;
                }
                let is_line = join.trim().is_empty() || join.trim() == ",";
                if column == "Yetkili" && is_line && is_word(one) {
                    continue;
                }
                let all = vec![parts[one], parts[two]];
                checks.push((column, all.join(join), all));
            }
        }
    }
    for (column, cell, parts) in [
        ("Müşteri", "Vestel ve\nArçelik", vec!["Vestel", "Arçelik"]),
        (
            "Müşteri",
            "Vestel; ve Deniz Lojistik A.Ş.",
            vec!["Vestel", "Deniz Lojistik"],
        ),
        ("Müşteri", "Vestel- Arçelik", vec!["Vestel", "Arçelik"]),
        (
            "Müşteri",
            "Vestel A.Ş. Arçelik Ltd. Şti.",
            vec!["Vestel", "Arçelik"],
        ),
        ("Müşteri", "1. Vestel 2. Arçelik", vec!["Vestel", "Arçelik"]),
        (
            "Müşteri",
            "Arçelik, Vestel A.Ş.",
            vec!["Arçelik", "Vestel A.Ş."],
        ),
        ("Müşteri", "Vestel / ABC / LG", vec!["Vestel", "ABC", "LG"]),
        (
            "Yetkili",
            "Can Öz ya da Ece Polat",
            vec!["Can Öz", "Ece Polat"],
        ),
        (
            "Yetkili",
            "Can Öz / Elif / Su",
            vec!["Can Öz", "Elif", "Su"],
        ),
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

/// The four cells that the review found: a sign or a word at the edge of a line or of another sign.
#[test]
fn names_are_found_whatever_stands_at_their_edge() {
    let table = "Yetkili;Müşteri\nCan Öz ya da Ece Polat;\"Vestel ve\nArçelik\"\n\
                 Elif Tok- Umut Er;\"Beko; ve Deniz Lojistik A.Ş.\"\nAli Şen;Arkas- Tuna\n";
    let names = [
        "Can Öz",
        "Ece Polat",
        "Elif Tok",
        "Umut Er",
        "Vestel",
        "Arçelik",
        "Beko",
        "Deniz Lojistik",
        "Arkas",
        "Tuna",
    ];
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", table);
    desk.write(
        "real/b.txt",
        names
            .map(|name| format!("Bugün {name} geldi."))
            .join("\n\n"),
    );
    let said = desk.mask();
    for (line, name) in desk.text("masked/b.txt").split("\n\n").zip(names) {
        assert!(
            line.starts_with("Bugün Kişi_") || line.starts_with("Bugün Firma"),
            "{name}: {line}"
        );
    }
    assert!(
        !said.contains("Cells that can hold several names"),
        "{said}"
    );
}

/// A sign without a space also stands inside a name, so the cell is counted as well.
#[test]
fn two_full_names_around_a_glued_sign_are_found() {
    for sign in ["-", "–", "_", ". "] {
        let desk = Desk::in_process(RULES);
        desk.write("real/a.csv", format!("Yetkili\nAli Şen{sign}Eda Tan\n"));
        desk.write("real/b.txt", "Bugün Ali Şen geldi.");
        desk.write("real/c.txt", "Bugün Eda Tan geldi.");
        assert_eq!(desk.there_and_back().not_searched, 1, "{sign}");
        for file in ["b", "c"] {
            let text = desk.text(&format!("masked/{file}.txt"));
            assert!(text.starts_with("Bugün Kişi_"), "{sign}: {text}");
        }
    }
}

/// What is surely one name is not counted, or the count would say nothing.
#[test]
fn one_name_is_not_counted() {
    let desk = Desk::new(RULES);
    let people = [
        "Ayşe Yılmaz",
        "Ayşe Nur Yılmaz",
        "Dr. Ayşe Yılmaz",
        "Prof. Dr. Ayşe Nur Yılmaz",
        "\"YILMAZ, Ayşe\"",
        "A. Yılmaz",
        "Ayşe Kaya-Demir",
        "AYŞE NUR YILMAZ",
        "ayşe yılmaz",
        "ayse.yilmaz",
        "Conan O'Brien",
        "Ayşe Yılmaz Hanım",
    ];
    let companies = [
        "Örnek Gıda San. ve Tic. A.Ş.",
        "ÖRNEK GIDA SAN. VE TİC. LTD. ŞTİ.",
        "Örnek Gıda",
        "ABC",
        "vestel",
        "Örnek Gıda Sanayi ve Ticaret Limited Şirketi",
        "Örnek Gıda İth. İhr. San. Tic. Ltd. Şti.",
        "3M A.Ş.",
        "Kaya Yapı Dış Tic. Ltd. Şti.",
        "Hayat A.Ş.",
        "Örnek Gıda A.Ş",
        "Yeni Hayat Tekstil",
    ];
    let rows = people.iter().zip(companies);
    let rows: String = rows
        .map(|(one, other)| format!("{one};{other}\n"))
        .collect();
    desk.write("real/a.csv", format!("Yetkili;Müşteri\n{rows}"));
    let said = desk.mask();
    assert!(
        !said.contains("Cells that can hold several names"),
        "{said}"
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
