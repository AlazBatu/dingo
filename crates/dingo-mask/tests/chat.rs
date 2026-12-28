//! A talk about a masked folder: the messages of the user and the answers of the agent. All names
//! are invented.

mod common;

use common::{holds, Desk, KEY};
use dingo_mask::chat::{self, Pieces};
use dingo_mask::{mask, Error, Existing, Key, KeySource, Rules, Vault};

const RULES: &str = r#"
[[file]]
match = "*"
[file.columns]
"Yetkili" = "person"
"Müşteri" = "company"
"Sipariş Notu" = "text"
"#;

const TABLE: &str = "Yetkili;Müşteri;Sipariş Notu\n\
    Ayşe Yılmaz;Arçelik A.Ş.;yok\n\
    Kaan Uslu;Örnek Gıda Ltd. Şti.;yok\n\
    Mehmet Karataş;Arçelik A.Ş.;yok\n\
    Murat Karataş;Arçelik A.Ş.;yok\n";

fn keys() -> KeySource {
    KeySource::Given(Key::from_hex(KEY).unwrap())
}

fn rules() -> Rules {
    Rules::parse(RULES).unwrap()
}

fn open(desk: &Desk) -> Vault {
    Vault::open_to_write(&desk.path("safe/vault"), &keys()).unwrap()
}

/// A desk whose vault knows the names of [`TABLE`].
fn desk() -> Desk {
    let desk = Desk::in_process(RULES);
    desk.write("real/a.csv", TABLE);
    // No rule names this column, so its cell would be hidden in every text.
    desk.write("real/b.csv", "Alan\nSipariş Notu\n");
    let [real, masked] = ["real", "masked"].map(|folder| desk.path(folder));
    mask(&real, &masked, &rules(), &mut open(&desk), Existing::Refuse).unwrap();
    desk
}

/// The pseudonym that the copy has for the value in this row and column of [`TABLE`].
fn in_copy(desk: &Desk, row: usize, column: usize) -> String {
    let copy = desk.text("masked/a.csv");
    let line = copy.lines().nth(row).unwrap();
    line.split(';').nth(column).unwrap().to_owned()
}

#[test]
fn a_message_gets_the_pseudonyms_of_the_copy_and_comes_back() {
    let desk = desk();
    let mut vault = open(&desk);
    let person = in_copy(&desk, 1, 0);
    let company = in_copy(&desk, 1, 1);
    let digits = |name: &str| name.split('_').nth(1).unwrap()[..3].to_owned();
    let person_short = format!("KişiKısa_{}", digits(&person));
    let company_short = format!("FirmaKısa_{}", digits(&company));
    for (text, wanted) in [
        ("Ayşe Yılmaz", &person),
        ("Ayşe Yılmaz'ın borcu ne?", &person),
        ("Ayşe Yılmaza yaz", &person),
        ("AYŞE YILMAZ", &person),
        ("ayse yilmaz kim", &person),
        ("Yılmaz, Ayşe", &person),
        ("AyşeYılmaz", &person),
        ("A. Yılmaz geldi mi?", &person_short),
        ("Arçelik A.Ş.'nin siparişi", &company),
        ("Arçelik’ten gelen", &company_short),
        ("ARÇELİK", &company_short),
        ("Arçeliğin borcu", &company_short),
    ] {
        let masked = chat::mask(text, &rules(), &mut vault).unwrap();
        assert!(
            masked.text.contains(wanted.as_str()),
            "{text}: {}",
            masked.text
        );
        let names = ["ayşe", "ayse", "yılmaz", "yilmaz", "arçeli"];
        assert_eq!(holds(masked.text.as_bytes(), &names), None, "{text}");
        let back = chat::unmask(&masked.text, &vault);
        assert_eq!(back.text, text);
        assert_eq!((back.turned_back, back.unknown.len()), (1, 0), "{text}");
    }
}

#[test]
fn a_name_that_two_people_have_is_nobody_for_sure() {
    let desk = desk();
    let mut vault = open(&desk);
    let text = "M. Karataş'ı ara";
    let masked = chat::mask(text, &rules(), &mut vault).unwrap().text;
    assert!(masked.starts_with("BelirsizKişi_"), "{masked}");
    assert!(masked.ends_with("'ı ara"), "{masked}");
    assert_eq!(chat::unmask(&masked, &vault).text, text);
}

#[test]
fn what_a_message_adds_is_in_the_saved_vault() {
    let desk = desk();
    let text = "0532 123 45 67 numarasını ve AYŞE yılmaz'ı bul, Sipariş Notu boş kalsın";
    let masked = chat::mask(text, &rules(), &mut open(&desk)).unwrap();
    assert!(masked.text.starts_with("Telefon_"), "{}", masked.text);
    // The user wrote this name of a column into the rules.
    assert!(masked.text.contains("Sipariş Notu"), "{}", masked.text);
    let vault = Vault::open(&desk.path("safe/vault"), &keys()).unwrap();
    assert_eq!(chat::unmask(&masked.text, &vault).text, text);
}

#[test]
fn places_that_can_have_a_value_are_counted() {
    let desk = desk();
    let mut vault = open(&desk);
    let mut left = |text| chat::mask(text, &rules(), &mut vault).unwrap().left;
    assert_eq!(left("Bugün hava güzel."), 0);
    assert_eq!(left("Ayşe Yılmaz"), 0);
    assert_eq!(left("Karataş aradı mı?"), 1);
}

#[test]
fn a_text_that_cannot_be_masked_is_an_error_without_it() {
    let desk = desk();
    let mut vault = open(&desk);
    // Wide letters, which only the last check sees.
    let wide = "Yeni müşteri Ａｒçelik A.Ş. olsun";
    for text in [wide.to_owned(), format!("anahtar {KEY}")] {
        let err = chat::mask(&text, &rules(), &mut vault).unwrap_err();
        assert!(matches!(err, Error::Text(_)));
        let said = format!("{err} {err:?}");
        assert_eq!(
            holds(said.as_bytes(), &["müşteri", "ｒçelik", "a.ş", &KEY[..12]]),
            None,
            "{said}"
        );
    }
    // A pseudonym that cannot be saved could not be turned back.
    drop(vault);
    let mut vault = Vault::open(&desk.path("safe/vault"), &keys()).unwrap();
    assert!(chat::mask("0532 123 45 67", &rules(), &mut vault).is_err());
}

/// An answer with everything that can stand at a cut.
fn an_answer(desk: &Desk) -> String {
    let (one, two) = (in_copy(desk, 1, 0), in_copy(desk, 2, 0));
    let company = in_copy(desk, 1, 1);
    let mut vault = open(desk);
    let other = chat::mask("AYSE YILMAZ", &rules(), &mut vault)
        .unwrap()
        .text;
    assert!(other.ends_with("v2"), "{other}");
    let decomposed = one.replace('ş', "s\u{327}");
    let escaped = one.replace('_', "\\_");
    format!(
        "{one}'in, {other}'ye {one}{two} **{escaped}** ({company})\n| {decomposed} | Kişi_9999 | \
         eski{one} rapor_{two}_v2.csv Kişi_ {one}ve {one}v son 🙂 {two}"
    )
}

#[test]
fn an_answer_in_pieces_is_the_same_as_in_one() {
    let desk = desk();
    let answer = an_answer(&desk);
    let vault = open(&desk);
    let whole = chat::unmask(&answer, &vault);
    assert!(whole.turned_back >= 10 && whole.unknown.len() == 2);
    let in_pieces = |pieces: &[&str]| {
        let mut ready = Pieces::default();
        let mut shown = String::new();
        let (mut turned_back, mut unknown) = (0, std::collections::BTreeSet::new());
        let mut show = |text: String| {
            let one = chat::unmask(&text, &vault);
            shown += &one.text;
            turned_back += one.turned_back;
            unknown.extend(one.unknown);
        };
        for piece in pieces {
            show(ready.push(piece));
        }
        show(ready.finish());
        assert!(shown == whole.text, "{pieces:?}");
        assert_eq!(
            (turned_back, &unknown),
            (whole.turned_back, &whole.unknown),
            "{pieces:?}"
        );
    };
    let cuts: Vec<_> = answer.char_indices().map(|(at, _)| at).collect();
    for (number, first) in cuts.iter().enumerate() {
        in_pieces(&[&answer[..*first], &answer[*first..]]);
        for second in &cuts[number..] {
            in_pieces(&[
                &answer[..*first],
                &answer[*first..*second],
                &answer[*second..],
            ]);
        }
    }
    let signs: Vec<_> = answer.split_inclusive(|_| true).collect();
    in_pieces(&signs);
}

#[test]
fn only_the_last_word_is_held_back() {
    let mut pieces = Pieces::default();
    assert_eq!(pieces.push("Merhaba, rapor ha"), "Merhaba, rapor ");
    assert_eq!(pieces.push("zır."), "hazır.");
    assert_eq!(pieces.finish(), "");
}

#[test]
fn unknown_pseudonyms_stay_and_are_named() {
    let desk = desk();
    let vault = open(&desk);
    let known = in_copy(&desk, 1, 0);
    let text = format!("{known} ve Firma_99999");
    let back = chat::unmask(&text, &vault);
    assert_eq!(back.text, "Ayşe Yılmaz ve Firma_99999");
    assert_eq!(
        back.unknown.into_iter().collect::<Vec<_>>(),
        ["Firma_99999"]
    );
}

#[test]
fn debug_output_shows_no_text() {
    let desk = desk();
    let mut vault = open(&desk);
    let masked = chat::mask("Zeynep ve Ayşe Yılmaz", &rules(), &mut vault).unwrap();
    let back = chat::unmask(&masked.text, &vault);
    assert!(back.text.contains("Ayşe Yılmaz"));
    let mut pieces = Pieces::default();
    pieces.push("Zeynep");
    let said = format!("{masked:?} {back:?} {pieces:?} {vault:?}");
    assert_eq!(
        holds(said.as_bytes(), &["zeynep", "ayşe", "yılmaz"]),
        None,
        "{said}"
    );
}
