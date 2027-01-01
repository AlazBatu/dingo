//! Known values in every company they can keep: glued to letters, digits, signs and each other. The
//! copies are searched here in a way of their own, which knows nothing of the program.

mod common;

use std::io::{Cursor, Read as _, Write as _};

use common::{printed, Desk};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"Not" = "text"
"Maaş" = "code"
"#;

const LONG: [&str; 6] = [
    "Arçelik",
    "Ayşe Yılmaz",
    "Işık Dağıtım A.Ş.",
    "Örnek-Gıda",
    "İPEK ŞAHİNGÖZ",
    "Çağrıbey",
];
const SHORT: [&str; 3] = ["Ali", "Kaya", "Can"];

/// The table that teaches the vault its names.
fn known() -> String {
    let rows = LONG.iter().chain(&SHORT).map(|name| format!("{name}\n"));
    "Yetkili\n".to_owned() + &rows.collect::<String>()
}

/// Small letters and digits only, one by one, without a table of Unicode.
fn bare(text: &str) -> String {
    let plain = |c: char| match c {
        'ç' | 'Ç' => 'c',
        'ğ' | 'Ğ' => 'g',
        'ı' | 'I' | 'İ' | 'i' => 'i',
        'ö' | 'Ö' => 'o',
        'ş' | 'Ş' => 's',
        'ü' | 'Ü' => 'u',
        c => c.to_ascii_lowercase(),
    };
    text.chars()
        .map(plain)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Every byte of the files in `folder` and of their names, with workbooks unzipped.
fn everything(desk: &Desk, folder: &str) -> Vec<(String, String)> {
    let mut all = Vec::new();
    for file in desk.files(folder) {
        all.push((file.clone(), file.clone()));
        let bytes = desk.read(&format!("{folder}/{file}"));
        if file.ends_with(".xlsx") {
            for (name, text) in unpack(&bytes) {
                all.push((format!("{file}: {name}"), text));
            }
        } else {
            all.push((file, String::from_utf8(bytes).unwrap()));
        }
    }
    all
}

fn assert_clean<'a>(desk: &Desk, values: impl IntoIterator<Item = &'a str>) {
    let values: Vec<_> = values.into_iter().map(bare).collect();
    for (place, text) in everything(desk, "masked") {
        let text = bare(&text);
        for value in &values {
            if let Some(at) = text.find(value.as_str()) {
                let around = &text[at.saturating_sub(20)..(at + value.len() + 20).min(text.len())];
                panic!("{value} is in {place}: {around}");
            }
        }
    }
}

fn assert_back(desk: &Desk) {
    desk.unmask();
    assert_eq!(desk.files("back"), desk.files("real"));
    for ((place, real), (_, back)) in everything(desk, "real")
        .into_iter()
        .zip(everything(desk, "back"))
    {
        for (real, back) in real.lines().zip(back.lines()) {
            assert_eq!(back, real, "{place}");
        }
        assert_eq!(back, real, "{place}");
    }
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A workbook with one sheet: the heading `Not`, then a cell for each text.
fn workbook(tab: &str, cells: &[String]) -> Vec<u8> {
    const MAIN: &str = "xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
        xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";
    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let row = |(at, text): (usize, &String)| {
        let text = escaped(text);
        format!(
            "<row r=\"{0}\"><c r=\"A{0}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{text}</t></is></c></row>\n",
            at + 2
        )
    };
    let rows: String = cells.iter().enumerate().map(row).collect();
    let parts = [
        (
            "[Content_Types].xml",
            "<Types><Default Extension=\"xml\" ContentType=\"application/xml\"/></Types>".to_owned(),
        ),
        (
            "xl/workbook.xml",
            format!(
                "<workbook {MAIN}><sheets><sheet name=\"{}\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>",
                escaped(tab)
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            format!(
                "<Relationships><Relationship Id=\"rId1\" Type=\"{REL}/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>"
            ),
        ),
        (
            "xl/worksheets/sheet1.xml",
            format!(
                "<worksheet {MAIN}><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>Not</t></is></c></row>\n\
                 {rows}</sheetData></worksheet>"
            ),
        ),
    ];
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in parts {
        let options = SimpleFileOptions::default();
        archive.start_file(name, options).unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

fn unpack(bytes: &[u8]) -> Vec<(String, String)> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let parts = (0..archive.len()).map(|index| {
        let mut file = archive.by_index(index).unwrap();
        let name = file.name().unwrap().to_string();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        (name, text)
    });
    parts.collect()
}

fn csv(cells: &[String]) -> String {
    let rows = cells
        .iter()
        .map(|cell| format!("\"{}\"\n", cell.replace('"', "\"\"")));
    "Not\n".to_owned() + &rows.collect::<String>()
}

/// Writes the texts into a file of each kind.
fn write_all(desk: &Desk, texts: &[String]) {
    desk.write("real/a.csv", csv(texts));
    desk.write("real/b.xlsx", workbook("Sheet1", texts));
    desk.write("real/c.txt", texts.join("\n;;;\n"));
    desk.write("real/d.md", texts.join("\n\n|\n\n"));
}

#[test]
fn the_cases_of_the_review_are_hidden_and_come_back() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", known());
    let texts = [
        "Arçelik2025 bütçesi",
        "TelAyşe Yılmaz",
        "2Ayşe Yılmaz",
        "AyşeYılmaz",
        "TelAli, Ali2, 2Kaya, AliTel",
    ]
    .map(str::to_owned);
    write_all(&desk, &texts);
    desk.write("real/Arçelik2025/x.txt", "bütçe");
    desk.write("real/Ayşe Yılmaz2.txt", "bütçe");
    desk.write("real/e.xlsx", workbook("Arçelik2025", &texts));
    let said = desk.mask();
    assert_clean(&desk, LONG.into_iter().chain(SHORT));
    assert!(!said.contains("inside other words"), "{said}");
    assert_back(&desk);
}

#[test]
fn endings_stay_outside_and_ordinary_words_stay_readable() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", known());
    let text = "Canlı yayın canlı kalite: kayak ve Arçelik'ten, Arçelikten, TelArçelikten.\n";
    desk.write("real/a.txt", text);
    desk.write("real/kalite/b.txt", "yok");
    let said = desk.mask();
    let masked = desk.text("masked/a.txt");
    for kept in [" canlı kalite: kayak ve ", "'ten, ", "ten, ", "lı yayın"] {
        assert!(masked.contains(kept), "{kept}: {masked}");
    }
    assert!(masked.ends_with("ten.\n"), "{masked}");
    // canlı, kalite and kayak, and the folder.
    assert!(said.contains("  a.txt: 3 inside other words\n"), "{said}");
    assert!(
        said.contains("  kalite/b.txt: 1 inside other words\n"),
        "{said}"
    );
    assert_back(&desk);
}

#[test]
fn what_is_left_as_it_is_gets_counted_without_its_value() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/0.csv",
        "Yetkili;Durum;Maaş\nHP;Beklemede;7500\nCan;Ertelendi;45000\n",
    );
    desk.write(
        "real/a.txt",
        "HP yazıcı ertelendi, 7500 lira, 45.000 lira. Kaç Can var, içecan?",
    );
    let said = desk.mask();
    let line = "  a.txt: 1 inside other words, 2 too short, 1 from places without a rule\n";
    assert!(said.contains(line), "{said}");
    for value in ["HP", "Ertelendi", "ertelendi", "7500", "45.000", "45000"] {
        assert!(!said.contains(value), "{value}: {said}");
    }
    let masked = desk.text("masked/a.txt");
    assert!(
        !masked.contains("45.000") && masked.contains(" 7500 lira"),
        "{masked}"
    );
    assert_back(&desk);
}

#[test]
fn a_name_that_the_check_alone_can_read_refuses_the_file() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", known());
    // Wide letters, which the search does not turn into others.
    let wide = "Ａｒｃｅｌｉｋ";
    desk.write("real/a.txt", format!("bütçe {wide} için"));
    desk.write("real/b.csv", format!("Not\n{wide}\n"));
    desk.write("real/c.xlsx", workbook("Sheet1", &[wide.to_owned()]));
    desk.write("real/d.xlsx", workbook(wide, &["yok".to_owned()]));
    desk.write(&format!("real/{wide}.txt"), "yok");
    desk.write(&format!("real/{wide}.pdf"), "yok");
    desk.write("real/Ayşe/Yılmaz.txt", "yok");
    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(said.matches("a real value is left in").count(), 5, "{said}");
    assert!(!said.contains(wide) && !said.contains("Ayşe"), "{said}");
    // The name of a sheet is hidden as a whole.
    assert_eq!(desk.files("masked"), ["0.csv", "d.xlsx"]);
}

#[test]
fn ids_places_and_formats_of_a_workbook_are_no_names() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", "Yetkili\nAda\nEce\nCan\nLight Medium\n");
    let bytes = workbook("Sheet1", &["yok".to_owned()]);
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in unpack(&bytes) {
        let text = text.replace(
            "</worksheet>",
            "<tabColor rgb=\"FF00ADA0\"/><x uid=\"{00ECE0AA-1ADA-4000-9ECE-0123456789AB}\"/>\
             <selection activeCell=\"CAN5\" sqref=\"CAN5:ADA7\"/>\
             <conditionalFormatting sqref=\"CAN5\"><cfRule><formula>CAN5+$ADA$1</formula></cfRule></conditionalFormatting>\
             <tableStyleInfo name=\"TableStyleMedium2\"/></worksheet>",
        );
        archive
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    desk.write("real/a.xlsx", archive.finish().unwrap().into_inner());
    desk.mask();
    assert_eq!(desk.files("masked"), ["0.csv", "a.xlsx"]);
}

/// An attribute that is in no list of the formats, with a number or a code of the vault.
#[test]
fn a_number_or_a_code_in_an_unknown_attribute_refuses_the_workbook() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/0.csv",
        "Yetkili;Maaş\nDede55;4500012345\nFadede;45000\nAda;1\nBE12AF99;2\n",
    );
    let cases = [
        ("a", "4500012345", false),
        ("b", "Dede55", false),
        ("c", "fadede", false),
        ("d", "be12af99", false),
        // Sizes and colors hold short numbers and names by chance.
        ("e", "45000", true),
        ("f", "FF00ADA0", true),
        ("g", "{00ECE0AA-1ADA-4000-9ECE-0123456789AB}", true),
    ];
    for (file, value, _) in cases {
        let bytes = workbook("Sheet1", &["yok".to_owned()]);
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in unpack(&bytes) {
            let text = text.replace("</worksheet>", &format!("<x own=\"{value}\"/></worksheet>"));
            archive
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            archive.write_all(text.as_bytes()).unwrap();
        }
        let bytes = archive.finish().unwrap().into_inner();
        desk.write(&format!("real/{file}.xlsx"), bytes);
    }
    printed(&desk.run(&["mask", "real", "masked"]), 3);
    let kept = cases.iter().filter(|(_, _, stays)| *stays);
    let kept = kept.map(|(file, _, _)| format!("{file}.xlsx"));
    let wanted: Vec<_> = ["0.csv".to_owned()].into_iter().chain(kept).collect();
    assert_eq!(desk.files("masked"), wanted);
}

/// Reading the rest of the word again for each name in it took a minute for 125 KB.
#[test]
fn the_time_for_names_without_a_space_grows_with_their_length() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", known());
    let mask = |size: usize| {
        let word = |names: &[&str]| names.concat().repeat(size / names.concat().len());
        desk.write(
            "real/a.txt",
            word(&["AyşeYılmaz", "Arçelik", "Ali", "Kaya", "Can"]),
        );
        desk.write("real/b.txt", word(&["ayşeyılmaz", "ali", "arçeliği"]));
        desk.write("real/c.txt", word(&["Ali2", "Kaya7", "Can\u{ad}"]));
        let start = std::time::Instant::now();
        desk.mask();
        start.elapsed()
    };
    // Eight times the text takes about eight times as long, on any computer. Reading again for
    // each name would take up to 64 times as long. Something else can hold up one of the tries.
    let tries: Vec<_> = (0..3).map(|_| (mask(30_000), mask(240_000))).collect();
    let in_step = tries.iter().any(|(short, long)| *long < *short * 16);
    assert!(in_step, "{tries:?}");
    for file in ["a", "b", "c"] {
        let masked = desk.text(&format!("masked/{file}.txt"));
        assert!(!bare(&masked).contains("yilmaz"), "{file}");
    }
    assert_back(&desk);
}

/// The digits of one that only looks like a pseudonym hold the next one, until they are replaced.
#[test]
fn text_that_looks_like_pseudonyms_in_a_row_comes_back() {
    let desk = Desk::new(RULES);
    let rows: String = (0..700).map(|at| format!("Ad Soyad {at}\n")).collect();
    desk.write("real/0.csv", format!("Yetkili\nArçelik\n{rows}"));
    let rows = (0..1000).map(|at| format!("ArçeliktenFirma_37Kişi_{at:03}\n"));
    desk.write("real/a.txt", rows.collect::<String>());
    desk.mask();
    assert_back(&desk);
}

/// A small generator, so that a failure can be repeated.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % sides
    }

    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.roll(of.len())]
    }

    /// Another spelling: capitals, and signs between the words or inside them.
    fn spelled(&mut self, value: &str) -> String {
        let value = match self.roll(4) {
            0 => value.to_uppercase(),
            1 => value.replace(' ', ""),
            2 => value.replace(' ', self.one_sign()),
            _ => value.to_owned(),
        };
        if self.roll(4) > 0 {
            return value;
        }
        let at = 1 + self.roll(value.chars().count() - 1);
        let (at, _) = value.char_indices().nth(at).unwrap();
        format!("{}{}{}", &value[..at], self.one_sign(), &value[at..])
    }

    fn one_sign(&mut self) -> &'static str {
        self.one(&["-", "_", "  ", ".", "**", "\u{ad}", "\n", " / ", "\u{200b}"])
    }
}

const SIGNS: [&str; 12] = [
    "", " ", "_", "-", ".", "'", "(", ")", "**", " ; ", "\"", "&",
];

/// Words of letters that are in no name together, so that no value comes about by chance.
fn texts(dice: &mut Dice, count: usize) -> Vec<String> {
    let letters = ["tuv", "Tuv", "ov", "TUV", "z", "o\u{308}"];
    let digits = ["2", "2025", "07"];
    let endings = ["ten", "'ten", "nin", "'nin", "a", "lar", "2'ye"];
    let text = |dice: &mut Dice| {
        let mut text = String::new();
        for _ in 0..1 + dice.roll(4) {
            let is_short = dice.roll(3) == 0;
            let name = dice.one(if is_short { &SHORT } else { &LONG });
            // Small letters hold a short name, which is the case that is only counted.
            let mut before = [&SIGNS[..], &digits].concat();
            let mut after = before.clone();
            if !is_short {
                before.extend(letters);
                after.extend(letters);
                after.extend(endings);
            }
            let (before, after) = (dice.one(&before), dice.one(&after));
            let name = dice.spelled(name);
            if is_short {
                text.push(' ');
            }
            // The next name starts with a capital, so it stands apart from this one.
            text.push_str(&format!("{before}{name}{after}"));
            if is_short || dice.roll(2) == 0 {
                text.push(' ');
            }
        }
        text
    };
    (0..count).map(|_| text(dice)).collect()
}

#[test]
fn no_known_name_stays_whatever_touches_it() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", known());
    let mut dice = Dice(0x5eed_1234_5678_9abc);
    let texts = texts(&mut dice, 3000);
    write_all(&desk, &texts);
    for (index, text) in texts.iter().take(60).enumerate() {
        let name: String = text
            .chars()
            .filter(|c| !"\n\"\u{ad}\u{200b}/*".contains(*c))
            .collect();
        desk.write(&format!("real/{index} {name}/{index} {name}.txt"), "yok");
    }
    let said = desk.mask();
    assert_clean(&desk, LONG.into_iter().chain(SHORT));
    for value in LONG {
        assert!(!bare(&said).contains(&bare(value)), "{value}: {said}");
    }
    assert_back(&desk);
}
