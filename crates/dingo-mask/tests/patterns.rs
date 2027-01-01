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

#[test]
fn clue_led_business_codes_and_spaced_values_are_masked() {
    let desk = Desk::new(RULES);
    let text = "\
Sözleşme No: SZ-2026/0412
Sözleşme: 2026-KRM-0089
Müşteri No: MST-88412
Müşteri Kodu: C 44210
Cari Kodu: 120.01.0042
Cari Hesap: 120.01.0099
Poliçe: POL/2026-991
Sipariş No: SIP-2026-0041
Sipariş Takip No: TRK-2026-7788
Mersis No: 0123456789012345
Vergi No: 123 456 7890
VKN: 123-456-7890
V.K.N.: 987 654 3210
TC: 123 456 789 01
TCKN: 100/000/001/47
Plaka: 34 ABC 1234
Şifre: Ornek!2026
Parola: \"Gizli-Parola-42\"
PIN: 7391
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for (label, clue, hidden) in [
        ("SözleşmeNo", "Sözleşme No: ", "SZ-2026/0412"),
        ("SözleşmeNo", "Sözleşme: ", "2026-KRM-0089"),
        ("MüşteriNo", "Müşteri No: ", "MST-88412"),
        ("MüşteriNo", "Müşteri Kodu: ", "C 44210"),
        ("MüşteriNo", "Cari Kodu: ", "120.01.0042"),
        ("HesapNo", "Cari Hesap: ", "120.01.0099"),
        ("PoliçeNo", "Poliçe: ", "POL/2026-991"),
        ("SiparişNo", "Sipariş No: ", "SIP-2026-0041"),
        ("SiparişNo", "Sipariş Takip No: ", "TRK-2026-7788"),
        ("SicilNo", "Mersis No: ", "0123456789012345"),
        ("VergiNo", "Vergi No: ", "123 456 7890"),
        ("VergiNo", "VKN: ", "123-456-7890"),
        ("VergiNo", "V.K.N.: ", "987 654 3210"),
        ("TCKN", "TC: ", "123 456 789 01"),
        ("TCKN", "TCKN: ", "100/000/001/47"),
        ("Plaka", "Plaka: ", "34 ABC 1234"),
        ("Şifre", "Şifre: ", "Ornek!2026"),
        ("Şifre", "Parola: \"", "Gizli-Parola-42"),
        ("PIN", "PIN: ", "7391"),
    ] {
        assert!(masked.contains(clue), "missing clue {clue} in:\n{masked}");
        assert!(
            !masked.contains(hidden),
            "value {hidden} leaked for {label} in:\n{masked}"
        );
    }
    // Identical tax IDs in spaced and dashed forms share one pseudonym base ID.
    let taxes = find_pseudonyms(&masked, "VergiNo");
    assert_eq!(taxes.len(), 3, "{masked}");
    assert_eq!(base_id(taxes[0]), base_id(taxes[1]), "{masked}");
    assert_ne!(base_id(taxes[0]), base_id(taxes[2]), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn post_positional_turkish_clues_mask_value_and_keep_clue() {
    let desk = Desk::new(RULES);
    let text = "\
12345678901 TC'li başvuru sahibi
123 456 789 01 T.C. kimlik numaralı kişi
1234567890 vergi numaralı firma
123-456-7890 VKN'li mükellef
34 ABC 123 plakalı araç
SZ-2026-0412 nolu sözleşme yenilendi
SZ-2026/0412 numaralı sözleşmemiz
MST-88412 numaralı müşteri
MST-88412 nolu müşteri
C 44210 kodlu müşteri
120.01.0042 kodlu cari
POL/2026-991 nolu poliçe
SIP-2026-0041 numaralı sipariş
TR33 0006 1005 1978 6457 8413 26 IBAN'lı hesap
TR330006100519786457841327 IBAN'lı hesap
4532 1234 5678 9012 numaralı kart
0532 123 45 67 numaralı telefon
U12345678 pasaport numaralı
192.168.1.42 IP'li sunucu
AA:BB:CC:DD:EE:FF MAC adresli cihaz
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for (clue, hidden) in [
        ("TC'li", "12345678901"),
        ("T.C. kimlik numaralı", "123 456 789 01"),
        ("vergi numaralı", "1234567890"),
        ("VKN'li", "123-456-7890"),
        ("plakalı", "34 ABC 123"),
        ("nolu sözleşme", "SZ-2026-0412"),
        ("numaralı sözleşmemiz", "SZ-2026/0412"),
        ("numaralı müşteri", "MST-88412"),
        ("kodlu müşteri", "C 44210"),
        ("kodlu cari", "120.01.0042"),
        ("nolu poliçe", "POL/2026-991"),
        ("numaralı sipariş", "SIP-2026-0041"),
        ("IBAN'lı hesap", "TR33 0006 1005 1978 6457 8413 26"),
        ("IBAN'lı hesap", "TR330006100519786457841327"),
        ("numaralı kart", "4532 1234 5678 9012"),
        ("numaralı telefon", "0532 123 45 67"),
        ("pasaport numaralı", "U12345678"),
        ("IP'li sunucu", "192.168.1.42"),
        ("MAC adresli cihaz", "AA:BB:CC:DD:EE:FF"),
    ] {
        assert!(masked.contains(clue), "missing clue {clue} in:\n{masked}");
        assert!(
            !masked.contains(hidden),
            "value {hidden} leaked in:\n{masked}"
        );
    }
    let tckns = find_pseudonyms(&masked, "TCKN");
    assert_eq!(tckns.len(), 2, "{masked}");
    assert_eq!(base_id(tckns[0]), base_id(tckns[1]), "{masked}");
    let taxes = find_pseudonyms(&masked, "VergiNo");
    assert_eq!(taxes.len(), 2, "{masked}");
    assert_eq!(base_id(taxes[0]), base_id(taxes[1]), "{masked}");
    let contracts = find_pseudonyms(&masked, "SözleşmeNo");
    assert_eq!(contracts.len(), 2, "{masked}");
    assert_eq!(base_id(contracts[0]), base_id(contracts[1]), "{masked}");
    let customers = find_pseudonyms(&masked, "MüşteriNo");
    assert_eq!(customers.len(), 4, "{masked}");
    assert_eq!(base_id(customers[0]), base_id(customers[1]), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn clean_turkish_prose_stays_completely_untouched() {
    let desk = Desk::new(RULES);
    let text = "\
Sayın ekip, 2026 yılı ilk çeyrek değerlendirme toplantısı 15 Mart 2026 tarihinde yapılacaktır.
Yeni fiyat listesinde birim tutar 12.500 TL olarak güncellenmiştir; KDV %18 ve vergi oranı %20 olarak uygulanır.
Sözleşme süresi 12 ay olup yenileme görüşmeleri 01.01.2026 tarihinde başlayacaktır.
Sözleşme: 2026 yılında tüm müşterilerle yenilenecek, toplam 150 kişilik kapasite hedeflenmektedir.
Müşteri memnuniyeti yüksek seyretti; geçen döneme göre 34 AD 2026 ve 12 AY 24 kalemi planlandı.
Şifre politikası gereği parola düzenli güncellenmelidir; şifre: mutlaka değiştirilmelidir.
Şifre (en az 12 karakter) ve şifre sıfırlama/değiştirme adımları dokümanda yer almaktadır.
Şifreli AES-256 bağlantısı ile veri aktarımı sürdürülür, plaka tanıma sistemi devreye alındı.
Uygulama sürümü v2.4.1 ve sürüm 1.2.3.4 notlarında madde 1.2.3.4 ile bölüm 2.1.3.1 güncellendi.
Örnek sözdiziminde ::add ve ::dead çağrıları yer alır; tarih kodu 15MAR26 ve 01OCA26 şeklindedir.
Depoda beş yüz otuz iki bin yüz kırk beş TL değerinde stok bulunmaktadır.
Kontrol et bir nokta daha var; 1 nolu sözleşme maddesi ve 2 numaralı müşteri beklentisi incelendi.
01.01.2026 tarihli sözleşme kapsamında 15.000 TL tutarlı sipariş onaylandı.
Daire 12 A 2026 planı ve 24 V 1000 mA adaptör teknik tabloda listelendi.
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(masked, text, "false positive found:\n{masked}");
}

#[test]
fn newline_after_tax_id_does_not_swallow_next_line_digit() {
    let desk = Desk::new(RULES);
    let text = "Vergi No: 123 456 7890\n5 kalem ürün teslim edildi.\n";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert!(masked.contains("\n5 kalem ürün"), "{masked}");
    assert!(!masked.contains("123 456 7890"), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn valid_ids_and_ips_in_csv_and_prose_are_masked() {
    let desk = Desk::new(RULES);
    let text = "\
10000000146,05321234567
10000000146 müşteri kaydı güncellendi
TC: 10000000147 kişi bilgisi
Vergi No: 1234567890,50
192.168.1.42,8080
uygulama 10.0.0.15 adresine bağlanır
node 10.0.0.12
kural: 192.168.1.10
sürüm: 192.168.1.25
Sunucu V: 172.16.0.5
Sözleşme No: SZ-2026-0412 yıllık bakım
Poliçe No: POL/2026-991 dönem yenileme
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for leaked in [
        "10000000146",
        "05321234567",
        "10000000147",
        "1234567890",
        "192.168.1.42",
        "10.0.0.15",
        "10.0.0.12",
        "192.168.1.10",
        "192.168.1.25",
        "172.16.0.5",
        "SZ-2026-0412",
        "POL/2026-991",
    ] {
        assert!(!masked.contains(leaked), "leaked {leaked} in:\n{masked}");
    }
    assert!(masked.contains(",8080\n"), "{masked}");
    assert!(masked.contains("yıllık bakım"), "{masked}");
    assert_round_trip(&desk);
}

/// `text` without the numbers of its pseudonyms. They are drawn by lot, so one of them can be the
/// same as a value that must not be in the text.
fn without_numbers(text: &str) -> String {
    let number = regex::Regex::new(r"(\p{L})_[0-9]{3,5}(v[0-9]+)?\b").unwrap();
    number.replace_all(text, "${1}_").into_owned()
}

#[test]
fn spaced_codes_are_masked_completely() {
    let desk = Desk::new(RULES);
    let text = "\
Cari Kodu: 120 01 0042
Sözleşme No: SZ 2026 04 12
Sözleşme No: 2026 KRM 0089
Sözleşme No: SZ - 2026 / 0412
Müşteri Kodu: C 44 210
Müşteri Kodu: MST 88 412
Hesap No: 1234 56 78
120 01 0042 kodlu cari
1234 5678 nolu hesap
SZ 2026 0412 nolu sözleşme
2026 KRM 0089 nolu sözleşme
C 44 210 kodlu müşteri
SZ - 2026 / 0412 nolu sözleşme
Sipariş No: 12345 01.01.2026 tarihinde
Sözleşme No: SZ-2026/0412 - Ankara şubesi
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let words = without_numbers(&masked);
    for leaked in [
        "120", "0042", "SZ 2026", "04 12", "KRM", "0089", "0412", "44 210", "MST", "88 412",
        "1234", "56 78", "5678", "12345",
    ] {
        assert!(!words.contains(leaked), "leaked {leaked} in:\n{masked}");
    }
    assert!(masked.contains("01.01.2026 tarihinde"), "{masked}");
    assert!(masked.contains("Ankara şubesi"), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn ordinary_dates_after_clues_or_month_abbrevs_stay_open() {
    let desk = Desk::new(RULES);
    let text = "\
Sözleşme: 01.01.2026
Sözleşme No: 15.03.2026
Sipariş: 14.03.2026
Poliçe: 01/06/2026
Müşteri: 10.05.2026
Cari: 31.12.2026
Cari Hesap: 31.12.2026
Sözleşme: 2026-01-15
Sözleşme: 15.03.26
Vergi: 01/01/2026
VKN: 15.03.2026
VKN: 2026-03-15
Kod listesinde 05MAY26 ve 15 MAY 202 yer alır.
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(masked, text, "date false positive found:\n{masked}");
}

#[test]
fn real_contract_codes_and_obfuscated_emails_are_masked() {
    let desk = Desk::new(RULES);
    let text = "\
Sözleşme SZ-2026/0412 kapsamında işlem yapıldı.
Sözleşme 2026-KRM-0089 yenilendi.
Sözleşme Kayıt No: SZ-2026-0912
Sözleşme Dosya No: DS-2026/441
Sözleşme Belge No: BLG-2026-007
Sözl. No: SZL-2026-123
Sözleşme #SZ-2026/0555
Müşteri MST-88412 aradı.
Poliçe POL/2026-991 iptal edildi.
Sipariş SIP-2026-0041 kargoya verildi.
SZ-2026-0412 nolu hizmet sözleşmesi imzalandı.
SZ-2026-0777 numaralı kira sözleşmesi yenilendi.
POL/2026-991 nolu kasko poliçesi onaylandı.
1234-887766 nolu vadesiz hesap açıldı.
MST-88412 nolu kurumsal müşteri kaydı güncellendi.
E-posta: selcen at ornek.com
İletişim: ali et firma.com.tr
Mail: ayse at sirket nokta com.tr
Mail: can at firma nokta com tr
Mail: mert at ajans nokta com ve diğerleri
Mail: deniz at ornek nokta shop
Mail: ece <at> ornek <dot> com
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for leaked in [
        "SZ-2026/0412",
        "2026-KRM-0089",
        "SZ-2026-0912",
        "DS-2026/441",
        "BLG-2026-007",
        "SZL-2026-123",
        "SZ-2026/0555",
        "MST-88412",
        "POL/2026-991",
        "SIP-2026-0041",
        "SZ-2026-0777",
        "1234-887766",
        "selcen at ornek.com",
        "ali et firma.com.tr",
        "ayse at sirket nokta com.tr",
        "can at firma nokta com tr",
        "mert at ajans nokta com",
        "deniz at ornek nokta shop",
        "ece <at> ornek <dot> com",
        ".tr",
    ] {
        assert!(!masked.contains(leaked), "leaked {leaked} in:\n{masked}");
    }
    assert!(masked.contains(" ve diğerleri"), "{masked}");
    assert!(masked.contains("nolu hizmet sözleşmesi"), "{masked}");
    assert!(masked.contains("numaralı kira sözleşmesi"), "{masked}");
    assert!(masked.contains("nolu kasko poliçesi"), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn policy_sentences_counts_and_annex_codes_stay_open() {
    let desk = Desk::new(RULES);
    let text = "\
Müşteri: 1500 aktif kullanıcı ve 2500 kayıtlı üye bulunmaktadır.
Sipariş: 450 toplam işlem, Sözleşme: 300 aktif kayıt mevcuttur.
Sözleşme: 12.500,00 tutarlı teklif değerlendirildi.
Şifre: büyük harf ve rakam içermelidir.
Şifre: düzenli olarak değiştirilmelidir.
Şifre: uzun ve karmaşık olmalıdır.
Şifre: güncellendi.
Ek belgeler 01 EK 2026 ve 05 DR 1234 ile 10 MD 2026 satırlarında yer alır.
Kontrol et bir nokta daha var; 2026 sayılı kanun incelendi.
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(masked, text, "clean prose false positive:\n{masked}");
}
