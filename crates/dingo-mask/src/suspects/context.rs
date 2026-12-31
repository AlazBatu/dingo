//! Little words that say what stands beside them.

use super::endings::Letters;
use super::words;
use crate::fold;

/// Whether `word`, in small letters, is in one of the lists below.
pub fn has(list: &str, word: &str, letters: Letters) -> bool {
    list.split_ascii_whitespace().any(|other| match letters {
        Letters::Plain => other
            .chars()
            .flat_map(fold::plain)
            .eq(word.chars().flat_map(fold::plain)),
        _ => other == word,
    })
}

/// The same for a word that can have endings.
pub fn has_with_endings(list: &str, word: &str, letters: Letters) -> bool {
    let adds = |other: &str| match letters {
        Letters::Plain => words::adds_endings(&fold::loose(word), &fold::loose(other), letters),
        _ => words::adds_endings(word, other, letters),
    };
    has(list, word, letters) || list.split_ascii_whitespace().any(adds)
}

/// Whether `word`, in small letters, starts with any stem in `list`.
pub fn starts_with_any(list: &str, word: &str, letters: Letters) -> bool {
    let check = match letters {
        Letters::Plain => fold::loose(word),
        _ => word.to_owned(),
    };
    list.split_ascii_whitespace().any(|stem| {
        let stem = match letters {
            Letters::Plain => fold::loose(stem),
            _ => stem.to_owned(),
        };
        check.starts_with(&stem)
    })
}

/// Words that stand beside the name of a person: before it, and after it.
pub const BEFORE_A_PERSON: &str = "sayın sn dr av avukat prof doç bay bayan mr mrs";

pub const AFTER_A_PERSON: &str = "bey hanım beyefendi hanımefendi efendi usta hoca abi abla";

/// Words that end the name of a company and belong to it.
pub const LEGAL: &str =
    "aş ş ltd şti san tic limited anonim şirketi holding inc gmbh llc corp ortaklığı kooperatifi \
    vakfı";

/// Those that are no ordinary words.
pub const SURELY_LEGAL: &str = "aş ltd holding gmbh llc";

/// What a company does, as the name of one says it.
pub const TRADES: &str =
    "lojistik tekstil gıda inşaat makina makine otomotiv turizm ticaret sanayi plastik ambalaj \
    mobilya tarım petrol enerji kimya metal elektrik elektronik mühendislik danışmanlık medikal \
    ilaç nakliyat yapı bilişim teknoloji sigorta bankası bank market toptan pazarlama reklam matbaa \
    kağıt cam döküm mermer madencilik denizcilik eczanesi hastanesi kozmetik seramik telekom \
    havacılık kargo taşımacılık gayrimenkul emlak mimarlık faktoring leasing holding grup group \
    ekspres express endüstri kırtasiye konfeksiyon kuyumculuk yayıncılık akaryakıt ecza eczane \
    hastane klinik laboratuvar poliklinik kooperatifi derneği sendikası vakfı üniversitesi koleji \
    tur oto servis yazılım çelik alüminyum beton çimento kauçuk kalıp boya deri güvenlik temizlik \
    catering dağıtım ithalat ihracat hizmetleri ürünleri sistemleri";

/// Words that stand before a name in a form or at the start of a sentence and are no part of it.
pub const ROLES: &str =
    "müşteri müdür müdürü başkan başkanı genel yetkili personel çalışan firma şirket tedarikçi ad \
    adı soyad soyadı isim alıcı satıcı gönderen uzman uzmanı mühendis mühendisi şef şefi \
    yönetici yöneticisi direktör direktörü sorumlu sorumlusu temsilci temsilcisi asistan doktor \
    hasta kurucu kurucusu ortak ortağı üye üyesi bayi not konu";

/// Roles and department forms that directly precede a person's name even in lowercase text.
pub const ROLES_BEFORE_LOWER: &str =
    "müdürü avukat avukatı av başkanı kurucusu sahibi temsilcisi temsilcimiz sorumlusu danışmanı \
    müşaviri asistanı şefi uzmanı muhasebecisi mühendisi direktörü yöneticisi vekili ekibinden \
    muhasebeden hukuktan kaliteden lojistikten planlamadan satıştan finanstan üretimden yönetimden \
    pazarlamadan operasyondan";

/// Possessive/plural generic actor stems that are never names before `ile`.
pub const GENERIC_ACTOR_STEMS: &str =
    "müşteri tedarikçi ekib ekip firma şirket banka yönetim bölüm birim departman takım kurum \
    kardeş arkadaş aile ortak taraf";

/// Stems after `ile` indicating the phrase before `ile` names a person or company.
pub const AFTER_ILE_ENTITY: &str =
    "anlaşma anlaş görüş sözleşme konuş buluş çalış toplantı yazış mutabakat protokol temas \
    irtibat tanış pazarlık randevu haberleş dava";

/// Strong actor verbs that follow a person or company subject even in lowercase text.
pub const ACTION_VERBS_AFTER: &str =
    "aradı arıyor arayacak aramış ödedi ödüyor ödeyecek ödemedi ödemiş onayladı onaylıyor \
    onaylayacak onaylamadı onaylamış imzaladı imzalıyor imzalayacak imzalamadı imzalamış \
    söyledi söylüyor söylemiş dedi diyor demiş anlattı anlatıyor belirtti belirtiyor erteledi \
    erteliyor sordu soruyor sormuş iletti iletiyor yazdı yazıyor açıkladı reddetti";

/// Verbs that follow 2-3 capital initials acting as a signer or approver (`AY onayladı`).
pub const SIGN_VERBS_AFTER: &str =
    "onayladı onaylıyor onay imzaladı imzalıyor imza yazdı yazıyor gönderdi iletti bildirdi aradı \
    söyledi dedi belirtti kontrol hazırladı inceledi kabul reddetti ekledi düzeltti değiştirdi \
    kapattı açtı sildi oluşturdu yaptı verdi aldı istedi ödedi yönetti tamamladı doğruladı \
    aktardı yükledi tarafından bakıyor yetkili";

/// Words that precede 2-3 capital initials acting as a signer or approver (`onay: AY`).
pub const SIGN_BEFORE: &str =
    "onay imza onaylayan imzalayan hazırlayan kontrol yazan ekleyen düzenleyen gönderen yöneten";

/// Generic words that must not be treated as names solely because of sentence position in lowercase.
pub const NOT_A_NAME_IN_CONTEXT: &str =
    "ben sen biz siz onlar bana sana ona bize size onlara benim senin onun bizim sizin onların \
    bunu şunu buna şuna bunda şunda bundan şundan bunun şunun bununla onunla şununla kendim \
    kendisi kendi kendimiz kendileri biri birisi kimse herkes hepsi bazısı çoğu tümü birçoğu \
    hiçbiri birbirleri aynı başka diğer farklı ilgili mevcut önceki sonraki şimdiki yeni eski \
    büyük küçük uzun kısa yüksek düşük iyi kötü tüm bütün bazı her birkaç birçok hangi nasıl neden \
    niçin ne kim nere burada orada şurada hemen henüz sadece yalnız artık yine tekrar daha pek çok \
    az için gibi kadar göre karşı rağmen doğru üzere üzerine altında yanında içinde dışında \
    hakkında tarafından nedeniyle sebebiyle sayesinde yoluyla aracılığıyla olarak olan oldu olacak \
    olabilir değil yok var ama fakat ancak lakin veya yahut hem ile ve de da ki mi mı mu mü \
    müşteri firma şirket tedarikçi ekip takım bölüm birim departman yönetim kurul banka devlet \
    bakanlık belediye kurum dernek sendika oda bayi taraf taraflar arkadaş kardeş aile ortak çocuk \
    insan kişi iş işlem konu plan sorun karar ilgi amaç hedef yöntem kapsam süre zaman durum fiyat \
    oran tutar miktar şart koşul ilke kural ürün araç cihaz yazılım program hat makine sistem \
    talep teklif sipariş fatura ödeme mal hizmet proje rapor belge evrak dosya kayıt bilgi veri \
    sonuç hız kalite güç dikkat özen başarı katkı destek yardım onay izin hak yetki görev nakit \
    kredi çek senet söz yazı mesaj posta eposta telefon mail link adres kargo malzeme para haber \
    cevap bi";

/// Short forms of the office that are no names.
pub const SHORT_FORMS: &str =
    "kdv ötv tl iban tckn tc sgk kvkk erp crm sms pdf usd eur imei cvv skt gsm vpn mac no";

/// Words that stay small in a heading where every other word has a capital.
pub const SMALL_IN_HEADINGS: &str = "ve veya ile için de da ki bir the of and for in";

/// Words that start a sentence before a name.
pub const STARTERS: &str =
    "yarın bugün dün şimdi sonra önce ayrıca lütfen yeni eski bu şu o her tüm bütün bazı son ilk \
    bir ve en";

/// What stands before one of these is the name of a street and of no person.
pub const STREET: &str = "mah mahallesi cad caddesi sok sokak sokağı bulv bulvar bulvarı";

pub const MONTHS: &str =
    "ocak şubat mart nisan mayıs haziran temmuz ağustos eylül ekim kasım aralık";

pub const DAYS: &str = "pazartesi salı çarşamba perşembe cuma cumartesi pazar";

/// Words that are in every English text and in no Turkish one.
pub const ENGLISH: &str = "the of and to is for with that are this from by was";
