//! The question "Are these names?" from the first copy to the last, through the program and the
//! library. All names are invented.

mod common;

use std::io::Write as _;
use std::process::{Output, Stdio};

use common::{holds, printed, Desk, KEY};
use dingo_mask::names::{self, Answer, Answered, List};
use dingo_mask::suspects::Suspect;
use dingo_mask::{Key, KeySource, Rules, Vault};

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Yetkili" = "person"
"Müşteri" = "company"
"Sicil" = { kind = "Sicil" }
"Not" = "text"
"#;

/// A workbook with one sheet, and a font as every real one has.
fn workbook(rows: &[&[&str]]) -> Vec<u8> {
    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    let cell = |text: &&str| format!("<c t=\"inlineStr\"><is><t>{text}</t></is></c>");
    let row = |cells: &&[&str]| {
        let cells: String = cells.iter().map(cell).collect();
        format!("<row>{cells}</row>")
    };
    let rows: String = rows.iter().map(row).collect();
    let parts = [
        (
            "xl/workbook.xml",
            format!(
                "<workbook xmlns:r=\"{REL}\"><sheets><sheet name=\"Sheet1\" r:id=\"a\"/></sheets></workbook>"
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<Relationships><Relationship Id=\"a\" Target=\"worksheets/sheet1.xml\"/></Relationships>"
                .to_owned(),
        ),
        (
            "xl/styles.xml",
            "<styleSheet><fonts><font><name val=\"Calibri\"/></font></fonts></styleSheet>".to_owned(),
        ),
        (
            "xl/worksheets/sheet1.xml",
            format!("<worksheet><sheetData>{rows}</sheetData></worksheet>"),
        ),
    ];
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in parts {
        let options = zip::write::SimpleFileOptions::default();
        archive.start_file(name, options).unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

/// The text of the sheet of [`workbook`].
fn sheet(bytes: &[u8]) -> String {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let file = archive.by_name("xl/worksheets/sheet1.xml").unwrap();
    std::io::read_to_string(file).unwrap()
}

fn keys() -> KeySource {
    KeySource::Given(Key::from_hex(KEY).unwrap())
}

fn list(desk: &Desk) -> List {
    let rules = Rules::parse(&desk.text("rules.toml")).unwrap();
    let vault = Vault::open(&desk.path("safe/vault"), &keys()).unwrap();
    names::list(&desk.path("masked"), &rules, &vault).unwrap()
}

fn words(suspects: &[Suspect]) -> Vec<&str> {
    let mut words: Vec<_> = suspects.iter().map(|one| one.name.as_str()).collect();
    words.sort_unstable();
    words
}

/// Gives `input` to the program the way another program does.
fn answer(desk: &Desk, input: impl AsRef<[u8]>) -> Output {
    let mut command = desk.command(&["answer", "masked"]);
    let command = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
    // It can stop before it has read everything.
    let _ = child.stdin.take().unwrap().write_all(input.as_ref());
    child.wait_with_output().unwrap()
}

fn say(desk: &Desk, input: &str) -> String {
    printed(&answer(desk, input), 0)
}

/// Masks a text beside a table with nobody in it, and gives the copy.
fn mask_text(desk: &Desk, text: &str) -> String {
    desk.write("real/not.txt", text);
    desk.mask();
    desk.text("masked/not.txt")
}

fn comes_back(desk: &Desk) {
    desk.unmask();
    for file in desk.files("real") {
        let path = |folder: &str| desk.read(&format!("{folder}/{file}"));
        assert!(path("back") == path("real"), "{file}");
    }
}

#[test]
fn a_name_is_asked_about_answered_and_hidden_in_every_kind_of_file() {
    let desk = Desk::new(RULES);
    let note = "Dün Vestell geldi, Derya Akça onayladı. raporu umut'a ilettim. Bugün Kutu geldi.";
    desk.write(
        "real/tablo.csv",
        format!("\u{feff}Yetkili;Not\r\nHale Tunç;\"{note}\"\r\n"),
    );
    desk.write("real/kitap.xlsx", workbook(&[&["Not"], &[note]]));
    desk.write("real/rapor.txt", format!("{note}\nHale Tunç aradı.\n"));
    desk.write("real/Vestell klasörü/Derya Akça.md", format!("# {note}\n"));
    desk.mask();

    let first = list(&desk);
    assert_eq!(
        words(&first.open),
        ["Derya Akça", "Kutu", "Vestell", "umut"]
    );
    // Four texts, and the names of a folder and of a file.
    let places = |name: &str| {
        first
            .open
            .iter()
            .find(|one| one.name == name)
            .unwrap()
            .places
    };
    assert_eq!((places("Vestell"), places("Kutu")), (5, 4));
    assert_eq!((places("Derya Akça"), places("umut")), (5, 4));
    assert!(first.unread.is_empty() && first.still_there.is_empty());

    let before = desk.text("masked/rapor.txt");
    let said = say(
        &desk,
        "person Derya Akça\r\ncompany vestell\nharmless Kutu\n\nperson umut\n",
    );
    assert!(
        said.contains("New answers: 4") && said.contains("Run mask again"),
        "{said}"
    );
    assert_eq!(desk.text("masked/rapor.txt"), before);
    assert_eq!(
        words(&list(&desk).still_there),
        ["Derya Akça", "Vestell", "umut"]
    );

    std::fs::remove_dir_all(desk.path("masked")).unwrap();
    desk.mask();
    let mut copy: Vec<_> = desk
        .files("masked")
        .into_iter()
        .map(String::into_bytes)
        .collect();
    for file in desk.files("masked") {
        let bytes = desk.read(&format!("masked/{file}"));
        let is_book = file.ends_with(".xlsx");
        copy.push(if is_book { sheet(&bytes).into() } else { bytes });
    }
    assert_eq!(copy.len(), 8);
    for text in &copy {
        let left = holds(text, &["Vestell", "Derya", "Akça", "umut", "Hale"]);
        assert_eq!(left, None, "{}", String::from_utf8_lossy(text));
    }
    let text = desk.text("masked/rapor.txt");
    assert!(
        text.contains("Dün Firma_") && text.contains("raporu Kişi_"),
        "{text}"
    );
    assert!(text.contains("Bugün Kutu geldi."), "{text}");
    let last = list(&desk);
    assert!(last.open.is_empty() && last.still_there.is_empty());
    comes_back(&desk);
}

#[test]
fn a_confirmed_person_has_the_short_forms_of_one_from_a_table() {
    let desk = Desk::new(RULES);
    let text = "Derya Akça geldi. Akça Hanım onayladı, D. Akça imzaladı.\n";
    mask_text(&desk, text);
    say(&desk, "person Derya Akça");
    let copy = mask_text(&desk, text);
    let digits = &copy["Kişi_".len()..][..3];
    assert_eq!(
        copy,
        format!(
            "Kişi_{digits} geldi. KişiSoyad_{digits} Hanım onayladı, KişiKısa_{digits} imzaladı.\n"
        )
    );
    comes_back(&desk);

    // One of a table with the same initial: now nobody knows whose `D. Akça` is.
    desk.write("real/a.csv", "Yetkili\nDeniz Akça\n");
    let copy = mask_text(&desk, "D. Akça imzaladı.\n");
    assert!(copy.starts_with("BelirsizKişi_"), "{copy}");
    comes_back(&desk);
}

#[test]
fn a_confirmed_short_form_belongs_to_the_company_that_has_it() {
    let desk = Desk::new(RULES);
    desk.write("real/a.csv", "Müşteri\nGüven A.Ş.\n");
    let text = "Dün Güven A.Ş. aradı. Parayı güven'e ilettim.\n";
    let copy = mask_text(&desk, text);
    assert!(copy.contains("güven'e"), "{copy}");
    say(&desk, "company güven");
    let copy = mask_text(&desk, text);
    let digits = &copy["Dün Firma_".len()..][..3];
    assert!(
        copy.contains(&format!("Parayı FirmaKısa_{digits}'e")),
        "{copy}"
    );
    comes_back(&desk);
    say(&desk, "harmless güven");
    assert!(mask_text(&desk, text).contains("güven'e"));
}

#[test]
fn the_user_can_think_again_in_both_directions() {
    let desk = Desk::new(RULES);
    let text = "Dün Vestell geldi.\n";
    assert_eq!(mask_text(&desk, text), text);
    say(&desk, "harmless Vestell");
    assert!(list(&desk).open.is_empty());
    // It is on no list now, and can be answered all the same, in other letters too.
    say(&desk, "company VESTELL");
    let as_company = mask_text(&desk, text);
    assert!(as_company.contains("Dün Firma_"), "{as_company}");

    say(&desk, "person Vestell");
    let as_person = mask_text(&desk, text);
    assert!(as_person.contains("Dün Kişi_"), "{as_person}");

    say(&desk, "harmless Vestell");
    assert_eq!(mask_text(&desk, text), text);
    let list = list(&desk);
    assert!(list.open.is_empty() && list.still_there.is_empty());
    // A copy from before can still be turned back.
    desk.write("masked/not.txt", as_company + &as_person);
    desk.unmask();
    assert_eq!(desk.text("back/not.txt"), text.repeat(2));

    say(&desk, "company Vestell");
    assert!(mask_text(&desk, text).contains("Dün Firma_"));
    comes_back(&desk);
}

#[test]
fn a_name_that_a_table_has_too_stays_hidden_when_the_answer_is_taken_back() {
    let desk = Desk::new(RULES);
    let text = "Dün Vestell geldi.\n";
    mask_text(&desk, text);
    say(&desk, "company Vestell");
    desk.write("real/a.csv", "Müşteri\nVestell\n");
    mask_text(&desk, text);
    say(&desk, "harmless Vestell");
    assert!(mask_text(&desk, text).contains("Dün Firma_"));
}

#[test]
fn the_same_answer_again_changes_nothing() {
    let desk = Desk::new(RULES);
    let text = "Dün Vestell geldi. Bugün Kutu geldi.\n";
    mask_text(&desk, text);
    let answers = "company Vestell\nharmless Kutu\n";
    say(&desk, answers);
    let copy = mask_text(&desk, text);
    let vault = desk.read("safe/vault");
    assert!(say(&desk, answers).contains("New answers: 0"));
    assert_eq!(mask_text(&desk, text), copy);
    assert_eq!(desk.read("safe/vault"), vault);
}

#[test]
fn harmless_words_do_not_make_a_harmless_name() {
    let desk = Desk::new(RULES);
    mask_text(&desk, "Bugün Deniz geldi. Bugün Kaya geldi.\n");
    say(&desk, "harmless Deniz\nharmless Kaya\n");
    assert!(list(&desk).open.is_empty());
    mask_text(&desk, "Bugün Deniz geldi. Faturayı Deniz Kaya gönderdi.\n");
    assert_eq!(words(&list(&desk).open), ["Deniz Kaya"]);
}

/// `Umut` was confirmed, and `umut` without a capital can be an ordinary word.
#[test]
fn a_name_in_small_letters_is_hidden_when_the_user_saw_it_like_that() {
    let desk = Desk::new(RULES);
    mask_text(&desk, "Dün Umut Bey geldi.\n");
    say(&desk, "person Umut");
    let text = "Dün Umut Bey geldi. raporu umut'a ilettim.\n";
    assert!(mask_text(&desk, text).contains("umut'a"));
    assert_eq!(words(&list(&desk).open), ["umut"]);
    say(&desk, "person umut");
    let copy = mask_text(&desk, text);
    assert_eq!(holds(copy.as_bytes(), &["umut"]), None, "{copy}");
    assert!(list(&desk).open.is_empty());
    comes_back(&desk);
}

#[test]
fn a_name_that_is_too_short_to_be_hidden_is_not_passed_over() {
    let desk = Desk::new(RULES);
    let text = "Siparişi LG firması verdi.\n";
    mask_text(&desk, text);
    say(&desk, "company LG");
    assert_eq!(mask_text(&desk, text), text);
    let list = list(&desk);
    assert!(list.open.is_empty());
    assert_eq!(words(&list.still_there), ["LG"]);
}

#[test]
fn an_answer_that_is_wrong_changes_nothing() {
    let desk = Desk::new(RULES);
    mask_text(&desk, "Dün Vestell geldi. Bugün Kutu geldi.\n");
    let vault = desk.read("safe/vault");
    for (input, why) in [
        (
            &b"company Vestell\nharmless Vestelll\n"[..],
            "number 2 is not on the list",
        ),
        (b"company Vestell\nnobody Kutu\n", "number 2 needs"),
        (b"company Vestell\nharmless\n", "number 2 needs"),
        (b"company Vestell\nharmless   \n", "number 2 needs"),
        (b"Vestell\n", "number 1 needs"),
        (b"", "there is none"),
        (b" \n\n", "there is none"),
        (b"company Vestell\nharmless \xff\xfe\n", "UTF-8"),
    ] {
        let said = printed(&answer(&desk, input), 1);
        assert!(said.contains(why), "{said}");
        assert_eq!(
            holds(said.as_bytes(), &["Vestel", "Kutu", "nobody"]),
            None,
            "{said}"
        );
        assert_eq!(desk.read("safe/vault"), vault, "{said}");
    }
}

#[test]
fn the_names_go_nowhere_but_to_the_user() {
    let desk = Desk::new(RULES);
    let real = ["Vestell", "Derya", "Akça", "Kutu", "görüştük"];
    let text = "Dün Vestell ile görüştük. Derya Akça onayladı. Bugün Kutu geldi.\n";
    desk.write("real/not.txt", text);
    let report = desk.mask();
    assert!(report.contains("dingo-mask names masked"), "{report}");
    assert_eq!(holds(report.as_bytes(), &real), None, "{report}");

    // The output of a test is no terminal.
    for args in [&["names", "masked"][..], &["names", "masked", "--json"]] {
        let said = printed(&desk.run(args), 1);
        assert!(said.contains("--show-names"), "{said}");
        assert_eq!(holds(said.as_bytes(), &real), None, "{said}");
    }
    let shown = printed(&desk.run(&["names", "masked", "--show-names"]), 0);
    for part in ["Derya Akça (1 place)", "Dün «Vestell» ile görüştük."] {
        assert!(shown.contains(part), "{shown}");
    }

    let files = desk.files("");
    let said = say(&desk, "company Vestell\nperson Derya Akça\nharmless Kutu\n");
    assert_eq!(holds(said.as_bytes(), &real), None, "{said}");
    let status = printed(&desk.run(&["status"]), 0);
    assert!(status.contains("harmless: 1"), "{status}");
    assert_eq!(holds(status.as_bytes(), &real), None, "{status}");
    assert_eq!(desk.files(""), files);
    let vault = desk.read("safe/vault");
    assert_eq!(holds(&vault, &["Vestell", "Kutu", "harmless"]), None);

    let list = list(&desk);
    let one = Answered {
        name: "Vestell".to_owned(),
        answer: Answer::Company,
    };
    let vault = Vault::open(&desk.path("safe/vault"), &keys()).unwrap();
    let debug = format!("{list:?} {one:?} {vault:?}");
    assert_eq!(holds(debug.as_bytes(), &real), None, "{debug}");
    let report = desk.mask();
    assert_eq!(holds(report.as_bytes(), &real), None, "{report}");
    let copy = desk.text("masked/not.txt");
    assert_eq!(holds(copy.as_bytes(), &["Vestell", "Derya", "Akça"]), None);
}

/// What another program reads. Its fields have to stay.
#[test]
fn the_list_can_be_read_by_a_program() {
    let desk = Desk::new(RULES);
    mask_text(&desk, "Dün Vestell geldi. Bugün Kutu geldi.\n");
    say(&desk, "harmless Kutu");
    desk.write("masked/ek.pdf", "x");
    let out = desk.run(&["names", "masked", "--json", "--show-names"]);
    assert_eq!(out.status.code(), Some(3));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "open": [{
                "name": "Vestell",
                "places": 1,
                "small": false,
                "example": { "before": "Dün ", "name": "Vestell", "after": " geldi. Bugün Kutu geldi." },
                "reason": "unknown-capital",
                "guess": "company",
                "unlikely": false,
                "also": [],
                "like": null,
            }],
            "still_there": [],
            "answered": [{ "name": "Kutu", "answer": "harmless" }],
            "unread": [["ek.pdf", "it is not a csv, xlsx, txt or md file"]],
        })
    );
}

#[test]
fn pseudonyms_with_a_label_of_the_user_are_not_asked_about() {
    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Sicil;Not\nS-1001;S-1001 için fatura kesildi\n",
    );
    desk.mask();
    assert!(desk.text("masked/a.csv").contains("Sicil_"));
    assert_eq!(words(&list(&desk).open), [""; 0]);
}

/// `tests/data` has a vault and a copy from the program before it kept answers.
#[test]
fn a_vault_from_before_the_answers_still_opens() {
    let desk = Desk::new(RULES);
    let vault = include_bytes!("data/vault-2");
    assert!(vault.starts_with(b"dingo-mask vault 2\n"));
    let copy = include_str!("data/vault-2-copy.txt");
    desk.write_private("safe/vault", "");
    desk.write("safe/vault", vault);
    desk.write("masked/not.txt", copy);
    desk.unmask();
    let text = "Hale Tunç, HALE TUNÇ ve Örnek Gıda ile Zirvem toplandı.\n";
    assert_eq!(desk.text("back/not.txt"), text);
    assert_eq!(mask_text(&desk, text), copy);

    let more = format!("{text}Dün Vestell geldi.\n");
    mask_text(&desk, &more);
    assert_eq!(words(&list(&desk).open), ["Vestell"]);
    say(&desk, "company Vestell");
    let masked = mask_text(&desk, &more);
    assert!(
        masked.starts_with(copy) && masked.contains("Dün Firma_"),
        "{masked}"
    );
    comes_back(&desk);
}

#[test]
fn a_known_multi_word_company_of_ordinary_words_is_hidden_in_any_case() {
    let desk = Desk::new(RULES);
    let setup = "Dün Bulut Gıda, Bakır Plastik, Dalga Kağıt, Çınar Lojistik, Çelik Yapı ve Kale İnşaat yazdı.\n";
    let text = "Bulut Gıda ile bulut gıda ve BULUT GIDA yazdı.\n\
                bakır plastik, dalga kağıt, çınar lojistik, çelik yapı ve kale inşaat geçti.\n\
                Ayrıca güven duyduk, kale kapısı açık, deniz kenarı sakin.\n";
    mask_text(&desk, setup);
    say(
        &desk,
        "company Bulut Gıda\ncompany Bakır Plastik\ncompany Dalga Kağıt\n\
         company Çınar Lojistik\ncompany Çelik Yapı\ncompany Kale İnşaat\n",
    );
    let copy = mask_text(&desk, text);
    assert_eq!(
        holds(
            copy.as_bytes(),
            &[
                "bulut gıda",
                "Bulut Gıda",
                "BULUT GIDA",
                "bakır plastik",
                "dalga kağıt",
                "çınar lojistik",
                "çelik yapı",
                "kale inşaat",
            ]
        ),
        None,
        "{copy}"
    );
    let first = copy.lines().next().unwrap();
    let digits = &first["Firma_".len()..][..3];
    assert!(
        first.contains(&format!("Firma_{digits} ile Firma_{digits}"))
            && first.contains(&format!("ve Firma_{digits}")),
        "{first}"
    );
    assert!(
        copy.ends_with("Ayrıca güven duyduk, kale kapısı açık, deniz kenarı sakin.\n"),
        "{copy}"
    );
    comes_back(&desk);

    let desk = Desk::new(RULES);
    let text = "Dün Bakır Plastik A.Ş. aradı. bakır plastik ve Bakır plastik yazdı.\n";
    mask_text(&desk, "Dün Bakır Plastik A.Ş. yazdı.\n");
    say(&desk, "company Bakır Plastik A.Ş.");
    let copy = mask_text(&desk, text);
    assert_eq!(
        holds(copy.as_bytes(), &["bakır plastik", "Bakır plastik"]),
        None,
        "{copy}"
    );
    comes_back(&desk);
}

#[test]
fn a_unique_company_prefix_links_as_short_and_shared_prefix_is_unclear() {
    let desk = Desk::new(RULES);
    let one = "Mervaka Lojistik aradı. Mervaka ödedi, Mervaka'ya yazdık, mervaka onayladı. \
               Mervaka A.Ş. ayrı. xmervakax açık.\n";
    let shared = "Tolvana ödeme yaptı.\n";
    let shared_with_one = "Tolvana Kimya aradı.\n\nTolvana ödeme yaptı.\n";
    let three = "Nektora ve Nektora Enerji geldi. Nektora Enerji Lojistik onayladı.\n";
    let ordinary = "Dün Kale geldi. Bugün Deniz geldi.\n";
    desk.write(
        "real/setup.txt",
        "Dün Mervaka Lojistik, Tolvana Kimya, Tolvana Gıda, Nektora Enerji Lojistik, \
         Kale İnşaat ve Deniz Lojistik yazdı.\n",
    );
    desk.write("real/one.txt", one);
    desk.write("real/shared.txt", shared);
    desk.write("real/shared_with_one.txt", shared_with_one);
    desk.write("real/three.txt", three);
    desk.write("real/ordinary.txt", ordinary);
    desk.mask();
    say(
        &desk,
        "company Mervaka Lojistik\ncompany Tolvana Kimya\ncompany Tolvana Gıda\n\
         company Nektora Enerji Lojistik\ncompany Kale İnşaat\ncompany Deniz Lojistik\n",
    );
    desk.mask();

    let copy_one = desk.text("masked/one.txt");
    let digits = &copy_one["Firma_".len()..][..3];
    assert!(
        copy_one.starts_with(&format!("Firma_{digits} aradı. "))
            && copy_one.contains(&format!("FirmaKısa_{digits} ödedi, "))
            && copy_one.contains(&format!("FirmaKısa_{digits}'ya yazdık, "))
            && copy_one.contains(&format!("FirmaKısa_{digits}v2 onayladı. "))
            && copy_one.contains("BelirsizFirma_")
            && copy_one.contains(" A.Ş. ayrı. xmervakax açık.\n"),
        "{copy_one}"
    );

    let copy_shared = desk.text("masked/shared.txt");
    assert!(
        copy_shared.starts_with("BelirsizFirma_") && copy_shared.ends_with(" ödeme yaptı.\n"),
        "{copy_shared}"
    );
    let copy_shared_with_one = desk.text("masked/shared_with_one.txt");
    let after = copy_shared_with_one.split_once("\n\n").unwrap().1;
    assert!(
        after.starts_with("BelirsizFirma_") && after.ends_with(" ödeme yaptı.\n"),
        "{copy_shared_with_one}"
    );

    let copy_three = desk.text("masked/three.txt");
    let full = copy_three
        .split("geldi. ")
        .nth(1)
        .unwrap()
        .strip_suffix(" onayladı.\n")
        .unwrap();
    let three_digits = &full["Firma_".len()..][..3];
    assert!(
        copy_three.starts_with(&format!(
            "FirmaKısa_{three_digits} ve FirmaKısa_{three_digits}v2 geldi. "
        )),
        "{copy_three}"
    );

    let copy_ordinary = desk.text("masked/ordinary.txt");
    assert_eq!(copy_ordinary, ordinary);
    let listed = list(&desk);
    let open = words(&listed.open);
    assert!(
        open.contains(&"Kale") && open.contains(&"Deniz"),
        "{open:?}"
    );
    comes_back(&desk);

    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Müşteri\nSorvala Kimya A.Ş.\nSorvala Gıda\nSorvala\n",
    );
    desk.write("real/b.txt", "Sorvala ödedi.\n");
    desk.mask();
    let table = desk.text("masked/a.csv");
    let rows: Vec<_> = table.lines().skip(1).collect();
    assert!(!rows[2].starts_with("FirmaKısa_"), "{table}");
    comes_back(&desk);

    let desk = Desk::new(RULES);
    desk.write(
        "real/a.csv",
        "Müşteri\n\"Dolvana Kimya A.Ş. 2024\"\nDolvana Gıda\n",
    );
    desk.write("real/b.txt", "Dolvana ödedi.\n");
    desk.mask();
    let copy = desk.text("masked/b.txt");
    assert!(copy.starts_with("BelirsizFirma_"), "{copy}");
    comes_back(&desk);
}

#[test]
fn a_company_prefix_never_leaves_part_of_another_full_company_open() {
    for (rows, text, open) in [
        (
            "Müşteri\nMervaka Enerji Lojistik\nEnerji Holding A.Ş.\n",
            "Mervaka Enerji Holding A.Ş.\n",
            &["Mervaka", "Enerji", "Holding", "A.Ş."][..],
        ),
        (
            "Müşteri\nMervaka Enerji Lojistik\nEnerji Holding\n",
            "Mervaka Enerji Holding\n",
            &["Mervaka", "Enerji", "Holding"][..],
        ),
        (
            "Müşteri\nMervaka Enerji Lojistik\nEnerjiKimya A.Ş.\n",
            "Mervaka EnerjiKimya A.Ş.\n",
            &["Mervaka", "Enerji", "Kimya", "A.Ş."][..],
        ),
        (
            "Müşteri\nMervaka Enerji Lojistik\nEnerji A.Ş.\n",
            "Mervaka Enerji A.Ş.\n",
            &["Mervaka", "Enerji", "A.Ş."][..],
        ),
        (
            "Müşteri\nÖrnek Zerkova Lojistik\nZerkova Holding A.Ş.\n",
            "Örnek Zerkova Holding A.Ş.\n",
            &["Zerkova", "Holding", "A.Ş."][..],
        ),
    ] {
        let desk = Desk::new(RULES);
        desk.write("real/a.csv", rows);
        desk.write("real/b.txt", text);
        desk.mask();
        let copy = desk.text("masked/b.txt");
        assert_eq!(holds(copy.as_bytes(), open), None, "{rows} => {copy}");
        comes_back(&desk);
    }
}

#[test]
fn a_confirmed_person_is_hidden_with_first_name_and_last_initial() {
    let desk = Desk::new(RULES);
    let text = "Selin Demir geldi. Selin D. imzaladı. Selin D.'nin notu. Selin D gitti.\n";
    mask_text(&desk, text);
    say(&desk, "person Selin Demir");
    let copy = mask_text(&desk, text);
    let digits = &copy["Kişi_".len()..][..3];
    assert!(
        copy.starts_with(&format!(
            "Kişi_{digits} geldi. KişiKısa_{digits}. imzaladı. \
             KişiKısa_{digits}.'nin notu. BelirsizKişiAd_"
        )) && copy.ends_with(" D gitti.\n"),
        "{copy}"
    );
    comes_back(&desk);

    let separate = "Selin D. onayladı.\n";
    desk.write("real/diger.txt", "Dün Selin Dere yazdı.\n");
    desk.mask();
    say(&desk, "person Selin Dere");
    desk.write("real/diger.txt", separate);
    desk.mask();
    let other = desk.text("masked/diger.txt");
    assert!(
        other.starts_with("BelirsizKişi_") && other.ends_with(". onayladı.\n"),
        "{other}"
    );
    comes_back(&desk);
}
