//! Integration tests for Turkish and general street/postal address detection and masking:
//! structured spans, clue-led spans, clean prose preservation, pseudonym reuse across formatting
//! variants, round-trip unmasking, and linear-time behavior on long repeated input.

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
fn structured_turkish_addresses_without_clues_are_masked() {
    let desk = Desk::new(RULES);
    let text = "\
Caferağa Mah. Moda Cad. No: 12 Kadıköy/İstanbul
Atatürk Mahallesi, İstiklal Caddesi, Gül Sokağı No: 4/A Kat: 2 D: 5, 34710 Kadıköy / İstanbul
Hürriyet Mh. 245. Sk. No. 8/3 Nilüfer, Bursa
Kızılay Mah. Gazi Mustafa Kemal Blv. No: 21/4 Çankaya/Ankara
İkitelli OSB Atatürk Bulvarı Tümsan 2. Kısım C Blok No: 18 Başakşehir / İstanbul
Organize Sanayi Bölgesi 1. Cadde 5. Sokak No: 7 Nilüfer / Bursa
Çamlıca Mah. Yeni Bağdat Cad. Güneş Sitesi B Blok Kat: 4 Daire: 12
Levent Mah. Büyükdere Cad. Örnek Plaza Kat: 5 No: 199 Şişli/İstanbul
Merkez Mah. Cumhuriyet Cad. Demir İş Merkezi No: 10 İç Kapı No: 7
caferaga mah. moda cad. no: 12 kadikoy/istanbul
Moda Cad. 12/4
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "Adres");
    assert_eq!(found.len(), 11, "{masked}");
    for leak in [
        "Caferağa",
        "Moda Cad",
        "İstiklal",
        "Gül Sokağı",
        "245. Sk",
        "Gazi Mustafa Kemal",
        "İkitelli OSB",
        "Tümsan",
        "Organize Sanayi",
        "Güneş Sitesi",
        "Örnek Plaza",
        "Demir İş Merkezi",
        "34710",
        "Kadıköy",
        "Çankaya",
        "Nilüfer",
        "Başakşehir",
        "Şişli",
        "caferaga",
    ] {
        assert!(!masked.contains(leak), "leaked {leak} in:\n{masked}");
    }
    assert_round_trip(&desk);
}

#[test]
fn clue_led_turkish_and_english_addresses_keep_clue_and_stop_at_separators() {
    let desk = Desk::new(RULES);
    let text = "\
Adres: Moda Cad. No: 12 Kadıköy/İstanbul; Tel: 0532 123 45 67
Teslimat adresi: Atatürk Mah. 12. Sok. No: 4 Kadıköy/İstanbul | E-posta: a@example.com
Fatura adresi: Levent Mah. Büyükdere Cad. No: 199 Şişli/İstanbul. Yarın kargo çıkacak.
İkametgah: Çankaya Mah. Gazi Blv. No: 18/3 Çankaya/Ankara
İkamet adresi: Bahçelievler Mah. 7. Sok. No: 5/2 Çankaya/Ankara
Merkez adresi: Ostim OSB 100. Yıl Blv. No: 42 Yenimahalle/Ankara
Şube adresi: Konak Mah. Cumhuriyet Blv. No: 88 Konak/İzmir
Address: 221B Baker Street, London NW1 6XE. Please deliver before 5pm.
Shipping address: 1600 Pennsylvania Ave NW, Washington, DC 20500
Billing address: 742 Evergreen Terrace, Springfield, IL 62704; Phone: +1 555 0100
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for clue in [
        "Adres: ",
        "Teslimat adresi: ",
        "Fatura adresi: ",
        "İkametgah: ",
        "İkamet adresi: ",
        "Merkez adresi: ",
        "Şube adresi: ",
        "Address: ",
        "Shipping address: ",
        "Billing address: ",
        "Tel: ",
        "E-posta: ",
        ". Yarın kargo çıkacak.",
        ". Please deliver before 5pm.",
        "; Phone: ",
    ] {
        assert!(masked.contains(clue), "missing {clue:?} in:\n{masked}");
    }
    assert_eq!(find_pseudonyms(&masked, "Adres").len(), 10, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Telefon").len(), 2, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Eposta").len(), 1, "{masked}");
    assert!(!masked.contains("221B Baker"), "{masked}");
    assert!(!masked.contains("Pennsylvania Ave"), "{masked}");
    assert!(!masked.contains("Evergreen Terrace"), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn identical_addresses_with_different_formatting_share_one_pseudonym() {
    let desk = Desk::new(RULES);
    let text = "\
Adres: Caferağa Mah. Moda Cad. No: 12, 34710 Kadıköy/İstanbul
CAFERAGA MAH MODA CAD NO:12 34710 KADIKOY / ISTANBUL
Caferağa Mah., Moda Cad. No: 12 34710 Kadıköy / İstanbul.
Atatürk Mah. Gül Sok. No: 4, Çankaya/Ankara
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "Adres");
    assert_eq!(found.len(), 4, "{masked}");
    assert_eq!(base_id(found[0]), base_id(found[1]), "{masked}");
    assert_eq!(base_id(found[0]), base_id(found[2]), "{masked}");
    assert_ne!(base_id(found[0]), base_id(found[3]), "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn clean_turkish_prose_and_non_postal_clues_stay_open() {
    let desk = Desk::new(RULES);
    let text = "\
Dün akşam sokakta yürüdük ve mahalle bakkalı açıktı.
Binanın kat sayısı 3 ve daire alanı 120 metrekare olarak ölçüldü.
Bu konuda no problem diyebiliriz, her şey yolunda.
Gelecek hafta İstanbul'da toplantı var ve Ankara şubesi de katılacak.
Web sitesi bakıma alındı ve sayfa güncellendi.
Adres değişikliği bildirimi yapıldı ancak teslimat adresi henüz girilmedi.
Adres: belirtilmedi
Adres: yok
Adres: -
Toplam tutar 34710 TL ve 45000 adet ürün depoya ulaştı.
Kasa tutarı 12345,50 olarak kapatıldı.
İstiklal Caddesi çok kalabalıktı, toplantı için bir kafede oturduk.
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(masked, text);

    let id_desk = Desk::new(RULES);
    let id_text = "Fatura No: 12345 ve Sipariş No: 67890 sistemde kayıtlıdır.\n";
    id_desk.write("real/ids.txt", id_text);
    id_desk.mask();
    let id_masked = id_desk.text("masked/ids.txt");
    assert!(
        find_pseudonyms(&id_masked, "Adres").is_empty(),
        "{id_masked}"
    );
    assert_eq!(
        find_pseudonyms(&id_masked, "SiparişNo").len(),
        1,
        "{id_masked}"
    );
}

#[test]
fn non_postal_network_and_email_address_clues_are_not_labeled_as_street_address() {
    let desk = Desk::new(RULES);
    let text = "\
IP adresi: 192.168.1.42
E-posta adresi: selcen@ornek.example
MAC adresi: AA:BB:CC:DD:EE:FF
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert!(find_pseudonyms(&masked, "Adres").is_empty(), "{masked}");
    assert_eq!(find_pseudonyms(&masked, "IP").len(), 1, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Eposta").len(), 1, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "MAC").len(), 1, "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn long_repeated_address_text_runs_in_linear_time() {
    let desk = Desk::new(RULES);
    let prose = "mahalle bakkalı sokakta yürüdük kat sayısı 3 daire alanı no problem ".repeat(3000);
    let addrs = "Adres: Caferağa Mah. Moda Cad. No: 12 Kadıköy/İstanbul\n".repeat(1000);
    let text = format!("{prose}\n{addrs}");
    desk.write("real/a.txt", text);
    let start = std::time::Instant::now();
    desk.mask();
    assert!(start.elapsed().as_secs() < 10, "took {:?}", start.elapsed());
    let masked = desk.text("masked/a.txt");
    assert_eq!(find_pseudonyms(&masked, "Adres").len(), 1000);
    assert!(masked.contains("mahalle bakkalı sokakta yürüdük"));
}

#[test]
fn embedded_address_keeps_surrounding_turkish_sentence_and_suffix() {
    let desk = Desk::new(RULES);
    let text = "Kargo Atatürk Mah. Gül Sok. No: 5 Kadıköy/İstanbul'da teslim edildi.\n";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "Adres");
    assert_eq!(found.len(), 1, "{masked}");
    assert!(masked.starts_with("Kargo "), "{masked}");
    assert!(masked.ends_with("'da teslim edildi.\n"), "{masked}");
    assert_round_trip(&desk);
}
