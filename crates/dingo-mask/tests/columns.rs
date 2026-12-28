//! The question "What do your columns hold?" from the first look at a folder to the masked copy, and
//! the rules between them. All names are invented.

mod common;

use std::fs;
use std::io::Write as _;

use common::{holds, Desk, KEY};
use dingo_mask::columns::{self, Answer, Column, Columns, Guess, Holds, Place};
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

/// Confirms all header rows as [`columns::read`] says them.
fn confirm(desk: &Desk, rules: &mut Rules) -> Columns {
    let columns = read(desk, rules);
    let places: Vec<_> = columns.tables.iter().map(|one| one.place.clone()).collect();
    columns::confirm(&desk.path("real"), &columns, &places, rules).unwrap()
}

/// The rules after the user confirmed all header rows and gave `answers`, written to a file and read
/// again.
fn answered(desk: &Desk, rules: &Rules, answers: &[Answer]) -> Rules {
    let mut rules = rules.clone();
    columns::answer(&confirm(desk, &mut rules), answers, &mut rules).unwrap();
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
    let rows = |columns: &Columns| -> Vec<_> {
        let tables = columns.tables.iter();
        tables.map(|one| (one.header_row, one.confirmed)).collect()
    };
    assert_eq!(rows(&columns), [(3, false); 2]);
    assert_eq!(columns.tables[1].headings(), ["Yetkili", "Adet", "Oran"]);
    assert_eq!(column(&columns, "Yetkili").places.len(), 2);

    let answers = [
        all("Yetkili", Holds::Person),
        all("Adet", Holds::Keep),
        all("Oran", Holds::Keep),
    ];
    let rules = answered(&desk, &Rules::default(), &answers);
    let again = read(&desk, &rules);
    assert_eq!(rows(&again), [(3, true); 2]);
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
        (columns.tables[0].header_row, columns.tables[0].confirmed),
        (2, false)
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

/// An answer about every table waits until the header of a new one is confirmed.
#[test]
fn a_known_column_of_a_new_table_is_hidden_until_the_row_is_confirmed() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Yetkili;Adet\nAyşe Yılmaz;1\n");
    let answers = [all("Yetkili", Holds::Person), all("Adet", Holds::Keep)];
    let rules = answered(&desk, &Rules::default(), &answers);
    desk.write("real/b.csv", "Rapor\nYetkili;Adet\nKaan Uslu;271828\n");
    let columns = read(&desk, &rules);
    assert_eq!(unanswered(&columns), ["Yetkili", "Adet"]);
    let places = &column(&columns, "Adet").places;
    let places: Vec<_> = places
        .iter()
        .map(|one| (one.confirmed, &one.answer))
        .collect();
    assert_eq!(places, [(true, &Some(Holds::Keep)), (false, &None)]);
    there_and_back(&desk, &rules);
    let copy = desk.read("masked/b.csv");
    assert_eq!(holds(&copy, &["Yetkili", "Adet", "271828"]), None);
    // After that no new answer is needed.
    let rules = answered(&desk, &rules, &[]);
    assert!(unanswered(&read(&desk, &rules)).is_empty());
    there_and_back(&desk, &rules);
    assert!(desk.text("masked/b.csv").contains("\nYetkili;Adet\nKişi_"));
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
    let columns = read(&desk, &Rules::default());
    assert_eq!(columns.columns.len(), 200);
    assert_eq!(columns.columns[199].examples, ["x199", "y199"]);
    let answers = columns
        .columns
        .iter()
        .map(|one| all(&one.name, Holds::Keep));
    let rules = answered(&desk, &Rules::default(), &answers.collect::<Vec<_>>());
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
    let rules = answered(&desk, &Rules::default(), &answers);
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
    }
}

#[test]
fn a_table_with_a_new_column_is_asked_about_again_and_keeps_its_answers() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Yetkili;Adet\nAyşe Yılmaz;271828\n");
    let here = |name| place(name, None);
    let answers = [
        all("Yetkili", Holds::Person),
        only("Adet", here("a.csv"), Holds::Keep),
    ];
    let rules = answered(&desk, &Rules::default(), &answers);
    assert!(unanswered(&read(&desk, &rules)).is_empty());
    let new = "Yetkili;Adet;Prim Notu\nAyşe Yılmaz;271828;gizli kalsın\n";
    desk.write("real/a.csv", new);
    let columns = read(&desk, &rules);
    assert!(!columns.tables[0].confirmed);
    assert_eq!(unanswered(&columns), ["Yetkili", "Adet", "Prim Notu"]);
    there_and_back(&desk, &rules);
    let copy = desk.read("masked/a.csv");
    let hidden = ["gizli", "Prim", "Yetkili", "Adet", "271828"];
    assert_eq!(holds(&copy, &hidden), None);

    let rules = answered(&desk, &rules, &[]);
    assert_eq!(unanswered(&read(&desk, &rules)), ["Prim Notu"]);
    there_and_back(&desk, &rules);
    let copy = desk.text("masked/a.csv");
    assert!(copy.starts_with("Yetkili;Adet;Sütun_"), "{copy}");
    assert!(copy.contains(";271828;"), "{copy}");
    assert_eq!(holds(copy.as_bytes(), &["gizli", "Prim"]), None);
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
    let mut confirmed = Rules::default();
    let columns = confirm(&desk, &mut confirmed);
    let good = all("Yetkili", Holds::Person);
    for wrong in [
        all("Yetkilli", Holds::Person),
        all("", Holds::Keep),
        only("Selin", place("a.csv", None), Holds::Keep),
        only("Selin", place("yok.csv", None), Holds::Keep),
        all("Selin", Holds::Kind("Sicil No".to_owned())),
    ] {
        let mut rules = confirmed.clone();
        let err = columns::answer(&columns, &[good.clone(), wrong], &mut rules).unwrap_err();
        let said = format!("{err} {err:?}");
        assert!(said.contains("number 2"), "{said}");
        assert_eq!(
            holds(said.as_bytes(), &["yetkil", "selin", "sicil"]),
            None,
            "{said}"
        );
        assert_eq!(rules.to_toml().unwrap(), confirmed.to_toml().unwrap());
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
    let rules = answered(&desk, &Rules::default(), &answers);
    let mut said = format!("{doubt} {doubt:?}");
    desk.write("real/Selin.csv", "Ayşe Yılmaz;1\n");
    for place in [place("Selin.csv", None), place("Selin", Some("Selin"))] {
        let real = desk.path("real");
        let confirmed = columns::confirm(&real, &columns, &[place], &mut rules.clone());
        let changed = confirmed.unwrap_err();
        assert!(changed.to_string().contains("number 1"), "{changed}");
        said += &format!("{changed} {changed:?}");
    }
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
        "[[file]]\nmatch = \"*\"\nheader_row = 1\nheadings = \"Selin\"",
        "[[file]]\nmatch = \"*\"\nheadings = [\"Selin\"]",
        "only_confirmed = \"Selin\"",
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

/// What a user can have confirmed as a heading somewhere, and what the first rows below have too.
const WORDS: [&str; 16] = [
    "Müdür",
    "Kod",
    "Kanser",
    "Yetkili",
    "Toni",
    "Tutar",
    "Zeynep Kaya",
    "Vestel",
    "52000",
    "1985",
    "Migren",
    "Ankara",
    "Gün Kalan",
    "Cari Müdür",
    "Tanı",
    "Adet",
];

/// Checks that every cell of the first row is one pseudonym in both copies of `real/b`.
fn assert_first_row_is_hidden(desk: &Desk, cells: usize) {
    let is_hidden = |cell: &str| {
        let parts = cell.split_once('_');
        parts.is_some_and(|(label, digits)| {
            let digits = digits.split('v').next().unwrap();
            ["Sütun", "Sayı", "Değer", "Kişi", "Firma"].contains(&label)
                && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    let csv = desk.text("masked/b.csv");
    let csv: Vec<_> = csv.lines().next().unwrap().split(';').collect();
    let xlsx = unpacked(&desk.read("masked/b.xlsx"));
    let row = xlsx.split("<row>").nth(1).unwrap().split("</row>").next();
    let texts = row.unwrap().split("</c>").filter(|cell| cell.contains('>'));
    let text = |cell: &str| {
        let cell = cell.trim_end_matches(|c| c != '<').trim_end_matches('<');
        let cell = cell.trim_end_matches("</is>").trim_end_matches("</t>");
        let cell = cell.trim_end_matches("</v>");
        cell.rsplit('>').next().unwrap().to_owned()
    };
    let xlsx: Vec<_> = texts.map(text).collect();
    assert_eq!((csv.len(), xlsx.len()), (cells, cells), "{xlsx:?}");
    for cell in csv.into_iter().chain(xlsx.iter().map(String::as_str)) {
        assert!(is_hidden(cell), "{cell}");
    }
}

/// Writes `rows` to `real/b.csv` and `real/b.xlsx`.
fn write_both(desk: &Desk, rows: &[Vec<String>]) {
    let lines: Vec<_> = rows.iter().map(|row| row.join(";")).collect();
    desk.write("real/b.csv", lines.join("\n"));
    let rows: Vec<Vec<&str>> = rows
        .iter()
        .map(|row| row.iter().map(String::as_str).collect())
        .collect();
    let rows: Vec<&[&str]> = rows.iter().map(Vec::as_slice).collect();
    desk.write("real/b.xlsx", workbook(&[("Ocak", &rows)], &[]));
}

/// A desk with a file whose confirmed headings are [`WORDS`], each shown with its numbers.
fn desk_with_words() -> (Desk, Rules) {
    let desk = Desk::in_process("");
    let numbers = ["1"; WORDS.len()].join(";");
    desk.write("real/a.csv", format!("{}\n{numbers}\n", WORDS.join(";")));
    let answers = WORDS.map(|word| all(word, Holds::Keep));
    let rules = answered(&desk, &Rules::default(), &answers);
    (desk, rules)
}

/// Tries every answer about the columns that only stand in tables without a confirmed header.
fn assert_nothing_can_be_answered(columns: &Columns, rules: &Rules) {
    let before = rules.to_toml().unwrap();
    for one in &columns.columns {
        let unconfirmed = one.places.iter().filter(|one| !one.confirmed);
        let places = unconfirmed.map(|one| Some(one.place.clone()));
        let everywhere = (!one.can_be_answered()).then_some(None);
        for place in places.chain(everywhere) {
            let answer = Answer {
                place,
                ..all(&one.name, Holds::Code)
            };
            let mut rules = rules.clone();
            let err = columns::answer(columns, &[answer], &mut rules).unwrap_err();
            assert!(err.to_string().ends_with("is not confirmed"), "{err}");
            assert!(rules.to_toml().unwrap() == before);
        }
    }
}

/// Also where each word of the row is a heading that the user confirmed in another file.
#[test]
fn nothing_of_a_row_is_shown_before_it_is_confirmed() {
    let (desk, rules) = desk_with_words();
    let mut seed = 7_u32;
    let mut random = |below: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as usize % below
    };
    for _ in 0..common::cases(40) {
        let width = 1 + random(5);
        let words = (0..2 * width).map(|_| WORDS[random(WORDS.len())].to_owned());
        let words: Vec<_> = words.collect();
        let rows: Vec<_> = words.chunks(width).map(<[_]>::to_vec).collect();
        write_both(&desk, &rows);
        let columns = read(&desk, &rules);
        let confirmed: Vec<_> = columns.tables.iter().map(|one| one.confirmed).collect();
        assert_eq!(confirmed, [true, false, false]);
        assert_nothing_can_be_answered(&columns, &rules);
        // An answer about the file with the header does not reach the others.
        let everywhere = WORDS.map(|word| all(word, Holds::Text));
        let mut rules = rules.clone();
        columns::answer(&columns, &everywhere, &mut rules).unwrap();
        there_and_back(&desk, &rules);
        assert_first_row_is_hidden(&desk, width);
    }
}

/// These went through as usual headings when their words decided.
#[test]
fn no_name_is_shown_before_its_row_is_confirmed() {
    let names = include_str!("../src/suspects/names.txt").lines();
    let names = names.filter(|line| !line.starts_with('#'));
    let names = names.flat_map(str::split_whitespace);
    let names: Vec<_> = names.map(|name| name.trim_end_matches('*')).collect();
    assert!(names.len() > 4000, "{}", names.len());
    let mut row: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(at, name)| format!("{name}{}", ["", " Kalan", " Müdür"][at % 3]))
        .collect();
    row.extend(
        [
            "Dmitri Volkov",
            "Şevki Kalan",
            "Gün Kalan",
            "Toni Kalan",
            "Kodi Kalan",
            "Ayu Kalan",
            "Cari Müdür",
            "Yetkili",
            "Müşteri No",
        ]
        .map(str::to_owned),
    );
    let width = row.len();
    let desk = Desk::in_process("");
    write_both(&desk, &[row, vec!["1".to_owned(); width]]);
    let columns = read(&desk, &Rules::default());
    assert!(columns.columns.iter().all(|one| !one.can_be_answered()));
    // The guess is there to be seen, and nobody can take it over.
    let known = column(&columns, "Müşteri No");
    assert_eq!(known.guess, Guess::Hide);
    let taken = all(&known.name, known.guess.holds().unwrap());
    let mut rules = Rules::default();
    assert!(columns::answer(&columns, &[taken], &mut rules).is_err());
    there_and_back(&desk, &rules);
    assert_first_row_is_hidden(&desk, width);
}

#[test]
fn a_confirmed_table_that_lost_its_header_is_hidden() {
    let head = ["Yetkili", "Müdür", "Kod", "Tutar"]
        .map(str::to_owned)
        .to_vec();
    let below = ["Kaan Uslu", "Elif", "3", "4"].map(str::to_owned).to_vec();
    for first in [
        ["Toni Kalan", "Zeynep", "52000", "1985"],
        ["Zeynep Kaya", "Müdür", "Kod", "Tutar"],
        // Only words of the header, but not all of them.
        ["Müdür", "Müdür", "Kod", "Tutar"],
        ["Kod", "Kod", "Kod", "Kod"],
    ] {
        let desk = Desk::in_process("");
        let first = first.map(str::to_owned).to_vec();
        write_both(&desk, &[head.clone(), first.clone(), below.clone()]);
        let answers: Vec<_> = head.iter().map(|name| all(name, Holds::Keep)).collect();
        let rules = answered(&desk, &Rules::default(), &answers);
        there_and_back(&desk, &rules);
        assert!(desk
            .text("masked/b.csv")
            .starts_with("Yetkili;Müdür;Kod;Tutar\n"));

        write_both(&desk, &[first, below.clone()]);
        // Masking does not depend on somebody who reads the columns before.
        there_and_back(&desk, &rules);
        assert_first_row_is_hidden(&desk, 4);
        let copies = desk.text("masked/b.csv") + &unpacked(&desk.read("masked/b.xlsx"));
        assert_eq!(holds(copies.as_bytes(), &["Kaan", "Uslu", "Elif"]), None);
        let columns = read(&desk, &rules);
        assert!(columns.tables.iter().all(|one| !one.confirmed));
        assert_nothing_can_be_answered(&columns, &rules);
    }
}

/// Tables and pivot tables of a workbook repeat the headings outside the cells.
#[test]
fn a_hidden_sheet_shows_no_heading_in_its_table() {
    let desk = Desk::in_process("");
    let open: &[&[&str]] = &[&["Müdür"], &["1"]];
    desk.write("real/a.xlsx", workbook(&[("Ocak", open)], &[]));
    let rules = answered(&desk, &Rules::default(), &[all("Müdür", Holds::Keep)]);
    let more = [
        (
            "xl/worksheets/_rels/sheet2.xml.rels",
            "<Relationships><Relationship Id=\"t\" Target=\"../tables/table1.xml\"/></Relationships>",
        ),
        (
            "xl/tables/table1.xml",
            "<table name=\"Tablo1\" displayName=\"Tablo1\" ref=\"A1:B2\"><tableColumns>\
             <tableColumn name=\"Müdür\"/><tableColumn name=\"Zeynep\"/></tableColumns></table>",
        ),
    ];
    let data: &[&[&str]] = &[&["Müdür", "Zeynep"], &["Sekreter", "Kaan"]];
    let sheets = [("Ocak", open), ("Mart", data)];
    desk.write("real/a.xlsx", workbook(&sheets, &more));
    let confirmed = read(&desk, &rules);
    let confirmed: Vec<_> = confirmed.tables.iter().map(|one| one.confirmed).collect();
    assert_eq!(confirmed, [true, false]);
    there_and_back(&desk, &rules);
    let copy = unpacked(&desk.read("masked/a.xlsx"));
    assert!(copy.contains("tableColumn name=\"Sütun_"), "{copy}");
    // Only the cell of the open sheet has it.
    assert_eq!(copy.matches("Müdür").count(), 1, "{copy}");
    assert_eq!(
        holds(copy.as_bytes(), &["Zeynep", "Sekreter", "Kaan"]),
        None
    );
}

#[test]
fn several_tables_are_confirmed_at_once_or_none() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Zırva;Fıstık\n3;5\n");
    desk.write("real/b.csv", "Rapor\nZırva;Tutar\n3;1.234,50\n4;20\n");
    let sheets: &[(&str, &[&[&str]])] = &[
        ("Ocak", &[&["Zırva"], &["3"]]),
        ("Mart", &[&["Kaan Uslu"], &["3"]]),
    ];
    desk.write("real/c.xlsx", workbook(sheets, &[]));
    let real = desk.path("real");
    let mut rules = Rules::default();
    let columns = read(&desk, &rules);
    let shown = [
        place("a.csv", None),
        place("b.csv", None),
        place("c.xlsx", Some("Ocak")),
    ];

    // One file gets another first row after it was shown.
    desk.write("real/b.csv", "Rapor\nToni;Tutar\n3;1.234,50\n4;20\n");
    let err = columns::confirm(&real, &columns, &shown, &mut rules).unwrap_err();
    assert!(err.to_string().contains("number 2"), "{err}");
    fs::remove_file(real.join("b.csv")).unwrap();
    assert!(columns::confirm(&real, &columns, &shown, &mut rules).is_err());
    let missing = [shown[0].clone(), place("yok.csv", None)];
    let err = columns::confirm(&real, &columns, &missing, &mut rules).unwrap_err();
    assert!(err.to_string().contains("number 2"), "{err}");
    // A row that the caller names without having seen it.
    let mut other = columns.clone();
    other.tables[0].header_row = 2;
    assert!(columns::confirm(&real, &other, &shown[..1], &mut rules).is_err());
    let nothing = Rules::default().to_toml().unwrap();
    assert_eq!(rules.to_toml().unwrap(), nothing);

    desk.write("real/b.csv", "Rapor\nZırva;Tutar\n3;1.234,50\n4;20\n");
    let columns = columns::confirm(&real, &columns, &shown, &mut rules).unwrap();
    let confirmed: Vec<_> = columns.tables.iter().map(|one| one.confirmed).collect();
    assert_eq!(confirmed, [true, true, true, false]);
    let answers = [all("Zırva", Holds::Keep), all("Tutar", Holds::Multiply)];
    columns::answer(&columns, &answers, &mut rules).unwrap();
    assert_eq!(unanswered(&read(&desk, &rules)), ["Fıstık", "Kaan Uslu"]);
    // The decimal sign was kept with the row.
    assert_eq!(there_and_back(&desk, &rules).not_numbers, 0);
    assert!(desk.text("masked/a.csv").starts_with("Zırva;Sütun_"));
    assert!(desk.text("masked/b.csv").contains("\nZırva;Tutar\n3;"));
    // To confirm the same again changes nothing.
    let mut again = rules.clone();
    columns::confirm(&real, &columns, &shown, &mut again).unwrap();
    let lines = |rules: &Rules| {
        let text = rules.to_toml().unwrap();
        let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    assert_eq!(lines(&again), lines(&rules));
}

/// The columns can say that a table is confirmed when these rules do not: they are the ones from before,
/// or somebody else's, or the user pointed to another row since.
#[test]
fn an_answer_needs_the_confirmation_in_the_rules_that_it_goes_into() {
    let desk = Desk::in_process("");
    let table = "Toni Kalan;kanser tedavisi\nKaan Uslu;grip tedavisi\n";
    desk.write("real/a.csv", table);
    let mut confirmed = Rules::default();
    let columns = confirm(&desk, &mut confirmed);
    assert!(columns.tables[0].confirmed);
    let here = place("a.csv", None);
    let mut moved = confirmed.clone();
    moved.set_header_row(&here, 2).unwrap();
    let by_hand = "[[file]]\nmatch = \"*\"\nheader_row = 1\n";
    let by_hand = Rules::parse(by_hand).unwrap();
    let name = "kanser tedavisi";
    for rules in [Rules::default(), moved, by_hand] {
        for answer in [
            all(name, Holds::Keep),
            only(name, here.clone(), Holds::Keep),
        ] {
            let mut answered = rules.clone();
            let err = columns::answer(&columns, &[answer], &mut answered).unwrap_err();
            assert!(err.to_string().ends_with("is not confirmed"), "{err}");
            assert_eq!(answered.to_toml().unwrap(), rules.to_toml().unwrap());
            let copy = desk_copy(&desk, &answered);
            let real = ["Toni", "kanser", "tedavisi", "Kaan", "grip"];
            assert_eq!(holds(copy.as_bytes(), &real), None, "{copy}");
        }
    }
    columns::answer(&columns, &[all(name, Holds::Keep)], &mut confirmed).unwrap();
    assert!(desk_copy(&desk, &confirmed).contains(";kanser tedavisi\n"));
}

/// Where the user points to another row, that one has to be seen too, and the old answers do not
/// open other tables meanwhile.
#[test]
fn another_header_row_takes_the_confirmation_back() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Kod;Müdür\nAdet;Yetkili\n271828;Kaan Uslu\n");
    let answers = [all("Kod", Holds::Keep), all("Adet", Holds::Keep)];
    let mut rules = answered(&desk, &Rules::default(), &answers[..1]);
    assert!(desk_copy(&desk, &rules).starts_with("Kod;Sütun_"));
    rules.set_header_row(&place("a.csv", None), 2).unwrap();
    let rules = Rules::parse(&rules.to_toml().unwrap()).unwrap();
    let hidden = ["Kod", "Müdür", "Adet", "Yetkili", "271828", "Kaan"];
    assert_eq!(holds(desk_copy(&desk, &rules).as_bytes(), &hidden), None);
    let columns = read(&desk, &rules);
    assert_eq!(columns.tables[0].headings(), ["Adet", "Yetkili"]);
    assert!(!columns.tables[0].confirmed);
    let rules = answered(&desk, &rules, &answers[1..]);
    let copy = desk_copy(&desk, &rules);
    assert!(copy.contains("\nAdet;"), "{copy}");
    assert_eq!(holds(copy.as_bytes(), &["Kod", "Müdür", "Yetkili"]), None);
}

/// The copy of `real/a.csv`.
fn desk_copy(desk: &Desk, rules: &Rules) -> String {
    there_and_back(desk, rules);
    desk.text("masked/a.csv")
}

/// Whoever writes the rules by hand sees the names of the columns, so nothing is confirmed there. A
/// file of the first version with screens has the same form.
#[test]
fn rules_without_headings_work_as_before() {
    let desk = Desk::in_process("");
    let table = "Rapor;\nYetkili;Tutar\nKaan Uslu;271828\n";
    desk.write("real/a.csv", table);
    desk.write("real/b.csv", table);
    let by_hand = "[[file]]\nmatch = \"*.csv\"\nheader_row = 2\n[file.columns]\n\
                   Yetkili = \"person\"\nTutar = \"keep\"\n";
    let mut rules = Rules::parse(by_hand).unwrap();
    assert!(!rules.to_toml().unwrap().contains("only_confirmed ="));
    there_and_back(&desk, &rules);
    for file in ["masked/a.csv", "masked/b.csv"] {
        let copy = desk.text(file);
        assert!(copy.contains("\nYetkili;Tutar\nKişi_"), "{copy}");
        assert!(copy.ends_with(";271828\n"), "{copy}");
    }
    // A screen asks all the same, and from then on every table needs it.
    let columns = read(&desk, &rules);
    assert!(columns.tables.iter().all(|one| !one.confirmed));
    let first = [place("a.csv", None)];
    columns::confirm(&desk.path("real"), &columns, &first, &mut rules).unwrap();
    there_and_back(&desk, &rules);
    assert!(desk.text("masked/a.csv").contains("\nYetkili;Tutar\n"));
    let copy = desk.read("masked/b.csv");
    assert_eq!(holds(&copy, &["Yetkili", "Tutar", "271828"]), None);
}

/// An agent works in a confirmed table, and its new column must not keep the amounts from coming
/// back.
#[test]
fn amounts_come_back_from_a_copy_with_a_new_column() {
    let desk = Desk::in_process("");
    desk.write("real/a.csv", "Tutar\n271828\n");
    let rules = answered(&desk, &Rules::default(), &[all("Tutar", Holds::Multiply)]);
    let copy = desk_copy(&desk, &rules);
    let (head, amount) = copy.trim_end().split_once('\n').unwrap();
    assert_ne!(amount, "271828");
    desk.write("masked/a.csv", format!("{head};Not\n{amount};yeni\n"));
    let keys = KeySource::Given(Key::from_hex(KEY).unwrap());
    let vault = Vault::open(&desk.path("safe/vault"), &keys).unwrap();
    let [masked, back] = ["masked", "back"].map(|folder| desk.path(folder));
    unmask(&masked, &back, &rules, &vault, Existing::Overwrite).unwrap();
    assert_eq!(desk.text("back/a.csv"), "Tutar;Not\n271828;yeni\n");
}

/// `Kadir.csv` and `Kadır.csv` have the same rules, so nobody may confirm one by the other.
#[test]
fn a_file_with_the_name_of_another_is_not_confirmed_with_it() {
    let desk = Desk::in_process("");
    desk.write("real/Kadir.csv", "Müdür\n1\n");
    desk.write("real/Kadır.csv", "Müdür\nSekreter\n");
    let columns = read(&desk, &Rules::default());
    let mut rules = Rules::default();
    let one = [place("Kadir.csv", None)];
    let err = columns::confirm(&desk.path("real"), &columns, &one, &mut rules).unwrap_err();
    assert_eq!(holds(err.to_string().as_bytes(), &["Kad", "Müdür"]), None);
    assert_eq!(unanswered(&read(&desk, &rules)), ["Müdür"]);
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
