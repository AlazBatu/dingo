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

/// Masks `text` beside a table and gives what became of it.
fn masked(table: &str, text: &str) -> (Desk, String, String) {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", table);
    desk.write("real/b.txt", text);
    let said = desk.mask();
    let masked = desk.text("masked/b.txt");
    assert_back(&desk);
    (desk, masked, said)
}

/// The pseudonym in each row of the first column.
fn rows(desk: &Desk) -> Vec<String> {
    let table = desk.text("masked/a.csv");
    let rows = table.lines().skip(1);
    rows.map(|row| row.split(';').next().unwrap().to_owned())
        .collect()
}

fn digits(pseudonym: &str) -> &str {
    who(pseudonym).split_once('_').unwrap().1
}

#[test]
fn a_company_is_known_without_its_ending_and_with_another_spelling_of_it() {
    let table = "Müşteri\nÖrnek Gıda San. ve Tic. A.Ş.\n";
    let short = [
        "Örnek Gıda'ya",
        "ÖRNEK GIDA",
        "ÖrnekGıda",
        "Örnek Gıdanın",
        "(Örnek_Gıda)",
        "ornekgida",
    ];
    let whole = [
        "ORNEK GIDA SAN.TIC.AS",
        "Örnek Gıda Sanayi ve Ticaret Anonim Şirketi",
        "Örnek Gıda A.Ş.'nin",
        "Örnek Gıda SAN VE TİC AŞ",
        "ÖRNEK GIDA SANAYİ TİCARET A.Ş",
        "Örnek Gıda AŞ'ye",
    ];
    let text = short
        .iter()
        .chain(&whole)
        .map(|name| format!("Bugün {name} geldi."));
    let (desk, masked, _) = masked(table, &text.collect::<Vec<_>>().join("\n\n"));
    let company = rows(&desk).remove(0);
    let names = pseudonyms(&masked);
    assert_eq!(names.len(), short.len() + whole.len(), "{masked}");
    for name in &names[..short.len()] {
        assert_eq!(
            who(name),
            format!("FirmaKısa_{}", digits(&company)),
            "{masked}"
        );
    }
    for name in &names[short.len()..] {
        assert_eq!(who(name), company, "{masked}");
    }
    assert!(
        masked.contains("'ya geldi.") && masked.contains("'nin geldi."),
        "{masked}"
    );
}

#[test]
fn the_same_company_in_two_tables_is_one() {
    let table = "Müşteri\nÖrnek Gıda\nORNEK GIDA SAN.TIC.AS\nÖrnek Gıda San. ve Tic. A.Ş.\n\
                 Örnek Gıda Anonim Şirketi\nBaşka Gıda A.Ş.\nBaşka Gıda Ltd. Şti.\nBaşka Gıda\n";
    let (desk, _, _) = masked(table, "yok");
    let rows = rows(&desk);
    for row in &rows[1..4] {
        assert_eq!(digits(row), digits(&rows[0]), "{rows:?}");
    }
    assert!(
        rows[0].starts_with("FirmaKısa_") && rows[1].starts_with("Firma_"),
        "{rows:?}"
    );
    // Two companies, and a name that both have.
    let all: std::collections::BTreeSet<_> = rows[4..].iter().map(|row| digits(row)).collect();
    assert_eq!(all.len(), 3, "{rows:?}");
    assert!(rows[6].starts_with("BelirsizFirma_"), "{rows:?}");
}

#[test]
fn a_person_is_known_with_the_last_name_first_and_with_initials() {
    let table = "Yetkili\nAyşe Yılmaz\nMehmet Can Öztürk\n";
    let whole = [
        "Yılmaz Ayşe",
        "YILMAZ, Ayşe",
        "YILMAZ Ayşe'nin",
        "yilmaz ayse",
        "Sn. Ayşe Yılmaz",
    ];
    let short = [
        "A. Yılmaz",
        "A.Yılmaz'ın",
        "A YILMAZ",
        "Yılmaz A.",
        "YILMAZ, A.",
        "a.yilmaz",
    ];
    let other = [
        "Mehmet Öztürk",
        "M. C. Öztürk",
        "M. Can Öztürk",
        "Mehmet C. Öztürk",
        "M. Öztürk",
    ];
    let text = [&whole[..], &short, &other].concat();
    let text: Vec<_> = text
        .iter()
        .map(|name| format!("Bugün {name} geldi."))
        .collect();
    let (desk, masked, _) = masked(table, &text.join("\n\n"));
    let rows = rows(&desk);
    let names = pseudonyms(&masked);
    assert_eq!(names.len(), text.len(), "{masked}");
    let (whole, rest) = names.split_at(whole.len());
    let (short, other) = rest.split_at(short.len());
    for name in whole {
        assert_eq!(who(name), rows[0], "{masked}");
    }
    for name in short {
        assert_eq!(
            who(name),
            format!("KişiKısa_{}", digits(&rows[0])),
            "{masked}"
        );
    }
    for name in other {
        assert_eq!(
            who(name),
            format!("KişiKısa_{}", digits(&rows[1])),
            "{masked}"
        );
    }
}

#[test]
fn what_only_looks_like_a_short_form_stays() {
    let table = "Yetkili;Müşteri\nAyşe Yılmaz;Örnek Gıda A.Ş.\nOkan Deniz;Kaya Yapı A.Ş.\n";
    let text = "Yılmaza dedi ki, bu a yılmaz bir iştir. O deniz çok derin.\n\
                Ahmet. Yılmaz A Blok. örnek. gıda alımı yapı ve örnek. gıda.\n\
                kaya. yapı malzemesi";
    let (_, masked, said) = masked(table, text);
    assert_eq!(pseudonyms(&masked), [""; 0], "{masked}");
    assert!(
        said.contains("b.txt: ") && said.contains("one name alone, or an ordinary word"),
        "{said}"
    );
}

#[test]
fn a_name_that_two_have_is_hidden_and_belongs_to_neither() {
    let table =
        "Yetkili;Müşteri\nElif Karataş;Örnek Gıda A.Ş.\nEmre Karataş;Örnek Gıda Ltd. Şti.\n";
    let text = "E. Karataş geldi.\n\nÖrnek Gıda aradı.\n\nE. KARATAŞ gitti.\n\n\
                Örnek Gıda Ltd. ve Örnek Gıda A.Ş. ayrı.\n\nEl. Karataş";
    let (desk, masked, said) = masked(table, text);
    let names = pseudonyms(&masked);
    let table = desk.text("masked/a.csv");
    let known: Vec<_> = pseudonyms(&table).into_iter().map(digits).collect();
    assert!(
        names[0].starts_with("BelirsizKişi_") && names[1].starts_with("BelirsizFirma_"),
        "{masked}"
    );
    assert_eq!(who(names[0]), who(names[2]), "{masked}");
    assert!(
        !known.contains(&digits(names[0])) && !known.contains(&digits(names[1])),
        "{masked}"
    );
    assert_eq!(
        [digits(names[3]), digits(names[4])],
        [known[3], known[1]],
        "{masked}"
    );
    assert!(said.contains("fit several people or companies: "), "{said}");
}

#[test]
fn one_name_alone_is_hidden_near_the_whole_one_and_counted_elsewhere() {
    let desk = Desk::new(RULES);
    let people = "Yetkili;Not\nElif Karataş;Elif aradı, Karataş Hanım'ın notu\n\
                  Emre Karataş;Karataş ödedi\nAyşe Yılmaz;\n";
    desk.write("real/a.csv", people);
    // The nearest whole name says who it is.
    desk.write(
        "real/b.txt",
        "Elif Karataş geldi. Karataş'a sorduk, Elif biliyor.\n\n\
         Emre Karataş gitti. Karataş dönecek.\n\nKarataş kim?",
    );
    desk.write("real/c.txt", "Karataş aradı, Ayşe de; elif yok.");
    desk.write("real/d.txt", "Karataş Hanım aradı. Sn. Yılmaz da.");
    desk.write("real/e.txt", "Ayşe Yılmaz ve Ayşe Kaya");
    let said = desk.mask();
    let table = desk.text("masked/a.csv");
    let rows: Vec<Vec<_>> = table.lines().map(pseudonyms).collect();
    let (elif, emre) = (digits(rows[1][0]), digits(rows[2][0]));
    assert_eq!(who(rows[1][1]), format!("KişiAd_{elif}"), "{table}");
    assert_eq!(who(rows[1][2]), format!("KişiSoyad_{elif}"), "{table}");
    assert_eq!(who(rows[2][1]), format!("KişiSoyad_{emre}"), "{table}");
    let text = desk.text("masked/b.txt");
    let names: Vec<_> = pseudonyms(&text).into_iter().map(who).collect();
    assert_eq!(
        names[1..3],
        [format!("KişiSoyad_{elif}"), format!("KişiAd_{elif}")],
        "{text}"
    );
    assert_eq!(names[4], format!("KişiSoyad_{emre}"), "{text}");
    assert!(names[5].starts_with("BelirsizKişiSoyad_"), "{text}");
    // Far from any whole name it can be anybody.
    assert_eq!(desk.text("masked/c.txt"), desk.text("real/c.txt"));
    assert!(
        said.contains("  c.txt: 3 one name alone, or an ordinary word\n"),
        "{said}"
    );
    // A title says that it is a person, but not which one.
    let text = desk.text("masked/d.txt");
    let names = pseudonyms(&text);
    assert_eq!(names.len(), 2, "{text}");
    assert!(
        names
            .iter()
            .all(|name| name.starts_with("BelirsizKişiSoyad_")),
        "{text}"
    );
    let text = desk.text("masked/e.txt");
    assert!(
        pseudonyms(&text)[1].starts_with("BelirsizKişiAd_"),
        "{text}"
    );
    assert_back(&desk);
}

#[test]
fn a_company_called_like_an_ordinary_word_leaves_the_word_alone() {
    let table = "Müşteri\nGüven Ltd. Şti.\nHayat A.Ş.\nEge Tic. A.Ş.\nArkas A.Ş.\n";
    let text = "Karşılıklı güven esastır, hayat güzel. Bugün Güven aradı, Güven'in malı geldi.\n\
                Güven ltd. ödedi. Arkas ve arkas geldi. Tatilde Ege kıyısındaydık.\n\
                Hayat devam ediyor.";
    let (desk, masked, said) = masked(table, text);
    for kept in [
        "Karşılıklı güven esastır, hayat güzel.",
        " Ege kıyısında",
        "Hayat devam",
    ] {
        assert!(masked.contains(kept), "{kept}: {masked}");
    }
    let rows = rows(&desk);
    let names: Vec<_> = pseudonyms(&masked).into_iter().map(digits).collect();
    let (guven, arkas) = (digits(&rows[0]), digits(&rows[3]));
    assert_eq!(names, [guven, guven, guven, arkas, arkas], "{masked}");
    assert!(
        said.contains("  b.txt: 4 one name alone, or an ordinary word\n"),
        "{said}"
    );
}

#[test]
fn an_ordinary_word_is_no_name_in_small_letters_or_other_ones() {
    let table = "Yetkili\nŞen\nGül\nEkim\nKarataş\nCan\nIşık\n";
    let text =
        "sen de gel, Senin raporun. 15 Ekim 2026, kara taş kaplama, gül gibi, can sıkıntısı.\n\
                Şen, Gül, Ekim'in, KARATAŞ, Can, ISIK ve isik, Şen'i.";
    let (_, masked, said) = masked(table, text);
    let (words, names) = masked.split_once('\n').unwrap();
    assert_eq!(words, text.lines().next().unwrap());
    assert_eq!(pseudonyms(names).len(), 8, "{masked}");
    assert!(
        said.contains("  b.txt: 1 inside other words, 5 one name alone, or an ordinary word\n"),
        "{said}"
    );
}

/// Without the search that hides, the last check has to know every form by itself. Wide letters
/// are such a case: only the check reads them.
#[test]
fn the_last_check_knows_the_short_forms() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Yetkili;Müşteri\nAyşe Yılmaz;Örnek Gıda San. ve Tic. A.Ş.\n",
    );
    let wide = |text: &str| -> String {
        let wide = |c: char| match c {
            'a'..='z' | 'A'..='Z' => char::from_u32(c as u32 + 0xfee0).unwrap(),
            c => c,
        };
        text.chars().map(wide).collect()
    };
    let names = ["Ornek Gida", "Yilmaz Ayse", "A. Yilmaz", "Yilmaz, A."];
    for (at, name) in names.iter().enumerate() {
        desk.write(
            &format!("real/{at}.txt"),
            format!("Bugün {} geldi.", wide(name)),
        );
    }
    let said = common::printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(desk.files("masked"), ["a.csv"], "{said}");
    assert_eq!(
        said.matches("a real value is left in").count(),
        names.len(),
        "{said}"
    );
}

/// Words that hid as a name in ordinary Turkish before each of them had a rule.
#[test]
fn ordinary_turkish_stays_as_it_is() {
    let table = "Yetkili;Müşteri\nAli Kara;Destek A.Ş.\nİpek Taş;Güven Ltd. Şti.\n\
                 Deniz Kaya;Proje A.Ş.\n";
    let text = "Müşteri desteği iyi, desteğin sürüyor. Ofiste Güvenlik önlemi alındı.\n\n\
                Kapılar kapalı; kararlı bir ekip. Oranın %1'i. Taşınca değişir.\n\n\
                Mesajı alıcıya ilet. Bugün Denizli kuru. Deniz kenarında bir depo.\n\n\
                Proje takvimi hazır, kapalı beyaz kutu.\n\n\
                Deniz Kaya burada. Ali Kara da.";
    let (_, masked, _) = masked(table, text);
    let same = text
        .rsplit_once("\n\n")
        .unwrap()
        .0
        .replace(" ali kıran", "");
    assert_eq!(
        masked
            .rsplit_once("\n\n")
            .unwrap()
            .0
            .replace(" ali kıran", ""),
        same
    );
}

/// The search that hides and the last check read a text in two ways. Where they do not agree, the
/// check refuses the file.
#[test]
fn the_last_check_agrees_with_the_search_whatever_stands_around_a_form() {
    let desk = Desk::new(RULES);
    let table = "Yetkili;Müşteri\nAyşe Nur Yılmaz;Örnek Gıda San. ve Tic. A.Ş.\n\
                 Can Kaya;Güven Ltd. Şti.\nDeniz Can;Yeni Hayat A.Ş.\nEce Su;Arkas A.Ş.\n\
                 Dr. Selin Aksoy;\nBora Öz / Elif Karataş;Tuna A.Ş. / Kaya Yapı Ltd. Şti.\n";
    desk.write("real/a.csv", table);
    let forms = [
        "Örnek Gıda",
        "Örnek Gıda Ltd.",
        "örnek gıda aş",
        "ORNEKGIDA",
        "Güven",
        "güven",
        "Güven A.Ş.",
        "Yeni Hayat",
        "yeni hayat",
        "Arkas",
        "arkas",
        "Yılmaz Ayşe Nur",
        "Ayşe Yılmaz",
        "YILMAZ, Ayşe",
        "A. N. Yılmaz",
        "A. Yılmaz",
        "Yılmaz A.",
        "a.yılmaz",
        "Ayşe N. Yılmaz",
        "Kaya Can",
        "C. Kaya",
        "Can",
        "can",
        "Can Deniz",
        "Deniz",
        "Su",
        "Ece",
        "Kaya Hanım",
        "Sn. Can",
        "E. Su",
        "Nur",
        "Selin\nAksoy",
        "selin aksoy",
        "Elif Karataş",
        "Kaya Yapı",
    ];
    let sides = [
        "",
        " ",
        "x",
        "X",
        "2",
        "_",
        "-",
        ", ",
        ". ",
        "'",
        "\n",
        " ve ",
        " O ",
        "A. ",
        " Sayın ",
        "Kaya ",
        "lar",
        "Ayşe",
        "(",
        " Hanım",
        " Ltd. Şti.",
        "@",
        "Kişi_014",
        "\u{ad}",
    ];
    let mut text = String::new();
    for form in forms {
        for before in sides {
            for after in sides {
                text.push_str(&format!("{before}{form}{after}\n\n;\n\n"));
            }
        }
    }
    for sign in [" ", ". ", ", "] {
        for one in forms {
            for other in forms {
                text.push_str(&format!("{one}{sign}{other}\n\n;\n\n"));
            }
        }
    }
    desk.write("real/b.txt", text);
    // Without a whole name in the file.
    let alone: String = forms.iter().map(|form| format!("{form};\n\n")).collect();
    desk.write("real/c.txt", alone);
    desk.mask();
    assert_eq!(desk.files("masked").len(), 3);
    assert_back(&desk);
}

/// Each text is in a file of its own. Gives how many were refused, and what was printed.
fn refused(desk: &Desk, texts: &[&str]) -> (usize, String) {
    for (at, text) in texts.iter().enumerate() {
        desk.write(&format!("real/{at}.txt"), format!("Bugün {text} geldi."));
    }
    let out = desk.run(&["mask", "real", "masked"]);
    let said = common::printed(&out, 3);
    (said.matches("a real value is left in").count(), said)
}

#[test]
fn a_name_whose_last_letters_change_before_a_vowel_is_hidden() {
    let table = "Yetkili;Müşteri\nIrmak Nehir;Vadi Tıp\nAyşe Gönül;Yeni Şehir A.Ş.\nEce Hak;\n";
    let text = "Irmak Nehrin, Vadi Tıbbın, Ayşe Gönlü, Yeni Şehrin, Ece Hakkı'nın, Yeni Şehre.\n\n\
                nehrin suyu, tıbbın gücü, gönlü geniş";
    let (_, masked, _) = masked(table, text);
    let (names, words) = masked.split_once("\n\n").unwrap();
    assert_eq!(pseudonyms(names).len(), 6, "{masked}");
    assert!(names.contains("in, ") && names.contains("ın, "), "{masked}");
    assert_eq!(words, "nehrin suyu, tıbbın gücü, gönlü geniş");
}

#[test]
fn letters_that_only_look_the_same_refuse_the_file() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Yetkili;Müşteri\nElif Karataş;Örnek Gıda A.Ş.\nAyşe Tokur;\n",
    );
    let texts = [
        "Еlif Karataş", // Cyrillic Е
        "Elif Kаrаtaş", // Cyrillic а
        "ΕLIF ΚΑRΑΤΑŞ", // Greek capitals
        "Örnеk Gıda",   // Cyrillic е
        "Elif Karataþ", // the Turkish code page read as the Western one
        "Aуşe Tokur",   // Cyrillic у
    ];
    let (count, said) = refused(&desk, &texts);
    assert_eq!(count, texts.len(), "{said}");
    assert_eq!(desk.files("masked"), ["a.csv"]);
}

#[test]
fn a_name_in_a_broken_or_second_encoding_refuses_the_file() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Yetkili;Müşteri\nElif Karataş;Örnek Gıda A.Ş.\n",
    );
    let texts = [
        "Elif KarataÅŸ",
        "Elif%20Karata%C5%9F",
        "Elif Karata&#351;",
        "Elif Karata&#x15f;'ın",
        "Elif Karata\\u015f",
        "E. KarataÅŸ",
        "Ã–rnek GÄ±da",
        "https://ornek.example/?ad=%C3%96rnek%20G%C4%B1da&x=1",
        "Elif\nKarata%C5%9F",
    ];
    desk.write("real/Elif%20Karata%C5%9F.txt", "yok");
    let (count, said) = refused(&desk, &texts);
    assert_eq!(count, texts.len() + 1, "{said}");
    assert!(!said.contains("Karata"), "{said}");
    // Percents and signs of ordinary text are no codes.
    desk.write(
        "real/x.txt",
        "%20 artış, %50'si, Ar-Ge &amp; Üretim, 100% Karaman, Ankara &#351;",
    );
    let _ = std::fs::remove_dir_all(desk.path("masked"));
    desk.run(&["mask", "real", "masked"]);
    assert_eq!(desk.files("masked"), ["a.csv", "x.txt"]);
}

/// Whichever spelling a table has first, each one that stands in a table is found in text, also in
/// a later run without the table.
#[test]
fn every_spelling_of_a_table_is_found_in_text_whichever_comes_first() {
    let groups = [
        (
            "Yetkili",
            ["Dr. Selin Aksoy", "Selin Aksoy", "AKSOY, Selin"],
        ),
        (
            "Yetkili",
            [
                "KARATAŞ, Elif Nur",
                "Elif Nur Karataş",
                "Av. Elif Nur KARATAŞ",
            ],
        ),
        (
            "Yetkili",
            ["Ali Can (Satış)", "Ali Can", "Ali Can / Veli Öz"],
        ),
        (
            "Müşteri",
            [
                "Örnek Gıda A.Ş.",
                "Örnek Gıda San. ve Tic. A.Ş.",
                "ORNEK GIDA ANONİM ŞİRKETİ",
            ],
        ),
        (
            "Müşteri",
            [
                "Su A.Ş.",
                "Su San. ve Tic. A.Ş.",
                "Su Sanayi ve Ticaret Anonim Şirketi",
            ],
        ),
    ];
    for (column, spellings) in groups {
        for first in 0..spellings.len() {
            for second in (0..spellings.len()).filter(|second| *second != first) {
                let pair = [spellings[first], spellings[second]];
                let desk = Desk::new(RULES);
                desk.write(
                    "real/a.csv",
                    format!("{column}\n\"{}\"\n\"{}\"\n", pair[0], pair[1]),
                );
                let text = format!("Bugün {} geldi.\n\nBugün x{} geldi.", pair[1], pair[1]);
                desk.write("real/b.txt", &text);
                for run in ["with the table", "without it"] {
                    desk.mask();
                    let masked = desk.text("masked/b.txt");
                    let left = masked.split("\n\n").next().unwrap();
                    let left: Vec<_> = pseudonyms(left)
                        .iter()
                        .fold(left.to_owned(), |left, name| left.replacen(name, "", 1))
                        .split(|c: char| !c.is_alphanumeric())
                        .map(str::to_owned)
                        .collect();
                    // A title and a department are no names.
                    let known = ["", "Bugün", "geldi", "Dr", "Av", "Hanım", "Satış"];
                    let left: Vec<_> = left
                        .iter()
                        .filter(|word| !known.contains(&&***word))
                        .collect();
                    assert!(left.is_empty(), "{pair:?} {run}: {masked}");
                    desk.unmask();
                    assert_eq!(desk.text("back/b.txt"), text, "{pair:?} {run}");
                    let _ = std::fs::remove_file(desk.path("real/a.csv"));
                }
            }
        }
    }
}

#[test]
fn a_name_that_a_table_has_only_with_a_title_is_found_without_it() {
    let table =
        "Yetkili\nDr. Selin Aksoy\n\"KARATAŞ, Elif\"\nAyşe Yılmaz (Satış)\nCan Öz / Ece Su\n";
    let text =
        "Selin Aksoy geldi. Elif Karataş'ın notu. ELİF KARATAŞ yok.\n\nAyşe Yılmaz ve Can Öz.";
    let (desk, masked, _) = masked(table, text);
    let names: Vec<_> = pseudonyms(&masked).into_iter().map(who).collect();
    let rows = rows(&desk);
    let wanted = [&rows[0], &rows[1], &rows[1], &rows[2]].map(|row| digits(row));
    let found: Vec<_> = names.iter().map(|name| digits(name)).collect();
    assert_eq!(found[..4], wanted, "{masked}");
    // One of two people in a cell is not the cell.
    assert_ne!(found[4], digits(&rows[3]), "{masked}");
}

/// Two people whose names differ in more than their spelling stay two.
#[test]
fn a_department_or_a_second_person_in_a_cell_is_not_dropped() {
    let table = "Yetkili\nAyşe Yılmaz (Satış)\nAyşe Yılmaz (Depo)\nCan Öz\nCan Öz / Ece Su\n\
                 Elif Karataş\nEmre Karatas\n";
    let (desk, masked, _) = masked(table, "Ayşe Yılmaz geldi. Bugün E. Karataş gitti.");
    let rows = rows(&desk);
    let all: std::collections::BTreeSet<_> = rows.iter().map(|row| digits(row)).collect();
    assert_eq!(all.len(), 6, "{rows:?}");
    let names = pseudonyms(&masked);
    assert_eq!(names.len(), 2, "{masked}");
    assert!(
        names.iter().all(|name| name.starts_with("BelirsizKişi_")),
        "{masked}"
    );
}

/// `Deniz` is the first name of one, the last name of another and the short name of a company.
#[test]
fn a_word_that_is_a_name_of_several_kinds_belongs_to_nobody() {
    let table = "Yetkili;Müşteri\nDeniz Kaya;Güven Ltd. Şti.\nOkan Deniz;\nGüven Taş;Tuna A.Ş.\n";
    for (text, wanted) in [
        (
            "Deniz Kaya ve Okan Deniz geldi. Sonra Deniz gitti.",
            "Belirsiz",
        ),
        (
            "Bugün Deniz gitti. Deniz Kaya ve Okan Deniz geldi.",
            "Belirsiz",
        ),
        ("Deniz Kaya geldi. Sonra Deniz gitti.", "KişiAd_"),
        ("Okan Deniz geldi. Sonra Deniz gitti.", "KişiSoyad_"),
        ("Bugün Deniz Hanım aradı.", "Belirsiz"),
        ("Bugün Güven aradı.", "Belirsiz"),
        ("Güven Taş geldi. Sonra Güven gitti.", "KişiAd_"),
        ("Güven Ltd. Şti. aradı. Sonra Güven ödedi.", "FirmaKısa_"),
        (
            "Güven Ltd. Şti. ve Güven Taş geldi. Sonra Güven gitti.",
            "Belirsiz",
        ),
        ("Bugün Tuna ödedi.", "FirmaKısa_"),
    ] {
        let (_, masked, _) = masked(table, text);
        // The single name is the only one that is not a whole value.
        let names = pseudonyms(&masked);
        let single = names
            .iter()
            .find(|name| !name.starts_with("Kişi_") && !name.starts_with("Firma_"));
        assert!(
            single.is_some_and(|name| name.starts_with(wanted)),
            "{text}: {masked}"
        );
    }
}

#[test]
fn everybody_in_a_cell_is_found_in_text() {
    let table = "Yetkili;Müşteri\nCan Öz / Elif Karataş;Arkas A.Ş. / Tuna Yapı Ltd. Şti.\n\
                 \"ŞAHİN, Ece; Dr. Emre Polat\";\nSatış Müdürü - Merve Avcı;\n\
                 \"Ali Tunç, Veli Koçak\";\nSelin Uçar (Hale Uzman) & Okan Er;\n\
                 Banu Ak (İnsan Kaynakları);\n\"YILMAZ KAYA, Ayşe Nur\";\n";
    let people = [
        "Can Öz",
        "Elif Karataş",
        "Ece Şahin",
        "Emre Polat",
        "Merve Avcı",
        "Ali Tunç",
        "Veli Koçak",
        "Selin Uçar",
        "Hale Uzman",
        "Okan Er",
        "Banu Ak",
        "Ayşe Nur Yılmaz Kaya",
        "Arkas A.Ş.",
        "Tuna Yapı",
        "E. Karataş",
        "V. Koçak",
    ];
    let lines = people.map(|name| format!("Bugün {name} geldi."));
    let text =
        lines.join("\n\n") + "\n\nsatış müdürü ve insan kaynakları toplandı, Satış Müdürü yok.";
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", table);
    desk.write("real/b.txt", &text);
    for run in ["with the table", "without it"] {
        desk.mask();
        let masked = desk.text("masked/b.txt");
        let (names, words) = masked.rsplit_once("\n\n").unwrap();
        let mut seen = std::collections::BTreeSet::new();
        for (line, name) in names.split("\n\n").zip(people) {
            let found = pseudonyms(line);
            assert_eq!(found.len(), 1, "{name} {run}: {line}");
            assert_eq!(line, format!("Bugün {} geldi.", found[0]), "{name} {run}");
            assert!(!found[0].starts_with("Belirsiz"), "{name} {run}: {line}");
            // A person and a company can have the same number.
            seen.insert((found[0].starts_with("Firma"), digits(found[0]).to_owned()));
        }
        assert_eq!(seen.len(), people.len() - 2, "{names}");
        assert_eq!(words, text.rsplit_once("\n\n").unwrap().1, "{run}");
        desk.unmask();
        assert_eq!(desk.text("back/b.txt"), text);
        let _ = std::fs::remove_file(desk.path("real/a.csv"));
    }
}

#[test]
fn a_name_that_goes_on_in_the_next_line_is_hidden() {
    let table = "Yetkili\nDr. Selin Aksoy\n\"KARATAŞ, Elif\"\nAyşe Nur Yılmaz\n";
    for name in [
        "Selin\nAksoy",
        "Elif\r\nKarataş",
        "Elif\n  Karataş",
        "Elif **Karataş**",
        "Elif | Karataş",
        "xElif Karataşx",
        "SELİNAKSOY",
        "S.\nAksoy",
        "Ayşe\nYılmaz",
        "KARATAŞ,\nElif",
    ] {
        let (_, masked, _) = masked(table, &format!("Bugün {name} geldi."));
        assert_eq!(pseudonyms(&masked).len(), 1, "{name}: {masked}");
        let left = masked.replace(pseudonyms(&masked)[0], "").to_lowercase();
        for part in ["selin", "aksoy", "elif", "karata", "ayşe", "yılmaz"] {
            assert!(!left.contains(part), "{name}: {masked}");
        }
    }
    // One name ends a line and another one starts the next.
    let (_, masked, _) = masked(table, "Onu gören Yılmaz\nAyşe değil.");
    assert_eq!(pseudonyms(&masked), [""; 0], "{masked}");
}

#[test]
fn a_short_form_in_a_table_is_found_like_a_whole_name_and_is_asked_anew() {
    let desk = Desk::new(RULES);
    let first = "Yetkili;Müşteri\nElif Karataş;Kaya Yapı A.Ş.\nE. Karataş;Kaya Yapı\n";
    desk.write("real/a.csv", first);
    let text = "xKaya\nYapıx geldi.\n\nxE.  Karataşx gitti.\n\nBugün E. Karataş aradı.";
    desk.write("real/b.txt", text);
    desk.mask();
    let table = desk.text("masked/a.csv");
    let rows: Vec<_> = table.lines().map(pseudonyms).collect();
    let masked = desk.text("masked/b.txt");
    let names = pseudonyms(&masked);
    assert_eq!(names.len(), 3, "{masked}");
    let wanted = [digits(rows[1][1]), digits(rows[1][0]), digits(rows[1][0])];
    assert_eq!(
        names.iter().map(|name| digits(name)).collect::<Vec<_>>(),
        wanted,
        "{masked}"
    );
    assert_back(&desk);

    // Somebody else with the same short form comes later, and the first table is gone.
    desk.write(
        "real/a.csv",
        "Yetkili;Müşteri\nEmre Karataş;Kaya Yapı Ltd. Şti.\n",
    );
    desk.mask();
    let masked = desk.text("masked/b.txt");
    let names = pseudonyms(&masked);
    assert_eq!(names.len(), 3, "{masked}");
    assert!(
        names.iter().all(|name| name.starts_with("Belirsiz")),
        "{masked}"
    );
    assert_back(&desk);
}

#[test]
fn first_name_and_last_initial_is_hidden_and_never_guessed() {
    let table = "Yetkili\nSelin Demir\nMert Can Koç\n";
    let text = "Selin D. geldi.\n\nSelin D.'nin notu.\n\nMert Can K. geldi.\n\nMert K. gitti.\n\n\
                Selin D geldi.";
    let (desk, copy, _) = masked(table, text);
    let rows = rows(&desk);
    let parts: Vec<_> = copy.split("\n\n").collect();
    assert_eq!(
        parts[0],
        format!("KişiKısa_{}. geldi.", digits(&rows[0])),
        "{copy}"
    );
    assert_eq!(
        parts[1],
        format!("KişiKısa_{}.'nin notu.", digits(&rows[0])),
        "{copy}"
    );
    assert_eq!(
        parts[2],
        format!("KişiKısa_{}. geldi.", digits(&rows[1])),
        "{copy}"
    );
    assert_eq!(
        parts[3],
        format!("KişiKısa_{}v2. gitti.", digits(&rows[1])),
        "{copy}"
    );
    assert!(parts[4].ends_with(" D geldi."), "{copy}");

    let table = "Yetkili\nSelin Demir\nSelin Dere\n";
    let (_, copy, _) = masked(table, "Selin D. geldi.");
    assert!(
        copy.starts_with("BelirsizKişi_") && copy.ends_with(". geldi."),
        "{copy}"
    );
}

#[test]
fn the_last_check_knows_prefix_initial_and_lowercase_multi_word_forms() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Yetkili;Müşteri\nSelin Demir;Mervaka Lojistik\n;Bulut Gıda\n;Bakır Plastik A.Ş.\n",
    );
    let wide = |text: &str| -> String {
        let wide = |c: char| match c {
            'a'..='z' | 'A'..='Z' => char::from_u32(c as u32 + 0xfee0).unwrap(),
            c => c,
        };
        text.chars().map(wide).collect()
    };
    let names = ["Mervaka", "Selin D.", "bulut gida", "bakir plastik"];
    for (at, name) in names.iter().enumerate() {
        desk.write(
            &format!("real/{at}.txt"),
            format!("Bugün {} geldi.", wide(name)),
        );
    }
    let said = common::printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(desk.files("masked"), ["a.csv"], "{said}");
    assert_eq!(
        said.matches("a real value is left in").count(),
        names.len(),
        "{said}"
    );
}
