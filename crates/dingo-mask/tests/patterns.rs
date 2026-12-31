//! Integration tests for fixed patterns: checksums, alternate spellings, Turkish word numbers,
//! clue words, clean prose preservation, canonical identity (`_014` / `_014v2`), byte-for-byte
//! unmasking, and linear-time performance on long digit runs.

mod common;

use common::Desk;

const RULES: &str = "[[file]]\nmatch = \"*\"\n";

fn base_id(pseudonym: &str) -> &str {
    let (label, rest) = pseudonym.split_once('_').expect(pseudonym);
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    &pseudonym[..label.len() + 1 + end]
}

fn find_pseudonyms<'a>(text: &'a str, label: &str) -> Vec<&'a str> {
    let prefix = format!("{label}_");
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(rel) = text[from..].find(&prefix) {
        let start = from + rel;
        let digits_start = start + prefix.len();
        let rest = &text[digits_start..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            from = digits_start;
            continue;
        }
        let mut end = digits_start + digits;
        if text[end..].starts_with('v') {
            let vdigits = text[end + 1..]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
            if vdigits > 0 {
                end += 1 + vdigits;
            }
        }
        found.push(&text[start..end]);
        from = end;
    }
    found
}

fn assert_round_trip(desk: &Desk) {
    desk.unmask();
    assert_eq!(desk.files("back"), desk.files("real"));
    for file in desk.files("real") {
        assert_eq!(
            desk.text(&format!("back/{file}")),
            desk.text(&format!("real/{file}")),
            "{file}"
        );
    }
}

#[test]
fn tckn_spellings_share_one_identity_and_unmask_byte_for_byte() {
    let desk = Desk::new(RULES);
    let lines = [
        "10000000146",
        "100 000 001 46",
        "1000-0000-146",
        "100.000.001.46",
        "1 0 0 0 0 0 0 0 1 4 6",
        "bir sıfır sıfır sıfır sıfır sıfır sıfır sıfır bir dört altı",
        "1OOOOOOO146",
        "１００００００0146",
        "1000000014 6",
    ];
    desk.write("real/a.txt", lines.join("\n") + "\n");
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "TCKN");
    assert_eq!(found.len(), lines.len(), "{masked}");
    let first = base_id(found[0]);
    for p in &found {
        assert_eq!(base_id(p), first, "{masked}");
    }
    assert_round_trip(&desk);
}

#[test]
fn tckn_grouped_words_and_wrong_checksum_with_clue_are_masked() {
    let desk = Desk::new(RULES);
    let text = "\
TC 10000000147
TC'si: 10000000147
kimlik no 10000000147
yüz yirmi üç kırk beş altmış yedi seksen dokuz on altı
";
    // Note: 12345678916 -> check? let's compute a real valid TCKN in grouped words:
    // d1..d9 = 1,0,0,0,0,0,0,0,1 -> odd=2, even=0 -> d10=4, d11=6 -> "yüz sıfır sıfır sıfır sıfır sıfır bir dört altı"
    let text = text.replace(
        "yüz yirmi üç kırk beş altmış yedi seksen dokuz on altı",
        "yüz sıfır sıfır sıfır sıfır sıfır bir dört altı",
    );
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "TCKN");
    assert_eq!(found.len(), 4, "{masked}");
    assert!(masked.contains("TC "), "{masked}");
    assert!(masked.contains("TC'si: "), "{masked}");
    assert!(masked.contains("kimlik no "), "{masked}");
    assert!(!masked.contains("10000000147"), "{masked}");
    assert!(!masked.contains("yüz sıfır"), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn phone_email_and_iban_variants_share_one_identity() {
    let desk = Desk::new(RULES);
    let text = "\
tel 0532 000 14 27
tel 05320001427
tel 532-000-1427
tel +90 (532) 000 14 27
tel 0 5 3 2 0 0 0 1 4 2 7
tel sıfır beş yüz otuz iki sıfır sıfır sıfır on dört yirmi yedi
mail selcen@ornek.example
mail selcen (at) ornek (nokta) example
mail selcen et ornek nokta example
IBAN TR33 0006 1005 1978 6457 8413 26
IBAN TR330006100519786457841326
IBAN TR33-0006-1005-1978-6457-8413-26
IBAN 0006 1005 1978 6457 8413 26
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for (label, expected) in [("Telefon", 6), ("Eposta", 3), ("IBAN", 4)] {
        let found = find_pseudonyms(&masked, label);
        assert_eq!(found.len(), expected, "{label}: {masked}");
        let first = base_id(found[0]);
        for p in &found {
            assert_eq!(base_id(p), first, "{label}: {masked}");
        }
    }
    assert_round_trip(&desk);
}

#[test]
fn clue_and_self_proving_kinds_keep_clue_readable() {
    let desk = Desk::new(RULES);
    let text = "\
vergi no 1234567890
plakası 34 ABC 123
pasaport no U12345678
doğum tarihi 14.03.1985
kart 4111 1111 1111 1111
müşteri no M-10452
sözleşme no SZ-2025-881
poliçe no PL-99812
sipariş no SP-77412
hesap no 1234-887766
sicil no SC-55412
ip adresi 192.168.1.42
mac adresi AA:BB:CC:DD:EE:FF
şifresi: Ornek!2025
şifremi Bulut4584. yapmıştım
pin kodu 4829
cvv si 317
imei no 490154203237518
şasi no 1HGCM82633A004352
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for (label, clue) in [
        ("VergiNo", "vergi no "),
        ("Plaka", "plakası "),
        ("Pasaport", "pasaport no "),
        ("DoğumTarihi", "doğum tarihi "),
        ("Kart", "kart "),
        ("MüşteriNo", "müşteri no "),
        ("SözleşmeNo", "sözleşme no "),
        ("PoliçeNo", "poliçe no "),
        ("SiparişNo", "sipariş no "),
        ("HesapNo", "hesap no "),
        ("SicilNo", "sicil no "),
        ("IP", "ip adresi "),
        ("MAC", "mac adresi "),
        ("Şifre", "şifresi: "),
        ("PIN", "pin kodu "),
        ("CVV", "cvv si "),
        ("IMEI", "imei no "),
        ("ŞasiNo", "şasi no "),
    ] {
        assert!(masked.contains(clue), "missing clue {clue} in:\n{masked}");
        assert!(
            !find_pseudonyms(&masked, label).is_empty(),
            "missing label {label} in:\n{masked}"
        );
    }
    assert_eq!(find_pseudonyms(&masked, "Şifre").len(), 2, "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn amounts_quantities_meeting_dates_and_accounting_codes_stay_open() {
    let desk = Desk::new(RULES);
    let text = "\
Toplantı tarihi 14.03.2025 olarak planlandı.
Fatura toplamı 12.450,00 TL ve KDV %20 olarak hesaplandı.
Depoda 250 adet ürün, 120 kg malzeme ve 30 gün teslim süresi var.
Muhasebe hesap kodu 120.01.002 ye virman yapıldı.
Müşteri memnuniyeti yüksek, sipariş iptal edildi, şifre güvenliği önemlidir.
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(masked, text);
}

#[test]
fn long_line_of_digits_finishes_fast() {
    let desk = Desk::new(RULES);
    let digits = "1234567890 ".repeat(4000);
    let text = format!("{digits}\n{}\n", "0".repeat(30_000));
    desk.write("real/a.txt", text);
    let start = std::time::Instant::now();
    desk.mask();
    assert!(start.elapsed().as_secs() < 10, "took {:?}", start.elapsed());
}

#[test]
fn repeated_clues_without_values_do_not_go_quadratic() {
    let desk = Desk::new(RULES);
    let text = format!(
        "{}\n{}\n{}\n{}\n",
        "mail yok ".repeat(6000),
        "ip yok ".repeat(6000),
        "mac yok ".repeat(6000),
        "şifre \"unclosed ".repeat(3000),
    );
    desk.write("real/a.txt", text);
    let start = std::time::Instant::now();
    desk.mask();
    assert!(start.elapsed().as_secs() < 10, "took {:?}", start.elapsed());
}

#[test]
fn tricky_spellings_and_trailing_years_are_masked_consistently() {
    let desk = Desk::new(RULES);
    let text = "\
TC 10000000147 2025 yılında güncellendi.
yüz sıfır sıfır sıfır sıfır sıfır bir dört altı
yuz sifir sifir sifir sifir sifir bir dort alti
IBAN 33 0006 1005 1978 6457 8413 26
IBAN TR33 0006 1005 1978 6457 8413 26
mail selcen ( at ) ornek ( nokta ) example
mail selcen (at) ornek nokta example
mail selcen＠ornek．example
ip 2001:0db8:0000:0000:0000:0000:0000:0001
ip 2001:DB8::1
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert!(!masked.contains("10000000147"), "{masked}");
    assert!(masked.contains("2025 yılında"), "{masked}");
    let tckn = find_pseudonyms(&masked, "TCKN");
    assert_eq!(tckn.len(), 3, "{masked}");
    assert_eq!(base_id(tckn[1]), base_id(tckn[2]), "{masked}");
    let ibans = find_pseudonyms(&masked, "IBAN");
    assert_eq!(ibans.len(), 2, "{masked}");
    assert_eq!(base_id(ibans[0]), base_id(ibans[1]), "{masked}");
    let emails = find_pseudonyms(&masked, "Eposta");
    assert_eq!(emails.len(), 3, "{masked}");
    assert_eq!(base_id(emails[0]), base_id(emails[1]), "{masked}");
    assert_eq!(base_id(emails[0]), base_id(emails[2]), "{masked}");
    let ips = find_pseudonyms(&masked, "IP");
    assert_eq!(ips.len(), 2, "{masked}");
    assert_eq!(base_id(ips[0]), base_id(ips[1]), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn birth_date_with_two_digit_year_requires_clue_and_keeps_century_apart() {
    let desk = Desk::new(RULES);
    let text = "\
14.03.85 doğumlu kişi
doğum tarihi: 14/03/85
d.t. 14-3-85
doğum tarihi: 14.03.1985
toplantı 14.03.26
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "DoğumTarihi");
    assert_eq!(found.len(), 4, "{masked}");
    assert_eq!(base_id(found[0]), base_id(found[1]), "{masked}");
    assert_eq!(base_id(found[0]), base_id(found[2]), "{masked}");
    assert_ne!(base_id(found[0]), base_id(found[3]), "{masked}");
    assert!(masked.contains(" doğumlu kişi"), "{masked}");
    assert!(masked.contains("doğum tarihi: "), "{masked}");
    assert!(masked.contains("d.t. "), "{masked}");
    assert!(masked.contains("toplantı 14.03.26"), "{masked}");
    assert_round_trip(&desk);

    let clean = Desk::new(RULES);
    clean.write("real/a.txt", "toplantı 14.03.26\nvade 14.03.85\n");
    clean.mask();
    assert_eq!(
        clean.text("masked/a.txt"),
        "toplantı 14.03.26\nvade 14.03.85\n"
    );
}

#[test]
fn valid_card_tckn_mac_and_long_password_are_not_left_open() {
    let desk = Desk::new(RULES);
    let long_pw = format!("Ornek!{}", "aB3x".repeat(25));
    let long_quoted = format!("uzun-parola-{}", "x9Y".repeat(25));
    let text = format!(
        "AA:BB:CC:DD:EE:FF.\n\
         fe-dc-ba-ab-cd-ef\n\
         4111 1111 1111 1111 2027\n\
         4111 - 1111 - 1111 - 1111\n\
         100 - 000 - 001 - 46\n\
         100/000/001/46\n\
         5OOOOOOOO5O\n\
         şifre: {long_pw}\n\
         parola: \"{long_quoted}\"\n"
    );
    desk.write("real/a.txt", &text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(find_pseudonyms(&masked, "MAC").len(), 2, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Kart").len(), 2, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "TCKN").len(), 3, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Şifre").len(), 2, "{masked}");
    assert!(!masked.contains("AA:BB:CC:DD:EE:FF"), "{masked}");
    assert!(!masked.contains("4111"), "{masked}");
    assert!(!masked.contains("5OOOOOOOO5O"), "{masked}");
    assert!(!masked.contains(&long_pw), "{masked}");
    assert!(!masked.contains(&long_quoted), "{masked}");
    assert!(masked.contains(" 2027\n"), "{masked}");
    assert_round_trip(&desk);
}
