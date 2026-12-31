//! Integration tests for Turkish and general street/postal address detection and masking:
//! structured spans, clue-led spans, clean prose preservation, pseudonym reuse across formatting
//! variants, round-trip unmasking, and linear-time behavior on long/adversarial repeated input.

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
Bülbülzade Mah. 10234 Nolu Sok. No: 5 Gaziantep
Boztepe Köyü Küme Evleri No: 12 Merkez/Ordu
Atatürk Mah. İnönü Cad. Çiçek Konutları A Blok No: 3
Meşrutiyet Mah. Selanik Cad. Konur Pasajı No: 5/12 Çankaya/Ankara
Levent Mah. 100. Yıl Blv. No: 12 34710 Kadıköy İstanbul
gül sokak no: 5 Bursa / Nilüfer
Atatürk Bulvarı No: 45, Ankara
Bağdat Cad. No: 120 İstanbul
Yeni Mah. Gül Sok. No: 5 Kadıköy/İstanbul
Eski Bağdat Cad. No: 45 Kadıköy/İstanbul
Banka Sok. No: 5 Karaköy/İstanbul
Posta Cad. No: 12 Ulus/Ankara
İkitelli O.S.B. 5. Cad. No: 12 Başakşehir/İstanbul
Ankara Yolu No: 45 Bursa
Eski Londra Asfaltı No: 12 Bakırköy/İstanbul
Moda Cad. Nr: 12 Kadıköy/İstanbul
moda caddesi 12
gazi mustafa kemal bulvari no: 21 cankaya/ankara
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    let found = find_pseudonyms(&masked, "Adres");
    assert_eq!(found.len(), 29, "{masked}");
    for leak in [
        "Caferağa",
        "Moda Cad",
        "İstiklal",
        "Gül Sokağı",
        "245. Sk",
        "Gazi Mustafa Kemal",
        "İkitelli OSB",
        "İkitelli O.S.B.",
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
        "10234 Nolu",
        "Boztepe Köyü",
        "Çiçek Konutları",
        "Konur Pasajı",
        "100. Yıl",
        "Gaziantep",
        "Bursa",
        "gül sokak",
        "Ankara",
        "İstanbul",
        "Yeni Mah",
        "Eski Bağdat",
        "Banka Sok",
        "Posta Cad",
        "Eski Londra",
        "moda caddesi",
        "gazi mustafa kemal",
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
Şirket adresi: Barajyolu Cad. No: 15 Seyhan/Adana
Müşteri adresi: Papatya Sk. No: 3/A; İlçe: Kadıköy; İl: İstanbul; Posta Kodu: 34710
Adres: Moda Cad. No: 12 Kadıköy/İstanbul - Tel: 0532 123 45 67
Adres: Moda Cad. No: 12 Kadıköy/İstanbul Tel 0532 123 45 67
Adres: Moda Cad. No: 12. Kadıköy/İstanbul
Fatura adresi: Moda Cad. No: 12 Kadıköy/İstanbul, Teslimat adresi: Atatürk Mah. 12. Sok. No: 4 Çankaya/Ankara
Teslim adresi: 42 Oak Road, Manchester M1 1AE
Müşterinin adresi: Papatya Sk. No: 8 Beşiktaş/İstanbul
Adres (Teslimat): Çınar Cad. No: 9 Bornova/İzmir
Adres:
221B Baker Street, London NW1 6XE
Address: 221B Baker Street, London NW1 6XE. Please deliver before 5pm.
Shipping address: 1600 Pennsylvania Ave NW, Washington, DC 20500
Billing address: 742 Evergreen Terrace, Springfield, IL 62704; Phone: +1 555 0100
Return address: 10 Downing Street, London SW1A 2AA
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    for clue in [
        "Adres: ",
        "Teslimat adresi: ",
        "Teslim adresi: ",
        "Müşterinin adresi: ",
        "Adres (Teslimat): ",
        "Fatura adresi: ",
        "İkametgah: ",
        "İkamet adresi: ",
        "Merkez adresi: ",
        "Şube adresi: ",
        "Şirket adresi: ",
        "Müşteri adresi: ",
        " - Tel: ",
        " Tel ",
        ", Teslimat adresi: ",
        "Address: ",
        "Shipping address: ",
        "Billing address: ",
        "Return address: ",
        "Tel: ",
        "E-posta: ",
        ". Yarın kargo çıkacak.",
        ". Please deliver before 5pm.",
        "; Phone: ",
    ] {
        assert!(masked.contains(clue), "missing {clue:?} in:\n{masked}");
    }
    assert_eq!(find_pseudonyms(&masked, "Adres").len(), 22, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Telefon").len(), 4, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Eposta").len(), 1, "{masked}");
    assert!(!masked.contains("221B Baker"), "{masked}");
    assert!(!masked.contains("Pennsylvania Ave"), "{masked}");
    assert!(!masked.contains("Evergreen Terrace"), "{masked}");
    assert!(!masked.contains("Downing Street"), "{masked}");
    assert!(!masked.contains("Seyhan/Adana"), "{masked}");
    assert!(!masked.contains("Kadıköy/İstanbul"), "{masked}");
    assert!(!masked.contains("Çankaya/Ankara"), "{masked}");
    assert!(!masked.contains("Posta Kodu: 34710"), "{masked}");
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
fn clean_turkish_prose_and_false_positive_traps_stay_open() {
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
Adres: aynı
Adres: yukarıdaki
Toplam tutar 34710 TL ve 45000 adet ürün depoya ulaştı.
Kasa tutarı 12345,50 olarak kapatıldı.
İstiklal Caddesi çok kalabalıktı, toplantı için bir kafede oturduk.
Konut Sitesi 3 aşamadan oluşuyor.
OSB 5 yeni fabrika açtı.
A Blok asansörü arızalı, B Blok kapısı açık.
Kat 3 alanı ile Kat 4 alanı aynıdır.
Eski daire 4 yıl önce satıldı, yeni daire 120 m2 oldu.
Daire 12 metrekare, Kat 3 metre yüksekliğinde.
Bina A Blok toplam 50 daire olarak planlandı. Daire 12 satıldı.
CD 12 çalar ve DVD oynatıcı rafta duruyor.
Galatasaray SK 12 yıl önce bu maçı kazandı.
2024 Main Road was updated after the report.
Kod 34500, Rize - Trabzon hattında aktif.
Ankara, İstanbul uçuşları açıklandı.
İstatistik: n = 5, d: 3, k: 2 olarak bulundu.
Akasya Sitesi, karşısında Güneş Sitesi yer alıyor.
İkitelli OSB, Dudullu OSB bölgeleri büyümeye devam ediyor.
Atatürk Caddesi, İstiklal Caddesi çok kalabalık.
Zorlu Plaza, Kanyon Plaza yan yana bulunuyor.
Galata Kulesi, Kız Kulesi en çok ziyaret edilen yerlerdir.
Köy evleri, bağ evleri yazın doluyor.
Atatürk Cad. 29 Ekim kutlamaları başladı.
Fatura 34500, Merkez/İzmir olarak kaydedildi.
Kanun No: 6698, Madde No: 5 gereği işlem yapıldı.
Esas No: 2024/12, Karar No: 2024/34 dosyaya eklendi.
Tablo No: 1, Şekil No: 2 raporda yer alıyor.
Koli No: 4, Paket No: 12 sevkiyata hazır.
Adres: henüz girilmedi
Adres: bilgi yok
Adres: www.ornek.com adresinden ulaşabilirsiniz
Adres:
Henüz müşteri tarafından paylaşılmadı.
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(masked, text);

    let id_desk = Desk::new(RULES);
    let id_text =
        "Fatura No: 12345, Kargo No: 45, Takip No: 99 ve Sipariş No: 67890 sistemde kayıtlıdır.\n";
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
fn non_postal_clues_and_values_are_not_labeled_as_street_address() {
    let desk = Desk::new(RULES);
    let text = "\
IP adresi: 192.168.1.42
E-posta adresi: selcen@ornek.example
MAC adresi: AA:BB:CC:DD:EE:FF
web-adres: https://example.com
ip-adres: 192.168.1.10
Adres: https://example.com/iletisim
Adres: selcen@ornek.example
Adres: 192.168.1.20
";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert!(find_pseudonyms(&masked, "Adres").is_empty(), "{masked}");
    assert_eq!(find_pseudonyms(&masked, "IP").len(), 3, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "Eposta").len(), 2, "{masked}");
    assert_eq!(find_pseudonyms(&masked, "MAC").len(), 1, "{masked}");
    assert_round_trip(&desk);
}

#[test]
fn adversarial_repeated_inputs_run_in_linear_time() {
    let desk = Desk::new(RULES);
    let dots = format!("Adres: {}\n", "a. ".repeat(10_000));
    let rejected = format!("{}\n", "Adres: - ".repeat(10_000));
    let many_clues = format!(
        "{}\n",
        "Adres: - | Adres: Moda Cad. No: 12 Kadıköy/İstanbul | ".repeat(1_500)
    );
    let colons = format!("Mah. {} Cad.\n", ":".repeat(20_000));
    let unclosed_parens = format!("{}\n", "Adres ( ".repeat(10_000));
    let prose = "mahalle bakkalı sokakta yürüdük kat sayısı 3 daire alanı no problem ".repeat(3000);
    let text = format!("{dots}{rejected}{many_clues}{colons}{unclosed_parens}{prose}\n");
    desk.write("real/a.txt", text);
    let start = std::time::Instant::now();
    desk.mask();
    let elapsed = start.elapsed();
    assert!(elapsed.as_secs() < 10, "took {elapsed:?}");
    let masked = desk.text("masked/a.txt");
    assert!(masked.contains("mahalle bakkalı sokakta yürüdük"));
}

#[test]
fn dotted_postal_prefix_does_not_panic_and_masks_address() {
    let desk = Desk::new(RULES);
    let text = "Kargo P.K. 34710 Kadıköy/İstanbul adresine gönderildi.\n";
    desk.write("real/a.txt", text);
    desk.mask();
    let masked = desk.text("masked/a.txt");
    assert_eq!(find_pseudonyms(&masked, "Adres").len(), 1, "{masked}");
    assert!(!masked.contains("34710"), "{masked}");
    assert_round_trip(&desk);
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
