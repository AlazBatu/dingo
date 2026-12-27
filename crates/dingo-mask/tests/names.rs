//! One value in many spellings: the agent sees one name, and each spelling comes back as it was.

mod common;

use common::Desk;

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"Maaş" = "code"
"Telefon" = { kind = "Hat" }
"Sınıf" = { kind = "Not" }
"Not" = "text"
"#;

/// The pseudonym without the number of its spelling: what an agent has to compare.
fn who(pseudonym: &str) -> &str {
    let (label, digits) = pseudonym.split_once('_').expect(pseudonym);
    let end = digits.find(|c: char| !c.is_ascii_digit());
    &pseudonym[..label.len() + 1 + end.unwrap_or(digits.len())]
}

/// Every pseudonym in `text`, with the number of its spelling.
fn pseudonyms(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for (line, _) in text.match_indices('_') {
        let before = &text[..line];
        let label = before.trim_end_matches(char::is_alphabetic).len();
        let rest = &text[line + 1..];
        let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
        let mut end = digits(rest);
        if rest[end..].starts_with('v') && digits(&rest[end + 1..]) > 0 {
            end += 1 + digits(&rest[end + 1..]);
        }
        found.push(&text[label..line + 1 + end]);
    }
    found
}

fn assert_back(desk: &Desk) {
    desk.unmask();
    assert_eq!(desk.files("back"), desk.files("real"));
    for file in desk.files("real") {
        let real = desk.text(&format!("real/{file}"));
        assert_eq!(desk.text(&format!("back/{file}")), real, "{file}");
    }
}

#[test]
fn every_spelling_of_a_value_has_one_identity_and_comes_back() {
    let desk = Desk::new(RULES);
    let cells = [
        "Ayşe Yılmaz",
        "AYŞE YILMAZ",
        "AYSE YILMAZ",
        "ayse.yilmaz",
        "Ayşe  Yılmaz",
        "Ays\u{327}e Yılmaz",
        "AyşeYılmaz",
        "Ayşe-Yılmaz",
    ];
    desk.write("real/a.csv", format!("Yetkili\n{}\n", cells.join("\n")));
    let texts = [
        "ayse_yilmaz geldi",
        "(AYŞE YILMAZ)",
        "Ayşe\nYılmaz'ın",
        "AYSEYILMAZ",
    ];
    desk.write("real/b.txt", texts.join("\n\n"));
    desk.write("real/Ayse Yilmaz/not.txt", "yok");
    let said = desk.mask();
    let table = desk.text("masked/a.csv");
    let note = desk.text("masked/b.txt");
    let folder = &desk.files("masked")[0];
    let all = [&*table, &*note, folder].map(pseudonyms).concat();
    assert_eq!(all.len(), 13, "{all:?}");
    for name in &all {
        assert_eq!(who(name), who(all[0]), "{all:?}");
    }
    let spellings: std::collections::BTreeSet<_> = all.iter().collect();
    assert_eq!(
        spellings.len(),
        12,
        "only one spelling is there twice: {all:?}"
    );
    assert!(said.contains("another spelling"), "{said}");
    assert_back(&desk);

    // Another run gives every spelling the same pseudonym again.
    desk.mask();
    assert_eq!(desk.text("masked/a.csv"), table);
    assert_eq!(desk.text("masked/b.txt"), note);
}

#[test]
fn a_softened_name_and_one_with_text_around_it_are_the_same_company() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Müşteri\nArçelik\nArkas\n");
    desk.write(
        "real/b.txt",
        "Arçeliği aradım, Arçelik2025 bütçesi, TelArçelik, ArçelikArkas.",
    );
    desk.mask();
    let table = desk.text("masked/a.csv");
    let note = desk.text("masked/b.txt");
    let company = who(pseudonyms(&table)[0]);
    let found = pseudonyms(&note);
    for name in &found[..3] {
        assert_eq!(who(name), company, "{note}");
    }
    assert!(note.contains("i aradım"), "{note}");
    // Two names in one word: which one it is has no answer.
    let both: Vec<_> = pseudonyms(&table).into_iter().map(who).collect();
    assert_eq!(found.len(), 5, "{note}");
    assert_eq!([who(found[3]), who(found[4])], both[..], "{note}");
    assert_back(&desk);
}

#[test]
fn values_that_differ_in_a_sign_or_a_number_stay_apart() {
    let desk = Desk::new(RULES);
    let marks = [
        "Ürün A+",
        "Ürün A-",
        "Ürün A",
        "Depo 1.5",
        "Depo 15",
        "Depo 1-5",
        "A+",
        "A-",
        "Depo -1",
        "Depo 1",
        "R&D",
        "RD",
        "%5 kota",
        "5 kota",
    ];
    desk.write("real/a.csv", format!("Sınıf\n{}\n", marks.join("\n")));
    let pay = ["45000", "-45000", "450.00", "45.000", "45.000,00"];
    desk.write("real/b.csv", format!("Maaş;x\n{}\n", pay.join(";\n") + ";"));
    let people = ["Kadir Şen", "Kadir Şan", "Can Er", "Caner"];
    desk.write("real/c.csv", format!("Yetkili\n{}\n", people.join("\n")));
    desk.mask();
    for (file, count) in [("a", marks.len()), ("b", pay.len()), ("c", people.len())] {
        let table = desk.text(&format!("masked/{file}.csv"));
        let rows = table.split_once('\n').unwrap().1.lines();
        let names: std::collections::BTreeSet<_> = rows.map(|row| who(row).to_owned()).collect();
        assert_eq!(names.len(), count, "{table}");
    }
    assert_back(&desk);
}

#[test]
fn an_address_and_a_phone_number_have_one_identity_too() {
    let desk = Desk::new(RULES);
    let text = "0532 123 45 67, 05321234567, +90 532 123 45 67, 0532-123-45-67;\n\
                ayse@ornek.com AYSE@ORNEK.COM; a.yse@ornek.com";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = pseudonyms(&masked);
    assert_eq!(found.len(), 7, "{masked}");
    for name in &found[..4] {
        assert_eq!(who(name), who(found[0]), "{masked}");
    }
    assert_eq!(who(found[4]), who(found[5]), "{masked}");
    assert_ne!(who(found[4]), who(found[6]), "{masked}");
    assert_back(&desk);
}

/// `_2` is what people and agents write after a name, so it is never a spelling.
#[test]
fn what_stands_after_a_pseudonym_is_not_taken_for_a_spelling() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Yetkili\nAyşe Yılmaz\nAYSE YILMAZ\n");
    let text = "Ayşe Yılmaz_2 Ayşe Yılmaz_v2 Ayşe Yılmazv2 Ayşe Yılmaz2 Ayşe Yılmaz've \
                05321234567v2 05321234567V22 Kişi_014v2 Kişi_014V3";
    desk.write("real/b.txt", text);
    desk.write("real/Ayşe Yılmaz_2.txt", "yok");
    desk.write("real/Ayşe Yılmazv2.txt", "yok");
    desk.mask();
    assert_back(&desk);

    // An agent changes capitals, adds an ending, or drops the number of the spelling.
    let table = desk.text("masked/a.csv");
    let second = table.lines().nth(2).unwrap();
    assert!(second.contains('v'), "{second}");
    let first = who(second);
    let (upper, lower) = (second.to_uppercase(), second.to_lowercase());
    let escaped = second.replace('_', "\\_");
    let text = format!("{upper} {lower}'ye {escaped}ye {first}_v2 {first}v {first}v99 {first}");
    desk.write("masked/c.md", text);
    let said = desk.unmask();
    assert_eq!(
        desk.text("back/c.md"),
        format!(
            "AYSE YILMAZ AYSE YILMAZ'ye AYSE YILMAZye Ayşe Yılmaz_v2 Ayşe Yılmazv {first}v99 \
             Ayşe Yılmaz"
        )
    );
    assert!(said.contains(&format!("  {first}v99\n")), "{said}");
}

/// Made by the program before spellings had numbers, with the rules and the names below.
const OLD_VAULT: &str = "\
64696e676f2d6d61736b207661756c7420310a87a7fc9be9550d36746ceeb9f1078a1f01bedcc9463fdb71cb3525f3c0 \
d8c16c86ca445e7b1267b66549295f332be128fea0dde7486768f5e85dda73e66690a22f3d8aff36bec473bf003cf522 \
b7454ff41903735989de862e417aa0c71b92ec67e089c17ee05a880924c4b336a2c1fcba0e4f37af5b4c1de5a5948de5 \
d8268e193d0407a3423c658029d69966a43e26be9dbf3f9d2656b7d1b1215d235cb88268425cdf00aae7f098b1f539f4 \
9ea230360bd6ef51791ac72338b6db48c95be65dd4091a734e787d1adce9cf193cc1a47fbf54c4c574c3ee7ed7f14182 \
39de87eb5829cb711860a09dcec8ca53378f9055ebbd3e7220011bfbcaf2f184755f62183391b5dd88597dcc653b57cd \
09fd6e75d64e07155c8bae73f52cf4a4bb3a6d0a8d1a8e10b0e1ffe79b41814acefde45bfa52e8d1c6f662d5fa0410e2 \
295f35aa44f179d3653ab754e94a4702913920d8d6594d0332a3854a8a0ef0a4651d2b5afba1c213de43acc192a0c504 \
acfc7726ef62fce9d363156e9dfaa39472d7e9d0d7d57e10e1b68c2e8acad6b00954b015ce0c4723b319c8ed6786825c \
bff51ba5650d2efad570ed5eeac8958e085a712eff1c64ce622a6da4fbc972f1c6745333e54d482f743fd54dfa54f7b0 \
d9c435f68cca17c3c6b58f884c19dc7709b1bd6052636db9a020b036141cefa726be28e2069127fb3d498d2ada9f0d11 \
8c411b9593c27a17b3dfbd5cf90d5cda4e8372ab6093e2e750f64f2bdf09a028b6e39cdd08733453d198fecf5b868733 \
29304e04d2c059d6293cd8592bbfa36d9af5bcd0d8cd8e81315905e2cfb8c988a17068c21b402323e8e4f3eab6975162 \
8d256b2f39f4a034d9b0f4900fe062443e093c2a4ff2c5f15d1d360c6b61f7e17f6ccb7b09ca36ba744a6e2a0f4a2451 \
a756e67e361525f4591173e01988e60687d1dbac3762e9b0703a3770450da008c567e3cd31648129afcbc7a61f294d8e \
f502dde9fabcec02c786f54dd5b9c2113c994bf2";

#[test]
fn a_vault_of_the_first_version_opens_and_its_copies_come_back() {
    let desk = Desk::new(RULES);
    let digits: String = OLD_VAULT.split_whitespace().collect();
    let bytes = (0..digits.len()).step_by(2);
    let bytes = bytes.map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap());
    desk.write("safe/vault", bytes.collect::<Vec<u8>>());
    let old = "Yetkili;Müşteri\nKişi_133;Firma_551\nKişi_147;Firma_551\nKişi_074;Firma_667\n";
    desk.write("masked/a.csv", old);
    desk.write("masked/b.txt", "Kişi_441 ve Kişi_133'ın notu\n");
    let real = "Yetkili;Müşteri\nAyşe Yılmaz;Örnek Gıda A.Ş.\nAYSE YILMAZ;Örnek Gıda A.Ş.\n\
                Can Öz;ORNEK GIDA A.Ş.\n";
    let note = "ayse.yilmaz ve Ayşe Yılmaz'ın notu\n";
    desk.unmask();
    assert_eq!(desk.text("back/a.csv"), real);
    assert_eq!(desk.text("back/b.txt"), note);

    // A new copy keeps the first pseudonym, and the other spellings join it.
    desk.write("real/a.csv", real);
    desk.write("real/b.txt", note);
    desk.mask();
    let table = desk.text("masked/a.csv");
    let rows: Vec<Vec<_>> = table.lines().map(|row| row.split(';').collect()).collect();
    assert_eq!(rows[1], ["Kişi_133", "Firma_551"]);
    assert_eq!(
        [who(rows[2][0]), who(rows[3][1])],
        ["Kişi_133", "Firma_551"]
    );
    assert_eq!(rows[3][0], "Kişi_074");
    let text = desk.text("masked/b.txt");
    let names: Vec<_> = pseudonyms(&text).into_iter().map(who).collect();
    assert_eq!(names, ["Kişi_133"; 2], "{text}");
    assert_back(&desk);
    // The copies of the old program still come back.
    desk.write("masked/a.csv", old);
    desk.unmask();
    assert_eq!(desk.text("back/a.csv"), real);
}
