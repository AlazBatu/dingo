//! Turkish text and CSV files saved as UTF-8, UTF-16 (LE/BE with BOM), and Windows-1254.

mod common;

use common::{holds, printed, Desk};
use dingo_mask::{columns, names, Key, KeySource, Rules, Vault};

const RULES: &str = r#"
[[file]]
match = "*.csv"
decimal = ","
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"Tutar" = "multiply"
"Adet" = "keep"
"Not" = "text"
"#;

const CSV_TEXT: &str = "Müşteri;Yetkili;Tutar;Adet;Not\r\n\
    \"Çağdaş; İğneci A.Ş.\";Şükrü Çoğalır;1.234,50;12;\"Şükrü Çoğalır'ın \"\"özel\"\" siparişi\"\r\n\
    Gözde Dağıtım;İsmail Öğünç;2.500,75;7;Işıl Güngör ile görüşüldü\r\n\
    Gözde Dağıtım;Işıl Güngör;0,05;3;Çağdaş İğneci A.Ş. için\r\n";

const NOTE_TEXT: &str = "# Görüşme Notu\n\n\
    Şükrü Çoğalır ve İsmail Öğünç katıldı.\n\
    Işıl Güngör’ün raporu Gözde Dağıtım’a iletildi.\n\
    Çağdaş İğneci A.Ş. teklifi onayladı.\n";

const REAL: [&str; 12] = [
    "Şükrü",
    "Çoğalır",
    "İsmail",
    "Öğünç",
    "Işıl",
    "Güngör",
    "Çağdaş",
    "İğneci",
    "Gözde",
    "1.234",
    "2.500",
    "0,05",
];

fn encode_utf16_le(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn encode_utf16_be(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    bytes
}

fn encode_windows_1254(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| match c {
            '\u{0000}'..='\u{007F}' => c as u8,
            '€' => 0x80,
            '‘' => 0x91,
            '’' => 0x92,
            '“' => 0x93,
            '”' => 0x94,
            '…' => 0x85,
            '–' => 0x96,
            '—' => 0x97,
            '™' => 0x99,
            'Ğ' => 0xD0,
            'İ' => 0xDD,
            'Ş' => 0xDE,
            'ğ' => 0xF0,
            'ı' => 0xFD,
            'ş' => 0xFE,
            '\u{00A0}'..='\u{00FF}' => c as u8,
            other => panic!("not in Windows-1254 test encoder: {other:?}"),
        })
        .collect()
}

fn assert_round_trip(name: &str, csv_bytes: Vec<u8>, note_bytes: Vec<u8>, expected_csv: &str) {
    let desk = Desk::new(RULES);
    desk.write("real/satış.csv", csv_bytes);
    desk.write("real/not.md", note_bytes);
    desk.mask();

    let masked_csv = desk.text("masked/satış.csv");
    let masked_note = desk.text("masked/not.md");
    assert_eq!(
        holds(masked_csv.as_bytes(), &REAL),
        None,
        "{name} csv: {masked_csv}"
    );
    assert_eq!(
        holds(masked_note.as_bytes(), &REAL),
        None,
        "{name} note: {masked_note}"
    );

    let rows: Vec<Vec<&str>> = masked_csv
        .lines()
        .map(|row| row.split(';').collect())
        .collect();
    let head = usize::from(masked_csv.starts_with("sep="));
    assert_eq!(
        rows[head].join(";"),
        expected_csv.lines().nth(head).unwrap(),
        "{name} header"
    );
    assert!(
        rows[head + 1][1].starts_with("Kişi_") && rows[head + 2][0].starts_with("Firma_"),
        "{name} pseudonyms: {masked_csv}"
    );
    assert_eq!(
        [rows[head + 1][3], rows[head + 2][3], rows[head + 3][3]],
        ["12", "7", "3"]
    );

    desk.unmask();
    assert_eq!(desk.text("back/satış.csv"), expected_csv, "{name} csv back");
    assert_eq!(desk.text("back/not.md"), NOTE_TEXT, "{name} note back");
}

#[test]
fn windows_1254_utf16_and_utf8_files_mask_and_unmask_cleanly() {
    assert_round_trip(
        "windows-1254",
        encode_windows_1254(CSV_TEXT),
        encode_windows_1254(NOTE_TEXT),
        CSV_TEXT,
    );
    assert_round_trip(
        "utf-16-le",
        encode_utf16_le(CSV_TEXT),
        encode_utf16_le(NOTE_TEXT),
        CSV_TEXT,
    );
    assert_round_trip(
        "utf-16-be",
        encode_utf16_be(CSV_TEXT),
        encode_utf16_be(NOTE_TEXT),
        CSV_TEXT,
    );
    assert_round_trip(
        "utf-8",
        CSV_TEXT.as_bytes().to_vec(),
        NOTE_TEXT.as_bytes().to_vec(),
        CSV_TEXT,
    );
    let bom_csv = format!("\u{feff}{CSV_TEXT}");
    assert_round_trip(
        "utf-8-bom",
        bom_csv.as_bytes().to_vec(),
        NOTE_TEXT.as_bytes().to_vec(),
        &bom_csv,
    );
}

#[test]
fn windows_1254_with_turkish_capital_and_smart_apostrophe_works() {
    let desk = Desk::new(RULES);
    let csv = "Yetkili;Not\r\nİSMAİL ALİ;GÖRÜŞÜLDÜ\r\n";
    let note = "İSMAİL ALİ’nin notu, ŞÜKRÜ’ye ve ÇAĞDAŞ’a iletildi.\n";
    desk.write("real/a.csv", encode_windows_1254(csv));
    desk.write("real/a.txt", encode_windows_1254(note));
    desk.mask();

    let masked = desk.text("masked/a.txt");
    assert_eq!(
        holds(masked.as_bytes(), &["İSMAİL", "ALİ"]),
        None,
        "{masked}"
    );
    assert!(masked.contains("’nin"), "{masked}");

    desk.unmask();
    assert_eq!(desk.text("back/a.txt"), note);
}

#[test]
fn sep_line_and_decimal_comma_work_in_windows_1254_and_utf16() {
    let with_sep = format!("sep=;\r\n{CSV_TEXT}");
    assert_round_trip(
        "windows-1254-sep",
        encode_windows_1254(&with_sep),
        encode_windows_1254(NOTE_TEXT),
        &with_sep,
    );
    assert_round_trip(
        "utf-16-le-sep",
        encode_utf16_le(&with_sep),
        encode_utf16_le(NOTE_TEXT),
        &with_sep,
    );
}

#[test]
fn columns_and_names_read_windows_1254_and_utf16_like_masking() {
    let desk = Desk::new(RULES);
    desk.write("real/win1254.csv", encode_windows_1254(CSV_TEXT));
    desk.write("real/utf16le.csv", encode_utf16_le(CSV_TEXT));
    desk.write("real/utf16be.csv", encode_utf16_be(CSV_TEXT));
    desk.write(
        "real/not.txt",
        encode_windows_1254("Dün Gözde Şenel geldi.\n"),
    );

    let rules = Rules::default();
    let found = columns::read(&desk.path("real"), &rules).unwrap();
    assert!(found.refused.is_empty(), "{:?}", found.refused);
    assert_eq!(found.tables.len(), 3);
    for table in &found.tables {
        assert_eq!(
            table.headings(),
            ["Müşteri", "Yetkili", "Tutar", "Adet", "Not"],
            "{}",
            table.place.file
        );
        assert!(
            table.decimal_comma,
            "{} should detect decimal comma",
            table.place.file
        );
    }

    desk.mask();
    let rules = Rules::parse(RULES).unwrap();
    let vault = Vault::open(
        &desk.path("safe/vault"),
        &KeySource::Given(Key::from_hex(common::KEY).unwrap()),
    )
    .unwrap();
    let listed = names::list(&desk.path("masked"), &rules, &vault).unwrap();
    assert!(listed.unread.is_empty(), "{:?}", listed.unread);
    assert!(
        listed.open.iter().any(|one| one.name.contains("Şenel")),
        "{:?}",
        listed.open
    );
}

#[test]
fn unmask_keeps_characters_outside_windows_1254() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", encode_windows_1254(CSV_TEXT));
    desk.mask();
    let masked = desk.text("masked/a.csv");
    let person = masked
        .lines()
        .nth(1)
        .unwrap()
        .split(';')
        .nth(1)
        .unwrap()
        .to_owned();
    let added = format!("Rapor → {person} ✓ 1.250 ₺\n");
    desk.write("masked/ozet.md", &added);

    desk.unmask();
    assert_eq!(desk.text("back/a.csv"), CSV_TEXT);
    assert_eq!(
        desk.text("back/ozet.md"),
        "Rapor → Şükrü Çoğalır ✓ 1.250 ₺\n"
    );
}

#[test]
fn key_in_non_utf8_file_is_still_refused() {
    let desk = Desk::new(RULES);
    let text = format!("Şükrü Çoğalır anahtar: {}\n", common::KEY);
    desk.write("real/win.txt", encode_windows_1254(&text));
    desk.write("real/u16.txt", encode_utf16_le(&text));
    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(
        said.matches("it holds the key of the vault").count(),
        2,
        "{said}"
    );
    assert!(desk.files("masked").is_empty());
}

#[test]
fn unclear_undefined_and_binary_files_are_refused() {
    let desk = Desk::new(RULES);
    desk.write("real/ok.txt", "temiz");
    for byte in [0x81u8, 0x8D, 0x8E, 0x8F, 0x90, 0x9D, 0x9E] {
        desk.write(&format!("real/undef_{byte:02x}.txt"), [b'A', byte, b'z']);
    }
    desk.write("real/bad_utf8_bom.txt", b"\xef\xbb\xbfAy\xfee");
    desk.write("real/mixed_utf8.txt", b"Ay\xc5\x9fe \xfe");
    desk.write("real/truncated_utf8.txt", b"Y\xc4\xb1lmaz\xc5");
    desk.write("real/utf16le_nobom.txt", b"A\x00y\x00\x5f\x01e\x00");
    desk.write("real/utf16be_nobom.txt", b"\x00A\x00y\x01\x5f\x00e");
    desk.write("real/utf16le_odd.txt", b"\xff\xfeA\x00B");
    desk.write("real/utf16le_surrogate.txt", b"\xff\xfe\x00\xd8");
    desk.write("real/utf32le.txt", b"\xff\xfe\x00\x00A\x00\x00\x00");
    desk.write("real/utf32be.txt", b"\x00\x00\xfe\xff\x00\x00\x00A");
    desk.write("real/png.txt", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    desk.write("real/zip.csv", b"PK\x03\x04\x14\x00\x00\x00\x08\x00");

    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(desk.files("masked"), ["ok.txt"]);
    for part in [
        "undef_81.txt: it has bytes that Windows-1254 does not have; save it as UTF-8",
        "undef_9e.txt: it has bytes that Windows-1254 does not have; save it as UTF-8",
        "bad_utf8_bom.txt: it starts with a UTF-8 mark",
        "mixed_utf8.txt: its text encoding is not clear; save it as UTF-8",
        "truncated_utf8.txt: its text encoding is not clear; save it as UTF-8",
        "utf16le_nobom.txt: it looks like binary data, not text; save it as UTF-8",
        "utf16be_nobom.txt: it looks like binary data, not text; save it as UTF-8",
        "utf16le_odd.txt: it starts with a UTF-16 mark",
        "utf16le_surrogate.txt: it starts with a UTF-16 mark",
        "utf32le.txt: it is saved as UTF-32; save it as UTF-8",
        "utf32be.txt: it is saved as UTF-32; save it as UTF-8",
        "png.txt: it looks like binary data, not text; save it as UTF-8",
        "zip.csv: it looks like binary data, not text; save it as UTF-8",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }

    let found = columns::read(&desk.path("real"), &Rules::default()).unwrap();
    assert_eq!(found.refused.len(), 18, "{:?}", found.refused);
}

#[test]
fn ambiguous_utf8_and_foreign_single_byte_encodings_are_refused() {
    let desk = Desk::new(RULES);
    desk.write("real/ok.txt", "temiz");
    desk.write("real/ru_utf8.txt", "Дмитрий Владимир Борис Григорий\n");
    desk.write("real/mixed_tr_ru.txt", "Şükrü Иван В.\n");
    desk.write("real/latin_ext_c.txt", "Ⱡ\n");
    desk.write("real/latin_sub.txt", "xₑ\n");
    desk.write("real/latin_az.txt", "Məmmədov DAРgeldi\n");
    desk.write("real/latin_ligature.txt", "ﬁyat DAРgeldi\n");
    desk.write("real/latin_fullwidth.txt", "ＡＢＣ DAРgeldi\n");
    desk.write("real/latin_angstrom.txt", "10 Å\n");
    desk.write("real/latin_turned_f.txt", "Ⅎ\n");
    let refused_files: &[(&str, &[u8])] = &[
        // Ambiguous valid-UTF-8 vs Turkish Windows-1254.
        ("amb_i.txt", b"AL\xdd\x92nin"),
        ("amb_s.txt", b"TA\xde\x92a"),
        ("amb_g.txt", b"DA\xd0\x92dan"),
        ("amb_d0_a0.txt", b"CAN DA\xd0\xa0geldi"),
        // Broken or truncated UTF-8 across scripts and symbols.
        ("broken_ru.txt", b"\xd0\x98\xd0\xb2\xd0\xb0\xd0\xbd \xfe"),
        ("broken_el.txt", b"\xce\xb1\xce\xb2 \xfe"),
        ("broken_ar.txt", b"\xd8\xa7\xd9\x84 \xfe"),
        ("drop_s.txt", b"Ay\xc5e"),
        ("drop_i.txt", b"Y\xc4lmaz"),
        ("corrupt_e2.txt", b"a\xe2\x80x"),
        ("trunc_emoji.txt", b"ok\xf0\x9f\x98"),
        // Non-Turkish single-byte encodings that must not be read as Windows-1254.
        (
            "cp1251_ivan.txt",
            b"\xc8\xe2\xe0\xed \xcf\xe5\xf2\xf0\xee\xe2",
        ),
        ("cp1251_sergey.txt", b"\xd1\xe5\xf0\xe3\xe5\xe9"),
        ("cp1250_lodz.txt", b"\xa3\xf3d\x9f"),
        ("cp1252_cafe.txt", b"caf\xe9"),
        ("cp1252_strasse.txt", b"Stra\xdfe"),
        ("cp1256_ahmed.txt", b"\xc3\xcd\xe3\xcf"),
        ("iso8859_5.txt", b"\xb8\xd2\xb0\xbd"),
        ("iso8859_7.txt", b"\xcd\xdf\xea\xef\xf2"),
        ("koi8r.txt", b"\xe9\xd7\xc1\xce"),
        ("cp857_gozde.txt", b"G\x94zde"),
        ("mac_kapi.txt", b"kap\xdd"),
        ("mac_dag.txt", b"da\xdb"),
        // Signs outside the accepted list are not read as Windows-1254 text.
        ("win1254_mu.txt", b"10 \xb5m\n"),
        ("win1254_para.txt", b"a\xb6b\n"),
        ("win1254_plusminus.txt", b"10 \xb1\n"),
        ("win1254_divide.txt", b"6 \xf7 2\n"),
        // Raw non-Turkish bytes.
        ("ff.txt", b"\xff"),
        ("fffe.csv", b"Yetkili\n\xff\xfe\n"),
    ];
    for (name, bytes) in refused_files {
        desk.write(&format!("real/{name}"), bytes);
    }

    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(
        desk.files("masked"),
        [
            "latin_angstrom.txt",
            "latin_az.txt",
            "latin_ext_c.txt",
            "latin_fullwidth.txt",
            "latin_ligature.txt",
            "latin_sub.txt",
            "latin_turned_f.txt",
            "mixed_tr_ru.txt",
            "ok.txt",
            "ru_utf8.txt",
        ]
    );
    for (name, _) in refused_files {
        assert!(
            said.contains(&format!("{name}: its text encoding is not clear")),
            "{name}: {said}"
        );
    }
    let found = columns::read(&desk.path("real"), &Rules::default()).unwrap();
    assert_eq!(
        found.refused.len(),
        refused_files.len(),
        "{:?}",
        found.refused
    );
}

#[test]
fn utf16_text_with_ambiguous_utf8_pairs_survives_second_read() {
    let desk = Desk::new(RULES);
    let text = "ALݒnin CAN DAРgeldi.\n";
    let mixed = "Şükrü Çoğalır ve ALݒnin.\n";
    desk.write("real/a.csv", encode_utf16_le(CSV_TEXT));
    desk.write("real/le.txt", encode_utf16_le(text));
    desk.write("real/be.md", encode_utf16_be(text));
    desk.write("real/mixed.txt", encode_utf16_le(mixed));
    desk.mask();

    for file in ["le.txt", "be.md"] {
        let masked = desk.text(&format!("masked/{file}"));
        assert!(masked.starts_with('\u{feff}'), "{file}: {masked:?}");
    }
    let masked_mixed = desk.text("masked/mixed.txt");
    assert!(!masked_mixed.starts_with('\u{feff}'), "{masked_mixed:?}");
    assert_eq!(
        holds(masked_mixed.as_bytes(), &["Şükrü", "Çoğalır"]),
        None,
        "{masked_mixed}"
    );

    let rules = Rules::parse(RULES).unwrap();
    let vault = Vault::open(
        &desk.path("safe/vault"),
        &KeySource::Given(Key::from_hex(common::KEY).unwrap()),
    )
    .unwrap();
    let listed = names::list(&desk.path("masked"), &rules, &vault).unwrap();
    assert!(listed.unread.is_empty(), "{:?}", listed.unread);

    desk.unmask();
    assert_eq!(
        desk.text("back/le.txt").strip_prefix('\u{feff}'),
        Some(text)
    );
    assert_eq!(desk.text("back/be.md").strip_prefix('\u{feff}'), Some(text));
    assert_eq!(desk.text("back/mixed.txt"), mixed);
}

#[test]
fn windows_1254_symbols_in_normal_places_still_work() {
    let desk = Desk::new(RULES);
    let note = "“Çağdaş İğneci A.Ş.” geldi: 100 €, 50 £, 25°C, 12 m², 10×20, Marka™, devam…\n\
        Şükrü Çoğalır ve İSMAİL ALİ’nin notu, DAĞ’dan geldi.\n";
    desk.write("real/a.csv", encode_windows_1254(CSV_TEXT));
    desk.write("real/not.txt", encode_windows_1254(note));
    desk.mask();

    let masked = desk.text("masked/not.txt");
    assert_eq!(
        holds(masked.as_bytes(), &["Çağdaş", "İğneci", "Şükrü", "Çoğalır"]),
        None,
        "{masked}"
    );
    assert!(
        masked.contains("100 €") && masked.contains("25°C"),
        "{masked}"
    );

    desk.unmask();
    assert_eq!(desk.text("back/not.txt"), note);
}
