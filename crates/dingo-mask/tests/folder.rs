//! Text files, csv files and their names, through the program.

mod common;

use common::{holds, printed, Desk};

const RULES: &str = r#"
[[file]]
match = "*.csv"
decimal = ","
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"Sicil" = { kind = "Sicil" }
"Tutar" = "multiply"
"Maaş" = "code"
"Adet" = "keep"
"Not" = "text"
"#;

const SALES: &str = "\u{feff}Müşteri;Yetkili;Sicil;Tutar;Maaş;Adet;Not\r\n\
    \"Örnek; Gıda A.Ş.\";Ayşe Yılmaz;S-1001;1.234,50;45.000,00;12;\"Ayşe Yılmaz'ın \"\"özel\"\" \
    siparişi\"\r\n\
    Işık Dağıtım;İpek Işık ;S-1002;-15;52000;7;ara: 0532 123 45 67\r\n\
    Işık Dağıtım;Ayşe Yılmaz;S-1003;0,05;45.000,00;;TC 10000000146\r\n";

const NOTES: &str = "# Toplantı\n\nAyşe Yılmaz'ın notu: **Işık Dağıtım**'tan İpek\nIşık geldi.\n\
    Işık Dağıtıma TR330006100519786457841326 yazıldı, ayse.yilmaz@ornek.com onayladı.\n\
    Kişi_014 bir takma ad değil, Kişi_01 de.\n";

const REAL: [&str; 14] = [
    "Ayşe",
    "Yılmaz",
    "yilmaz",
    "İpek",
    "Örnek",
    "ornek",
    "Işık",
    "S-100",
    "1.234",
    "45.000",
    "52000",
    "532 123",
    "10000000146",
    "TR33",
];

#[test]
fn csv_and_text_come_back_byte_for_byte_and_the_copy_has_no_real_value() {
    let desk = Desk::new(RULES);
    desk.write("real/satış.csv", SALES);
    // Sorted before the table that names the people in it.
    desk.write("real/Ayşe Yılmaz/a_not.md", NOTES);
    desk.write("real/Ayşe Yılmaz/rapor_ışık-dağıtım.txt", NOTES);
    let said = desk.mask();

    let masked = desk.files("masked");
    assert_eq!(masked.len(), 3, "{masked:?}");
    for file in &masked {
        assert_eq!(holds(file.as_bytes(), &REAL), None, "{file}");
        let bytes = desk.read(&format!("masked/{file}"));
        assert_eq!(
            holds(&bytes, &REAL),
            None,
            "{file}: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
    assert_eq!(holds(said.as_bytes(), &REAL), None, "{said}");

    let table = desk.text("masked/satış.csv");
    let rows: Vec<Vec<&str>> = table.lines().map(|row| row.split(';').collect()).collect();
    assert_eq!(
        rows[0].join(";"),
        "\u{feff}Müşteri;Yetkili;Sicil;Tutar;Maaş;Adet;Not"
    );
    assert_eq!(rows[1][1], rows[3][1], "one person has one pseudonym");
    assert!(rows[1][1].starts_with("Kişi_") && rows[2][0].starts_with("Firma_"));
    assert!(rows[1][4].starts_with("Sayı_"), "{table}");
    assert_eq!([rows[1][5], rows[2][5], rows[3][5]], ["12", "7", ""]);
    let note = desk.text(&format!(
        "masked/{}",
        masked.iter().find(|f| f.ends_with(".md")).unwrap()
    ));
    assert!(
        note.contains(&format!("{}'ın notu: **{}**'tan", rows[1][1], rows[2][0])),
        "{note}"
    );
    assert!(
        note.contains(&format!("{}a TR", rows[2][0]))
            || note.contains(&format!("{}a IBAN_", rows[2][0])),
        "{note}"
    );

    desk.unmask();
    assert_eq!(desk.files("back"), desk.files("real"));
    for file in desk.files("real") {
        let (real, back) = (
            desk.text(&format!("real/{file}")),
            desk.text(&format!("back/{file}")),
        );
        assert_eq!(back, real, "{file}");
    }
}

/// Windows opens a folder with such a name only by its full path.
#[test]
fn a_folder_whose_name_ends_in_a_space_or_a_dot_comes_back() {
    let desk = Desk::new(RULES);
    desk.write("real/0.csv", SALES);
    desk.write(
        "real/Ayşe Yılmaz /Örnek Ltd./not.txt",
        "Ayşe Yılmaz geldi.\n",
    );
    desk.mask();
    desk.unmask();
    assert_eq!(desk.files("back"), desk.files("real"));
    let masked = desk.files("masked").concat();
    assert!(!masked.contains("Yılmaz"), "{masked}");
}

#[test]
fn a_column_without_a_rule_is_hidden_and_reported() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Adet,Danışman\n1,Mehmet Kaya\n2,Evet\n");
    // No header at all: the first row is data.
    desk.write("real/b.csv", "Zeynep Demir,250\nMehmet Kaya,300\n");
    desk.write("real/c.txt", "Mehmet Kaya evet dedi.");
    let said = desk.mask();
    assert!(said.contains("a.csv: column B"), "{said}");
    assert!(
        said.contains("b.csv: column A") && said.contains("b.csv: column B"),
        "{said}"
    );
    for file in desk.files("masked") {
        let text = desk.text(&format!("masked/{file}"));
        assert_eq!(
            holds(text.as_bytes(), &["Mehmet", "Zeynep", "Danışman", "250"]),
            None,
            "{text}"
        );
    }
    assert!(desk.text("masked/a.csv").starts_with("Adet,Sütun_"));
    assert!(desk.text("masked/c.txt").ends_with(" evet dedi."));
    desk.unmask();
    for file in desk.files("real") {
        assert_eq!(
            desk.text(&format!("back/{file}")),
            desk.text(&format!("real/{file}"))
        );
    }
}

#[test]
fn a_name_from_a_column_without_a_rule_is_known_in_later_runs() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Bölge Sorumlusu\nMehmet Kaya\n");
    desk.mask();
    std::fs::remove_file(desk.path("real/a.csv")).unwrap();
    desk.write("real/b.txt", "Mehmet Kaya'nın notu");
    desk.mask();
    let note = desk.text("masked/b.txt");
    assert_eq!(holds(note.as_bytes(), &["Mehmet", "Kaya"]), None, "{note}");

    // A rule for the column shows its heading again, but not the name in it.
    let rules = RULES.replace("\"Adet\"", "\"Bölge Sorumlusu\" = \"keep\"\n\"Adet\"");
    desk.write("rules.toml", rules);
    desk.write("real/a.csv", "Bölge Sorumlusu\nMehmet Kaya\n");
    desk.mask();
    let table = desk.text("masked/a.csv");
    assert!(table.starts_with("Bölge Sorumlusu\nDeğer_"), "{table}");
}

#[test]
fn the_key_never_gets_into_a_copy() {
    let desk = Desk::new(RULES);
    desk.write("real/a.txt", "iş");
    desk.write_private("real/key.txt", common::KEY);
    let run = |command: &str, from: &str| {
        let mut run = std::process::Command::new(env!("CARGO_BIN_EXE_dingo-mask"));
        run.args([
            command,
            from,
            "out",
            "--vault",
            "safe/vault",
            "--rules",
            "rules.toml",
        ]);
        run.args(["--key-file", "real/key.txt"]);
        run.current_dir(desk.path("")).output().unwrap()
    };
    for command in ["mask", "unmask"] {
        let said = printed(&run(command, "real"), 1);
        assert!(
            said.contains("the key file is inside one of the folders"),
            "{said}"
        );
        assert!(!desk.path("out").exists());
    }
    // A copy of the key that nobody named.
    desk.write(
        "real/kopya.md",
        format!("anahtar: {}\n", common::KEY.to_uppercase()),
    );
    desk.write("real/kopya.csv", format!("Not\n{}\n", common::KEY));
    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(
        said.matches("it holds the key of the vault").count(),
        3,
        "{said}"
    );
    assert_eq!(desk.files("masked"), ["a.txt"]);
}

#[test]
fn pseudonyms_stay_the_same_across_runs_and_capitals() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Yetkili\nİpek Işık\n");
    desk.mask();
    let first = desk.text("masked/a.csv");
    desk.write("real/a.csv", "Yetkili\n İPEK IŞIK \nIpek Isik\n");
    let said = desk.mask();
    let second = desk.text("masked/a.csv");
    let name = first.lines().nth(1).unwrap();
    let rows: Vec<_> = second.lines().skip(1).collect();
    assert_eq!(rows, [format!(" {name}v2 "), format!("{name}v3")]);
    assert!(said.contains("another spelling: 2"), "{said}");
    desk.unmask();
    assert_eq!(desk.text("back/a.csv"), desk.text("real/a.csv"));
}

#[test]
fn rows_above_the_header_are_hidden() {
    let rules = RULES.replace("decimal", "header_row = 3\ndecimal");
    let desk = Desk::new(&rules);
    let table = "Hazırlayan Hasan;250\n;Gizli Gül\nAdet;Not\n3;tamam\n";
    desk.write("real/a.csv", table);
    let said = desk.mask();
    assert!(said.contains("a.csv: the rows above the header"), "{said}");
    assert!(!said.contains("column"), "{said}");
    let masked = desk.text("masked/a.csv");
    assert!(masked.ends_with("\nAdet;Not\n3;tamam\n"), "{masked}");
    assert_eq!(holds(masked.as_bytes(), &["Hasan", "250", "Gül"]), None);
    desk.unmask();
    assert_eq!(desk.text("back/a.csv"), table);
}

#[test]
fn a_cell_to_multiply_that_is_no_number_is_hidden() {
    let desk = Desk::new(RULES);
    let table = "Tutar;Maaş\n12 TL;yok\n;\n007;5\n12,50;\n";
    desk.write("real/a.csv", table);
    let said = desk.mask();
    assert!(said.contains("and were hidden: 2"), "{said}");
    assert_eq!(
        holds(&desk.read("masked/a.csv"), &["12", "TL", "yok", "007"]),
        None
    );
    desk.unmask();
    assert_eq!(desk.text("back/a.csv"), table);
}

#[test]
fn what_an_agent_wrote_is_turned_back() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Yetkili,Tutar\nAyşe Yılmaz,\"1.250,50\"\nCan Öz,80\n",
    );
    desk.mask();
    let table = desk.text("masked/a.csv");
    let name = table.lines().nth(1).unwrap().split(',').next().unwrap();
    let digits = name.split_once('_').unwrap().1;
    let shorter = &digits[..2];
    desk.write(
        &format!("masked/{name}_özet.md"),
        format!("KİŞİ_{digits}'in, Kişi\\_{digits}ten; Kişi_{digits}0 Kişi_{shorter} Rapor_2025"),
    );
    let said = desk.unmask();
    assert_eq!(
        desk.text("back/Ayşe Yılmaz_özet.md"),
        format!("Ayşe Yılmaz'in, Ayşe Yılmazten; Kişi_{digits}0 Kişi_{shorter} Rapor_2025")
    );
    assert!(said.contains(&format!("  Kişi_{digits}0\n")), "{said}");
    assert!(
        said.contains(&format!("  Kişi_{shorter}\n")) && !said.contains("Rapor"),
        "{said}"
    );
}

/// Whatever touches a value, its pseudonym has to be one that is found again.
#[test]
fn values_that_touch_other_text_come_back() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Müşteri\nÖrnek Gıda A.Ş.\n(Can) Lojistik\n");
    let values = [
        "05321234567",
        "+90 532 123 45 67",
        "10000000146",
        "TR330006100519786457841326",
        "ayse@ornek.com",
        "Örnek Gıda A.Ş.",
        "(Can) Lojistik",
        "Kişi_014",
    ];
    let mut lines = vec![String::new()];
    for value in values {
        for before in [
            "", " ", "Tel", "No5", "Soy", "Kişi", "_", "2025", "s\u{327}",
        ] {
            for after in ["", " ", "ya", "'nın", "_2", "5", "Kişi", "."] {
                lines.push(format!("{before}{value}{after}"));
            }
            for next in values {
                lines.push(format!("{before}{value}{next}"));
                lines.push(format!("{before}{value}x{next}"));
            }
        }
    }
    let text = lines.join("\n\n\n\n\n");
    desk.write("real/b.txt", &text);
    desk.mask();
    let said = desk.unmask();
    let back = desk.text("back/b.txt");
    let masked = desk.text("masked/b.txt");
    let lines = text.split("\n\n\n\n\n").zip(back.split("\n\n\n\n\n"));
    let wrong: Vec<_> = lines
        .zip(masked.split("\n\n\n\n\n"))
        .filter(|((real, back), _)| real != back)
        .collect();
    assert!(
        wrong.is_empty(),
        "{} lines: {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(8)]
    );
    assert!(!said.contains("does not know"), "{said}");
}

#[test]
fn a_pseudonym_that_an_agent_glued_to_a_word_is_reported() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Yetkili\nAyşe Yılmaz\n");
    desk.mask();
    let table = desk.text("masked/a.csv");
    let name = table.lines().nth(1).unwrap();
    desk.write(
        "masked/b.md",
        format!("eski{name} 2{name} {name}{name} Murad_2025"),
    );
    let said = desk.unmask();
    assert_eq!(
        desk.text("back/b.md"),
        format!("eski{name} 2{name} Ayşe YılmazAyşe Yılmaz Murad_2025")
    );
    assert!(said.contains(&format!("  eski{name}\n")), "{said}");
    assert!(
        said.contains(&format!("  2{name}\n")) && !said.contains("Murad"),
        "{said}"
    );
}

#[test]
fn files_that_cannot_be_masked_are_refused_with_a_reason() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Yetkili\nAyşe Yılmaz\n");
    desk.write("real/Ayşe Yılmaz.pdf", "Ayşe Yılmaz");
    desk.write("real/tanimsiz.txt", b"Ay\x81e Y\xfdlmaz");
    desk.write("real/karisik.txt", b"Ay\xc5\x9fe Y\xc4\xb1lmaz \xff");
    desk.write("real/genis.txt", "A\0y\0");
    desk.write("real/bozuk.csv", "Yetkili\n\"Ayşe Yılmaz\n");
    desk.write("real/.gizli", "Ayşe Yılmaz");
    #[cfg(unix)]
    std::os::unix::fs::symlink(desk.path("real/a.csv"), desk.path("real/link.csv")).unwrap();
    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    assert_eq!(desk.files("masked"), ["a.csv"]);
    for part in [
        ".pdf: it is not a csv, xlsx, txt or md file",
        "tanimsiz.txt: it has bytes that Windows-1254 does not have",
        "karisik.txt: its text encoding is not clear",
        "genis.txt: it looks like binary data, not text",
        "bozuk.csv: a quote in it is never closed",
        ".gizli",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert_eq!(holds(said.as_bytes(), &["Ayşe", "Yılmaz"]), None, "{said}");
}

/// Whoever reads a pipe waits for a writer, and here there is none.
#[cfg(unix)]
#[test]
fn a_pipe_in_the_folder_is_left_out() {
    let desk = Desk::new(RULES);
    desk.write("real/a.txt", "yeni");
    let made = std::process::Command::new("mkfifo")
        .arg(desk.path("real/boru.txt"))
        .status();
    assert!(made.unwrap().success());
    let (done, wait) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let said = desk.mask();
        done.send((said, desk.files("masked"))).unwrap();
    });
    let ended = wait.recv_timeout(std::time::Duration::from_secs(30));
    let (said, files) = ended.expect("masking waits for the pipe");
    assert!(said.contains("boru.txt"), "{said}");
    assert_eq!(files, ["a.txt"]);
}

#[test]
fn folders_are_protected() {
    let desk = Desk::new(RULES);
    desk.write("real/a.txt", "yeni");
    desk.write("masked/a.txt", "eski");
    desk.write("masked/ajan.txt", "iş");
    let said = printed(&desk.run(&["mask", "real", "masked"]), 1);
    assert!(said.contains("--overwrite"), "{said}");
    assert_eq!(desk.text("masked/a.txt"), "eski");
    desk.mask();
    assert_eq!(desk.text("masked/a.txt"), "yeni");
    assert_eq!(desk.text("masked/ajan.txt"), "iş");
    assert_eq!(desk.text("real/a.txt"), "yeni");
    for (from, to) in [
        ("real", "real"),
        ("real", "real/in"),
        (".", "out"),
        ("real", "safe"),
    ] {
        let said = printed(&desk.run(&["mask", from, to, "--overwrite"]), 1);
        assert!(said.contains("inside"), "{from} {to}: {said}");
    }
    assert_eq!(desk.files("real"), ["a.txt"]);
}

#[cfg(unix)]
#[test]
fn a_link_in_the_target_leads_nowhere() {
    let desk = Desk::new(RULES);
    desk.write("masked/sub/a.txt", "x");
    desk.write("other/keep.txt", "y");
    std::fs::create_dir(desk.path("back")).unwrap();
    std::os::unix::fs::symlink(desk.path("other"), desk.path("back/sub")).unwrap();
    let said = printed(&desk.run(&["unmask", "masked", "back", "--overwrite"]), 3);
    assert!(said.contains("a link is in the place"), "{said}");
    assert_eq!(desk.files("other"), ["keep.txt"]);
}

#[test]
fn a_real_name_with_a_slash_stays_in_its_folder() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Müşteri\n../../Kötü A/Ş\n");
    desk.mask();
    let table = desk.text("masked/a.csv");
    let name = table.lines().nth(1).unwrap();
    desk.write(&format!("masked/{name}.txt"), "x");
    desk.unmask();
    assert_eq!(desk.files("back"), ["..-..-Kötü A-Ş.txt", "a.csv"]);
}

#[test]
fn two_real_files_never_become_one() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Yetkili\nAyşe Yılmaz\n");
    desk.write("real/1/Ayşe Yılmaz.txt", "bir");
    desk.write("real/1/Kişi.txt", "iki");
    desk.mask();
    let pseudonym = desk.text("masked/a.csv").lines().nth(1).unwrap().to_owned();
    desk.write(&format!("real/1/{pseudonym}.txt"), "üç");
    desk.mask();
    assert_eq!(desk.files("masked/1").len(), 3);
    desk.unmask();
    assert_eq!(desk.text("back/1/Ayşe Yılmaz.txt"), "bir");
    assert_eq!(desk.text(&format!("back/1/{pseudonym}.txt")), "üç");
}

#[test]
fn quantities_that_are_multiplied_are_reported() {
    let rules = RULES.replace("\"Adet\" = \"keep\"", "\"Adet\" = \"multiply\"");
    let desk = Desk::new(&rules);
    desk.write("real/a.csv", "Adet;Tutar;Not\n12;2.946,00;yok\n");
    let said = desk.mask();
    let part = "These look like a quantity or a ratio";
    assert!(
        said.contains(part) && said.contains("  a.csv: column A\n"),
        "{said}"
    );
    assert!(!said.contains("a.csv: column B"), "{said}");
    let said = printed(&desk.run(&["--help"]), 0);
    assert!(
        said.contains("does not hide") && said.contains("\"code\" for salaries"),
        "{said}"
    );
    // The rules that `init` writes say so too, and can be read.
    desk.run(&["init", "--vault", "x"]);
    let starter = include_str!("../src/starter-rules.toml");
    assert!(starter.contains("Do not multiply quantities, ratios and percents"));
}
