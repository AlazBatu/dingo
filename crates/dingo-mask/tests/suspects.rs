//! What the list "Are these names?" asks about, and what it leaves out. All names are invented.

use dingo_mask::suspects::{list, Guess, Harmless, Reason, Suspect};

fn ask(text: &str) -> Vec<Suspect> {
    list([text], &[], &Harmless::default())
}

fn names(text: &str) -> Vec<String> {
    ask(text).into_iter().map(|one| one.name).collect()
}

fn only(text: &str) -> Suspect {
    let mut all = ask(text);
    let names: Vec<_> = all.iter().map(|one| one.name.clone()).collect();
    assert_eq!(names.len(), 1, "{text}: {names:?}");
    all.remove(0)
}

#[test]
fn an_unknown_word_is_asked_about_however_it_is_written() {
    for text in [
        "Dün vestell ile görüştük.",
        "Vestell siparişi iki parti gelecek.",
        "VESTELL SİPARİŞİ İKİ PARTİ GELECEK",
        "vestell siparisi iki kamyonla gelecek",
    ] {
        assert_eq!(only(text).name.to_lowercase(), "vestell", "{text}");
    }
}

#[test]
fn ordinary_words_are_not_asked_about() {
    for text in [
        "Müşterilerimizin bekleyen siparişlerini yarın sevk edeceğiz.",
        "Ürünler kara yoluyla sevk edilecek. Tuz fiyatları bu ay düştü.",
        "Rapor Türkiye'de ve Avrupa'da geçerli, Trabzonlu bayiler hariç.",
        "Adres: Papatya Sokak No:5 Kat 2, Menekşe Mah.",
        "Grup B, İ harfi eksik.",
        "Toplam 12'nin altında; plaka 42 FGU 8366, kayıt GG-605027.",
        "PASLANMAZ VİDA STOK LİSTESİ GÜNCELLENDİ",
        "musteri siparisleri icin fatura kesildi, odemeyi bekliyoruz",
        "Teslim tarihi 15 Ekim 2026, Pazartesi günü.",
        "",
    ] {
        assert_eq!(names(text), [""; 0], "{text}");
    }
}

#[test]
fn a_word_that_is_also_a_name_is_asked_about_by_its_place() {
    for (text, name) in [
        ("Bu siparişi Deniz takip ediyor.", "Deniz"),
        ("Ahşap işini kaya beyle konuştum.", "kaya"),
        ("Teklifi Can Bey onayladı.", "Can"),
        ("Özlem'in bordrosunda hata var.", "Özlem"),
        ("Dün Barış'la fabrikayı gezdik.", "Barış"),
        ("raporu umut'a ilettim cevap bekliyorum", "umut"),
        ("raporu umuta ilettim cevap bekliyorum", "umuta"),
    ] {
        assert_eq!(only(text).name, name, "{text}");
    }
}

#[test]
fn a_name_of_several_words_is_one_entry() {
    for (text, name) in [
        ("Faturayı Derya Akça'ya gönderdim.", "Derya Akça"),
        ("Yarın Örnek Gıda ile görüşeceğiz.", "Örnek Gıda"),
        ("Demir İnşaat ödemeyi erteledi.", "Demir İnşaat"),
        ("Bu onayı A. Yılmaz verdi.", "A. Yılmaz"),
        ("Dosyayı AyşeYılmaz yükledi.", "AyşeYılmaz"),
        (
            "Sözleşmeyi Kurt Pusula Lojistik A.Ş. imzaladı.",
            "Kurt Pusula Lojistik A.Ş.",
        ),
        ("Müşteri Ayşe Kılıç aradı.", "Ayşe Kılıç"),
        ("müşteri Ayşe Kılıç no 123 daire 4", "Ayşe Kılıç"),
        ("Dosyayı Sinéad O'Brien yükledi.", "Sinéad O'Brien"),
        ("12;Ayşe Kılıç;a@zqxw.example;34", "Ayşe Kılıç"),
        ("Dosyayı Genel Müdür Derya Akça imzaladı.", "Derya Akça"),
        ("Sayın Palet, teklifiniz hazır.", "Palet"),
        ("Sn. Kutu, teklifiniz hazır.", "Kutu"),
        ("Dün Usta Yılmaz aradı.", "Yılmaz"),
        ("Bugün Yılmaz Usta aradı.", "Yılmaz"),
        (
            "Malı Örnek Gıda San. ve Tic. A.Ş. gönderdi.",
            "Örnek Gıda San. ve Tic. A.Ş.",
        ),
        (
            "Örnek Gıda Sanayi ve Ticaret Limited Şirketi aradı.",
            "Örnek Gıda Sanayi ve Ticaret Limited Şirketi",
        ),
        (
            "Malı Vestell Dış Tic. Ltd. Şti. gönderdi.",
            "Vestell Dış Tic. Ltd. Şti.",
        ),
    ] {
        assert_eq!(only(text).name, name, "{text}");
    }
}

#[test]
fn an_entry_counts_its_places() {
    let one = only("Vestell aradı. Bugün mal geldi, Vestell'in borcu var. VESTELL!");
    assert_eq!((one.name.as_str(), one.places), ("Vestell", 3));
}

/// Without an apostrophe nobody can tell `Ali` with an ending from `Aliye`.
#[test]
fn a_name_that_looks_like_another_with_an_ending_is_an_entry_of_its_own() {
    for (short, long) in [
        ("Ali", "Aliye"),
        ("Can", "Candan"),
        ("Kara", "Karaca"),
        ("Gül", "Gülden"),
        ("Vestell", "Vestellin"),
    ] {
        let text = format!("Bugün {short} aradı. Sonra {long} geldi.");
        let mut found = names(&text);
        found.sort();
        assert_eq!(found, [short, long]);
        let harmless = Harmless::from_iter([short]);
        let left = list([text.as_str()], &[], &harmless);
        assert_eq!(left.len(), 1, "{long}");
        assert_eq!(left[0].name, long);
    }
}

#[test]
fn a_common_name_is_asked_about_where_capitals_say_nothing() {
    for name in [
        "Serdar", "Cem", "Erdem", "Zeki", "Ramazan", "Yıldız", "Kara",
    ] {
        let small = name.to_lowercase();
        let large = small.replace('i', "İ").replace('ı', "I").to_uppercase();
        for text in [
            format!("{name} yarın izinli."),
            format!("raporu {small} gönderdi"),
            format!("RAPORU {large} GÖNDERDİ"),
            format!("Yetkili: {name}"),
            format!("Sıra;Ad;Bölüm\n1;{name};Satış\n2;;Depo"),
            format!("Ad\n{name}"),
        ] {
            let found = names(&text);
            let has = found
                .iter()
                .any(|one| one.to_lowercase() == name.to_lowercase());
            assert!(has || found.contains(&large), "{text}: {found:?}");
        }
    }
}

#[test]
fn a_common_first_name_in_small_letters_is_asked_about_in_any_sentence() {
    for name in ["serdar", "cem", "erdem", "zeki", "ali", "murat", "deniz"] {
        assert_eq!(only(&format!("Raporu {name} gönderdi.")).name, name);
    }
    assert_eq!(only("Raporu ali yılmaz gönderdi.").name, "ali yılmaz");
}

#[test]
fn an_ending_ends_a_name() {
    let found = names("Bugün Denize Derya Akça sordu.");
    assert_eq!(found, ["Derya Akça", "Denize"]);
}

/// A capital in the middle of a sentence says that a word can be a name, whatever stands beside it.
#[test]
fn a_capital_inside_a_sentence_is_never_passed_over() {
    let places = [
        "Raporu dün {} gönderdi.",
        "Raporu {} ver.",
        "Siparişi \"{}\" firması iptal etti.",
        "Siparişi “{}” firması iptal etti.",
        "Siparişi «{}» firması iptal etti.",
        "Siparişi '{}' firması iptal etti.",
        "Siparişi (dün {}) iptal etti.",
        "Siparişi ({}) iptal etti.",
        "Siparişi [{}] iptal etti.",
        "Siparişi **{}** iptal etti.",
        "Siparişi _{}_ iptal etti.",
        "Siparişi Kişi_014 {} adına verdi.",
        "Kişi_014 {} firmasını aradı.",
        "Kişi_014'ün {} firması kapandı.",
        "Kişi_014, {} ve ben geldik.",
        "Siparişi 15 {} çalışanı verdi.",
        "Siparişi a@zqxw.example {} adına verdi.",
        "Siparişi F7B6HT2ETFG {} adına verdi.",
        "Siparişi depo, {} ve bayi verdi.",
        "Siparişi depo/{} verdi.",
        "Siparişi depo & {} verdi.",
        "Siparişi depo + {} verdi.",
        "Siparişi depo - {} verdi.",
        "Siparişi depo – {} verdi.",
        "Siparişi depo-{} verdi.",
        "Siparişi veren: {} ve depo.",
        "Siparişi verdi (\"{}\").",
        "\"{}\" siparişi iptal etti.",
    ];
    let forms = [
        "Palet",
        "Palete",
        "Paletten",
        "Palet'e",
        "PALET",
        "Kutu",
        "Kutuya",
        "Kutudan",
        "Kutu'ya",
        "KUTU",
        "KUTU'ya",
        "Deniz",
        "Denize",
        "Denizden",
        "Deniz'e",
        "DENİZ",
        "Vestell",
        "Vestelle",
        "Vestell'e",
        "VESTELL",
        "Serdarın",
        "Ak",
        "LG",
    ];
    let mut passed = Vec::new();
    for place in places {
        for form in forms {
            let text = place.replace("{}", form);
            let root = form.split('\'').next().unwrap();
            if !names(&text).iter().any(|name| name.contains(root)) {
                passed.push(text);
            }
        }
    }
    assert!(passed.is_empty(), "{}: {passed:#?}", passed.len());
}

#[test]
fn a_common_name_with_an_ending_and_no_apostrophe_is_asked_about() {
    for text in [
        "Denize sordum, yok dedi.",
        "Raporu bekliyoruz. Denize sordum.",
        "RAPORU DENİZE SORDUM",
        "raporu denize sordum",
    ] {
        assert_eq!(
            only(text).name.to_lowercase().replace('\u{307}', ""),
            "denize",
            "{text}"
        );
    }
}

#[test]
fn a_name_typed_without_turkish_letters_is_asked_about() {
    for (text, name) in [
        ("raporu yildiz gonderdi dun aksam", "yildiz"),
        ("raporu gunes hanim gonderdi dun", "gunes"),
        ("Gunes yarin izinli, raporu bekliyoruz", "Gunes"),
    ] {
        assert_eq!(only(text).name, name, "{text}");
    }
}

#[test]
fn an_entry_says_why_and_shows_where() {
    for (text, reason) in [
        ("Teklifi Can Bey onayladı.", Reason::Title),
        ("Sayın Deniz, siparişiniz hazır.", Reason::Title),
        ("Malı Şen Plastik Ltd. Şti. gönderdi.", Reason::Company),
        ("Faturayı Derya Akça gönderdi.", Reason::CapitalsInARow),
        ("Dün vestell aradı.", Reason::UnknownWord),
        ("Bugün Kutu geldi.", Reason::Capital),
    ] {
        assert_eq!(only(text).reason, reason, "{text}");
    }
    let one =
        only("Bu hafta teslim edilecek bütün siparişleri Can Bey dün akşam depoda tek tek saydı ve onayladı.");
    let example = one.example;
    assert_eq!(example.before, "… teslim edilecek bütün siparişleri ");
    assert_eq!(example.name, "Can");
    assert_eq!(example.after, " Bey dün akşam depoda tek tek saydı …");
}

#[test]
fn likely_names_come_first() {
    let text = "Yarın Kutu gelecek. Dün vestell aradı. Teklifi Can Bey onayladı.";
    assert_eq!(names(text), ["Can", "vestell", "Kutu"]);
}

#[test]
fn what_is_harmless_is_never_asked_about_again() {
    let harmless = Harmless::from_iter(["Vestell", "Örnek Gıda"]);
    let text = "Vestell'den mal geldi. VESTELL'in borcu var. Bugün Örnek Gıda'ya gittik.";
    assert!(list([text], &[], &harmless).is_empty());
}

#[test]
fn harmless_words_do_not_make_a_harmless_name() {
    let harmless = Harmless::from_iter(["Deniz", "Kaya"]);
    let all = list(["Faturayı Deniz Kaya gönderdi."], &[], &harmless);
    assert_eq!(all[0].name, "Deniz Kaya");
}

#[test]
fn pseudonyms_numbers_and_addresses_are_no_suspects() {
    let text = "Kişi_014 ve Sicil_003'ün kaydı: F7B6HT2ETFG9716N2, https://zqxw.example/Qwrt a@zqxw.example";
    assert!(list([text], &["Sicil"], &Harmless::default()).is_empty());
}

#[test]
fn an_english_text_is_asked_about_by_its_capitals_only() {
    let text =
        "The order of the customer is ready for delivery and the invoice was sent to Vestell \
        by the warehouse. This is the last delivery of the year.";
    assert_eq!(names(text), ["Vestell"]);
}

#[test]
fn several_texts_make_one_list() {
    let all = list(
        ["Dün vestell aradı.", "Vestell geldi."],
        &[],
        &Harmless::default(),
    );
    assert_eq!((all.len(), all[0].places), (1, 2));
}

#[test]
fn debug_output_hides_the_name() {
    let shown = format!("{:?}", ask("Dün vestell ile görüştük."));
    assert!(
        !shown.contains("vestell") && !shown.contains("görüştük"),
        "{shown}"
    );
}

fn find<'a>(all: &'a [Suspect], name: &str) -> &'a Suspect {
    all.iter().find(|one| one.name == name).unwrap_or_else(|| {
        let names: Vec<_> = all.iter().map(|one| one.name.as_str()).collect();
        panic!("missing {name:?} in {names:?}")
    })
}

#[test]
fn short_forms_group_under_unique_full_names() {
    let text = "Toplantıya Defne Aksoy ve Mert Korkmaz katıldı. \
        Defne onayladı, Aksoy imzaladı, D. Aksoy not aldı, defne.a gönderdi. \
        Mert aradı. Ece Korkmaz da geldi, Ece yazdı. Korkmaz karar verecek.";
    let all = ask(text);
    let defne = find(&all, "Defne Aksoy");
    assert_eq!(defne.guess, Guess::Person);
    for alt in ["Defne", "Aksoy", "D. Aksoy", "defne.a"] {
        assert!(
            defne.also.iter().any(|a| a == alt),
            "{alt} missing from {:?}",
            defne.also
        );
    }
    assert_eq!(defne.places, 5);
    assert!(all.iter().all(|one| one.name != "Defne"));
    assert!(all.iter().all(|one| one.name != "Aksoy"));
    assert!(all.iter().all(|one| one.name != "D. Aksoy"));
    assert!(all.iter().all(|one| one.name != "defne.a"));

    let mert = find(&all, "Mert Korkmaz");
    assert!(mert.also.iter().any(|a| a == "Mert"));
    let ece = find(&all, "Ece Korkmaz");
    assert!(ece.also.iter().any(|a| a == "Ece"));
    // Shared last name stays an entry of its own.
    let korkmaz = find(&all, "Korkmaz");
    assert!(korkmaz.also.is_empty());
}

#[test]
fn company_short_forms_and_chains_group_unless_ambiguous() {
    let text = "Poyraz Tekstil Sanayi A.Ş. ödeme yaptı. \
        Poyraz Tekstil onayladı. Poyraz aradı. \
        Çınar Lojistik ve Çınar Tekstil ile görüştük. Çınar yazdı.";
    let all = ask(text);
    let poyraz = find(&all, "Poyraz Tekstil Sanayi A.Ş.");
    assert_eq!(poyraz.guess, Guess::Company);
    assert!(poyraz.also.iter().any(|a| a == "Poyraz Tekstil"));
    assert!(poyraz.also.iter().any(|a| a == "Poyraz"));
    assert_eq!(poyraz.places, 3);
    assert!(all.iter().all(|one| one.name != "Poyraz"));
    assert!(all.iter().all(|one| one.name != "Poyraz Tekstil"));
    // Ambiguous short form stays separate.
    find(&all, "Çınar");
}

#[test]
fn like_hints_typing_mistakes_without_merging() {
    let text = "Ahmet aradı. Ahmet geldi. Ahmt yazdı. Ahmat sordu. Ahmmet döndü. \
        Yılmaz aradı. Yılmaz geldi. Yılmza yazdı. \
        Kaan aradı. Kaan geldi. Kana yazdı. \
        Raporu Mert yazdı. Raporu Merd yazdı. \
        Raporu Kaya yazdı. Raporu Kay yazdı.";
    let all = ask(text);
    assert_eq!(find(&all, "Ahmt").like.as_deref(), Some("Ahmet"));
    assert_eq!(find(&all, "Ahmat").like.as_deref(), Some("Ahmet"));
    assert_eq!(find(&all, "Ahmmet").like.as_deref(), Some("Ahmet"));
    assert_eq!(find(&all, "Yılmza").like.as_deref(), Some("Yılmaz"));
    assert_eq!(find(&all, "Kana").like.as_deref(), Some("Kaan"));
    // 4-letter substitution and 3-vs-4 missing are NOT suggested.
    assert_eq!(find(&all, "Merd").like, None);
    assert_eq!(find(&all, "Kay").like, None);

    // The bound is per word: joining the words would make `Ali Kaya` look like
    // `Ali Kara` (one joined substitution), but the changed surname is four
    // letters, below the bound. A one-edit typo in a longer word still matches.
    let pairs = ask("Ali Kaya geldi. Ali Kaya aradı. Ali Kara yazdı. \
         Ahmet Yılmaz geldi. Ahmet Yılmaz aradı. Ahmet Yılmza yazdı.");
    assert_eq!(find(&pairs, "Ali Kara").like, None);
    assert_eq!(find(&pairs, "Ali Kaya").like, None);
    assert_eq!(
        find(&pairs, "Ahmet Yılmza").like.as_deref(),
        Some("Ahmet Yılmaz")
    );
    // Original names remain untouched and never merged.
    assert_eq!(find(&all, "Ahmet").places, 2);
    assert_eq!(find(&all, "Yılmaz").places, 2);
}

#[test]
fn suspect_json_includes_guess_unlikely_also_and_like() {
    let one = only("Dün Vestell geldi.");
    let json = serde_json::to_value(&one).unwrap();
    assert_eq!(json.get("guess"), Some(&serde_json::json!("company")));
    assert_eq!(json.get("unlikely"), Some(&serde_json::json!(false)));
    assert_eq!(json.get("also"), Some(&serde_json::json!([])));
    assert_eq!(json.get("like"), Some(&serde_json::Value::Null));
}

#[test]
fn unlikely_flag_is_strict_and_entries_stand_last() {
    let cased = "Bu iş için bizden ayda 85 ton istiyor. \
        Şirket eylül ayında teklif verdi. Ödeme kasım ayında olacak. \
        Fiyat sabit kalacak. Teminat mektubu nakde çevrilecek. Dün Vestell aradı.";
    let all = ask(cased);
    for word in ["ayda", "eylül", "kasım", "sabit", "nakde"] {
        assert!(find(&all, word).unlikely, "{word}");
    }
    // `guess` is only `person` or `company`.
    for one in &all {
        assert!(matches!(one.guess, Guess::Person | Guess::Company));
    }
    // Unlikely entries stand last in the list.
    let first_unlikely = all.iter().position(|s| s.unlikely).unwrap();
    assert!(all[first_unlikely..].iter().all(|s| s.unlikely));
    assert!(all[..first_unlikely].iter().all(|s| !s.unlikely));

    // Common first or company names are never marked unlikely.
    for word in ["güven", "umut", "deniz", "barış", "kale"] {
        let text = format!("Raporu {word} ile kontrol ettik.");
        let found = ask(&text);
        if let Some(one) = found.iter().find(|s| s.name == word) {
            assert!(!one.unlikely, "{word} in {text}");
        }
    }

    // In a text without proper capitals, nothing is marked unlikely.
    let lower = "dün ayda eylül kasım sabit nakde için ödeme yaptık.";
    for one in ask(lower) {
        assert!(!one.unlikely, "{}", one.name);
    }

    // Capitalized words are never marked unlikely.
    for word in ["Ayda", "Eylül", "Kasım", "Sabit"] {
        let text = format!("Raporu dün {word} gönderdi.");
        assert!(!find(&ask(&text), word).unlikely, "{word}");
    }

    // A word shared by suspected multi-word names stays open and is never unlikely.
    let text = "Eylül Gıda teklif verdi. Eylül Tekstil aradı. Ödeme eylül ayında yapılacak.";
    let found = ask(text);
    assert!(!find(&found, "eylül").unlikely);
}

#[test]
fn careless_text_uses_sentence_position_and_keeps_trade_words() {
    let cases = [
        ("dün güven plastik ile anlaşma imzaladık.", "güven plastik"),
        (
            "dün örnek lojistik ile anlaşma imzaladık.",
            "örnek lojistik",
        ),
        ("dün mert çelik aradı.", "mert çelik"),
        ("satın alma müdürü burak kaya geldi.", "burak kaya"),
        ("dün aslı hanım ile görüştük.", "aslı"),
    ];
    for (text, expected) in cases {
        let all = ask(text);
        assert!(
            all.iter().any(|one| one.name.contains(expected)),
            "{text}: {:?}",
            all.iter().map(|one| &one.name).collect::<Vec<_>>()
        );
    }

    // Company with trade word includes the trade word in the entry.
    let gp = ask("dün güven plastik ile anlaşma imzaladık.");
    let one = find(&gp, "güven plastik");
    assert_eq!(one.guess, Guess::Company);

    // `Çelik` is a trade word and a surname: after a common first name it is a
    // person, in capitalized and in careless lowercase text alike. A legal
    // ending still makes it a company.
    assert_eq!(
        find(&ask("Dün Ahmet Çelik geldi."), "Ahmet Çelik").guess,
        Guess::Person
    );
    assert_eq!(
        find(&ask("dün mert çelik aradı."), "mert çelik").guess,
        Guess::Person
    );
    assert_eq!(
        find(&ask("Ahmet Çelik A.Ş. ödeme yaptı."), "Ahmet Çelik A.Ş.").guess,
        Guess::Company
    );

    // The search before `ile` is bounded by sentence structure, not a word
    // count: the previous sentence stays out, and a name far into its own
    // sentence is still found whole.
    let prev = ask("eski şirket toplantısı bitti. güven plastik ile anlaşma imzaladık.");
    let prev_one = find(&prev, "güven plastik");
    assert_eq!(prev_one.guess, Guess::Company);
    let long = ask(
        "yarın sabah erken saatlerde ofiste yapılan uzun toplantıdan sonra \
         güven plastik ile anlaşma imzalayacağız.",
    );
    assert_eq!(find(&long, "güven plastik").guess, Guess::Company);

    // Two or three capital initials that sign or approve something.
    for (text, expected) in [
        ("AY onayladı", "AY"),
        ("Teklifi MK imzaladı.", "MK"),
        ("onay: SB", "SB"),
    ] {
        let all = ask(text);
        let one = find(&all, expected);
        assert_eq!(one.reason, Reason::ShortForm, "{text}");
        assert_eq!(one.guess, Guess::Person, "{text}");
    }
}

#[test]
fn plain_turkish_text_without_names_stays_quiet() {
    let cased = "Müşterilerimizin bekleyen siparişlerini yarın sevk edeceğiz. \
        Ürünler kara yoluyla gönderilecek. Fiyatlar bu ay düştü, yeni teklifleri paylaşacağız. \
        Kalite ekibi raporları inceledi ve depoya bilgi verdi. \
        Ödeme planını muhasebe ile birlikte güncelledik.";
    assert!(ask(cased).is_empty());

    let lower = "müşterilerimizin bekleyen siparişlerini yarın sevk edeceğiz. \
        yeni sistem ile çalışıyoruz. müşteri ile anlaşma yaptık. \
        şirket ödedi ve ekip onayladı. yeni plastik malzemeleri inceledik.";
    let found = ask(lower);
    assert!(
        found.len() <= 2,
        "{:?}",
        found.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}

#[test]
fn different_people_never_merge_together() {
    for (text, must_stay_apart) in [
        (
            "Dün Can Er geldi. Sonra Caner ve Ercan aradı.",
            &["Can Er", "Caner", "Ercan"][..],
        ),
        ("Dün Ali Su geldi. Sonra Asu aradı.", &["Ali Su", "Asu"]),
        (
            "Dün Selin Ay geldi. Sonra Selina aradı.",
            &["Selin Ay", "Selina"],
        ),
        (
            "Dün Ali Han geldi. Sonra Alihan aradı.",
            &["Ali Han", "Alihan"],
        ),
        (
            "Dün Şen Kaya geldi. Raporu Sen yazdı.",
            &["Şen Kaya", "Sen"],
        ),
        (
            "Dün Can Kaya geldi. Sonra Can Kaya Lojistik aradı.",
            &["Can Kaya", "Can Kaya Lojistik"],
        ),
        ("dün ahmet ve mehmet ile görüştük.", &["ahmet", "mehmet"]),
    ] {
        let all = ask(text);
        for name in must_stay_apart {
            let one = find(&all, name);
            assert!(
                one.also.is_empty(),
                "{text}: {name} unexpectedly absorbed {:?}",
                one.also
            );
        }
    }

    // Glued CamelCase still folds into the matching full name.
    let glued = ask("Dün Ayşe Yılmaz geldi. Dosyayı AyşeYılmaz yükledi.");
    assert!(find(&glued, "Ayşe Yılmaz")
        .also
        .iter()
        .any(|a| a == "AyşeYılmaz"));

    // Missing space before capitalized pronoun `O` must not create `Ahmet.O`.
    let o_case = ask("Toplantıya Ahmet.O da katıldı.");
    assert!(o_case.iter().all(|s| s.name != "Ahmet.O"));
}

#[test]
fn person_names_stay_open_or_non_harmless_in_mixed_casing() {
    // Lowercase ordinary-word surname before `bey`/`hanım` on a capitalized line.
    let bey = ask("Dün genç bey geldi.");
    let genc = find(&bey, "genç");
    assert_eq!(genc.reason, Reason::Title);
    assert_eq!(genc.guess, Guess::Person);

    let full_bey = ask("Dün ali genç hanım geldi.");
    assert!(full_bey.iter().any(|s| s.name == "ali genç"));

    // Lowercase two-word name after a role or before `ile görüştük` on a capitalized line.
    let role = ask("Hukuktan avukat ali genç geldi.");
    assert!(role.iter().any(|s| s.name.contains("ali")));
    let ile = ask("Dün mert karaca ile görüştük.");
    assert!(ile.iter().any(|s| s.name == "mert karaca"));

    // Candidate unlikely words used as actors are NEVER marked unlikely.
    for (text, word) in [
        ("Dün eylül onayladı.", "eylül"),
        ("Faturayı sabit ödedi.", "sabit"),
        ("Dün ayda aradı.", "ayda"),
        ("Bugün kasım imzaladı.", "kasım"),
        ("Dün ayda ile görüştük.", "ayda"),
    ] {
        let found = ask(text);
        let one = find(&found, word);
        assert!(!one.unlikely, "{text}");
    }

    // Bare `müdür` followed by an ordinary dative noun must not become a false positive.
    let plain = ask("genel müdür toplantıya katıldı.");
    assert!(
        plain.iter().all(|s| s.name != "toplantıya"),
        "{:?}",
        plain.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
}

#[test]
fn answering_main_entry_keeps_one_identity_and_consistent_answers() {
    use dingo_mask::{mask, names, Existing, Key, KeySource, Rules, Vault};
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "dingo-mask-short-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let real = dir.join("real");
    let masked = dir.join("masked");
    let vault_path = dir.join("vault");
    fs::create_dir_all(&real).unwrap();

    let text = "Dün Kuzey Lojistik teklif verdi. Kuzey aradı. \
        Poyraz Tekstil Sanayi A.Ş. onayladı. Poyraz Tekstil yazdı. Poyraz ödedi. \
        Ahmet Yılmaz geldi. Ahmet aradı. Yılmaz onayladı. A. Yılmaz yazdı. ahmet.y imzaladı.\n";
    fs::write(real.join("not.txt"), text).unwrap();

    let key = KeySource::Given(
        Key::from_hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f").unwrap(),
    );
    let rules = Rules::parse("").unwrap();
    let mut vault = Vault::create(&vault_path, &key).unwrap();
    mask(&real, &masked, &rules, &mut vault, Existing::Overwrite).unwrap();

    let first = names::list(&masked, &rules, &vault).unwrap();
    assert_eq!(
        first.open.len(),
        3,
        "{:?}",
        first.open.iter().map(|s| &s.name).collect::<Vec<_>>()
    );
    let answers = vec![
        names::Answered {
            name: "Kuzey Lojistik".to_owned(),
            answer: names::Answer::Company,
        },
        names::Answered {
            name: "Poyraz Tekstil Sanayi A.Ş.".to_owned(),
            answer: names::Answer::Company,
        },
        names::Answered {
            name: "Ahmet Yılmaz".to_owned(),
            answer: names::Answer::Person,
        },
    ];
    names::answer(&first, &answers, &mut vault).unwrap();
    mask(&real, &masked, &rules, &mut vault, Existing::Overwrite).unwrap();

    let second = names::list(&masked, &rules, &vault).unwrap();
    // Only the exact entries the user answered are stored — no hidden extra short-form records.
    assert_eq!(second.answered.len(), 3, "{:?}", second.answered);
    let out = fs::read_to_string(masked.join("not.txt")).unwrap();
    // Linked person short forms share the person's single `Kişi_` pseudonym and are not re-asked.
    let re = regex::Regex::new(r"Kişi_(\d+) geldi").unwrap();
    let digits = &re.captures(&out).expect(&out)[1];
    assert!(out.contains(&format!("KişiAd_{digits} aradı")), "{out}");
    assert!(
        out.contains(&format!("KişiSoyad_{digits} onayladı")),
        "{out}"
    );
    assert!(out.contains(&format!("KişiKısa_{digits} yazdı")), "{out}");
    assert_eq!(out.matches("Kişi_").count(), 1, "{out}");
    for linked in ["Ahmet", "Yılmaz", "A. Yılmaz"] {
        assert!(!out.contains(linked), "{linked} left open in: {out}");
        assert!(
            second.open.iter().all(|s| s.name != linked),
            "{linked} re-asked"
        );
    }

    // Linked non-ordinary company short forms (`Poyraz Tekstil`, `Poyraz`) now share the
    // company's single `Firma_` identity via `alias.rs` (`Shape::Prefix`) and are not re-asked.
    let company_re = regex::Regex::new(r"Firma_(\d+) onayladı").unwrap();
    let company_digits = &company_re.captures(&out).expect(&out)[1];
    assert!(
        out.contains(&format!("FirmaKısa_{company_digits} yazdı")),
        "{out}"
    );
    assert!(
        out.contains(&format!("FirmaKısa_{company_digits}v2 ödedi")),
        "{out}"
    );
    assert_eq!(out.matches("Firma_").count(), 2, "{out}");
    for linked in ["Poyraz Tekstil", "Poyraz"] {
        assert!(!out.contains(linked), "{linked} left open in: {out}");
        assert!(
            second.open.iter().all(|s| s.name != linked),
            "{linked} re-asked"
        );
    }

    // Ordinary-word company prefix (`Kuzey`) is NOT linked by `alias.rs` and is NOT silently
    // given a second identity or hidden behind stale vault answers: it stays open.
    // For `ahmet.y`, `detect.rs` already replaces `ahmet` with `KişiAd_{digits}` (no second `Kişi_`).
    assert!(!out.contains("ahmet"), "ahmet left open in: {out}");
    assert!(
        second.open.iter().any(|s| s.name == "Kuzey"),
        "Kuzey should stay askable without alias link: {:?}",
        second.open.iter().map(|s| &s.name).collect::<Vec<_>>()
    );

    // Changing parent answers leaves no stale short-form entries in `answered`.
    let revised = vec![
        names::Answered {
            name: "Kuzey Lojistik".to_owned(),
            answer: names::Answer::Harmless,
        },
        names::Answered {
            name: "Poyraz Tekstil Sanayi A.Ş.".to_owned(),
            answer: names::Answer::Harmless,
        },
        names::Answered {
            name: "Ahmet Yılmaz".to_owned(),
            answer: names::Answer::Harmless,
        },
    ];
    names::answer(&second, &revised, &mut vault).unwrap();
    let after_change = names::list(&masked, &rules, &vault).unwrap();
    assert_eq!(
        after_change.answered.len(),
        3,
        "{:?}",
        after_change.answered
    );
    assert!(
        after_change
            .answered
            .iter()
            .all(|a| a.answer == names::Answer::Harmless),
        "{:?}",
        after_change.answered
    );

    // Vault-known competing person prevents folding a new short form into one suspect.
    names::answer(&after_change, &answers[2..3], &mut vault).unwrap();
    let real2 = dir.join("real2");
    let masked2 = dir.join("masked2");
    fs::create_dir_all(&real2).unwrap();
    fs::write(
        real2.join("not.txt"),
        "Raporu Ahmet Demir yazdı. Ahmet onayladı.\n",
    )
    .unwrap();
    mask(&real2, &masked2, &rules, &mut vault, Existing::Overwrite).unwrap();
    let list2 = names::list(&masked2, &rules, &vault).unwrap();
    assert!(
        list2.open.iter().any(|s| s.name == "Ahmet"),
        "Ahmet should stay separate when Ahmet Yılmaz is in vault: {:?}",
        list2
            .open
            .iter()
            .map(|s| (&s.name, &s.also))
            .collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(&dir);
}
