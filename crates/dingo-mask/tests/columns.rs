//! The question "What do your columns hold?" from the first look at a folder to the masked copy, and
//! the rules between them. All names are invented.

mod common;

use std::io::Write as _;

use common::{holds, Desk, KEY};
use dingo_mask::columns::{self, Answer, Column, Columns, Guess, Header, Holds, Place};
use dingo_mask::{mask, unmask, Existing, Key, KeySource, Report, Rules, Vault};

const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn escape(text: &str) -> String {
    let text = text.replace('&', "&amp;").replace('<', "&lt;");
    text.replace('"', "&quot;").replace('\n', "&#10;")
}

/// A workbook with these sheets. A cell that is a number is one, and `more` are further parts.
fn workbook(sheets: &[(&str, &[&[&str]])], more: &[(&str, &str)]) -> Vec<u8> {
    let cell = |text: &&str| match text.parse::<f64>() {
        Ok(_) => format!("<c><v>{text}</v></c>"),
        Err(_) if text.is_empty() => "<c/>".to_owned(),
        Err(_) => format!(
            "<c t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
            escape(text)
        ),
    };
    let row =
        |cells: &&[&str]| format!("<row>{}</row>", cells.iter().map(cell).collect::<String>());
    let (mut list, mut links, mut parts) = (String::new(), String::new(), Vec::new());
    for ((name, rows), number) in sheets.iter().zip(1..) {
        let name = escape(name);
        list += &format!("<sheet name=\"{name}\" r:id=\"s{number}\"/>");
        links +=
            &format!("<Relationship Id=\"s{number}\" Target=\"worksheets/sheet{number}.xml\"/>");
        let rows: String = rows.iter().map(row).collect();
        parts.push((
            format!("xl/worksheets/sheet{number}.xml"),
            format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"),
        ));
    }
    parts.push((
        "xl/workbook.xml".to_owned(),
        format!("<workbook xmlns:r=\"{REL}\"><sheets>{list}</sheets></workbook>"),
    ));
    parts.push((
        "xl/_rels/workbook.xml.rels".to_owned(),
        format!("<Relationships>{links}</Relationships>"),
    ));
    let more = more.iter();
    parts.extend(more.map(|(name, text)| ((*name).to_owned(), (*text).to_owned())));
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in parts {
        let options = zip::write::SimpleFileOptions::default();
        archive.start_file(name, options).unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

/// Everything in the workbook as one text.
fn unpacked(bytes: &[u8]) -> String {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let parts = 0..archive.len();
    parts
        .map(|at| std::io::read_to_string(archive.by_index(at).unwrap()).unwrap())
        .collect()
}

fn read(desk: &Desk, rules: &Rules) -> Columns {
    columns::read(&desk.path("real"), rules).unwrap()
}

fn column<'a>(columns: &'a Columns, name: &str) -> &'a Column {
    let mut found = columns.columns.iter().filter(|column| column.name == name);
    let one = found.next().unwrap_or_else(|| panic!("no column {name}"));
    assert!(found.next().is_none(), "{name} is there twice");
    one
}

fn place(file: &str, sheet: Option<&str>) -> Place {
    Place {
        file: file.to_owned(),
        sheet: sheet.map(str::to_owned),
    }
}

fn places(column: &Column) -> Vec<Place> {
    column.places.iter().map(|one| one.place.clone()).collect()
}

fn unanswered(columns: &Columns) -> Vec<&str> {
    columns.unanswered().map(|one| one.name.as_str()).collect()
}

/// An answer about the column in every table.
fn all(column: &str, holds: Holds) -> Answer {
    Answer {
        column: column.to_owned(),
        place: None,
        holds,
    }
}

fn only(column: &str, place: Place, holds: Holds) -> Answer {
    let place = Some(place);
    Answer {
        place,
        ..all(column, holds)
    }
}

/// The rules after the user gave `answers`, written to a file and read again.
fn answered(desk: &Desk, rules: &Rules, answers: &[Answer]) -> Rules {
    let mut rules = rules.clone();
    columns::answer(&read(desk, &rules), answers, &mut rules).unwrap();
    let file = desk.path("safe/dingo-mask.toml");
    rules.write(&file).unwrap();
    Rules::read(&file).unwrap()
}

/// Masks the folder and checks that everything comes back.
fn there_and_back(desk: &Desk, rules: &Rules) -> Report {
    let keys = KeySource::Given(Key::from_hex(KEY).unwrap());
    let mut vault = Vault::open_to_write(&desk.path("safe/vault"), &keys).unwrap();
    let [real, masked, back] = ["real", "masked", "back"].map(|folder| desk.path(folder));
    let over = Existing::Overwrite;
    let report = mask(&real, &masked, rules, &mut vault, over).unwrap();
    unmask(&masked, &back, rules, &vault, over).unwrap();
    for file in desk.files("back") {
        let [real, back] = ["real", "back"].map(|folder| desk.read(&format!("{folder}/{file}")));
        if file.ends_with(".xlsx") {
            assert_eq!(unpacked(&back), unpacked(&real), "{file}");
        } else {
            assert_eq!(back, real, "{file}");
        }
    }
    report
}

#[test]
fn a_column_of_several_tables_is_there_once() {
    let desk = Desk::in_process("");
    desk.write(
        "real/a.csv",
        "Yetkili;Adet\nAyşe Yılmaz;1\nAyşe Yılmaz;2\nKaan Uslu;3\n",
    );
    desk.write(
        "real/alt/b.csv",
        "Adet;YETKİLİ \n4;Hale Tunç\n5;Elif Karataş\n",
    );
    let sheets: &[(&str, &[&[&str]])] = &[
        ("Ocak", &[&["Yetkili", "Not"], &["Can Öz", "aradı"]]),
        ("Boş", &[]),
        ("Şubat", &[&["Bölge", "Yetkili"], &["Ege", "Can Öz"]]),
    ];
    desk.write("real/c.xlsx", workbook(sheets, &[]));
    desk.write("real/not.txt", "Ayşe Yılmaz aradı.");
    let columns = read(&desk, &Rules::default());
    let names: Vec<_> = columns
        .columns
        .iter()
        .map(|one| one.name.as_str())
        .collect();
    assert_eq!(names, ["Yetkili", "Adet", "Not", "Bölge"]);
    let person = column(&columns, "Yetkili");
    assert_eq!(
        places(person),
        [
            place("a.csv", None),
            place("alt/b.csv", None),
            place("c.xlsx", Some("Ocak")),
            place("c.xlsx", Some("Şubat")),
        ]
    );
    assert_eq!(person.examples, ["Ayşe Yılmaz", "Kaan Uslu", "Hale Tunç"]);
    assert_eq!(person.guess, Guess::Person);
    assert_eq!(
        places(column(&columns, "Not")),
        [place("c.xlsx", Some("Ocak"))]
    );
    assert!(columns.refused.is_empty() && columns.left_out.is_empty());
}

#[test]
fn an_empty_column_and_one_without_a_name() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Yetkili;Adet;\n;1;gizli\n;2;\n");
    let columns = read(&desk, &Rules::default());
    let empty = column(&columns, "Yetkili");
    assert!(empty.examples.is_empty());
    assert_eq!(empty.guess, Guess::Unsure);
    assert_eq!(columns.columns.len(), 2);
    assert_eq!(columns.tables[0].nameless, ["C"]);
}

#[test]
fn a_header_in_row_3_is_found_and_the_copy_is_made_with_it() {
    let desk = Desk::in_process("");
    let rows: &[&[&str]] = &[
        &["Satış raporu"],
        &[],
        &["Yetkili", "Bölge", "Adet"],
        &["Ayşe Yılmaz", "Ege", "3"],
        &["Kaan Uslu", "Ege", "4"],
    ];
    desk.write("real/a.xlsx", workbook(&[("Ocak", rows)], &[]));
    // The title has no delimiter, and the numbers have the wrong one.
    let text =
        "Satış raporu\n\n\"Yetkili\";Adet;Oran\n\"Ayşe Yılmaz\";3;1,5\n\"Kaan Uslu\";4;2,5\n";
    desk.write("real/b.csv", text);
    let columns = read(&desk, &Rules::default());
    assert!(columns.refused.is_empty(), "{:?}", columns.refused);
    let headers: Vec<_> = columns
        .tables
        .iter()
        .map(|one| (one.header_row, one.header))
        .collect();
    assert_eq!(headers, [(3, Header::Found); 2]);
    assert_eq!(column(&columns, "Yetkili").places.len(), 2);

    let answers = [
        all("Yetkili", Holds::Person),
        all("Adet", Holds::Keep),
        all("Oran", Holds::Keep),
    ];
    let rules = answered(&desk, &Rules::default(), &answers);
    let again = read(&desk, &rules);
    assert!(again
        .tables
        .iter()
        .all(|one| (one.header_row, one.header) == (3, Header::Given)));
    assert_eq!(unanswered(&again), ["Bölge"]);
    let report = there_and_back(&desk, &rules);
    assert!(report.refused.is_empty());
    let copy = desk.text("masked/b.csv");
    assert!(copy.contains("\"Yetkili\";Adet;Oran\n\"Kişi_"), "{copy}");
    assert!(
        copy.contains(";3;1,5\n") && copy.contains(";4;2,5\n"),
        "{copy}"
    );
}

#[test]
fn the_caller_can_name_another_header_row() {
    let desk = Desk::in_process("");
    desk.write(
        "real/a.csv",
        "Rapor;Ocak;Ege\nYetkili;Bölge;Adet\nAyşe Yılmaz;Ege;3\n",
    );
    let here = place("a.csv", None);
    let mut rules = Rules::default();
    // The first row is as full as the header, so it is taken for it.
    assert_eq!(read(&desk, &rules).tables[0].header_row, 1);
    rules.set_header_row(&here, 2).unwrap();
    let columns = read(&desk, &rules);
    assert_eq!(
        (columns.tables[0].header_row, columns.tables[0].header),
        (2, Header::Given)
    );
    assert_eq!(unanswered(&columns), ["Yetkili", "Bölge", "Adet"]);
    let rules = answered(&desk, &rules, &[all("Yetkili", Holds::Person)]);
    there_and_back(&desk, &rules);
    assert!(desk.text("masked/a.csv").contains("\nYetkili;"));

    // The first row stays the first when the user says so.
    desk.write("real/a.csv", "Yetkili\n\nBölge;Adet;Not\nEge;1;yok\n");
    let mut rules = Rules::default();
    assert_eq!(read(&desk, &rules).tables[0].header_row, 3);
    rules.set_header_row(&here, 1).unwrap();
    let rules = answered(&desk, &rules, &[]);
    assert_eq!(read(&desk, &rules).tables[0].header_row, 1);
    assert!(rules.clone().set_header_row(&here, 0).is_err());
}

/// Where masking would look for the names in another row, an old answer does not count.
#[test]
fn a_known_column_below_a_title_is_unanswered_until_its_row_is_known() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Yetkili;Adet\nAyşe Yılmaz;1\n");
    let answers = [all("Yetkili", Holds::Person), all("Adet", Holds::Keep)];
    let rules = answered(&desk, &Rules::default(), &answers);
    desk.write("real/b.csv", "Rapor\nYetkili;Adet\nKaan Uslu;2\n");
    let columns = read(&desk, &rules);
    assert_eq!(unanswered(&columns), ["Yetkili", "Adet"]);
    let answers: Vec<_> = column(&columns, "Adet")
        .places
        .iter()
        .map(|one| &one.answer)
        .collect();
    assert_eq!(answers, [&Some(Holds::Keep), &None]);
    // Without a new answer the row is kept all the same.
    let rules = answered(&desk, &rules, &[]);
    assert!(unanswered(&read(&desk, &rules)).is_empty());
}

#[test]
fn files_that_cannot_be_masked_are_named_before_with_the_reason_that_masking_gives() {
    let desk = Desk::in_process("");
    let table: &[&[&str]] = &[&["Maaş"], &["45000"]];
    let picture = [("xl/media/image1.png", "")];
    desk.write("real/a.csv", "Adet\n1\n");
    desk.write("real/b.pdf", "x");
    desk.write("real/c.csv", b"Yetkili\n\xff\xfe\n");
    desk.write("real/d.csv", "Yetkili\n\"Ayşe\n");
    desk.write("real/e.xlsx", "no workbook");
    desk.write("real/f.xlsx", workbook(&[("Ocak", table)], &picture));
    desk.write("real/g.txt", b"\xff");
    desk.write("real/.gizli", "x");
    let columns = read(&desk, &Rules::default());
    let refused: Vec<_> = columns
        .refused
        .iter()
        .map(|one| (one.file.clone(), one.why.clone()))
        .collect();
    let files: Vec<_> = refused.iter().map(|(file, _)| file.as_str()).collect();
    assert_eq!(
        files,
        ["b.pdf", "c.csv", "d.csv", "e.xlsx", "f.xlsx", "g.txt"]
    );
    assert!(columns.refused.iter().all(|one| !one.for_now));
    assert_eq!(columns.left_out, [".gizli"]);
    assert_eq!(there_and_back(&desk, &Rules::default()).refused, refused);
    // Their columns are not asked about.
    assert_eq!(unanswered(&columns), ["Adet"]);
}

#[test]
fn an_answer_can_make_a_workbook_with_a_pivot_table_maskable() {
    let desk = Desk::in_process("");
    let pivot = [(
        "xl/pivotCache/pivotCacheDefinition1.xml",
        "<pivotCacheDefinition><cacheSource><worksheetSource sheet=\"Ocak\"/></cacheSource>\
             <cacheFields><cacheField name=\"Tutar\"><sharedItems minValue=\"10\" maxValue=\"20\"/>\
             </cacheField></cacheFields></pivotCacheDefinition>",
    )];
    let table: &[&[&str]] = &[&["Tutar"], &["10"], &["20"]];
    desk.write("real/a.xlsx", workbook(&[("Ocak", table)], &pivot));
    desk.write("real/b.txt", "yok");
    let columns = read(&desk, &Rules::default());
    assert_eq!(columns.refused.len(), 1);
    assert!(columns.refused[0].for_now);
    assert_eq!(unanswered(&columns), ["Tutar"]);
    let hidden = answered(&desk, &Rules::default(), &[all("Tutar", Holds::Code)]);
    assert!(read(&desk, &hidden).refused[0].for_now);
    assert_eq!(there_and_back(&desk, &hidden).refused.len(), 1);
    let blurred = answered(&desk, &hidden, &[all("Tutar", Holds::Multiply)]);
    assert!(read(&desk, &blurred).refused.is_empty());
    assert!(there_and_back(&desk, &blurred).refused.is_empty());
}

#[test]
fn two_hundred_columns() {
    let desk = Desk::in_process("");
    let names: Vec<_> = (0..200).map(|at| format!("Alan {at}")).collect();
    let row = |sign: &str| (0..200).map(|at| format!("{sign}{at}")).collect::<Vec<_>>();
    let text = [names.join(";"), row("x").join(";"), row("y").join(";")].join("\n");
    desk.write("real/a.csv", &text);
    let mut confirmed = Rules::default();
    confirmed.set_header_row(&place("a.csv", None), 1).unwrap();
    let columns = read(&desk, &confirmed);
    assert_eq!(columns.columns.len(), 200);
    assert_eq!(columns.columns[199].examples, ["x199", "y199"]);
    let answers = columns
        .columns
        .iter()
        .map(|one| all(&one.name, Holds::Keep));
    let rules = answered(&desk, &confirmed, &answers.collect::<Vec<_>>());
    assert!(unanswered(&read(&desk, &rules)).is_empty());
    there_and_back(&desk, &rules);
    assert_eq!(desk.text("masked/a.csv"), text);
}

#[test]
fn guesses() {
    for (heading, values, wanted) in [
        ("Yetkili", ["Ayşe Yılmaz", "Kaan Uslu"], Guess::Person),
        ("Adı Soyadı", ["AYSE YILMAZ", "Elif Karataş"], Guess::Person),
        ("Müşteri", ["Ayşe Yılmaz", "Elif Karataş"], Guess::Person),
        (
            "Müşteri",
            ["Örnek Gıda A.Ş.", "Deneme Tekstil Ltd. Şti."],
            Guess::Company,
        ),
        (
            "Müşteri Adı",
            ["Örnek Gıda", "Deneme Tekstil"],
            Guess::Unsure,
        ),
        ("Firma", ["Örnek Gıda", "Deneme Tekstil"], Guess::Company),
        // The heading and the values do not say the same.
        ("Firma", ["Ayşe Yılmaz", "Elif Karataş"], Guess::Unsure),
        ("Yetkili", ["Örnek Gıda A.Ş.", "17"], Guess::Unsure),
        ("Tutar", ["1.234,50", "20"], Guess::Money),
        ("Birim Fiyat (TL)", ["12.5", "20"], Guess::Money),
        ("Personel Maaşı", ["45000", "52000"], Guess::Money),
        ("Değer", ["1.234,50 TL", "₺20"], Guess::Money),
        ("Tutar", ["Ayşe ödedi", "20"], Guess::Unsure),
        ("Adet", ["3", "4"], Guess::Open),
        ("Müşteri Sayısı", ["3", "4"], Guess::Open),
        ("KDV %", ["20", "10"], Guess::Open),
        (
            "Sipariş Tarihi",
            ["01.10.2025", "2025-10-02 08:30"],
            Guess::Open,
        ),
        ("Birim", ["KG", "adet"], Guess::Open),
        ("Durum", ["Bekliyor", "Kapalı"], Guess::Open),
        // One cell with something else is enough.
        ("Adet", ["3", "Ayşe'de"], Guess::Unsure),
        ("Durum", ["Bekliyor", "Ayşe aradı"], Guess::Unsure),
        ("Doğum Tarihi", ["01.10.1985", "02.11.1990"], Guess::Hide),
        ("Müşteri No", ["1200", "1201"], Guess::Hide),
        ("Telefon", ["0532 123 45 67", "yok"], Guess::Hide),
        ("Bilgi", ["ayse@ornek.com", "kaan@ornek.com"], Guess::Hide),
        ("Açıklama", ["Ayşe aradı", "gelecek"], Guess::Unsure),
        ("Puan", ["3", "4"], Guess::Unsure),
        // An answer would show this heading.
        ("Ayşe Yılmaz", ["3", "4"], Guess::Unsure),
    ] {
        let desk = Desk::in_process("");
        let rows: &[&[&str]] = &[&[heading], &[values[0]], &[values[1]]];
        desk.write("real/a.xlsx", workbook(&[("Ocak", rows)], &[]));
        let guess = column(&read(&desk, &Rules::default()), heading).guess;
        assert_eq!(guess, wanted, "{heading}: {values:?}");
        assert_eq!(guess.is_sure(), wanted != Guess::Unsure);
    }
    // Without an answer the heading is hidden too.
    assert_eq!(Guess::Unsure.holds(), None);
    assert_eq!(Guess::Hide.holds(), Some(Holds::Code));
    assert_eq!(Guess::Money.holds(), None);
}

/// Without the decimal sign no amount would be a number, and all of them would be hidden.
#[test]
fn amounts_with_a_decimal_comma_are_multiplied() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Tutar;Bölge\n1.234,50;Ege\n20;Ege\n");
    assert!(read(&desk, &Rules::default()).tables[0].decimal_comma);
    let rules = answered(&desk, &Rules::default(), &[all("Tutar", Holds::Multiply)]);
    let report = there_and_back(&desk, &rules);
    assert_eq!(report.not_numbers, 0);
    let copy = desk.text("masked/a.csv");
    assert!(
        !copy.contains("1.234,50") && !copy.contains("Sayı_"),
        "{copy}"
    );
}

const HARD: [&str; 14] = [
    "Ad \"Soyad\"",
    "Tek 'tırnak'",
    "İki\nsatır",
    "Ters \\ çizgi",
    "a = b # c",
    "[file.columns]",
    "nokta.lı.ad",
    "*",
    "{a,b}",
    "Soru?[1-3]!",
    "Oran %",
    "İIıi ÇĞ",
    "🙂",
    "'''",
];

#[test]
fn hard_names_come_back_from_the_file_as_they_were() {
    let desk = Desk::in_process("");
    let (head, values) = (&HARD[..], ["1"; HARD.len()]);
    let choices = [
        Holds::Person,
        Holds::Company,
        Holds::Kind("Sicil".to_owned()),
        Holds::Text,
        Holds::Keep,
        Holds::Multiply,
        Holds::Code,
    ];
    // A sheet and a file can have most of these names too.
    let sheet = " Ayşe's {1,2} & !x ";
    let table: &[&[&str]] = &[head, &values];
    desk.write(
        "real/{a,b}[1] !, 'x'.xlsx",
        workbook(&[(sheet, table), ("b", table)], &[]),
    );
    let columns = read(&desk, &Rules::default());
    assert_eq!(columns.columns.len(), HARD.len());
    let of = |at: usize| choices[at % choices.len()].clone();
    let everywhere = HARD.iter().enumerate().map(|(at, name)| all(name, of(at)));
    let first = place("{a,b}[1] !, 'x'.xlsx", Some(sheet));
    let here = HARD.iter().enumerate();
    let here = here.map(|(at, name)| only(name, first.clone(), of(at + 1)));
    let answers: Vec<_> = everywhere.chain(here).collect();
    // Nobody but the user can say that these are headings.
    let mut rules = Rules::default();
    for table in &columns.tables {
        rules.set_header_row(&table.place, 1).unwrap();
    }
    let rules = answered(&desk, &rules, &answers);
    let again = read(&desk, &rules);
    for (at, name) in HARD.iter().enumerate() {
        let found: Vec<_> = column(&again, name)
            .places
            .iter()
            .map(|one| one.answer.clone())
            .collect();
        assert_eq!(found, [Some(of(at + 1)), Some(of(at))], "{name}");
    }
    let text = rules.to_toml().unwrap();
    assert_eq!(Rules::parse(&text).unwrap().to_toml().unwrap(), text);
}

#[test]
fn one_file_can_have_an_answer_of_its_own() {
    let desk = Desk::in_process("");
    for file in ["a.csv", "eski/a.csv", "b.csv"] {
        desk.write(&format!("real/{file}"), "Ad\nAyşe Yılmaz\n");
    }
    let answer_of = |columns: &Columns, file: &str| {
        let mut places = column(columns, "Ad").places.iter();
        let one = places.find(|one| one.place.file == file).unwrap();
        one.answer.clone()
    };
    // The file in the folder itself says nothing about the one below with the same name.
    let first = only("Ad", place("a.csv", None), Holds::Keep);
    let rules = answered(&desk, &Rules::default(), std::slice::from_ref(&first));
    let columns = read(&desk, &rules);
    assert_eq!(answer_of(&columns, "a.csv"), Some(Holds::Keep));
    assert_eq!(answer_of(&columns, "eski/a.csv"), None);
    assert_eq!(answer_of(&columns, "b.csv"), None);

    // The order of the two does not matter.
    let rest = all("Ad", Holds::Person);
    for answers in [[first.clone(), rest.clone()], [rest.clone(), first.clone()]] {
        let rules = answered(&desk, &Rules::default(), &answers);
        let columns = read(&desk, &rules);
        assert_eq!(answer_of(&columns, "a.csv"), Some(Holds::Keep));
        assert_eq!(answer_of(&columns, "eski/a.csv"), Some(Holds::Person));
        // A later answer about all takes the other one back.
        let rules = answered(&desk, &rules, &[all("Ad", Holds::Company)]);
        assert_eq!(
            answer_of(&read(&desk, &rules), "a.csv"),
            Some(Holds::Company)
        );
        assert!(!rules.to_toml().unwrap().contains("a.csv,/}\""));
    }
}

#[test]
fn a_new_column_is_unanswered_and_hidden() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Yetkili;Adet\nAyşe Yılmaz;1\n");
    let answers = [all("Yetkili", Holds::Person), all("Adet", Holds::Keep)];
    let rules = answered(&desk, &Rules::default(), &answers);
    assert!(unanswered(&read(&desk, &rules)).is_empty());
    desk.write(
        "real/a.csv",
        "Yetkili;Adet;Prim Notu\nAyşe Yılmaz;1;gizli kalsın\n",
    );
    desk.write("real/yeni.csv", "adet\n2\n");
    let columns = read(&desk, &rules);
    assert_eq!(unanswered(&columns), ["Prim Notu"]);
    assert!(column(&columns, "Adet").is_answered());
    there_and_back(&desk, &rules);
    let copy = desk.read("masked/a.csv");
    assert_eq!(holds(&copy, &["gizli", "Prim"]), None);
}

#[test]
fn answers_keep_the_other_rules_and_do_not_pile_up() {
    let desk = Desk::in_process("");
    desk.write(
        "real/satis1.csv",
        "Yetkili|Tutar|Bölge\nAyşe Yılmaz|1,5|Ege\n",
    );
    let by_hand = "[[file]]\nmatch = \"satis*.csv\"\ndecimal = \",\"\ndelimiter = \"|\"\n\
                   other_text = \"text\"\n[file.columns]\n\"YETKİLİ\" = \"code\"\n\"Bölge\" = \"keep\"\n";
    let rules = Rules::parse(by_hand).unwrap();
    let answers = [
        all("Yetkili", Holds::Company),
        all("Yetkili", Holds::Person),
        only("Tutar", place("satis1.csv", None), Holds::Multiply),
    ];
    let rules = answered(&desk, &rules, &answers);
    let columns = read(&desk, &rules);
    let answer = |name: &str| column(&columns, name).places[0].answer.clone();
    assert_eq!(answer("Yetkili"), Some(Holds::Person));
    assert_eq!(answer("Tutar"), Some(Holds::Multiply));
    assert_eq!(answer("Bölge"), Some(Holds::Keep));
    let text = rules.to_toml().unwrap();
    for kept in [
        "satis*.csv",
        "decimal = \",\"",
        "delimiter = \"|\"",
        "other_text = \"text\"",
    ] {
        assert!(text.contains(kept), "{kept}: {text}");
    }
    assert_eq!(answered(&desk, &rules, &answers).to_toml().unwrap(), text);
}

#[test]
fn a_wrong_answer_changes_nothing() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Yetkili\nAyşe Yılmaz\n");
    desk.write("real/b.csv", "Selin\n1\n");
    let columns = read(&desk, &Rules::default());
    let good = all("Yetkili", Holds::Person);
    for wrong in [
        all("Yetkilli", Holds::Person),
        all("", Holds::Keep),
        only("Selin", place("a.csv", None), Holds::Keep),
        only("Selin", place("yok.csv", None), Holds::Keep),
        all("Selin", Holds::Kind("Sicil No".to_owned())),
    ] {
        let mut rules = Rules::default();
        let err = columns::answer(&columns, &[good.clone(), wrong], &mut rules).unwrap_err();
        let said = format!("{err} {err:?}");
        assert!(said.contains("number 2"), "{said}");
        assert_eq!(
            holds(said.as_bytes(), &["yetkil", "selin", "sicil"]),
            None,
            "{said}"
        );
        assert_eq!(
            rules.to_toml().unwrap(),
            Rules::default().to_toml().unwrap()
        );
    }
}

/// Rules that a person writes show a sheet to the agent. An answer on a screen says nothing about
/// the name of the sheet.
#[test]
fn an_answer_about_a_sheet_does_not_show_its_name() {
    let desk = Desk::in_process("");
    let rows: &[&[&str]] = &[&["Rapor"], &["Adet", "Bölge", "Yıl"], &["1", "Ege", "2025"]];
    desk.write("real/a.xlsx", workbook(&[("Zam Listesi", rows)], &[]));
    let here = place("a.xlsx", Some("Zam Listesi"));
    let rules = answered(&desk, &Rules::default(), &[only("Adet", here, Holds::Keep)]);
    assert_eq!(unanswered(&read(&desk, &rules)), ["Bölge", "Yıl"]);
    there_and_back(&desk, &rules);
    let copy = unpacked(&desk.read("masked/a.xlsx"));
    assert_eq!(
        holds(copy.as_bytes(), &["Zam", "Listesi", "Bölge"]),
        None,
        "{copy}"
    );
    assert!(
        copy.contains("Adet") && copy.contains("name=\"Sayfa_"),
        "{copy}"
    );
}

#[test]
fn nothing_real_is_in_debug_output_or_errors() {
    let desk = Desk::in_process("");
    desk.write("real/Selin.csv", "Yetkili Selin;Adet\nAyşe Yılmaz;1\n");
    desk.write("real/Selin.pdf", "x");
    let sheets: &[(&str, &[&[&str]])] = &[("Selin", &[&["Selin"], &["Kaan Uslu"]])];
    desk.write("real/b.xlsx", workbook(sheets, &[]));
    let columns = read(&desk, &Rules::default());
    let answers = [only(
        "Yetkili Selin",
        place("Selin.csv", None),
        Holds::Person,
    )];
    let doubt = columns::answer(&columns, &answers, &mut Rules::default()).unwrap_err();
    let mut rules = Rules::default();
    rules.set_header_row(&place("Selin.csv", None), 1).unwrap();
    let rules = answered(&desk, &rules, &answers);
    let mut said = format!("{doubt} {doubt:?}");
    said += &format!("{columns:?} {columns:#?} {answers:?} {rules:?}");
    said += &format!(
        "{:?} {:?}",
        columns.columns[0], columns.columns[0].places[0]
    );
    said += &format!("{:?} {:?}", columns.tables[0], columns.refused[0]);
    for text in [
        "[[file]]\nmatch = \"*\"\ncolumns = { Selin = \"kisi\" }",
        "[[file]]\nmatch = \"*\"\ncolumns = { Selin = \"keep\", selin = \"text\" }",
        "[[file]]\nmatch = \"*\"\ncolumns = { Selin = \"keep\", Selin = \"text\" }",
        "[[file]]\nmatch = \"*\"\nSelin = \"keep\"",
        "[[file]]\nmatch = \"*\"\nheader_row = \"Selin\"",
        "[[file]]\nmatch = \"*\"\nother_text = \"Selin\"",
        "[[file]]\nmatch = \"Selin[\"",
        "[[file]]\nmatch = \"*\"\n[file.columns]\n[Selin]\n[Selin]",
        "[[file]]\nmatch = \"*\"\nmatch.Selin = 1",
        "Selin",
    ] {
        let err = Rules::parse(text).unwrap_err();
        said += &format!("{err} {err:?}\n");
    }
    let missing = columns::read(&desk.path("Selin"), &rules).unwrap_err();
    said += &format!("{missing} {missing:?}");
    assert_eq!(
        holds(said.as_bytes(), &["selin", "ayşe", "kaan", "yetkili"]),
        None,
        "{said}"
    );
    assert!(said.contains("line 3: a column needs one of"), "{said}");
}

/// The first row of these tables is no header, or the header has too few names to be seen.
#[test]
fn no_row_with_data_is_shown_as_a_header() {
    const REAL: [&str; 12] = [
        "Zeynep",
        "Kaya",
        "Kanser",
        "52000",
        "Selin",
        "Müdür",
        "Ankara",
        "Vestel",
        "Kronik",
        "0532",
        "ornek.com",
        "Migren",
    ];
    for rows in [
        &["Zeynep Kaya;Kanser;52000", "Kaan Uslu;Grip;41000"][..],
        &["Zeynep;Kanser;Ankara", "Kaan;Grip;Ege"],
        &["Zeynep;Müdür", "Kaan;Sekreter"],
        &["Müdür;Kronik", "Müdür;Kapalı", "Sekreter;Açık"],
        &["Vestel A.Ş.;Migren", "Örnek Gıda A.Ş.;Grip"],
        &["0532 123 45 67;Migren", "0533 123 45 67;Grip"],
        &["selin@ornek.com;Migren;1", "kaan@ornek.com;Grip;2"],
        &["Ad;;", "Zeynep Kaya;Kanser;52000", "Kaan Uslu;Grip;41000"],
        &["Ad;;", "Zeynep;Kanser;Kronik", "Kaan;Grip;Yeni"],
        &[
            "Rapor",
            "",
            "Zeynep Kaya;Kanser;52000",
            "Kaan Uslu;Grip;41000",
        ],
        &[
            "Ad;Tanı;;;",
            "Zeynep;Kanser;Kronik;Ankara;Migren",
            "Kaan;Grip;Yeni;Ege;Yok",
        ],
    ] {
        let desk = Desk::in_process("");
        desk.write("real/a.csv", rows.join("\n"));
        let cells: Vec<Vec<&str>> = rows.iter().map(|row| row.split(';').collect()).collect();
        let cells: Vec<&[&str]> = cells.iter().map(Vec::as_slice).collect();
        desk.write("real/b.xlsx", workbook(&[("Ocak", &cells)], &[]));
        let columns = read(&desk, &Rules::default());
        assert!(
            columns
                .tables
                .iter()
                .all(|one| one.header == Header::Doubtful),
            "{rows:?}"
        );
        // What a screen does that takes over every guess.
        let guessed = columns.columns.iter().filter(|one| one.can_be_answered());
        let guessed = guessed.filter_map(|one| Some(all(&one.name, one.guess.holds()?)));
        let guessed: Vec<_> = guessed.collect();
        let rules = answered(&desk, &Rules::default(), &guessed);
        there_and_back(&desk, &rules);
        let copies = desk.text("masked/a.csv") + &unpacked(&desk.read("masked/b.xlsx"));
        assert_eq!(holds(copies.as_bytes(), &REAL), None, "{rows:?}: {copies}");
        // One that hides them by name is told, and nothing is written.
        for one in &columns.columns {
            assert!(!one.can_be_answered());
            for place in [None, Some(one.places[0].place.clone())] {
                let answer = Answer {
                    place,
                    ..all(&one.name, Holds::Code)
                };
                let mut rules = Rules::default();
                let err = columns::answer(&columns, &[answer], &mut rules).unwrap_err();
                assert_eq!(holds(err.to_string().as_bytes(), &REAL), None, "{err}");
                assert!(rules.to_toml().unwrap() == Rules::default().to_toml().unwrap());
            }
        }
        // The doubt stays until somebody names the row.
        assert_eq!(read(&desk, &rules).tables[0].header, Header::Doubtful);
    }
}

/// Takes over every guess for `rows`, as a screen can do with one press, and gives the copy.
fn with_every_guess(rows: &[String], rules: &Rules) -> (Header, String) {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", rows.join("\n"));
    let columns = read(&desk, rules);
    let answers = columns.columns.iter().filter(|one| one.can_be_answered());
    let answers = answers.filter_map(|one| Some(all(&one.name, one.guess.holds()?)));
    let rules = answered(&desk, rules, &answers.collect::<Vec<_>>());
    there_and_back(&desk, &rules);
    (columns.tables[0].header, desk.text("masked/a.csv"))
}

/// However many words of headings stand beside it, a value is never taken for one.
#[test]
fn no_guess_shows_a_value_of_the_first_row() {
    let values = [
        "Dmitri Volkov",
        "Vestel",
        "Volkov Şirketi",
        "Nguyen",
        "Ayşe",
        "Veli",
        "Yılmaz Bayi",
        "Ankara Bölgesi",
        "Acme Yetkili Bayi",
        "Kanser",
        "Personel Volkov",
        "Kod 4512",
        "52000",
        "Tutar 52000",
        "1985",
        "Doktor Schmidt",
        "Müşteri-Volkov",
        "VolkovFirma",
        "Şevki Kalan",
        "ŞEVKİ MÜDÜR",
        "Değer Kalan",
        "山田",
    ];
    let below = [
        ("Örnek Gıda A.Ş.", "Deneme Tekstil Ltd. Şti."),
        ("Kaan Uslu", "Elif Karataş"),
        ("3", "4"),
        ("Kapalı", "Bekliyor"),
    ];
    let cases = values.iter().enumerate().flat_map(|(at, value)| {
        let rows = [
            format!("{value};Satış Temsilcisi;Bölge;Tutar;Adet"),
            format!("Yetkili;Firma;{value};Tarih;Durum"),
            format!("{value};Yetkili Bayi"),
            (*value).to_owned(),
        ];
        rows.into_iter()
            .zip(at..)
            .map(move |(row, at)| (value.to_lowercase(), row, at))
    });
    for (value, row, at) in cases {
        let (one, two) = below[at % below.len()];
        let line = |cell: &str| vec![cell; row.split(';').count()].join(";");
        let rows = [row.clone(), line(one), line(two)];
        let is_shown = |copy: &str| copy.lines().next().unwrap().to_lowercase().contains(&value);
        let (header, copy) = with_every_guess(&rows, &Rules::default());
        assert!(!is_shown(&copy), "{row}: {copy}");
        assert_eq!(header, Header::Doubtful, "{row}");
        // The file had a header once, and the rules still name its row.
        let mut rules = Rules::default();
        rules.set_header_row(&place("a.csv", None), 1).unwrap();
        let (_, copy) = with_every_guess(&rows, &rules);
        assert!(!is_shown(&copy), "{row}: {copy}");
    }
}

#[test]
fn usual_headings_need_no_confirmation() {
    for row in [
        "Yetkili;Müşteri;Tutar;Adet;Tarih;Durum;Not",
        "Müşteri Adı;Sipariş No;Sipariş Tarihi;Birim Fiyat (TL);KDV %;Açıklama",
        "ADI SOYADI;TELEFON;E-POSTA;ADRES;DOĞUM TARİHİ",
        "Customer Name;Order Date;Quantity;Unit Price;Total Amount;Status",
        "Ürün Kodu;Ürün Adı;Stok Miktarı;Depo;Satış Temsilcisi;Bölge",
    ] {
        let below = vec!["1"; row.split(';').count()].join(";");
        let (header, _) = with_every_guess(&[row.to_owned(), below], &Rules::default());
        assert_eq!(header, Header::First, "{row}");
    }
}

#[test]
fn a_doubtful_header_can_be_confirmed() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Zırva;Fıstık\n3;5\n");
    let mut rules = Rules::default();
    let columns = read(&desk, &rules);
    assert_eq!(columns.tables[0].header, Header::Doubtful);
    assert!(columns
        .columns
        .iter()
        .all(|one| one.guess == Guess::Unsure && !one.can_be_answered()));
    rules.set_header_row(&place("a.csv", None), 1).unwrap();
    let rules = answered(&desk, &rules, &[all("Zırva", Holds::Keep)]);
    let columns = read(&desk, &rules);
    assert_eq!(columns.tables[0].header, Header::Given);
    assert_eq!(unanswered(&columns), ["Fıstık"]);
    there_and_back(&desk, &rules);
    assert!(desk.text("masked/a.csv").starts_with("Zırva;Sütun_"));
}

#[test]
fn a_mistake_in_the_rules_says_what_is_possible() {
    let said = |line: &str| {
        let text = format!("[[file]]\nmatch = \"*\"\n{line}");
        Rules::parse(&text).unwrap_err().to_string()
    };
    let choices = said("columns = { Selin = \"kisi\" }");
    for word in [
        "line 3", "person", "company", "text", "keep", "multiply", "code", "kind",
    ] {
        assert!(choices.contains(word), "{word}: {choices}");
    }
    assert!(said("Selin = 1").contains("`header_row`"));
    assert!(said("header_row = \"Selin\"").contains("expected u32"));
    assert!(said("other_text = \"Selin\"").contains("`hide`"));
    for line in [
        "\"x, expected Selin\" = 1",
        "\"x\\nexpected Selin\" = 1",
        "header_row = \"x, expected Selin\"",
    ] {
        assert_eq!(
            holds(said(line).as_bytes(), &["selin"]),
            None,
            "{}",
            said(line)
        );
    }
}

/// A screen sends its answers as JSON.
#[test]
fn answers_have_the_words_of_the_rules_file() {
    let json = r#"[{"column":"Ad","holds":"person"},
        {"column":"No","place":{"file":"a.csv","sheet":null},"holds":{"kind":"Sicil"}}]"#;
    let answers: Vec<Answer> = serde_json::from_str(json).unwrap();
    let wanted = [
        all("Ad", Holds::Person),
        only("No", place("a.csv", None), Holds::Kind("Sicil".to_owned())),
    ];
    assert!(answers == wanted);
    assert!(serde_json::from_str::<Holds>("\"kisi\"").is_err());
}
