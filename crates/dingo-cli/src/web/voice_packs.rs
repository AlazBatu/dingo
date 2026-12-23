use super::{json_error, Command, Stdio};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;

const TINYASR_HF_REV: &str = "444b8ff30da9237f4b0e9532bf483d158dde40cb";

#[derive(Clone, Copy, Debug)]
struct AssetSpec {
    rel_path: &'static str,
    hf_file: &'static str,
    gz_size_bytes: u64,
    gz_sha256: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct DirectAssetSpec {
    rel_path: &'static str,
    url: &'static str,
    size_bytes: u64,
    sha256: &'static str,
}

#[derive(Clone, Copy, Debug)]
enum InstallKind {
    TinyAsr(AssetSpec),
    Helper(AssetSpec),
    DirectDownload(DirectAssetSpec),
    Supertonic,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PackSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub category: &'static str,
    pub kind_label: &'static str,
    pub description: &'static str,
    pub languages: &'static [&'static str],
    pub license: &'static str,
    pub size_label: &'static str,
    pub version: u32,
    pub schema_version: u32,
    pub default_suggested: bool,
    install: InstallKind,
}

const SILERO_VAD: AssetSpec = AssetSpec {
    rel_path: "tinyasr/silero_vad.onnx",
    hf_file: "models/silero_vad.onnx.gz",
    gz_size_bytes: 1_936_861,
    gz_sha256: "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
};

const TINYLID_ASSET: AssetSpec = AssetSpec {
    rel_path: "tinyasr/tinylid.bin",
    hf_file: "models/tinylid.bin.gz",
    gz_size_bytes: 3_877_996,
    gz_sha256: "40237963d6012b31ac8a62a3efe887f0a1a1a07ed6dd99bf0b3e48b739029876",
};

macro_rules! stt_pack {
    ($id:expr, $name:expr, $desc:expr, $langs:expr, $file:expr, $size_label:expr, $gz_size:expr, $gz_sha:expr, $suggested:expr) => {
        PackSpec {
            id: $id,
            name: $name,
            category: "stt",
            kind_label: if $suggested {
                "STT · Default language"
            } else {
                "STT · Language pack"
            },
            description: $desc,
            languages: $langs,
            license: "GPL-3.0-or-later",
            size_label: $size_label,
            version: 1,
            schema_version: 1,
            default_suggested: $suggested,
            install: InstallKind::TinyAsr(AssetSpec {
                rel_path: concat!("tinyasr/", $file, ".tzf"),
                hf_file: concat!("models/", $file, ".tzf.gz"),
                gz_size_bytes: $gz_size,
                gz_sha256: $gz_sha,
            }),
        }
    };
}

// English-first catalog covering all 38 TelegramMessenger/TinyASR packs (75 languages)
// pinned to Hugging Face commit `TINYASR_HF_REV`, plus Auto Language Detect and Supertonic 3.
pub(super) const CATALOG: &[PackSpec] = &[
    stt_pack!(
        "tinyasr-en",
        "English · Spanish · Italian · Portuguese",
        "English, Spanish, Italian, Portuguese.",
        &["en", "es", "it", "pt"],
        "en-es-it-pt",
        "32 MB",
        32_201_841,
        "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20",
        true
    ),
    stt_pack!(
        "tinyasr-tr",
        "Turkish · Azerbaijani",
        "Turkish, Azerbaijani.",
        &["tr", "az"],
        "tr-az",
        "31 MB",
        31_313_496,
        "8c24de3262e4615cb0734a32be7ebf9e48eaddf60d9a9bfd4f95d16bb0691a78",
        false
    ),
    stt_pack!(
        "tinyasr-fr-de",
        "French · German",
        "French, German.",
        &["fr", "de"],
        "fr-de",
        "32 MB",
        32_274_593,
        "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226",
        false
    ),
    stt_pack!(
        "tinyasr-en-ru-uk",
        "Russian · Ukrainian (+ English)",
        "Russian, Ukrainian, English.",
        &["en", "ru", "uk"],
        "en-ru-uk",
        "33 MB",
        33_400_935,
        "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53",
        false
    ),
    stt_pack!(
        "tinyasr-ar",
        "Arabic",
        "Standard Arabic and regional dialects.",
        &["ar"],
        "ar",
        "31 MB",
        31_288_180,
        "ab77dcb6a17fd2b4b0d0ecf1534f6b1147ab28dbabcd6e5a4c4340bdd5eeb4e3",
        false
    ),
    stt_pack!(
        "tinyasr-zh",
        "Chinese (Mandarin)",
        "Simplified and Traditional Chinese.",
        &["zh"],
        "zh",
        "37 MB",
        37_248_428,
        "533cd1ccf30fc6f4e0308dfa81f80f0323bacc51a927c1850a24e7a8e176bb59",
        false
    ),
    stt_pack!(
        "tinyasr-ja",
        "Japanese",
        "Japanese (Kanji, Hiragana, Katakana).",
        &["ja"],
        "ja",
        "39 MB",
        38_764_152,
        "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7",
        false
    ),
    stt_pack!(
        "tinyasr-ko",
        "Korean",
        "Korean.",
        &["ko"],
        "ko",
        "38 MB",
        37_771_646,
        "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0",
        false
    ),
    stt_pack!(
        "tinyasr-hi-mr-ur",
        "Hindi · Marathi · Urdu",
        "Hindi, Marathi, Urdu.",
        &["hi", "mr", "ur"],
        "hi-mr-ur",
        "32 MB",
        31_845_582,
        "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed",
        false
    ),
    stt_pack!(
        "tinyasr-nl-sv-no-da-is-af",
        "Dutch · Nordic · Afrikaans",
        "Dutch, Swedish, Norwegian, Danish, Icelandic, Afrikaans.",
        &["nl", "sv", "no", "da", "is", "af"],
        "nl-sv-no-da-is-af",
        "38 MB",
        38_278_216,
        "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234",
        false
    ),
    stt_pack!(
        "tinyasr-pl-cs-sk",
        "Polish · Czech · Slovak",
        "Polish, Czech, Slovak.",
        &["pl", "cs", "sk"],
        "pl-cs-sk",
        "32 MB",
        31_813_763,
        "66ecf9a7b787e9dc77e8b1eb56357e38f309101ea8c531825b34961f8da891fd",
        false
    ),
    stt_pack!(
        "tinyasr-bg-sr-hr-bs-sl-mk",
        "South Slavic",
        "Bulgarian, Serbian, Croatian, Bosnian, Slovenian, Macedonian.",
        &["bg", "sr", "hr", "bs", "sl", "mk"],
        "bg-sr-hr-bs-sl-mk",
        "37 MB",
        36_792_910,
        "5a0818f88129b4ca15a6e5684901329a056661d9b8b8025d69ac8bb242d9d189",
        false
    ),
    stt_pack!(
        "tinyasr-id-ms",
        "Indonesian · Malay",
        "Indonesian, Malay.",
        &["id", "ms"],
        "id-ms",
        "31 MB",
        31_307_736,
        "5f4dc3a9a59b4ffbac3dfcef3cbd487c1859cb3967f38c1400e7a85230ae7eac",
        false
    ),
    stt_pack!(
        "tinyasr-vi",
        "Vietnamese",
        "Vietnamese.",
        &["vi"],
        "vi",
        "37 MB",
        36_794_068,
        "57435cb0ccc03aabd571b15fe550dcb5474f7abc75d4e7f541aaa7d5cf6d25fe",
        false
    ),
    stt_pack!(
        "tinyasr-th-lo",
        "Thai · Lao",
        "Thai, Lao.",
        &["th", "lo"],
        "th-lo",
        "37 MB",
        36_804_870,
        "0293cfe94a3a344c308365e348570427d6436f7bcc737da961d69eedc4c2b7d8",
        false
    ),
    stt_pack!(
        "tinyasr-el",
        "Greek",
        "Greek.",
        &["el"],
        "el",
        "36 MB",
        35_845_004,
        "d3f8672c1908d2bcc34c92ee33b32ea89deea0c0e94559b923d5b4a7f3cc2361",
        false
    ),
    stt_pack!(
        "tinyasr-he",
        "Hebrew",
        "Hebrew.",
        &["he"],
        "he",
        "38 MB",
        37_799_563,
        "dcda824d137c690816796803af6dfccaab82beb3a1d9387e446803b12aa2d365",
        false
    ),
    stt_pack!(
        "tinyasr-hu-fi-et",
        "Hungarian · Finnish · Estonian",
        "Hungarian, Finnish, Estonian.",
        &["hu", "fi", "et"],
        "hu-fi-et",
        "38 MB",
        37_774_766,
        "1a9748a89206e1dd0d34111d36e9c26e6ce81118da9258287601adcaaebca353",
        false
    ),
    stt_pack!(
        "tinyasr-ro-sq",
        "Romanian · Albanian",
        "Romanian, Albanian.",
        &["ro", "sq"],
        "ro-sq",
        "37 MB",
        36_809_390,
        "3ded1e7a2330cf38ebabbf1521d90f91ab6f3c32fbf01be009910fc190546d91",
        false
    ),
    stt_pack!(
        "tinyasr-lt-lv",
        "Lithuanian · Latvian",
        "Lithuanian, Latvian.",
        &["lt", "lv"],
        "lt-lv",
        "37 MB",
        36_807_639,
        "908d833e27a77289c20ff114b9567e45836d33eb7b79af037df649906b7d6991",
        false
    ),
    stt_pack!(
        "tinyasr-fa",
        "Persian (Farsi)",
        "Persian.",
        &["fa"],
        "fa",
        "36 MB",
        35_815_690,
        "88dce8f9af55e337f325834222808017fe5764a35e5a8ac52375b4779808e71f",
        false
    ),
    stt_pack!(
        "tinyasr-en-fa",
        "Persian (+ English)",
        "Persian and English code-switching pack.",
        &["en", "fa"],
        "en-fa",
        "30 MB",
        30_111_631,
        "026ec5da9f9eede7619f2c18e1fe2766a389dd6368f998572d2edc7cb9e36411",
        false
    ),
    stt_pack!(
        "tinyasr-bn",
        "Bengali",
        "Bengali.",
        &["bn"],
        "bn",
        "36 MB",
        35_834_382,
        "acf676cdf33b97072f83224a5af7af105f1a4d86d7e448b6a4afc5d387cba791",
        false
    ),
    stt_pack!(
        "tinyasr-ta-te-kn-ml",
        "Tamil · Telugu · Kannada · Malayalam",
        "South Indian Dravidian languages.",
        &["ta", "te", "kn", "ml"],
        "ta-te-kn-ml",
        "39 MB",
        38_749_394,
        "650a602c38c3472f0edc7aed79419fa059dc1b8887dc2e49e2333503add04853",
        false
    ),
    stt_pack!(
        "tinyasr-gu-bn-pa-si-or-as",
        "Gujarati · Punjabi · Sinhala · Odia · Assamese",
        "Gujarati, Bengali, Punjabi, Sinhala, Odia, Assamese.",
        &["gu", "bn", "pa", "si", "or", "as"],
        "gu-bn-pa-si-or-as",
        "38 MB",
        38_290_793,
        "5199fb8981ed019731d7baa1b078043607814b9c10ee76f0ef741a4583d9c83d",
        false
    ),
    stt_pack!(
        "tinyasr-yue",
        "Cantonese",
        "Cantonese (Yue).",
        &["yue"],
        "yue",
        "40 MB",
        39_728_127,
        "8e7cce5aed5c546930259bb7f0eb5073b72194c2a403775b5b30e00c32fec29e",
        false
    ),
    stt_pack!(
        "tinyasr-am",
        "Amharic",
        "Amharic.",
        &["am"],
        "am",
        "37 MB",
        36_730_123,
        "51a75b6df8bdc1b1d220015c5a9849499dfe63b8e1c59b7e9d4fa5777f6bb827",
        false
    ),
    stt_pack!(
        "tinyasr-be",
        "Belarusian",
        "Belarusian.",
        &["be"],
        "be",
        "37 MB",
        36_771_925,
        "550c75a2e67f7d9a8f9a294a30d174ea3d4e6823035ce7905581f034c406f744",
        false
    ),
    stt_pack!(
        "tinyasr-en-km",
        "Khmer (+ English)",
        "Khmer, English.",
        &["en", "km"],
        "en-km",
        "30 MB",
        30_127_841,
        "3c967ecf85208ef859f8610084df306b844f01a82f072aeda1413f960774d590",
        false
    ),
    stt_pack!(
        "tinyasr-ka-hy",
        "Georgian · Armenian",
        "Georgian, Armenian.",
        &["ka", "hy"],
        "ka-hy",
        "37 MB",
        36_813_389,
        "28977ea8f4dae34968e1bc8f717dc8c34773fdbad97e5991c4fa369e22e5d73b",
        false
    ),
    stt_pack!(
        "tinyasr-kk-ky",
        "Kazakh · Kyrgyz",
        "Kazakh, Kyrgyz.",
        &["kk", "ky"],
        "kk-ky",
        "38 MB",
        37_766_858,
        "9af0bc3bb49824d7c5e02a9f81118b19d5d8984af75479a8ab18e8e0ccc7bd12",
        false
    ),
    stt_pack!(
        "tinyasr-ku",
        "Kurdish",
        "Kurdish (Kurmanji, Sorani).",
        &["ku"],
        "ku",
        "37 MB",
        36_787_158,
        "142e1985f19571e75761fecd7d40d27d67f6c21090e4245cdebbb28205b08ae8",
        false
    ),
    stt_pack!(
        "tinyasr-mn",
        "Mongolian",
        "Mongolian.",
        &["mn"],
        "mn",
        "37 MB",
        36_715_471,
        "4ad0c074a4996f2e7de27a96504b5967fb53dc218b1c701c7c7b34d87f50f295",
        false
    ),
    stt_pack!(
        "tinyasr-my",
        "Burmese",
        "Burmese (Myanmar).",
        &["my"],
        "my",
        "36 MB",
        35_838_550,
        "d0deec7b8c745e5f66424c3b98e745d300b0c5f881372a040216dfcbdffda7ce",
        false
    ),
    stt_pack!(
        "tinyasr-tg",
        "Tajik",
        "Tajik.",
        &["tg"],
        "tg",
        "37 MB",
        36_742_394,
        "362f72d70df36b7c7dfeb78b440165d2c3035468dcb39eed0997aa371ebe2f69",
        false
    ),
    stt_pack!(
        "tinyasr-tk",
        "Turkmen",
        "Turkmen.",
        &["tk"],
        "tk",
        "37 MB",
        36_778_359,
        "17c8a03f92f6a80f3d20536fea81b685b8fe801f7b2226c767cf0f27fb27c967",
        false
    ),
    stt_pack!(
        "tinyasr-tt-ba",
        "Tatar · Bashkir",
        "Tatar, Bashkir.",
        &["tt", "ba"],
        "tt-ba",
        "38 MB",
        37_754_681,
        "3417ec872ce7cd9fff0935534a01d788d05b66d5c3e1b6c84f2b46d020442052",
        false
    ),
    stt_pack!(
        "tinyasr-uz",
        "Uzbek",
        "Uzbek (Latin and Cyrillic).",
        &["uz"],
        "uz",
        "34 MB",
        34_192_838,
        "28593eb4d94907077162a508c3953913e25ee1ae7e1c49888812e86e4a955546",
        false
    ),
    PackSpec {
        id: "tinyasr-lid",
        name: "Auto Language Detect",
        category: "helper",
        kind_label: "STT · Optional helper",
        description: "Automatically detects which installed language is spoken (78 languages).",
        languages: &[],
        license: "GPL-3.0-or-later",
        size_label: "3.9 MB",
        version: 1,
        schema_version: 1,
        default_suggested: false,
        install: InstallKind::Helper(TINYLID_ASSET),
    },
    PackSpec {
        id: "speaker-id",
        name: "Identify different speakers",
        category: "feature",
        kind_label: "Meetings · Optional",
        description:
            "Label each remote speaker separately in meeting notes (Speaker 1, Speaker 2…).",
        languages: &[],
        license: "Apache-2.0",
        size_label: "25 MB",
        version: 1,
        schema_version: 1,
        default_suggested: false,
        install: InstallKind::DirectDownload(DirectAssetSpec {
            rel_path: "speaker/wespeaker_resnet34.onnx",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34_LM.onnx",
            size_bytes: 26_530_589,
            sha256: "ce2c5db3fb2c438f1d58de35577c951bc27ea0d41ef74968de4a480a1a59e39b",
        }),
    },
    PackSpec {
        id: "supertonic-3",
        name: "Read replies aloud",
        category: "feature",
        kind_label: "Voice · Optional",
        description: "Listen to assistant replies with local voices on your Mac.",
        languages: &["en", "tr"],
        license: "MIT + OpenRAIL-M",
        size_label: "385 MB",
        version: 1,
        schema_version: 1,
        default_suggested: false,
        install: InstallKind::Supertonic,
    },
];

pub(super) fn language_name(code: &str) -> &'static str {
    match code {
        "en" => "English",
        "tr" => "Turkish",
        "es" => "Spanish",
        "it" => "Italian",
        "pt" => "Portuguese",
        "fr" => "French",
        "de" => "German",
        "ru" => "Russian",
        "uk" => "Ukrainian",
        "ar" => "Arabic",
        "zh" => "Chinese",
        "ja" => "Japanese",
        "ko" => "Korean",
        "hi" => "Hindi",
        "mr" => "Marathi",
        "ur" => "Urdu",
        "nl" => "Dutch",
        "sv" => "Swedish",
        "no" => "Norwegian",
        "da" => "Danish",
        "is" => "Icelandic",
        "af" => "Afrikaans",
        "pl" => "Polish",
        "cs" => "Czech",
        "sk" => "Slovak",
        "bg" => "Bulgarian",
        "sr" => "Serbian",
        "hr" => "Croatian",
        "bs" => "Bosnian",
        "sl" => "Slovenian",
        "mk" => "Macedonian",
        "id" => "Indonesian",
        "ms" => "Malay",
        "vi" => "Vietnamese",
        "th" => "Thai",
        "lo" => "Lao",
        "el" => "Greek",
        "he" => "Hebrew",
        "hu" => "Hungarian",
        "fi" => "Finnish",
        "et" => "Estonian",
        "ro" => "Romanian",
        "sq" => "Albanian",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "fa" => "Persian",
        "bn" => "Bengali",
        "ta" => "Tamil",
        "te" => "Telugu",
        "kn" => "Kannada",
        "ml" => "Malayalam",
        "gu" => "Gujarati",
        "pa" => "Punjabi",
        "si" => "Sinhala",
        "or" => "Odia",
        "as" => "Assamese",
        "yue" => "Cantonese",
        "am" => "Amharic",
        "be" => "Belarusian",
        "km" => "Khmer",
        "ka" => "Georgian",
        "hy" => "Armenian",
        "kk" => "Kazakh",
        "ky" => "Kyrgyz",
        "ku" => "Kurdish",
        "mn" => "Mongolian",
        "my" => "Burmese",
        "tg" => "Tajik",
        "tk" => "Turkmen",
        "tt" => "Tatar",
        "ba" => "Bashkir",
        "uz" => "Uzbek",
        "az" => "Azerbaijani",
        _ => "Other",
    }
}

#[derive(Clone, Debug, Default)]
struct InstalledRecord {
    version: u32,
    schema_version: u32,
}

#[derive(Clone, Debug, Default)]
struct JobState {
    installing: bool,
    error: Option<String>,
}

fn jobs() -> &'static Mutex<BTreeMap<String, JobState>> {
    static JOBS: OnceLock<Mutex<BTreeMap<String, JobState>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub(super) fn models_root() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("DINGO_MODELS_DIR") {
        return Some(PathBuf::from(custom));
    }
    let home = crate::home_dir()?;
    #[cfg(target_os = "macos")]
    {
        Some(home.join("Library/Application Support/Dingo/Models"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(home.join(".local/share/dingo/models"))
    }
}

fn registry_path(root: &Path) -> PathBuf {
    root.join("voice-packs.json")
}

fn load_registry(root: &Path) -> BTreeMap<String, InstalledRecord> {
    let Ok(raw) = fs::read_to_string(registry_path(root)) else {
        return BTreeMap::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return BTreeMap::new();
    };
    let Some(obj) = val.get("packs").and_then(|v| v.as_object()) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (id, entry) in obj {
        let version = entry.get("version").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let schema_version = entry
            .get("schema_version")
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;
        if version > 0 {
            out.insert(
                id.clone(),
                InstalledRecord {
                    version,
                    schema_version,
                },
            );
        }
    }
    out
}

fn save_registry(root: &Path, registry: &BTreeMap<String, InstalledRecord>) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|e| format!("Cannot create models directory: {e}"))?;
    let mut packs = serde_json::Map::new();
    for (id, rec) in registry {
        packs.insert(
            id.clone(),
            serde_json::json!({
                "version": rec.version,
                "schema_version": rec.schema_version,
            }),
        );
    }
    let body = serde_json::json!({
        "manifest_version": 1,
        "packs": packs,
    })
    .to_string();
    let target = registry_path(root);
    let tmp = root.join("voice-packs.json.tmp");
    fs::write(&tmp, body).map_err(|e| format!("Cannot write pack registry: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Cannot save pack registry: {e}")
    })
}

fn pack_files_present(root: &Path, spec: &PackSpec) -> bool {
    match spec.install {
        InstallKind::TinyAsr(asset) => {
            root.join(asset.rel_path).is_file() && root.join(SILERO_VAD.rel_path).is_file()
        }
        InstallKind::Helper(asset) => root.join(asset.rel_path).is_file(),
        InstallKind::DirectDownload(asset) => root.join(asset.rel_path).is_file(),
        InstallKind::Supertonic => super::tts::available(),
    }
}

fn words_path(root: &Path) -> PathBuf {
    root.join("voice-words.json")
}

pub(super) fn parse_custom_words(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split([',', '\n', ';']) {
        let trimmed = part.trim();
        let len = trimmed.chars().count();
        if !(2..=64).contains(&len) {
            continue;
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_owned());
        }
        if out.len() >= 200 {
            break;
        }
    }
    out
}

pub(super) fn load_custom_words() -> Vec<String> {
    let Some(root) = models_root() else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(words_path(&root)) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    val["words"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn keywords_env_value(extra: &[String]) -> Option<String> {
    let mut merged = load_custom_words();
    for item in extra {
        let trimmed = item.trim();
        let len = trimmed.chars().count();
        if !(2..=64).contains(&len) {
            continue;
        }
        if !merged.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
            merged.push(trimmed.to_owned());
        }
        if merged.len() >= 200 {
            break;
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged.join("\n"))
    }
}

pub(super) fn save_custom_words_api(body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let words = if let Some(text) = val["text"].as_str() {
        parse_custom_words(text)
    } else if let Some(arr) = val["words"].as_array() {
        let joined = arr
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        parse_custom_words(&joined)
    } else {
        return (400, json_error("Missing words"));
    };
    let Some(root) = models_root() else {
        return (503, json_error("Home folder not found"));
    };
    if let Err(e) = fs::create_dir_all(&root) {
        return (
            500,
            json_error(&format!("Cannot create models folder: {e}")),
        );
    }
    let payload = serde_json::json!({"words": words}).to_string();
    let target = words_path(&root);
    let tmp = root.join("voice-words.json.tmp");
    if let Err(e) = fs::write(&tmp, payload) {
        return (500, json_error(&format!("Cannot write custom words: {e}")));
    }
    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return (500, json_error(&format!("Cannot save custom words: {e}")));
    }
    (
        200,
        serde_json::json!({"ok": true, "custom_words": words}).to_string(),
    )
}

fn detected_system_language() -> String {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            let base = val
                .split(['_', '-', '.'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if base.len() == 2 && is_known_stt_lang(&base) {
                return base;
            }
        }
    }
    "en".to_owned()
}

/// Returns unique installed STT language `(code, display_name)` pairs, English first when present.
pub(super) fn installed_stt_languages() -> Vec<(String, String)> {
    let Some(root) = models_root() else {
        return Vec::new();
    };
    let mut seen = Vec::<String>::new();
    for spec in CATALOG {
        if spec.category != "stt" || !pack_files_present(&root, spec) {
            continue;
        }
        for &lang in spec.languages {
            if !seen.iter().any(|existing| existing == lang) {
                seen.push(lang.to_owned());
            }
        }
    }
    if let Some(pos) = seen.iter().position(|c| c == "en") {
        let en = seen.remove(pos);
        seen.insert(0, en);
    }
    seen.into_iter()
        .map(|code| {
            let label = format!("{} ({code})", language_name(&code));
            (code, label)
        })
        .collect()
}

pub(super) fn is_known_stt_lang(code: &str) -> bool {
    CATALOG
        .iter()
        .filter(|p| p.category == "stt")
        .any(|p| p.languages.iter().any(|l| l.eq_ignore_ascii_case(code)))
}

fn supertonic_cache_dir() -> Option<PathBuf> {
    Some(crate::home_dir()?.join(".cache/supertonic3"))
}

fn supertonic_venv_dir() -> Option<PathBuf> {
    let home = crate::home_dir()?;
    #[cfg(target_os = "macos")]
    {
        Some(home.join("Library/Application Support/Dingo/tts-venv"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(home.join(".local/share/dingo/tts-venv"))
    }
}

/// The interpreter inside a venv: `Scripts\python.exe` on Windows, `bin/python` elsewhere.
pub(super) fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

fn resolve_status(
    spec: &PackSpec,
    files_ok: bool,
    record: Option<&InstalledRecord>,
    job: Option<&JobState>,
) -> &'static str {
    if job.is_some_and(|j| j.installing) {
        return "installing";
    }
    if files_ok {
        if let Some(rec) = record {
            if rec.schema_version != spec.schema_version {
                return "incompatible";
            }
            if rec.version < spec.version {
                return "update_available";
            }
        }
        return "installed";
    }
    if job.is_some_and(|j| j.error.is_some()) {
        return "error";
    }
    "not_installed"
}

pub(super) fn list_packs() -> String {
    let root = models_root();
    let registry = root.as_deref().map(load_registry).unwrap_or_default();
    let jobs_map = jobs().lock().map(|g| g.clone()).unwrap_or_default();

    let items: Vec<serde_json::Value> = CATALOG
        .iter()
        .map(|spec| {
            let files_ok = root.as_deref().is_some_and(|r| pack_files_present(r, spec));
            let record = registry.get(spec.id);
            let job = jobs_map.get(spec.id);
            let status = resolve_status(spec, files_ok, record, job);
            let installed_version = if files_ok {
                record.map(|r| r.version).or(Some(spec.version))
            } else {
                None
            };
            serde_json::json!({
                "id": spec.id,
                "name": spec.name,
                "category": spec.category,
                "kind": spec.kind_label,
                "description": spec.description,
                "languages": spec.languages,
                "license": spec.license,
                "size": spec.size_label,
                "version": spec.version,
                "schema_version": spec.schema_version,
                "installed_version": installed_version,
                "default_suggested": spec.default_suggested,
                "status": status,
                "error": job.and_then(|j| j.error.clone()),
            })
        })
        .collect();

    serde_json::json!({
        "default_language": "en",
        "system_language": detected_system_language(),
        "models_dir": root.map(|p| p.display().to_string()),
        "total_stt_packs": CATALOG.iter().filter(|p| p.category == "stt").count(),
        "custom_words": load_custom_words(),
        "packs": items,
    })
    .to_string()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .or_else(|_| Command::new("sha256sum").arg(path).output())
        .map_err(|e| format!("Cannot run checksum tool: {e}"))?;
    if !output.status.success() {
        return Err("Checksum command failed".to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .next()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| s.len() == 64)
        .ok_or_else(|| "Unexpected checksum output".to_owned())
}

fn install_asset(root: &Path, asset: &AssetSpec, force: bool) -> Result<(), String> {
    let target = root.join(asset.rel_path);
    if !force && target.is_file() && fs::metadata(&target).is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "Invalid asset destination".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("Cannot create model folder: {e}"))?;

    let part = target.with_extension("part");
    let staged = target.with_extension("new");
    let backup = target.with_extension("bak");
    let _ = fs::remove_file(&part);
    let _ = fs::remove_file(&staged);

    let url = format!(
        "https://huggingface.co/TelegramMessenger/TinyASR/resolve/{TINYASR_HF_REV}/{}",
        asset.hf_file
    );
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(&part)
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Download failed to start: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err("Model download failed. Check network connection.".to_owned());
    }

    // Verify compressed archive byte size + SHA-256 against pinned Hugging Face LFS digest before decompressing.
    let gz_size = fs::metadata(&part)
        .map(|m| m.len())
        .map_err(|e| format!("Cannot stat downloaded archive: {e}"))?;
    if gz_size != asset.gz_size_bytes {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "Downloaded archive size mismatch (got {gz_size}, expected {}).",
            asset.gz_size_bytes
        ));
    }
    let digest = sha256_file(&part)?;
    if digest != asset.gz_sha256 {
        let _ = fs::remove_file(&part);
        return Err("Downloaded archive checksum mismatch.".to_owned());
    }

    let out_file =
        fs::File::create(&staged).map_err(|e| format!("Cannot stage decompressed model: {e}"))?;
    let unzip = Command::new("gunzip")
        .args(["-c"])
        .arg(&part)
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Cannot run gunzip: {e}"))?;
    let _ = fs::remove_file(&part);
    if !unzip.success() {
        let _ = fs::remove_file(&staged);
        return Err("Failed to decompress downloaded model.".to_owned());
    }

    // Atomic swap with rollback so an interrupted update never breaks an existing model.
    let had_old = target.is_file();
    if had_old {
        let _ = fs::remove_file(&backup);
        fs::rename(&target, &backup).map_err(|e| {
            let _ = fs::remove_file(&staged);
            format!("Cannot back up previous model: {e}")
        })?;
    }
    if let Err(err) = fs::rename(&staged, &target) {
        let _ = fs::remove_file(&staged);
        if had_old {
            let _ = fs::rename(&backup, &target);
        }
        return Err(format!("Cannot activate updated model: {err}"));
    }
    if had_old {
        let _ = fs::remove_file(&backup);
    }
    Ok(())
}

fn install_direct_asset(root: &Path, asset: &DirectAssetSpec, force: bool) -> Result<(), String> {
    let target = root.join(asset.rel_path);
    if !force
        && target.is_file()
        && fs::metadata(&target).is_ok_and(|m| m.len() == asset.size_bytes)
    {
        return Ok(());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "Invalid asset destination".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("Cannot create model folder: {e}"))?;

    let staged = target.with_extension("new");
    let backup = target.with_extension("bak");
    let _ = fs::remove_file(&staged);

    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(&staged)
        .arg(asset.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Download failed to start: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&staged);
        return Err("Download failed. Check your network connection.".to_owned());
    }

    let got_size = fs::metadata(&staged)
        .map(|m| m.len())
        .map_err(|e| format!("Cannot stat downloaded model: {e}"))?;
    if got_size != asset.size_bytes {
        let _ = fs::remove_file(&staged);
        return Err(format!(
            "Downloaded model size mismatch (got {got_size}, expected {}).",
            asset.size_bytes
        ));
    }
    let digest = sha256_file(&staged)?;
    if digest != asset.sha256 {
        let _ = fs::remove_file(&staged);
        return Err("Downloaded model checksum mismatch.".to_owned());
    }

    let had_old = target.is_file();
    if had_old {
        let _ = fs::remove_file(&backup);
        fs::rename(&target, &backup).map_err(|e| {
            let _ = fs::remove_file(&staged);
            format!("Cannot back up previous model: {e}")
        })?;
    }
    if let Err(err) = fs::rename(&staged, &target) {
        let _ = fs::remove_file(&staged);
        if had_old {
            let _ = fs::rename(&backup, &target);
        }
        return Err(format!("Cannot activate updated model: {err}"));
    }
    if had_old {
        let _ = fs::remove_file(&backup);
    }
    Ok(())
}

// Exact version, checked against the API `tts_helper.py` uses. Its dependencies are
// not pinned or hash-checked.
const SUPERTONIC_REQUIREMENT: &str = "supertonic==1.3.1";

fn install_supertonic() -> Result<(), String> {
    let venv = supertonic_venv_dir().ok_or_else(|| "Home folder not found".to_owned())?;
    let py = venv_python(&venv);
    if !py.is_file() {
        let parent = venv
            .parent()
            .ok_or_else(|| "Invalid TTS venv path".to_owned())?;
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create Dingo data folder: {e}"))?;
        let status = Command::new("uv")
            .args(["venv"])
            .arg(&venv)
            .args(["--python", "3.13"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| {
                "Supertonic 3 needs `uv` to create its isolated Python environment.".to_owned()
            })?;
        if !status.success() {
            return Err(
                "Could not create isolated Python environment for Supertonic 3.".to_owned(),
            );
        }
    }
    let pip = Command::new("uv")
        .args(["pip", "install", "--python"])
        .arg(&py)
        .arg(SUPERTONIC_REQUIREMENT)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "Could not run `uv pip install supertonic`.".to_owned())?;
    if !pip.success() {
        return Err("Failed to install Supertonic Python package.".to_owned());
    }
    let warm = Command::new(&py)
        .args([
            "-c",
            "from supertonic import TTS; TTS(model='supertonic-3', auto_download=True)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("Could not initialize Supertonic 3: {e}"))?;
    if !warm.success() {
        return Err("Failed to download Supertonic 3 model weights.".to_owned());
    }
    Ok(())
}

fn pack_needs_refresh(spec: &PackSpec, record: Option<&InstalledRecord>) -> bool {
    record.is_some_and(|r| r.version < spec.version || r.schema_version != spec.schema_version)
}

pub(super) fn start_install(body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let Some(id) = val["id"].as_str() else {
        return (400, json_error("Missing pack id"));
    };
    let Some(spec) = CATALOG.iter().find(|p| p.id == id) else {
        return (404, json_error("Unknown voice pack"));
    };
    let Some(root) = models_root() else {
        return (503, json_error("Home folder not found"));
    };

    if let Ok(mut map) = jobs().lock() {
        if map.get(id).is_some_and(|j| j.installing) {
            return (409, json_error("Pack install is already running"));
        }
        map.insert(
            id.to_owned(),
            JobState {
                installing: true,
                error: None,
            },
        );
    }

    let spec = *spec;
    let existing_reg = load_registry(&root);
    let force =
        val["force"].as_bool().unwrap_or(false) || pack_needs_refresh(&spec, existing_reg.get(id));
    thread::spawn(move || {
        let result = match spec.install {
            InstallKind::TinyAsr(asset) => install_asset(&root, &asset, force)
                .and_then(|_| install_asset(&root, &SILERO_VAD, false))
                .map(|_| {
                    // Automatically install auto-language detection once 2+ language packs exist.
                    let stt_installed = CATALOG
                        .iter()
                        .filter(|p| {
                            matches!(p.install, InstallKind::TinyAsr(a) if root.join(a.rel_path).is_file())
                        })
                        .count();
                    if stt_installed >= 2 {
                        let _ = install_asset(&root, &TINYLID_ASSET, false);
                    }
                }),
            InstallKind::Helper(asset) => install_asset(&root, &asset, force),
            InstallKind::DirectDownload(asset) => install_direct_asset(&root, &asset, force),
            InstallKind::Supertonic => install_supertonic(),
        };
        if result.is_ok() {
            let mut reg = load_registry(&root);
            reg.insert(
                spec.id.to_owned(),
                InstalledRecord {
                    version: spec.version,
                    schema_version: spec.schema_version,
                },
            );
            let _ = save_registry(&root, &reg);
        }
        if let Ok(mut map) = jobs().lock() {
            map.insert(
                spec.id.to_owned(),
                JobState {
                    installing: false,
                    error: result.err(),
                },
            );
        }
    });

    (
        202,
        serde_json::json!({"ok": true, "id": spec.id, "status": "installing"}).to_string(),
    )
}

pub(super) fn remove_pack(body: &str) -> (u16, String) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return (400, json_error("Invalid JSON body"));
    };
    let Some(id) = val["id"].as_str() else {
        return (400, json_error("Missing pack id"));
    };
    let Some(spec) = CATALOG.iter().find(|p| p.id == id) else {
        return (404, json_error("Unknown voice pack"));
    };
    if let Ok(map) = jobs().lock() {
        if map.get(id).is_some_and(|j| j.installing) {
            return (
                409,
                json_error("Wait for install to finish before removing"),
            );
        }
    }
    let Some(root) = models_root() else {
        return (503, json_error("Home folder not found"));
    };

    match spec.install {
        InstallKind::TinyAsr(asset) => {
            let _ = fs::remove_file(root.join(asset.rel_path));
            let stt_left = CATALOG
                .iter()
                .filter(|other| {
                    other.id != spec.id
                        && matches!(other.install, InstallKind::TinyAsr(a) if root.join(a.rel_path).is_file())
                })
                .count();
            if stt_left == 0 {
                let _ = fs::remove_file(root.join(SILERO_VAD.rel_path));
            }
            if stt_left < 2 {
                let _ = fs::remove_file(root.join(TINYLID_ASSET.rel_path));
            }
        }
        InstallKind::Helper(asset) => {
            let _ = fs::remove_file(root.join(asset.rel_path));
        }
        InstallKind::DirectDownload(asset) => {
            let _ = fs::remove_file(root.join(asset.rel_path));
        }
        InstallKind::Supertonic => {
            if let Some(venv) = supertonic_venv_dir() {
                let _ = fs::remove_dir_all(venv);
            }
            if let Some(cache) = supertonic_cache_dir() {
                let _ = fs::remove_dir_all(cache);
            }
        }
    }

    let mut reg = load_registry(&root);
    reg.remove(spec.id);
    let _ = save_registry(&root, &reg);
    if let Ok(mut map) = jobs().lock() {
        map.remove(spec.id);
    }
    (
        200,
        serde_json::json!({"ok": true, "id": spec.id, "status": "not_installed"}).to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_is_first_and_all_38_stt_packs_are_cataloged() {
        assert_eq!(CATALOG[0].id, "tinyasr-en");
        assert!(CATALOG[0].default_suggested);
        assert!(CATALOG[1..].iter().all(|p| !p.default_suggested));
        let stt_count = CATALOG.iter().filter(|p| p.category == "stt").count();
        assert_eq!(stt_count, 38);
        assert!(is_known_stt_lang("en"));
        assert!(is_known_stt_lang("tr"));
        assert!(is_known_stt_lang("es"));
        assert!(is_known_stt_lang("de"));
        assert!(is_known_stt_lang("ja"));
        assert!(!is_known_stt_lang("xx"));
        assert!(CATALOG.iter().any(|p| p.id == "speaker-id"));
    }

    #[test]
    fn detects_update_and_schema_incompatibility() {
        let mut spec = CATALOG[0];
        spec.version = 2;
        let old = InstalledRecord {
            version: 1,
            schema_version: 1,
        };
        assert_eq!(
            resolve_status(&spec, true, Some(&old), None),
            "update_available"
        );
        assert!(pack_needs_refresh(&spec, Some(&old)));

        let bad_schema = InstalledRecord {
            version: 2,
            schema_version: 99,
        };
        assert_eq!(
            resolve_status(&spec, true, Some(&bad_schema), None),
            "incompatible"
        );
        assert!(pack_needs_refresh(&spec, Some(&bad_schema)));
        let current = InstalledRecord {
            version: 2,
            schema_version: 1,
        };
        assert!(!pack_needs_refresh(&spec, Some(&current)));
        assert_eq!(
            resolve_status(&spec, false, Some(&old), None),
            "not_installed"
        );
    }

    #[test]
    fn rejects_unknown_pack_ids() {
        assert_eq!(start_install(r#"{"id":"bogus"}"#).0, 404);
        assert_eq!(remove_pack(r#"{"id":"bogus"}"#).0, 404);
    }

    #[test]
    fn parses_and_deduplicates_custom_words() {
        let words = parse_custom_words("Acme, GraphQL\nKubernetes; acme, x, Project Atlas");
        assert_eq!(
            words,
            vec!["Acme", "GraphQL", "Kubernetes", "Project Atlas"]
        );
    }
}
