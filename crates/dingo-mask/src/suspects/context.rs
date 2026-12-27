//! Little words that say what stands beside them.

/// Whether `word`, in small letters, is in one of the lists below.
pub fn has(list: &str, word: &str) -> bool {
    list.split_whitespace().any(|other| other == word)
}

/// Words that stand beside the name of a person: before it, and after it.
pub const BEFORE_A_PERSON: &str = "sayın sn dr av prof doç bay bayan mr mrs";

pub const AFTER_A_PERSON: &str = "bey hanım beyefendi hanımefendi efendi usta hoca abi abla";

/// Words that end the name of a company and belong to it.
pub const LEGAL: &str =
    "aş ş ltd şti san tic limited anonim şirketi holding inc gmbh llc corp ortaklığı kooperatifi \
    vakfı";

/// What a company does, as the name of one says it.
pub const TRADES: &str =
    "lojistik tekstil gıda inşaat makina makine otomotiv turizm ticaret sanayi plastik ambalaj \
    mobilya tarım petrol enerji kimya metal elektrik elektronik mühendislik danışmanlık medikal \
    ilaç nakliyat yapı bilişim teknoloji sigorta bankası market toptan pazarlama reklam matbaa \
    kağıt cam döküm mermer madencilik denizcilik eczanesi hastanesi";

/// Words that stand before a name in a form or at the start of a sentence and are no part of it.
pub const ROLES: &str =
    "müşteri müdür müdürü başkan başkanı genel yetkili personel çalışan firma şirket tedarikçi ad \
    adı soyad soyadı isim alıcı satıcı gönderen uzman uzmanı mühendis mühendisi şef şefi \
    yönetici yöneticisi direktör direktörü sorumlu sorumlusu temsilci temsilcisi asistan doktor \
    hasta kurucu kurucusu ortak ortağı üye üyesi bayi not konu";

/// Words that start a sentence before a name.
pub const STARTERS: &str =
    "yarın bugün dün şimdi sonra önce ayrıca lütfen yeni eski bu şu o her tüm bütün bazı son ilk \
    bir ve";

/// What stands before one of these is the name of a street and of no person.
pub const STREET: &str = "mah mahallesi cad caddesi sok sokak sokağı bulv bulvar bulvarı";

pub const MONTHS: &str =
    "ocak şubat mart nisan mayıs haziran temmuz ağustos eylül ekim kasım aralık";

pub const DAYS: &str = "pazartesi salı çarşamba perşembe cuma cumartesi pazar";

/// Words that are in every English text and in no Turkish one.
pub const ENGLISH: &str = "the of and to is for with that are this from by was";
