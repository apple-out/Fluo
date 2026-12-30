use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::Read;
use std::num::NonZeroU32;
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use llama_cpp_2::context::params::{KvCacheType, LlamaContextParams};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{LlamaChatMessage, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::logit_bias::LlamaLogitBias;
use llama_cpp_2::token::LlamaToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelFamily {
    HyMt2,
    HyMt3,
    Qwen35,
    Gemma4,
}

#[derive(Debug, Clone, Copy)]
struct ModelFamilyCapabilities {
    supports_kv_q8: bool,
    supports_flash_attn: bool,
    #[allow(dead_code)]
    prefer_clean_context_per_request: bool,
    #[allow(dead_code)]
    supports_kv_prefix_reuse: bool,
}

impl ModelFamily {
    fn capabilities(self) -> ModelFamilyCapabilities {
        match self {
            Self::HyMt2 | Self::HyMt3 => ModelFamilyCapabilities {
                supports_kv_q8: true,
                supports_flash_attn: true,
                prefer_clean_context_per_request: false,
                supports_kv_prefix_reuse: true,
            },
            Self::Qwen35 => ModelFamilyCapabilities {
                supports_kv_q8: false,
                supports_flash_attn: true,
                prefer_clean_context_per_request: true,
                supports_kv_prefix_reuse: false,
            },
            Self::Gemma4 => ModelFamilyCapabilities {
                supports_kv_q8: true,
                supports_flash_attn: true,
                prefer_clean_context_per_request: false,
                supports_kv_prefix_reuse: true,
            },
        }
    }

    fn detect_from_meta(arch: &str, name_or_path: &str, chat_template: &str) -> Self {
        let arch_l = arch.to_ascii_lowercase();
        let name_l = name_or_path.to_ascii_lowercase();
        if arch_l.contains("qwen35") || name_l.contains("qwen3.5") || name_l.contains("qwen35") {
            Self::Qwen35
        } else if arch_l.contains("gemma4")
            || name_l.contains("gemma-4")
            || name_l.contains("gemma4")
        {
            Self::Gemma4
        } else if arch_l.contains("hunyuan") || chat_template.contains("hy_User") {
            if name_l.contains("mt3") || name_l.contains("hy-mt3") {
                Self::HyMt3
            } else {
                Self::HyMt2
            }
        } else if chat_template.contains("<|turn>") {
            Self::Gemma4
        } else if chat_template.contains("<|im_start|>") {
            Self::Qwen35
        } else {
            Self::HyMt2
        }
    }

    fn detect(model: &LlamaModel, model_id_or_path: &str) -> Self {
        let arch = model
            .meta_val_str("general.architecture")
            .unwrap_or_default();
        let name = model.meta_val_str("general.name").unwrap_or_default();
        let tmpl = model
            .meta_val_str("tokenizer.chat_template")
            .unwrap_or_default();
        let combined = format!("{name} {model_id_or_path}");
        Self::detect_from_meta(&arch, &combined, &tmpl)
    }
}

struct LoadedModel {
    model_path: String,
    n_ctx: u32,
    family: ModelFamily,
    backend: Arc<LlamaBackend>,
    model: LlamaModel,
}

static GLOBAL_BACKEND: OnceLock<Result<Arc<LlamaBackend>, String>> = OnceLock::new();
static ACTIVE_MODEL: OnceLock<Mutex<Option<LoadedModel>>> = OnceLock::new();
static LAST_LOAD_ERROR: OnceLock<Mutex<String>> = OnceLock::new();
static CANCEL_REQUESTED: AtomicBool = AtomicBool::new(false);

fn set_last_error(msg: &str) {
    let lock = LAST_LOAD_ERROR.get_or_init(|| Mutex::new(String::new()));
    if let Ok(mut guard) = lock.lock() {
        *guard = msg.to_string();
    }
}

fn get_backend() -> Result<Arc<LlamaBackend>, String> {
    GLOBAL_BACKEND
        .get_or_init(|| {
            LlamaBackend::init()
                .map(Arc::new)
                .map_err(|e| format!("Failed to init llama backend: {e}"))
        })
        .clone()
}

fn active_slot() -> &'static Mutex<Option<LoadedModel>> {
    ACTIVE_MODEL.get_or_init(|| Mutex::new(None))
}

fn cstr_to_string(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_string)
}

fn json_ok(translation: &str) -> *mut c_char {
    let payload = serde_json::json!({ "ok": true, "translation": translation }).to_string();
    CString::new(payload)
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString nul byte"}"#).unwrap())
        .into_raw()
}

fn json_err(message: &str) -> *mut c_char {
    let payload = serde_json::json!({ "ok": false, "error": message }).to_string();
    CString::new(payload)
        .unwrap_or_else(|_| CString::new(r#"{"ok":false,"error":"CString nul byte"}"#).unwrap())
        .into_raw()
}

fn normalize_target_lang(lang: &str) -> String {
    let trimmed = lang.trim();
    match trimmed.to_lowercase().as_str() {
        "ko" | "kor" | "korean" | "한국어" => "Korean".into(),
        "en" | "eng" | "english" | "영어" => "English".into(),
        "ja" | "jpn" | "japanese" | "일본어" | "日本語" => "Japanese".into(),
        "zh"
        | "zh-cn"
        | "zh_cn"
        | "zh-hans"
        | "chinese"
        | "simplified chinese"
        | "chinese (simplified)"
        | "chinese(simplified)"
        | "중국어"
        | "중국어(간체)"
        | "간체중국어"
        | "中文"
        | "简体中文"
        | "中文(简体)" => "Chinese".into(),
        "zh-tw"
        | "zh_tw"
        | "zh-hant"
        | "zh-hk"
        | "traditional chinese"
        | "chinese (traditional)"
        | "chinese(traditional)"
        | "중국어(번체)"
        | "번체중국어"
        | "繁體中文"
        | "中文(繁體)" => "Traditional Chinese".into(),
        "yue" | "cantonese" | "광둥어" | "粵語" => "Cantonese".into(),
        "fr" | "fra" | "french" | "프랑스어" | "français" => "French".into(),
        "de" | "deu" | "german" | "독일어" | "deutsch" => "German".into(),
        "es" | "spa" | "spanish" | "스페인어" | "español" => "Spanish".into(),
        "pt" | "por" | "portuguese" | "포르투갈어" | "português" => "Portuguese".into(),
        "it" | "ita" | "italian" | "이탈리아어" | "italiano" => "Italian".into(),
        "ru" | "rus" | "russian" | "러시아어" | "русский" => "Russian".into(),
        "ar" | "ara" | "arabic" | "아랍어" | "العربية" => "Arabic".into(),
        "vi" | "vie" | "vietnamese" | "베트남어" | "tiếng việt" => "Vietnamese".into(),
        "th" | "tha" | "thai" | "태국어" | "ไทย" => "Thai".into(),
        "id" | "ind" | "indonesian" | "인도네시아어" | "bahasa indonesia" => {
            "Indonesian".into()
        }
        "hi" | "hin" | "hindi" | "힌디어" | "हिन्दी" => "Hindi".into(),
        "tr" | "tur" | "turkish" | "터키어" | "튀르키예어" | "türkçe" => "Turkish".into(),
        "pl" | "pol" | "polish" | "폴란드어" | "polski" => "Polish".into(),
        "nl" | "nld" | "dutch" | "네덜란드어" | "nederlands" => "Dutch".into(),
        "uk" | "ukr" | "ukrainian" | "우크라이나어" | "українська" => {
            "Ukrainian".into()
        }
        "cs" | "ces" | "czech" | "체코어" | "čeština" => "Czech".into(),
        "fa" | "fas" | "persian" | "페르시아어" | "فارسی" => "Persian".into(),
        "he" | "heb" | "hebrew" | "히브리어" | "עברית" => "Hebrew".into(),
        "ms" | "msa" | "malay" | "말레이어" | "bahasa melayu" => "Malay".into(),
        "tl" | "fil" | "filipino" | "tagalog" | "필리핀어" | "타갈로그어" => {
            "Filipino".into()
        }
        "bo" | "tibetan" | "티베트어" => "Tibetan".into(),
        "mn" | "mongolian" | "몽골어" => "Mongolian".into(),
        "ug" | "uyghur" | "위구르어" => "Uyghur".into(),
        "kk" | "kazakh" | "카자흐어" => "Kazakh".into(),
        "km" | "khmer" | "크메르어" => "Khmer".into(),
        "my" | "burmese" | "미얀마어" => "Burmese".into(),
        "" => "Korean".into(),
        _ => trimmed.to_string(),
    }
}

fn hy_mt2_zh_language_name(norm_lang: &str) -> &str {
    match norm_lang {
        "Korean" => "韩语",
        "English" => "英语",
        "Japanese" => "日语",
        "Chinese" => "中文",
        "Traditional Chinese" => "繁体中文",
        "Cantonese" => "粤语",
        "French" => "法语",
        "German" => "德语",
        "Spanish" => "西班牙语",
        "Portuguese" => "葡萄牙语",
        "Italian" => "意大利语",
        "Russian" => "俄语",
        "Arabic" => "阿拉伯语",
        "Vietnamese" => "越南语",
        "Thai" => "泰语",
        "Indonesian" => "印度尼西亚语",
        "Hindi" => "印地语",
        "Turkish" => "土耳其语",
        "Polish" => "波兰语",
        "Dutch" => "荷兰语",
        "Ukrainian" => "乌克兰语",
        "Czech" => "捷克语",
        "Persian" => "波斯语",
        "Hebrew" => "希伯来语",
        "Malay" => "马来语",
        "Filipino" => "菲律宾语",
        "Tibetan" => "藏语",
        "Mongolian" => "蒙古语",
        "Uyghur" => "维吾尔语",
        "Kazakh" => "哈萨克语",
        "Khmer" => "高棉语",
        "Burmese" => "缅甸语",
        _ => norm_lang,
    }
}

fn has_cjk_or_kana(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{3040}'..='\u{30FF}').contains(&c)
            || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
    })
}

fn source_is_chinese(source_text: &str) -> bool {
    let mut hanzi = 0usize;
    for ch in source_text.chars() {
        match ch {
            '\u{AC00}'..='\u{D7A3}' | '\u{3131}'..='\u{318E}' => return false,
            '\u{3040}'..='\u{30FF}' | '\u{FF65}'..='\u{FF9F}' => return false,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' => hanzi += 1,
            _ => {}
        }
    }
    hanzi > 0
}

fn is_dialogue_line(line: &str, is_cjk: bool) -> bool {
    let l = line.trim();
    if l.is_empty() {
        return false;
    }
    const QUOTE_PAIRS: [(char, char); 6] = [
        ('「', '」'),
        ('『', '』'),
        ('“', '”'),
        ('"', '"'),
        ('〝', '〟'),
        ('（', '）'),
    ];
    if QUOTE_PAIRS
        .iter()
        .any(|&(open, close)| l.starts_with(open) && l.ends_with(close))
        || (is_cjk && l.starts_with('(') && l.ends_with(')'))
    {
        return true;
    }
    const OPEN_DIALOGUE_ONLY: [char; 5] = ['「', '“', '"', '〝', '（'];
    l.starts_with(OPEN_DIALOGUE_ONLY)
        || (is_cjk && l.starts_with('('))
        || l.starts_with("— ")
        || l.starts_with("― ")
}

fn split_list_bullet_prefix(line: &str) -> Option<(&str, &str)> {
    let trimmed_start = line.trim_start();
    let indent_len = line.len() - trimmed_start.len();
    for bullet in ["- ", "* ", "• ", "· ", "・ ", "・"] {
        if let Some(body) = trimmed_start.strip_prefix(bullet) {
            let body_trim = body.trim();
            if !body_trim.is_empty()
                && !body_trim
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
            {
                let prefix_len = indent_len + bullet.len();
                return Some((&line[..prefix_len], body_trim));
            }
        }
    }
    None
}

fn split_changelog_scope_prefix(body: &str) -> Option<(&str, &str)> {
    let check_scope = |scope: &str| -> bool {
        if scope.is_empty() || !scope.starts_with(|c: char| c.is_ascii_lowercase()) {
            return false;
        }
        let is_plain_scope = scope.len() <= 20
            && scope.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '/')
            });
        let is_conventional_scope = if let Some((ty, inner_rest)) = scope.split_once('(') {
            if let Some(inner) = inner_rest.strip_suffix(')') {
                ty.len() >= 2
                    && ty.len() <= 12
                    && ty.chars().all(|c| c.is_ascii_lowercase())
                    && !inner.is_empty()
                    && inner.len() <= 24
                    && inner
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
            } else {
                false
            }
        } else {
            false
        };
        is_plain_scope || is_conventional_scope
    };
    if let Some(after_stars) = body.strip_prefix("**") {
        if let Some(colon_idx) = after_stars.find(":**") {
            if colon_idx > 0 && colon_idx <= 30 {
                let scope = &after_stars[..colon_idx];
                let after_bold = &after_stars[colon_idx + ":**".len()..];
                if after_bold.starts_with(' ') && check_scope(scope) {
                    let rest = after_bold.trim_start_matches(' ');
                    if !rest.is_empty() {
                        let prefix_len = body.len() - rest.len();
                        return Some((&body[..prefix_len], rest));
                    }
                }
            }
        }
    }
    let colon_idx = body.find(':')?;
    if colon_idx == 0 || colon_idx > 30 {
        return None;
    }
    let scope = &body[..colon_idx];
    let after_colon = &body[colon_idx + 1..];
    if !after_colon.starts_with(' ') {
        return None;
    }
    let rest = after_colon.trim_start_matches(' ');
    if rest.is_empty() {
        return None;
    }
    if check_scope(scope) {
        let prefix_len = body.len() - rest.len();
        Some((&body[..prefix_len], rest))
    } else {
        None
    }
}

fn has_structured_multiline_entries(text: &str) -> bool {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return false;
    }
    let bullet_count = lines
        .iter()
        .filter(|l| split_list_bullet_prefix(l).is_some())
        .count();
    if bullet_count >= 2 {
        return true;
    }
    if lines.len() <= 2 || text.chars().count() <= 160 {
        return false;
    }
    let has_soft_wrap = lines.windows(2).any(|w| {
        let prev = w[0];
        let next = w[1];
        let prev_is_heading = prev.chars().count() <= 36;
        let prev_is_structured = prev.contains(';')
            || prev.ends_with([
                '.', '!', '?', ':', ';', '。', '！', '？', '」', '』', '”', '"', ')', ']',
            ]);
        let next_is_list = split_list_bullet_prefix(next).is_some();
        let next_starts_mid_phrase = next
            .chars()
            .next()
            .map(|c| c.is_ascii_lowercase() || c.is_ascii_uppercase())
            .unwrap_or(false);
        !prev_is_heading && !prev_is_structured && !next_is_list && next_starts_mid_phrase
    });
    if has_soft_wrap {
        return false;
    }
    let is_cjk = has_cjk_or_kana(text);
    let structured_count = lines
        .iter()
        .filter(|l| {
            is_dialogue_line(l, is_cjk)
                || l.contains(';')
                || l.ends_with([
                    '.', '!', '?', ':', ';', '。', '！', '？', '」', '』', '”', '"',
                ])
                || l.chars().count() <= 36
        })
        .count();
    structured_count * 2 >= lines.len()
}

fn has_mixed_dialogue_and_narration(text: &str) -> bool {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return false;
    }
    let is_cjk = has_cjk_or_kana(text);
    let mut has_dlg = false;
    let mut has_narration = false;
    for line in lines {
        if is_dialogue_line(line, is_cjk) {
            has_dlg = true;
        } else {
            has_narration = true;
        }
        if has_dlg && has_narration {
            return true;
        }
    }
    false
}

fn is_dialogue_segment(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let is_cjk = has_cjk_or_kana(trimmed);
    const QUOTE_PAIRS: [(char, char); 6] = [
        ('「', '」'),
        ('『', '』'),
        ('“', '”'),
        ('"', '"'),
        ('〝', '〟'),
        ('（', '）'),
    ];
    if QUOTE_PAIRS
        .iter()
        .any(|&(open, close)| trimmed.starts_with(open) && trimmed.ends_with(close))
        || (is_cjk && trimmed.starts_with('(') && trimmed.ends_with(')'))
    {
        return true;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() > 1 {
        let dialogue_lines = lines.iter().filter(|l| is_dialogue_line(l, is_cjk)).count();
        if dialogue_lines * 2 >= lines.len() {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DialogueRegister {
    Polite,
    Casual,
    Neutral,
}

fn detect_dialogue_register(text: &str) -> DialogueRegister {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return DialogueRegister::Neutral;
    }
    const JA_POLITE: &[&str] = &[
        "ございます",
        "いたします",
        "おります",
        "存じます",
        "くださいませ",
        "ください",
        "お願い",
        "申し訳",
        "恐れ入り",
        "失礼",
        "ませんか",
        "ましょう",
        "でしょう",
        "ですね",
        "ですよ",
        "ますね",
        "ますよ",
        "ますか",
        "ですか",
        "ました",
        "ません",
        "です。",
        "ます。",
        "です」",
        "ます」",
        "です』",
        "ます』",
        "です”",
        "ます”",
        "です？",
        "ます？",
        "です！",
        "ます！",
        "です…",
        "ます…",
        "様",
        "先輩",
        "先生",
        "閣下",
        "殿下",
    ];
    const JA_CASUAL: &[&str] = &[
        "だぜ",
        "だぞ",
        "だろ",
        "だろう",
        "じゃん",
        "じゃねえ",
        "じゃねー",
        "てめえ",
        "てめぇ",
        "お前",
        "あんた",
        "貴様",
        "おい、",
        "おい ",
        "ちっ",
        "くそ",
        "クソ",
        "ふざけ",
        "俺は",
        "俺が",
        "俺を",
        "俺の",
        "あたし",
        "わよ",
        "のよ",
        "なの？",
        "るの？",
        "んだよ",
        "んだぜ",
        "なんだな",
        "んだな",
        "のだな",
        "だな」",
        "だな』",
        "だな。",
        "てくれ",
        "でくれ",
        "くれ」",
        "あるんだ",
        "なんだ？",
        "のか？",
        "出た？",
        "覚えておけ",
        "事か）",
        "ことか）",
        "……ふむ",
        "「ああ」",
        "うん。",
        "うん、",
        "まかせて",
        "だろ？",
        "なのか",
        "するぞ",
    ];
    let polite_hits = JA_POLITE
        .iter()
        .filter(|pat| trimmed.contains(**pat))
        .count();
    let casual_hits = JA_CASUAL
        .iter()
        .filter(|pat| trimmed.contains(**pat))
        .count();

    let has_ja_kana = trimmed
        .chars()
        .any(|c| ('\u{3040}'..='\u{309F}').contains(&c) || ('\u{30A0}'..='\u{30FF}').contains(&c));
    if has_ja_kana {
        if polite_hits > 0 && polite_hits >= casual_hits {
            return DialogueRegister::Polite;
        }
        return DialogueRegister::Casual;
    }

    let lower = trimmed.to_ascii_lowercase();
    const EN_POLITE: &[&str] = &[
        "excuse me",
        "pardon me",
        "thank you",
        "please,",
        "please ",
        "i apologize",
        "my lord",
        "my lady",
        "your highness",
        "your majesty",
        "mr. ",
        "ms. ",
        "mrs. ",
        "professor ",
        ", sir",
        " sir.",
        " ma'am",
    ];
    const EN_CASUAL: &[&str] = &[
        "gonna ",
        "wanna ",
        "gotta ",
        "ain't ",
        "yeah,",
        "yeah ",
        "nope",
        "shut up",
        "damn",
        "crap",
        "what the hell",
        "hey!",
        "hey,",
        "buddy",
        "dude",
    ];
    let en_polite_hits = EN_POLITE.iter().filter(|pat| lower.contains(**pat)).count();
    let en_casual_hits = EN_CASUAL.iter().filter(|pat| lower.contains(**pat)).count();

    let total_polite = polite_hits + en_polite_hits;
    let total_casual = casual_hits + en_casual_hits;
    if total_polite > total_casual {
        DialogueRegister::Polite
    } else if total_casual > total_polite {
        DialogueRegister::Casual
    } else {
        DialogueRegister::Neutral
    }
}

fn hy_mt2_style_tag(style: &str, source_text: &str, is_dialogue: bool) -> Option<&'static str> {
    let trimmed = style.trim().to_ascii_lowercase();
    if trimmed == "ui_polite" {
        return Some("polite UI/documentation instruction in consistent respectful style");
    }
    if !is_dialogue
        && split_list_bullet_prefix(source_text).is_some()
        && !matches!(
            trimmed.as_str(),
            "novel" | "auto:novel" | "auto:casual" | "literal"
        )
    {
        return Some("concise technical changelog note in plain declarative style");
    }
    match trimmed.as_str() {
        "literal" => {
            Some("faithful literal translation preserving original meaning and sentence structure")
        }
        "auto:casual" => {
            if is_dialogue {
                Some("natural casual dialogue")
            } else {
                None
            }
        }
        "novel" | "auto:novel" => {
            if is_dialogue {
                match detect_dialogue_register(source_text) {
                    DialogueRegister::Polite => {
                        Some("natural polite colloquial dialogue preserving respectful tone")
                    }
                    DialogueRegister::Casual => Some("natural casual informal colloquial dialogue"),
                    DialogueRegister::Neutral => Some("natural colloquial dialogue"),
                }
            } else {
                None
            }
        }
        _ => {
            if is_dialogue {
                Some("natural colloquial dialogue")
            } else {
                None
            }
        }
    }
}

fn find_matching_double_bracket_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'[' {
            depth += 1;
            idx += 1;
        } else if bytes[idx] == b']' {
            if depth > 0 {
                depth -= 1;
                idx += 1;
            } else if idx + 1 < bytes.len() && bytes[idx + 1] == b']' {
                return Some(idx);
            } else {
                idx += 1;
            }
        } else {
            idx += 1;
        }
    }
    None
}

fn unwrap_inline_markers_for_shortcut(source_text: &str) -> String {
    if !source_text.contains("[[") || !source_text.contains("]]") {
        return source_text.to_string();
    }
    let mut out = String::with_capacity(source_text.len());
    let mut rest = source_text;
    while let Some(open) = rest.find("[[") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = find_matching_double_bracket_close(after_open) {
            let inner = &after_open[..close];
            if inner.starts_with("img")
                && inner.len() > 3
                && inner[3..].chars().all(|c| c.is_ascii_digit())
            {
                // Skip standalone [[imgN]] placeholders
            } else if let Some((id_str, body)) = inner.split_once('|') {
                if !id_str.trim().is_empty() && id_str.trim().chars().all(|c| c.is_ascii_digit()) {
                    out.push_str(body);
                } else {
                    out.push_str(&rest[open..open + 2 + close + 2]);
                }
            } else {
                out.push_str(&rest[open..open + 2 + close + 2]);
            }
            rest = &after_open[close + 2..];
        } else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn silent_ellipsis_shortcut(source_text: &str) -> Option<String> {
    let trimmed = source_text.trim();
    match trimmed {
        "「……」" | "「…」" | "「・・・・・・」" | "「・・・」" | "\"...\"" | "“……”" => {
            Some("“……”".to_string())
        }
        "『……』" | "『…』" | "（……）" | "（…）" | "(...)" | "(……)" => {
            Some("‘……’".to_string())
        }
        "……" | "…" => Some("……".to_string()),
        _ => None,
    }
}

fn non_translatable_shortcut(source_text: &str) -> Option<String> {
    let trimmed = source_text.trim();
    if trimmed.is_empty() {
        return Some(source_text.to_string());
    }
    let unwrapped_buf;
    let check = if trimmed.contains("[[") && trimmed.contains("]]") {
        unwrapped_buf = unwrap_inline_markers_for_shortcut(trimmed);
        unwrapped_buf.trim()
    } else {
        trimmed
    };
    if check.is_empty() {
        return Some(source_text.to_string());
    }
    if !check.chars().any(|c| c.is_alphabetic()) {
        return Some(source_text.to_string());
    }
    if !check.contains(char::is_whitespace) {
        let lower = check.to_ascii_lowercase();
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("mailto:")
            || lower.starts_with("ftp://")
        {
            return Some(source_text.to_string());
        }
        if let Some(hex_body) = lower.strip_prefix("0x") {
            if !hex_body.is_empty() && hex_body.chars().all(|c| c.is_ascii_hexdigit()) {
                return Some(source_text.to_string());
            }
        }
        if check.contains('_')
            && check
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
        {
            return Some(source_text.to_string());
        }
    }
    if is_pure_cli_synopsis_syntax(check) {
        return Some(source_text.to_string());
    }
    None
}

fn is_pure_cli_synopsis_syntax(check: &str) -> bool {
    if check.len() < 40 || !check.chars().all(|c| c.is_ascii() || c == '…') {
        return false;
    }
    if check.contains(", ")
        || check.contains("? ")
        || check.contains("! ")
        || check.replace("...", "").contains(". ")
    {
        return false;
    }
    if check.matches('[').count() < 4 || check.matches(']').count() < 4 {
        return false;
    }
    let mut flag_count = 0usize;
    for tok in check.split_whitespace() {
        let t = tok.trim_start_matches(['[', '(']);
        if let Some(after_dash) = t.strip_prefix("--") {
            if after_dash
                .chars()
                .next()
                .map_or(false, |c| c.is_ascii_alphabetic())
            {
                flag_count += 1;
            }
        } else if let Some(after_single) = t.strip_prefix('-') {
            if !after_single.starts_with('-')
                && after_single
                    .chars()
                    .next()
                    .map_or(false, |c| c.is_ascii_alphabetic())
            {
                flag_count += 1;
            }
        }
    }
    if flag_count < 4 {
        return false;
    }
    let mut placeholder_count = 0usize;
    let mut rest = check;
    while let Some(open_idx) = rest.find('<') {
        let after_open = &rest[open_idx + 1..];
        let close_idx = match after_open.find('>') {
            Some(i) => i,
            None => break,
        };
        let inner = &after_open[..close_idx];
        if (2..=24).contains(&inner.len())
            && inner.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')
            })
        {
            placeholder_count += 1;
        }
        rest = &after_open[close_idx + 1..];
    }
    placeholder_count >= 3
}

fn already_in_target_language_shortcut(source_text: &str, norm_target: &str) -> Option<String> {
    let trimmed = source_text.trim();
    if trimmed.is_empty() {
        return Some(source_text.to_string());
    }
    let mut hangul = 0usize;
    let mut kana = 0usize;
    let mut hanzi = 0usize;
    let mut lower_latin = 0usize;
    let mut cyrillic = 0usize;
    let mut arabic = 0usize;
    let mut thai = 0usize;
    for ch in trimmed.chars() {
        match ch {
            '\u{AC00}'..='\u{D7A3}' | '\u{3131}'..='\u{318E}' => hangul += 1,
            '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' | '\u{FF65}'..='\u{FF9F}' => {
                kana += 1;
            }
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' => hanzi += 1,
            'a'..='z' => lower_latin += 1,
            '\u{0400}'..='\u{04FF}' => cyrillic += 1,
            '\u{0600}'..='\u{06FF}' => arabic += 1,
            '\u{0E00}'..='\u{0E7F}' => thai += 1,
            _ => {}
        }
    }
    let is_native = match norm_target {
        "Korean" => {
            hangul >= 2
                && kana == 0
                && hanzi == 0
                && lower_latin == 0
                && cyrillic == 0
                && arabic == 0
                && thai == 0
        }
        "Japanese" => {
            kana >= 2
                && hangul == 0
                && lower_latin == 0
                && cyrillic == 0
                && arabic == 0
                && thai == 0
        }
        "Thai" => {
            thai >= 2
                && hangul == 0
                && kana == 0
                && hanzi == 0
                && lower_latin == 0
                && cyrillic == 0
                && arabic == 0
        }
        "Arabic" => {
            arabic >= 2
                && hangul == 0
                && kana == 0
                && hanzi == 0
                && lower_latin == 0
                && cyrillic == 0
                && thai == 0
        }
        _ => false,
    };
    if is_native {
        Some(source_text.to_string())
    } else {
        None
    }
}

fn shortcut_translation(source_text: &str, norm_target: &str) -> Option<String> {
    if source_text.trim().is_empty() {
        return Some(source_text.to_string());
    }
    if let Some(silent) = silent_ellipsis_shortcut(source_text) {
        return Some(silent);
    }
    if let Some(passthrough) = non_translatable_shortcut(source_text) {
        return Some(passthrough);
    }
    if let Some(native) = already_in_target_language_shortcut(source_text, norm_target) {
        return Some(native);
    }
    None
}

fn segment_needs_line_split(source_text: &str) -> bool {
    has_structured_multiline_entries(source_text) || has_mixed_dialogue_and_narration(source_text)
}

fn is_western_abbreviation_before_dot(chars: &[(usize, char)], dot_idx: usize) -> bool {
    if dot_idx == 0 {
        return false;
    }
    if dot_idx + 1 < chars.len()
        && chars[dot_idx - 1].1.is_ascii_digit()
        && chars[dot_idx + 1].1.is_ascii_digit()
    {
        return true;
    }
    let mut k = dot_idx;
    while k > 0 && chars[k - 1].1.is_ascii_alphanumeric() {
        k -= 1;
    }
    let word: String = chars[k..dot_idx].iter().map(|(_, c)| *c).collect();
    if word.is_empty() {
        return false;
    }
    if word.len() == 1 && word.chars().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    matches!(
        word.to_ascii_lowercase().as_str(),
        "mr" | "mrs"
            | "ms"
            | "dr"
            | "prof"
            | "sr"
            | "jr"
            | "st"
            | "vs"
            | "etc"
            | "e.g"
            | "i.e"
            | "no"
            | "inc"
            | "ltd"
            | "corp"
            | "vol"
            | "ch"
            | "fig"
            | "al"
            | "jan"
            | "feb"
            | "mar"
            | "apr"
            | "aug"
            | "sep"
            | "sept"
            | "oct"
            | "nov"
            | "dec"
    )
}

fn split_paragraph_sentences_inner(
    text: &str,
    min_chars: usize,
    merge_short_tail: bool,
) -> Option<Vec<String>> {
    if text.chars().count() <= min_chars || text.contains('\n') || is_dialogue_segment(text) {
        return None;
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let track_ascii_quotes = text.chars().filter(|&c| c == '"').count() % 2 == 0;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut in_ascii_quote = false;
    let mut cjk_quote_depth = 0usize;
    let mut raw_sentences: Vec<String> = Vec::new();
    let mut sent_start_byte = 0usize;
    let mut i = 0usize;

    while i < chars.len() {
        let (_, ch) = chars[i];
        match ch {
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '(' => paren_depth += 1,
            ')' => paren_depth = paren_depth.saturating_sub(1),
            '"' if track_ascii_quotes => in_ascii_quote = !in_ascii_quote,
            '“' | '「' | '『' => cjk_quote_depth += 1,
            '”' | '」' | '』' => cjk_quote_depth = cjk_quote_depth.saturating_sub(1),
            '。' | '！' | '？' | '.' | '!' | '?'
                if bracket_depth == 0
                    && paren_depth == 0
                    && !in_ascii_quote
                    && cjk_quote_depth == 0 =>
            {
                let is_cjk_end = matches!(ch, '。' | '！' | '？');
                if ch == '.' && is_western_abbreviation_before_dot(&chars, i) {
                    i += 1;
                    continue;
                }
                let mut end_idx = i + 1;
                let mut end_byte = if end_idx < chars.len() {
                    chars[end_idx].0
                } else {
                    text.len()
                };
                while end_byte < text.len() && text[end_byte..].starts_with("[[") {
                    if let Some(rel_close) =
                        find_matching_double_bracket_close(&text[end_byte + 2..])
                    {
                        let inner = &text[end_byte + 2..end_byte + 2 + rel_close];
                        let is_footnote = inner
                            .split_once('|')
                            .map(|(_, rhs)| rhs.trim_start().starts_with('['))
                            .unwrap_or(false)
                            || inner.starts_with("img");
                        if is_footnote {
                            end_byte = end_byte + 2 + rel_close + 2;
                            while end_idx < chars.len() && chars[end_idx].0 < end_byte {
                                end_idx += 1;
                            }
                            continue;
                        }
                    }
                    break;
                }

                let mut ws_idx = end_idx;
                while ws_idx < chars.len() && chars[ws_idx].1.is_whitespace() {
                    ws_idx += 1;
                }
                if (is_cjk_end || ws_idx > end_idx) && ws_idx < chars.len() {
                    let next_byte = chars[ws_idx].0;
                    let next_ch = chars[ws_idx].1;
                    let next_starts_sentence = next_ch.is_uppercase()
                        || next_ch.is_ascii_digit()
                        || matches!(next_ch, '"' | '“' | '\'' | '‘' | '「' | '『')
                        || text[next_byte..].starts_with("[[")
                        || !next_ch.is_ascii();
                    if next_starts_sentence {
                        let piece = text[sent_start_byte..end_byte].trim();
                        if !piece.is_empty() {
                            raw_sentences.push(piece.to_string());
                            sent_start_byte = next_byte;
                            i = ws_idx;
                            continue;
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }

    if sent_start_byte < text.len() {
        let tail = text[sent_start_byte..].trim();
        if !tail.is_empty() {
            raw_sentences.push(tail.to_string());
        }
    }
    if raw_sentences.len() < 2 {
        return None;
    }

    let mut grouped: Vec<String> = Vec::with_capacity(raw_sentences.len());
    for sent in raw_sentences {
        let s_len = sent.chars().count();
        if let Some(prev) = grouped.last_mut() {
            let p_len = prev.chars().count();
            let should_merge = if merge_short_tail {
                (p_len < 150 && p_len + 1 + s_len <= 300) || s_len < 50
            } else {
                s_len < 12 || p_len < 12
            };
            if should_merge {
                if !prev.ends_with(['。', '！', '？']) {
                    prev.push(' ');
                }
                prev.push_str(&sent);
                continue;
            }
        }
        grouped.push(sent);
    }

    if grouped.len() >= 2 {
        Some(grouped)
    } else {
        None
    }
}

fn split_long_paragraph_sentences(text: &str) -> Option<Vec<String>> {
    split_paragraph_sentences_inner(text, 300, true)
}

fn split_paragraph_sentences_for_refinement(text: &str) -> Option<Vec<String>> {
    split_paragraph_sentences_inner(text, 100, false)
}

fn join_translated_sentences(parts: &[String], norm_target: &str) -> String {
    let sep = if matches!(norm_target, "Japanese" | "Chinese" | "Traditional Chinese") {
        ""
    } else {
        " "
    };
    let mut joined = String::new();
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push_str(sep);
        }
        joined.push_str(trimmed);
    }
    joined
}

#[derive(Clone, Debug)]
struct IosGlossaryRule {
    source: String,
    target: String,
    do_not_translate: bool,
}

fn sanitize_page_title_context(title: &str) -> Option<String> {
    let mut collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("tb://") {
        return None;
    }
    for suffix in [
        " - Wikipedia",
        " — Wikipedia",
        " - Wikipédia",
        " — Wikipédia",
        " - 위키백과",
        " - 维基百科",
        " - 維基百科",
        " - GitHub",
        " — GitHub",
        " | GitHub",
        " | MDN",
        " - MDN",
        " - YouTube",
        " - Google Search",
        " - Google 검색",
    ] {
        if let Some(stripped) = collapsed.strip_suffix(suffix) {
            let s = stripped.trim();
            if s.chars().count() >= 2 {
                collapsed = s.to_string();
            }
        }
    }
    let clean = collapsed.trim();
    if clean.is_empty() {
        return None;
    }
    let clean_lower = clean.to_ascii_lowercase();
    if matches!(
        clean_lower.as_str(),
        "fluo" | "new tab" | "새 탭" | "untitled" | "blank" | "start" | "home" | "about:blank"
    ) {
        return None;
    }
    let clipped: String = clean.chars().take(80).collect();
    let has_word_char = clipped.chars().any(|c| c.is_alphabetic());
    has_word_char.then(|| clipped.trim().to_string())
}

fn parse_ios_glossary_hint(glossary_hint: &str) -> (Option<String>, Vec<IosGlossaryRule>) {
    let mut page_title: Option<String> = None;
    let mut rules = Vec::new();
    for raw_line in glossary_hint.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pair = if let Some((s, t)) = trimmed.split_once('\t') {
            Some((s, t))
        } else {
            trimmed.split_once(" -> ")
        };
        if let Some((src, rhs)) = pair {
            let clean_src = src.trim();
            if clean_src == "@page_title" {
                if page_title.is_none() {
                    page_title = sanitize_page_title_context(rhs);
                }
                continue;
            }
            if clean_src.is_empty() {
                continue;
            }
            let mut clean_tgt = rhs.trim();
            let mut explicit_dnt = false;
            if let Some(pos) = clean_tgt.find("(do NOT translate") {
                clean_tgt = clean_tgt[..pos].trim();
                explicit_dnt = true;
            }
            let final_tgt = if clean_tgt.is_empty() {
                clean_src.to_string()
            } else {
                clean_tgt.to_string()
            };
            let is_dnt =
                explicit_dnt || clean_tgt.is_empty() || final_tgt.eq_ignore_ascii_case(clean_src);
            rules.push(IosGlossaryRule {
                source: clean_src.to_string(),
                target: final_tgt,
                do_not_translate: is_dnt,
            });
        }
    }
    (page_title, rules)
}

fn is_ascii_word_char_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_glossary_match_range(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let needle_trimmed = needle.trim();
    if needle_trimmed.is_empty() || haystack.is_empty() {
        return None;
    }
    if needle_trimmed.is_ascii() {
        let hay_bytes = haystack.as_bytes();
        let hay_lower = haystack.to_ascii_lowercase();
        let needle_lower = needle_trimmed.to_ascii_lowercase();
        let nlen = needle_lower.len();
        let first_ascii = needle_trimmed
            .as_bytes()
            .first()
            .map(|&b| is_ascii_word_char_byte(b))
            .unwrap_or(false);
        let last_ascii = needle_trimmed
            .as_bytes()
            .last()
            .map(|&b| is_ascii_word_char_byte(b))
            .unwrap_or(false);
        let mut from = 0usize;
        while let Some(rel) = hay_lower[from..].find(&needle_lower) {
            let start = from + rel;
            let end = start + nlen;
            let left_ok =
                !first_ascii || start == 0 || !is_ascii_word_char_byte(hay_bytes[start - 1]);
            let right_ok =
                !last_ascii || end >= hay_bytes.len() || !is_ascii_word_char_byte(hay_bytes[end]);
            if left_ok
                && right_ok
                && haystack.is_char_boundary(start)
                && haystack.is_char_boundary(end)
            {
                return Some((start, end));
            }
            from = start + 1;
            while from < hay_bytes.len() && !hay_lower.is_char_boundary(from) {
                from += 1;
            }
        }
        return None;
    }
    haystack
        .find(needle_trimmed)
        .map(|pos| (pos, pos + needle_trimmed.len()))
}

fn filter_ios_glossary<'a>(
    source_text: &str,
    rules: &'a [IosGlossaryRule],
) -> Vec<&'a IosGlossaryRule> {
    if rules.is_empty() || source_text.trim().is_empty() {
        return Vec::new();
    }
    let mut matched: Vec<&IosGlossaryRule> = rules
        .iter()
        .filter(|rule| find_glossary_match_range(source_text, &rule.source).is_some())
        .collect();
    matched.sort_by_key(|r| std::cmp::Reverse(r.source.len()));
    matched
}

fn glossary_exact_segment_shortcut(
    source_text: &str,
    rules: &[&IosGlossaryRule],
) -> Option<String> {
    if rules.is_empty() {
        return None;
    }
    let trimmed = source_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let match_rule_exact = |candidate: &str| -> Option<String> {
        let c = candidate.trim();
        for rule in rules {
            let src = rule.source.trim();
            if src.is_empty() {
                continue;
            }
            let same = if src.is_ascii() {
                c.eq_ignore_ascii_case(src)
            } else {
                c == src
            };
            if same {
                return Some(rule.target.clone());
            }
        }
        None
    };

    if let Some(hit) = match_rule_exact(trimmed) {
        return Some(hit);
    }

    if let Some(rest) = trimmed.strip_prefix("[[") {
        if let Some(pipe_pos) = rest.find('|') {
            let id_part = &rest[..pipe_pos];
            if !id_part.is_empty() && id_part.chars().all(|c| c.is_ascii_digit()) {
                let after_pipe = &rest[pipe_pos + 1..];
                if let Some(close_pos) = find_matching_double_bracket_close(after_pipe) {
                    if close_pos + 2 == after_pipe.len() {
                        let inner = &after_pipe[..close_pos];
                        if let Some(hit) = match_rule_exact(inner) {
                            return Some(format!("[[{id_part}|{hit}]]"));
                        }
                    }
                }
            }
        }
    }
    None
}

fn should_skip_parenthetical_glossary_replacement_ios(
    accumulated_out: &str,
    after: &str,
    term: &str,
    target: &str,
    skip_if_already_target: bool,
) -> bool {
    let (t_start, t_end) = match find_glossary_match_range(target, term) {
        Some(range) => range,
        None => return false,
    };
    let t_prefix_no_sp: String = target[..t_start]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let t_suffix_no_sp: String = target[t_end..]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if !t_prefix_no_sp.is_empty() {
        let out_no_sp: String = accumulated_out
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let after_no_sp: String = after
            .chars()
            .take(target.chars().count() + 4)
            .filter(|c| !c.is_whitespace())
            .collect();
        if out_no_sp.ends_with(&t_prefix_no_sp)
            && (t_suffix_no_sp.is_empty() || after_no_sp.starts_with(&t_suffix_no_sp))
        {
            return true;
        }
    }
    let _ = skip_if_already_target;
    if target.contains('(')
        && t_prefix_no_sp.contains('(')
        && accumulated_out.trim_end().ends_with('(')
        && after.trim_start().starts_with(')')
    {
        return true;
    }
    false
}

fn apply_ios_glossary_pre_substitute(source_text: &str, rules: &[&IosGlossaryRule]) -> String {
    if rules.is_empty() {
        return source_text.to_string();
    }
    let source_lower = source_text.to_lowercase();
    let mut cur = source_text.to_string();
    for rule in rules {
        let tgt = rule.target.trim();
        if tgt.is_empty() {
            continue;
        }
        if rule.do_not_translate {
            let wrapped_tgt_lower = format!("`{}`", tgt.to_lowercase());
            if source_lower.contains(&wrapped_tgt_lower) {
                continue;
            }
            let mut out = String::with_capacity(cur.len() + 8);
            let mut rest = cur.as_str();
            while let Some((start, end)) = find_glossary_match_range(rest, &rule.source) {
                let before = &rest[..start];
                let after = &rest[end..];
                let already_wrapped =
                    before.trim_end().ends_with('`') && after.trim_start().starts_with('`');
                let touches_backtick = before.ends_with('`') || after.starts_with('`');
                out.push_str(before);
                if already_wrapped || touches_backtick {
                    out.push_str(&rest[start..end]);
                } else {
                    out.push('`');
                    out.push_str(tgt);
                    out.push('`');
                }
                rest = after;
            }
            out.push_str(rest);
            cur = out;
        } else {
            let mut out = String::with_capacity(cur.len());
            let mut rest = cur.as_str();
            while let Some((start, end)) = find_glossary_match_range(rest, &rule.source) {
                out.push_str(&rest[..start]);
                let after = &rest[end..];
                if should_skip_parenthetical_glossary_replacement_ios(
                    &out,
                    after,
                    &rule.source,
                    tgt,
                    false,
                ) {
                    out.push_str(&rest[start..end]);
                } else {
                    out.push_str(tgt);
                }
                rest = after;
            }
            out.push_str(rest);
            cur = out;
        }
    }
    cur
}

fn unwrap_synthetic_dnt_quotes_ios(
    out: &mut String,
    source_lower: &str,
    rule: &IosGlossaryRule,
    target: &str,
) {
    let mut candidates = vec![target];
    let main = rule.source.trim();
    if !main.is_empty() && !main.eq_ignore_ascii_case(target) {
        candidates.push(main);
    }
    for (open_ch, close_ch) in [('`', '`'), ('‘', '’'), ('\'', '\''), ('“', '”'), ('"', '"')]
    {
        let already_in_src = candidates
            .iter()
            .any(|c| source_lower.contains(&format!("{open_ch}{}{close_ch}", c.to_lowercase())));
        if already_in_src {
            continue;
        }
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(open) = rest.find(open_ch) {
            rebuilt.push_str(&rest[..open]);
            let after_open = &rest[open + open_ch.len_utf8()..];
            if let Some(close) = after_open.find(close_ch) {
                let inner = after_open[..close].trim();
                if candidates.iter().any(|c| inner.eq_ignore_ascii_case(c)) {
                    rebuilt.push_str(target);
                    rest = &after_open[close + close_ch.len_utf8()..];
                    continue;
                }
            }
            rebuilt.push(open_ch);
            rest = after_open;
        }
        rebuilt.push_str(rest);
        *out = rebuilt;
    }
}

fn infer_korean_particle_batchim_for_term(term: &str) -> Option<bool> {
    let cleaned = term.trim_end_matches([
        '》', '』', '」', '〉', '】', '”', '’', '"', '\'', ')', ']', '`',
    ]);
    let last_ch = cleaned.chars().last()?;
    if ('가'..='힣').contains(&last_ch) {
        return Some(has_korean_final_consonant(last_ch));
    }
    let lower = cleaned.to_ascii_lowercase();
    if [
        "ware", "core", "node", "code", "mode", "api", "cli", "ui", "ux", "cpu", "gpu", "uri",
        "os", "js", "ts", "css", "https", "tls", "dns", "saas", "k8s",
    ]
    .iter()
    .any(|suf| lower.ends_with(suf))
        || (matches!(last_ch, 'a' | 'i' | 'o' | 'u' | 'A' | 'I' | 'O' | 'U')
            && cleaned.chars().any(|c| c.is_ascii_alphabetic()))
    {
        return Some(false);
    }
    if [
        "sql", "html", "xml", "yaml", "toml", "url", "ssl", "ttl", "acl", "wsl",
    ]
    .iter()
    .any(|suf| lower.ends_with(suf))
    {
        return Some(true);
    }
    None
}

fn fix_korean_particle_after_term(text: &str, term: &str) -> String {
    let trimmed_term = term.trim();
    if trimmed_term.is_empty() || !text.contains(trimmed_term) {
        return text.to_string();
    }
    let has_batchim = match infer_korean_particle_batchim_for_term(trimmed_term) {
        Some(v) => v,
        None => return text.to_string(),
    };
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(pos) = rest.find(trimmed_term) {
        let after_term_idx = pos + trimmed_term.len();
        out.push_str(&rest[..after_term_idx]);
        let mut rem = &rest[after_term_idx..];
        while let Some(ch) = rem.chars().next() {
            if matches!(
                ch,
                '》' | '』' | '」' | '〉' | '】' | '”' | '’' | '"' | '\'' | ')' | ']'
            ) {
                out.push(ch);
                rem = &rem[ch.len_utf8()..];
            } else {
                break;
            }
        }
        if let Some(particle) = rem.chars().next() {
            let after_particle = &rem[particle.len_utf8()..];
            let next_is_sep = after_particle.is_empty()
                || after_particle.starts_with(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']')
                });
            if next_is_sep {
                let fixed = match particle {
                    '는' | '은' => Some(if has_batchim { '은' } else { '는' }),
                    '가' | '이' => Some(if has_batchim { '이' } else { '가' }),
                    '를' | '을' => Some(if has_batchim { '을' } else { '를' }),
                    '와' | '과' => Some(if has_batchim { '과' } else { '와' }),
                    _ => None,
                };
                if let Some(replacement) = fixed {
                    out.push(replacement);
                    rest = after_particle;
                    continue;
                }
            }
        }
        rest = rem;
    }
    out.push_str(rest);
    out
}

fn glossary_rule_appears_in_output_ios(out: &str, rule: &IosGlossaryRule, tgt: &str) -> bool {
    if find_glossary_match_range(out, tgt).is_some() {
        return true;
    }
    let main = rule.source.trim();
    !main.is_empty() && find_glossary_match_range(out, main).is_some()
}

fn recover_corrupted_single_synthetic_dnt_backtick_ios(
    source_text: &str,
    out: &mut String,
    rules: &[&IosGlossaryRule],
) {
    if source_text.contains('`') || out.matches('`').count() != 2 {
        return;
    }
    let mut missing_dnt_targets: Vec<&str> = Vec::new();
    for &rule in rules {
        let tgt = rule.target.trim();
        if !tgt.is_empty()
            && rule.do_not_translate
            && !glossary_rule_appears_in_output_ios(out, rule, tgt)
        {
            missing_dnt_targets.push(tgt);
        }
    }
    if missing_dnt_targets.len() != 1 {
        return;
    }
    let start = match out.find('`') {
        Some(i) => i,
        None => return,
    };
    let rel_end = match out[start + 1..].find('`') {
        Some(i) => i,
        None => return,
    };
    let end = start + 1 + rel_end;
    let inner = out[start + 1..end].trim();
    if !inner.is_empty() && inner.chars().count() <= 48 && !inner.contains('\n') {
        out.replace_range(start..=end, missing_dnt_targets[0]);
    }
}

fn has_missing_dnt_glossary_term_ios(out: &str, seg_glossary: &[&IosGlossaryRule]) -> bool {
    if seg_glossary.is_empty() {
        return false;
    }
    seg_glossary.iter().any(|rule| {
        let tgt = rule.target.trim();
        !tgt.is_empty() && rule.do_not_translate && find_glossary_match_range(out, tgt).is_none()
    })
}

fn apply_ios_glossary_post_enforce(
    source_text: &str,
    out: &mut String,
    rules: &[&IosGlossaryRule],
) {
    if rules.is_empty() || out.trim().is_empty() {
        return;
    }
    let source_lower = source_text.to_lowercase();
    for rule in rules {
        let tgt = rule.target.trim();
        if tgt.is_empty() {
            continue;
        }
        if rule.do_not_translate {
            unwrap_synthetic_dnt_quotes_ios(out, &source_lower, rule, tgt);
        }
        let mut replaced = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some((start, end)) = find_glossary_match_range(rest, &rule.source) {
            replaced.push_str(&rest[..start]);
            let after = &rest[end..];
            if (&rest[start..end] == tgt || rest[start..].starts_with(tgt))
                || should_skip_parenthetical_glossary_replacement_ios(
                    &replaced,
                    after,
                    &rule.source,
                    tgt,
                    true,
                )
            {
                replaced.push_str(&rest[start..end]);
            } else {
                replaced.push_str(tgt);
            }
            rest = after;
        }
        replaced.push_str(rest);
        *out = fix_korean_particle_after_term(&replaced, tgt);
    }
    recover_corrupted_single_synthetic_dnt_backtick_ios(source_text, out, rules);
    for rule in rules {
        let tgt = rule.target.trim();
        if !tgt.is_empty() {
            *out = fix_korean_particle_after_term(out, tgt);
        }
    }
}

#[allow(dead_code)]
fn build_prompt_ext(
    model: &LlamaModel,
    source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    glossary_hint: &str,
    omit_marker_clause: bool,
) -> (String, bool) {
    build_prompt_ext_with_history(
        model,
        source,
        norm_target,
        style,
        page_title,
        glossary_hint,
        omit_marker_clause,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn build_prompt_ext_with_history(
    model: &LlamaModel,
    source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    glossary_hint: &str,
    omit_marker_clause: bool,
    history_pairs: &[(String, String)],
) -> (String, bool) {
    let tmpl_raw = model
        .meta_val_str("tokenizer.chat_template")
        .unwrap_or_default();
    let uses_hy_template =
        tmpl_raw.is_empty() || tmpl_raw.contains("hy_User") || tmpl_raw.contains("hy_Assistant");

    let is_dialogue = is_dialogue_segment(source);
    let style_clause = hy_mt2_style_tag(style, source, is_dialogue)
        .map(|tag| format!(" Style: [{tag}]."))
        .unwrap_or_default();
    let is_zh_pair =
        matches!(norm_target, "Chinese" | "Traditional Chinese") || source_is_chinese(source);
    let use_zh_template = is_zh_pair && style_clause.is_empty();

    let mut sections: Vec<String> = Vec::new();
    if !glossary_hint.trim().is_empty() {
        let mut lines = Vec::new();
        lines.push(if use_zh_template {
            "参考下面的翻译：".to_string()
        } else {
            "Reference the following translations:".to_string()
        });
        for raw_line in glossary_hint.lines().take(12) {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((src, tgt)) = trimmed.split_once("->") {
                let s = src.trim();
                let mut t = tgt.trim();
                if let Some(pos) = t.find("(do NOT translate") {
                    t = t[..pos].trim();
                }
                if use_zh_template {
                    lines.push(format!("{s} 翻译成 {t}"));
                } else {
                    lines.push(format!("\"{s}\" translates to \"{t}\""));
                }
            } else {
                lines.push(trimmed.to_string());
            }
        }
        sections.push(lines.join("\n"));
    }

    let clean_topic = page_title
        .and_then(sanitize_page_title_context)
        .filter(|t| {
            !is_dialogue
                && source.chars().count() >= 8
                && !source
                    .to_ascii_lowercase()
                    .contains(&t.to_ascii_lowercase())
        });
    let mut bg_blocks: Vec<String> = Vec::new();
    if let Some(topic) = clean_topic {
        if use_zh_template {
            bg_blocks.push(format!(
                "主题：{topic}（仅作背景参考，切勿用标题词替换原文词汇）"
            ));
        } else {
            bg_blocks.push(format!(
                "Topic: {topic} (genre/context hint only — do NOT replace source words with title words)"
            ));
        }
    }
    if !history_pairs.is_empty() && source.trim().chars().count() > 14 {
        let mut total_tokens = 0usize;
        let mut pair_lines = Vec::new();
        for (prev_src, prev_tgt) in history_pairs.iter().rev().take(2) {
            let s_trim = prev_src.trim().replace('\n', " ");
            let t_trim = prev_tgt.trim().replace('\n', " ");
            if s_trim.is_empty()
                || t_trim.is_empty()
                || s_trim.chars().count() > 160
                || t_trim.chars().count() > 200
            {
                continue;
            }
            let line = format!("{s_trim} -> {t_trim}");
            let line_tokens = estimate_approx_tokens(&line);
            if !pair_lines.is_empty() && total_tokens + line_tokens > 120 {
                break;
            }
            total_tokens += line_tokens;
            pair_lines.push(line);
        }
        pair_lines.reverse();
        bg_blocks.extend(pair_lines);
    }
    let has_bg = !bg_blocks.is_empty();
    if has_bg {
        sections.push(format!(
            "{}\n{}",
            if use_zh_template {
                "[背景信息]"
            } else {
                "[Background Information]"
            },
            bg_blocks.join("\n")
        ));
    }

    let has_markers = !omit_marker_clause && source.contains("[[") && source.contains("]]");
    let has_link_markers = has_markers && source.contains('|');
    let has_img_markers = !omit_marker_clause && source.contains("[[img");

    if use_zh_template {
        let zh_lang = hy_mt2_zh_language_name(norm_target);
        let marker_clause_zh = if has_link_markers && has_img_markers {
            "，原样保留 [[0|...]] 和 [[img0]] 标记"
        } else if has_link_markers {
            "，原样保留 [[0|...]] 标记"
        } else if has_img_markers {
            "，原样保留 [[img0]] 标记"
        } else if has_markers {
            "，原样保留 [[0|...]] 标记"
        } else {
            ""
        };
        if has_bg {
            sections.push(format!(
                "请参考上面提供的背景信息，将以下文本翻译为{zh_lang}{marker_clause_zh}，注意只需要输出翻译后的结果，不要额外解释：\n\n[原文]\n{source}"
            ));
        } else {
            sections.push(format!(
                "将以下文本翻译为{zh_lang}{marker_clause_zh}，注意只需要输出翻译后的结果，不要额外解释：\n\n{source}"
            ));
        }
    } else {
        let marker_clause = if has_link_markers && has_img_markers {
            ", preserving [[0|...]] and [[img0]] markers intact"
        } else if has_link_markers {
            ", preserving [[0|...]] markers intact"
        } else if has_img_markers {
            ", preserving [[img0]] markers intact"
        } else if has_markers {
            ", preserving [[0|...]] markers intact"
        } else {
            ""
        };
        if has_bg {
            sections.push(format!(
                "Translate the following segment into {norm_target}{marker_clause}, considering the background information, without additional explanation.{style_clause}\n\n[Source Text]\n{source}"
            ));
        } else {
            sections.push(format!(
                "Translate the following segment into {norm_target}{marker_clause}, without additional explanation.{style_clause}\n\n{source}"
            ));
        }
    }

    let user_prompt = sections.join("\n\n");
    if uses_hy_template {
        return (
            format!("<｜hy_begin▁of▁sentence｜><｜hy_User｜>{user_prompt}<｜hy_Assistant｜>"),
            true,
        );
    }
    if let Ok(tmpl) = model.chat_template(None) {
        if let Ok(msg) = LlamaChatMessage::new("user".to_string(), user_prompt.clone()) {
            if let Ok(rendered) = model.apply_chat_template(&tmpl, &[msg], true) {
                if !rendered.trim().is_empty() {
                    return (rendered, false);
                }
            }
        }
    }
    (
        format!("<｜hy_begin▁of▁sentence｜><｜hy_User｜>{user_prompt}<｜hy_Assistant｜>"),
        true,
    )
}

const IOS_PROMPT_VERSION: &str = "fluo-ios-v15";

fn sha256_hex_ios(input: &str) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = input.as_bytes().to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

fn detect_source_lang_tag(text: &str) -> &'static str {
    let mut has_kana = false;
    let mut has_hangul = false;
    let mut has_hanzi = false;
    let mut has_cyrillic = false;
    let mut has_arabic = false;
    let mut has_latin = false;
    for ch in text.chars() {
        match ch {
            '\u{3040}'..='\u{30FF}' | '\u{FF66}'..='\u{FF9F}' => has_kana = true,
            '\u{AC00}'..='\u{D7A3}' | '\u{3131}'..='\u{318E}' => has_hangul = true,
            '\u{4E00}'..='\u{9FFF}' | '\u{3400}'..='\u{4DBF}' => has_hanzi = true,
            '\u{0400}'..='\u{04FF}' => has_cyrillic = true,
            '\u{0600}'..='\u{06FF}' => has_arabic = true,
            'a'..='z' | 'A'..='Z' => has_latin = true,
            _ => {}
        }
    }
    if has_kana {
        "ja"
    } else if has_hangul {
        "ko"
    } else if has_hanzi {
        "zh"
    } else if has_cyrillic {
        "ru"
    } else if has_arabic {
        "ar"
    } else if has_latin {
        "en"
    } else {
        "auto"
    }
}

#[allow(clippy::too_many_arguments)]
fn build_ios_cache_key(
    source: &str,
    model_id: &str,
    runtime_id: &str,
    prompt_version: &str,
    source_lang: &str,
    target_lang: &str,
    style: &str,
    glossary_hash: &str,
) -> String {
    let source_hash = sha256_hex_ios(source.trim());
    let joined = [
        "ckv2",
        source_hash.as_str(),
        runtime_id.trim(),
        model_id.trim(),
        prompt_version.trim(),
        source_lang.trim(),
        target_lang.trim(),
        style.trim(),
        glossary_hash.trim(),
    ]
    .join("\u{1f}");
    sha256_hex_ios(&joined)
}

fn estimate_approx_tokens(s: &str) -> usize {
    let mut cjk = 0usize;
    let mut ascii_bytes = 0usize;
    for ch in s.chars() {
        if ('\u{3040}'..='\u{30FF}').contains(&ch)
            || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            || ('\u{AC00}'..='\u{D7A3}').contains(&ch)
        {
            cjk += 1;
        } else if ch.is_ascii() && !ch.is_ascii_whitespace() {
            ascii_bytes += 1;
        }
    }
    let cjk_toks = ((cjk as f32) * 1.2).ceil() as usize;
    let ascii_toks = ((ascii_bytes as f32) / 3.5).ceil() as usize;
    cjk_toks + ascii_toks
}

fn count_non_empty_lines(s: &str) -> usize {
    s.lines().filter(|l| !l.trim().is_empty()).count()
}

fn extract_inline_marker_ids(s: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find("[[") {
        let after = &rest[open + 2..];
        let Some(close) = after.find("]]") else {
            break;
        };
        let inner = &after[..close];
        if inner.starts_with("img")
            && inner.len() > 3
            && inner[3..].chars().all(|c| c.is_ascii_digit())
        {
            ids.push(inner.to_string());
        } else if let Some((id_part, _)) = inner.split_once('|') {
            let id_t = id_part.trim();
            if !id_t.is_empty() && id_t.chars().all(|c| c.is_ascii_digit()) {
                ids.push(id_t.to_string());
            }
        }
        rest = &after[close + 2..];
    }
    ids
}

#[derive(Debug, Clone, PartialEq)]
struct OutputPollutionReport {
    meta_leaked: bool,
    markers_corrupted: bool,
    excess_ja_cjk_residue: bool,
    ja_cjk_residue_ratio: f32,
    line_count_mismatch: bool,
}

impl OutputPollutionReport {
    fn needs_retry(&self) -> bool {
        self.meta_leaked
            || self.markers_corrupted
            || self.excess_ja_cjk_residue
            || self.line_count_mismatch
    }
}

fn inspect_translation_pollution(
    family: ModelFamily,
    source_text: &str,
    raw_output: &str,
    cleaned_output: &str,
    norm_target: &str,
    dnt_terms: &[&str],
) -> OutputPollutionReport {
    let lower_raw = raw_output.to_ascii_lowercase();
    let lower_src = source_text.to_ascii_lowercase();
    let meta_markers = [
        "[background information]",
        "[source text]",
        "[출처 텍스트]",
        "[원문 텍스트]",
        "[배경 정보]",
        "<context>",
        "</context>",
        "<recent_context>",
        "translates to \"",
    ];
    let mut meta_leaked = meta_markers
        .iter()
        .any(|m| lower_raw.contains(m) && !lower_src.contains(m));
    if !meta_leaked && !source_text.contains("->") && cleaned_output.contains("->") {
        meta_leaked = cleaned_output.lines().any(|l| l.contains(" -> "));
    }

    let src_markers = extract_inline_marker_ids(source_text);
    let out_markers = extract_inline_marker_ids(cleaned_output);
    let markers_corrupted = src_markers.iter().any(|id| !out_markers.contains(id));

    let src_has_kana = source_text
        .chars()
        .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c));
    let src_has_hanzi = source_text
        .chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c));
    let mut excess_ja_cjk_residue = false;
    let mut ja_cjk_residue_ratio = 0.0f32;
    if norm_target == "Korean" && (src_has_kana || src_has_hanzi) {
        let mut scrubbed = unwrap_inline_markers_for_shortcut(cleaned_output);
        for term in dnt_terms {
            let t = term.trim();
            if !t.is_empty() {
                scrubbed = scrubbed.replace(t, "");
            }
        }
        let mut kana = 0usize;
        let mut hanzi = 0usize;
        let mut total_letters = 0usize;
        for ch in scrubbed.chars() {
            if ('\u{3040}'..='\u{30FF}').contains(&ch) {
                kana += 1;
                total_letters += 1;
            } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            {
                hanzi += 1;
                total_letters += 1;
            } else if ('\u{AC00}'..='\u{D7A3}').contains(&ch)
                || ('\u{3131}'..='\u{318E}').contains(&ch)
                || ch.is_ascii_alphabetic()
            {
                total_letters += 1;
            }
        }
        if total_letters > 0 {
            ja_cjk_residue_ratio = ((kana + hanzi) as f32) / (total_letters as f32);
            if total_letters >= 4
                && (ja_cjk_residue_ratio >= 0.15
                    || (src_has_kana && kana >= 2 && ja_cjk_residue_ratio >= 0.10))
            {
                excess_ja_cjk_residue = true;
            }
        }
    }

    let src_lines = count_non_empty_lines(source_text);
    let out_lines = count_non_empty_lines(cleaned_output);
    let line_count_mismatch = family == ModelFamily::HyMt3
        && ((src_lines >= 2 && out_lines != src_lines) || (src_lines == 1 && out_lines >= 2));

    OutputPollutionReport {
        meta_leaked,
        markers_corrupted,
        excess_ja_cjk_residue,
        ja_cjk_residue_ratio,
        line_count_mismatch,
    }
}

fn family_sampling_defaults(family: ModelFamily) -> (f32, f32, i32, f32) {
    match family {
        ModelFamily::Gemma4 => (0.15, 0.90, 40, 1.05),
        ModelFamily::Qwen35 => (0.20, 0.85, 20, 1.05),
        ModelFamily::HyMt3 => (0.10, 0.85, 20, 1.05),
        ModelFamily::HyMt2 => (0.00, 0.80, 20, 1.01),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_pure_family_prompts(
    family: ModelFamily,
    source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    glossary_rules: &[&IosGlossaryRule],
    history_pairs: &[(String, String)],
    omit_marker_clause: bool,
) -> (String, String, String, bool) {
    let is_dialogue = is_dialogue_segment(source);
    let style_clause = hy_mt2_style_tag(style, source, is_dialogue)
        .map(|tag| format!(" Style: [{tag}]."))
        .unwrap_or_default();
    let has_markers = !omit_marker_clause && source.contains("[[") && source.contains("]]");
    let has_link_markers = has_markers && source.contains('|');
    let has_img_markers = !omit_marker_clause && source.contains("[[img");
    let marker_clause = if has_link_markers && has_img_markers {
        ", preserving [[0|...]] and [[img0]] markers verbatim"
    } else if has_link_markers {
        ", preserving [[0|...]] markers verbatim"
    } else if has_img_markers {
        ", preserving [[img0]] markers verbatim"
    } else if has_markers {
        ", preserving [[0|...]] markers verbatim"
    } else {
        ""
    };
    let clean_topic = page_title
        .and_then(sanitize_page_title_context)
        .filter(|t| {
            !is_dialogue
                && source.chars().count() >= 8
                && !source
                    .to_ascii_lowercase()
                    .contains(&t.to_ascii_lowercase())
        });

    let mut capped_history = Vec::new();
    if !history_pairs.is_empty() && source.trim().chars().count() > 14 {
        let mut total_tokens = 0usize;
        for (prev_src, prev_tgt) in history_pairs.iter().rev().take(2) {
            let s_trim = prev_src.trim().replace('\n', " ");
            let t_trim = prev_tgt.trim().replace('\n', " ");
            if s_trim.is_empty()
                || t_trim.is_empty()
                || s_trim.chars().count() > 160
                || t_trim.chars().count() > 200
            {
                continue;
            }
            let line = format!("{s_trim} -> {t_trim}");
            let line_tokens = estimate_approx_tokens(&line);
            if !capped_history.is_empty() && total_tokens + line_tokens > 120 {
                break;
            }
            total_tokens += line_tokens;
            capped_history.push(line);
        }
        capped_history.reverse();
    }

    match family {
        ModelFamily::Qwen35 => {
            let sys = format!(
                "You are a professional translator. Output ONLY the translated text into {norm_target} with no explanations, notes, XML tags, or thinking. Preserve every [[n|...]] and [[imgN]] marker verbatim. Follow all glossary rules and do NOT translate protected terms.{style_clause}"
            );
            let mut ctx_parts = Vec::new();
            if let Some(topic) = clean_topic {
                ctx_parts.push(format!(
                    "<topic note=\"genre/background hint only; do NOT replace source words with title words\">{topic}</topic>"
                ));
            }
            if !glossary_rules.is_empty() {
                let mut g_lines = Vec::new();
                for r in glossary_rules.iter().take(12) {
                    let t = if r.do_not_translate {
                        r.source.as_str()
                    } else {
                        r.target.as_str()
                    };
                    g_lines.push(format!("{} => {}", r.source, t));
                }
                ctx_parts.push(format!("<glossary>\n{}\n</glossary>", g_lines.join("\n")));
            }
            if !capped_history.is_empty() {
                ctx_parts.push(format!(
                    "<recent_context>\n{}\n</recent_context>",
                    capped_history.join("\n")
                ));
            }
            let ctx_block = if ctx_parts.is_empty() {
                String::new()
            } else {
                format!("<context>\n{}\n</context>\n\n", ctx_parts.join("\n"))
            };
            let user = format!(
                "{ctx_block}<source>\n{source}\n</source>\n\nTranslate ONLY the text inside <source>...</source> into {norm_target}{marker_clause}.{style_clause} Never output <context>, <source>, XML tags, explanations, or thinking."
            );
            let raw = format!(
                "<|im_start|>system\n{sys}<|im_end|>\n<|im_start|>user\n{user}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n"
            );
            (sys, user, raw, false)
        }
        ModelFamily::Gemma4 => {
            let sys = format!(
                "You are a professional translator into {norm_target}. Rules: (1) Output ONLY the translated text—no thinking, notes, explanations, or wrapping quotes. (2) Keep dialogue speech register (polite vs. casual / 존댓말·반말) consistent for each speaker. (3) Keep character names and proper nouns consistent across the page, obey glossary/do-NOT-translate terms, and preserve every [[n|...]] and [[imgN]] marker verbatim.{style_clause}"
            );
            let mut sections = Vec::new();
            if !glossary_rules.is_empty() {
                let mut lines = vec!["Reference the following translations:".to_string()];
                for r in glossary_rules.iter().take(12) {
                    if r.do_not_translate {
                        lines.push(format!("\"{}\" (do NOT translate)", r.source));
                    } else {
                        lines.push(format!("\"{}\" translates to \"{}\"", r.source, r.target));
                    }
                }
                sections.push(lines.join("\n"));
            }
            let mut bg = Vec::new();
            if let Some(topic) = clean_topic {
                bg.push(format!(
                    "Topic: {topic} (genre/context hint only — do NOT replace source words with title words)"
                ));
            }
            bg.extend(capped_history);
            if !bg.is_empty() {
                sections.push(format!("[Background Information]\n{}", bg.join("\n")));
            }
            if sections.is_empty() {
                sections.push(format!(
                    "Translate the following segment into {norm_target}{marker_clause}, without additional explanation.{style_clause}\n\n{source}"
                ));
            } else {
                sections.push(format!(
                    "Translate the following segment into {norm_target}{marker_clause}, considering the background information, without additional explanation.{style_clause}\n\n[Source Text]\n{source}"
                ));
            }
            let user = sections.join("\n\n");
            let raw =
                format!("<|turn>system\n{sys}<turn|>\n<|turn>user\n{user}<turn|>\n<|turn>model\n");
            (sys, user, raw, true)
        }
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => {
            let mut sections = Vec::new();
            if !glossary_rules.is_empty() {
                let mut lines = vec!["Reference the following translations:".to_string()];
                for r in glossary_rules.iter().take(12) {
                    let t = if r.do_not_translate {
                        r.source.as_str()
                    } else {
                        r.target.as_str()
                    };
                    lines.push(format!("\"{}\" translates to \"{}\"", r.source, t));
                }
                sections.push(lines.join("\n"));
            }
            let mut bg = Vec::new();
            if let Some(topic) = clean_topic {
                bg.push(format!(
                    "Topic: {topic} (genre/context hint only — do NOT replace source words with title words)"
                ));
            }
            bg.extend(capped_history);
            if !bg.is_empty() {
                sections.push(format!("[Background Information]\n{}", bg.join("\n")));
            }
            sections.push(format!(
                "Translate the following segment into {norm_target}{marker_clause}, without additional explanation.{style_clause}\n\n[Source Text]\n{source}"
            ));
            let user = sections.join("\n\n");
            let raw = format!("<｜hy_begin▁of▁sentence｜><｜hy_User｜>{user}<｜hy_Assistant｜>");
            (String::new(), user, raw, false)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_prompt_for_family_with_history(
    model: &LlamaModel,
    family: ModelFamily,
    source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    glossary_hint: &str,
    omit_marker_clause: bool,
    history_pairs: &[(String, String)],
) -> (String, bool) {
    match family {
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => {
            let (hy_or_rendered, uses_hy_template) = build_prompt_ext_with_history(
                model,
                source,
                norm_target,
                style,
                page_title,
                glossary_hint,
                omit_marker_clause,
                history_pairs,
            );
            (hy_or_rendered, !uses_hy_template)
        }
        ModelFamily::Qwen35 | ModelFamily::Gemma4 => {
            let (_, rules) = parse_ios_glossary_hint(glossary_hint);
            let rule_refs: Vec<&IosGlossaryRule> = rules.iter().collect();
            let (_, _, raw, add_bos) = build_pure_family_prompts(
                family,
                source,
                norm_target,
                style,
                page_title,
                &rule_refs,
                history_pairs,
                omit_marker_clause,
            );
            (raw, add_bos)
        }
    }
}

#[inline]
#[allow(dead_code)]
fn has_stop_marker(output: &str) -> bool {
    output.contains("<｜hy_place▁holder▁no▁2｜>")
        || output.contains("<｜hy_EOT｜>")
        || output.contains("<｜hy_User｜>")
        || output.contains("<|im_end|>")
        || output.contains("<|endoftext|>")
        || output.contains("<|im_start|>")
        || output.contains("<turn|>")
        || output.contains("<|turn>")
        || output.contains("<end_of_turn>")
        || output.contains("<start_of_turn>")
        || output.contains("[|endofturn|]")
        || output.contains("<|eot_id|>")
}

#[inline]
fn has_stop_marker_for_family(family: ModelFamily, output: &str) -> bool {
    match family {
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => {
            output.contains("<｜hy_place▁holder▁no▁2｜>")
                || output.contains("<｜hy_EOT｜>")
                || output.contains("<｜hy_User｜>")
        }
        ModelFamily::Qwen35 => {
            output.contains("<|im_end|>")
                || output.contains("<|endoftext|>")
                || output.contains("<|im_start|>")
        }
        ModelFamily::Gemma4 => {
            output.contains("<turn|>")
                || output.contains("<|turn>")
                || output.contains("<end_of_turn>")
                || output.contains("<start_of_turn>")
        }
    }
}

#[inline]
fn piece_might_complete_stop_marker(piece: &[u8]) -> bool {
    piece
        .iter()
        .any(|&b| matches!(b, b'<' | b'>' | b'[' | b']'))
}

struct RepetitionGuard {
    tokens: Vec<LlamaToken>,
    byte_starts: Vec<usize>,
}

impl RepetitionGuard {
    fn new() -> Self {
        Self {
            tokens: Vec::with_capacity(64),
            byte_starts: Vec::with_capacity(64),
        }
    }

    fn push_and_check(&mut self, token: LlamaToken, pre_append_byte_len: usize) -> Option<usize> {
        self.tokens.push(token);
        self.byte_starts.push(pre_append_byte_len);
        let n = self.tokens.len();

        if n >= 12 && self.tokens[n - 12..n].iter().all(|&t| t == token) {
            return Some(self.byte_starts[n - 11]);
        }

        for p in 2..=12usize {
            let reps = if p <= 3 { 4 } else { 3 };
            let span = p * reps;
            if n < span {
                continue;
            }
            let tail_start = n - span;
            let pat = &self.tokens[n - p..n];
            let mut matched = true;
            for r in 0..(reps - 1) {
                let slice = &self.tokens[tail_start + r * p..tail_start + (r + 1) * p];
                if slice != pat {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some(self.byte_starts[tail_start + p]);
            }
        }

        if self.tokens.len() > 128 {
            self.tokens.drain(..64);
            self.byte_starts.drain(..64);
        }
        None
    }
}

fn estimate_max_output_tokens_for_prompt(
    source_token_len: u32,
    _source_text: &str,
    _norm_target: &str,
    ctx_size: u32,
) -> u32 {
    let dynamic_cap = ((source_token_len as f64) * 2.4).ceil() as u32;
    dynamic_cap.clamp(48, ctx_size.saturating_sub(256).max(48))
}

fn strip_tagged_block(mut s: String, open_tag: &str, close_tag: &str) -> String {
    loop {
        let Some(start) = s.find(open_tag) else {
            break;
        };
        let content_start = start + open_tag.len();
        if let Some(rel_end) = s[content_start..].find(close_tag) {
            let end = content_start + rel_end + close_tag.len();
            s.replace_range(start..end, "");
        } else {
            s.truncate(start);
            break;
        }
    }
    if let Some(end_idx) = s.rfind(close_tag) {
        s = s[end_idx + close_tag.len()..].to_string();
    }
    s
}

fn clean_general_slm_output(source_text: &str, raw: &str) -> String {
    let mut s = raw.to_string();
    s = strip_tagged_block(s, "<think>", "</think>");
    s = strip_tagged_block(s, "<thought>", "</thought>");
    s = strip_tagged_block(s, "<|channel>thought", "<channel|>");
    if !source_text.contains("<context>") {
        s = strip_tagged_block(s, "<context>", "</context>");
    }
    if !source_text.contains("<source>") {
        s = s.replace("<source>", "").replace("</source>", "");
    }

    for stop in [
        "<|im_start|>",
        "<|turn>",
        "<start_of_turn>",
        "<|endoftext|>",
        "<｜hy_User｜>",
    ] {
        if let Some(pos) = s.find(stop) {
            s.truncate(pos);
        }
    }
    for tok in [
        "<|im_end|>",
        "<turn|>",
        "<end_of_turn>",
        "<｜hy_place▁holder▁no▁2｜>",
        "<｜hy_EOT｜>",
        "<｜hy_Assistant｜>",
        "<｜hy_begin▁of▁sentence｜>",
        "<｜hy_end▁of▁sentence｜>",
        "[|endofturn|]",
        "<|eot_id|>",
    ] {
        if s.contains(tok) {
            s = s.replace(tok, "");
        }
    }

    let src_has_arrow = source_text.contains("->");
    let src_lower_all = source_text.to_ascii_lowercase();
    let mut kept_lines = Vec::new();
    for line in s.lines() {
        let lt = line.trim();
        let ll = lt.to_ascii_lowercase();
        let is_leaked_meta = [
            "[background information]",
            "[source text]",
            "[출처 텍스트]",
            "[원문 텍스트]",
            "[배경 정보]",
        ]
        .iter()
        .any(|m| ll == *m && !src_lower_all.contains(m))
            || (ll.starts_with("topic:") && !src_lower_all.contains("topic:"))
            || (!src_has_arrow && lt.contains(" -> "));
        if is_leaked_meta {
            continue;
        }
        kept_lines.push(line);
    }
    let mut out = kept_lines.join("\n").trim().to_string();
    let src_trim = source_text.trim();
    let src_lower = src_trim.to_ascii_lowercase();
    let src_has_outer_quote = matches!(
        (src_trim.chars().next(), src_trim.chars().last()),
        (Some('"'), Some('"'))
            | (Some('\''), Some('\''))
            | (Some('“'), Some('”'))
            | (Some('「'), Some('」'))
            | (Some('『'), Some('』'))
    );

    for _ in 0..2 {
        let before = out.clone();
        if !src_trim.contains("```") && out.starts_with("```") {
            if let Some(after_open) = out.strip_prefix("```") {
                let body = if let Some(nl) = after_open.find('\n') {
                    &after_open[nl + 1..]
                } else {
                    after_open
                };
                let body = body.trim_end();
                let body = body.strip_suffix("```").unwrap_or(body);
                out = body.trim().to_string();
            }
        }

        for prefix in [
            "here is the translation:",
            "here's the translation:",
            "translated text:",
            "korean translation:",
            "english translation:",
            "japanese translation:",
            "chinese translation:",
            "translation:",
            "translated:",
            "번역 결과:",
            "번역문:",
            "번역:",
            "翻訳:",
            "訳文:",
            "译文:",
            "翻译:",
        ] {
            if src_lower.starts_with(prefix) {
                continue;
            }
            let lower_out = out.to_ascii_lowercase();
            if let Some(rest_start) = lower_out
                .starts_with(prefix)
                .then_some(prefix.len())
                .filter(|&len| out.is_char_boundary(len))
            {
                out = out[rest_start..].trim().to_string();
                break;
            }
        }

        if !src_has_outer_quote {
            for (open, close) in [
                ('"', '"'),
                ('\'', '\''),
                ('“', '”'),
                ('「', '」'),
                ('『', '』'),
            ] {
                if out.starts_with(open)
                    && out.ends_with(close)
                    && out.len() >= open.len_utf8() + close.len_utf8()
                {
                    let inner = &out[open.len_utf8()..out.len() - close.len_utf8()];
                    if !inner.contains(open) && !inner.contains(close) {
                        out = inner.trim().to_string();
                        break;
                    }
                }
            }
        }

        if out == before {
            break;
        }
    }

    out.trim().to_string()
}

fn clean_output_for_family(family: ModelFamily, source_text: &str, raw: &str) -> String {
    match family {
        ModelFamily::HyMt2 | ModelFamily::HyMt3 => {
            clean_translation_output_for_source(source_text, raw)
        }
        ModelFamily::Qwen35 | ModelFamily::Gemma4 => clean_general_slm_output(source_text, raw),
    }
}

#[allow(dead_code)]
fn clean_translation_output(raw: &str) -> String {
    clean_translation_output_for_source("", raw)
}

fn clean_translation_output_for_source(source_text: &str, raw: &str) -> String {
    let mut s = raw
        .replace("<｜hy_place▁holder▁no▁2｜>", "")
        .replace("<｜hy_EOT｜>", "")
        .replace("<｜hy_Assistant｜>", "")
        .replace("<｜hy_begin▁of▁sentence｜>", "")
        .replace("<｜hy_end▁of▁sentence｜>", "")
        .replace("<|im_end|>", "")
        .replace("<|eot_id|>", "")
        .replace("<end_of_turn>", "")
        .replace("[|endofturn|]", "");
    if let Some(end_think) = s.find("</think>") {
        s = s[end_think + "</think>".len()..].to_string();
    }
    for stop in ["<｜hy_User｜>", "<｜end▁of▁sentence｜>", "<|endoftext|>"] {
        if let Some(pos) = s.find(stop) {
            s = s[..pos].to_string();
        }
    }
    for marker in [
        "[출처 텍스트]",
        "[Source Text]",
        "[원문 텍스트]",
        "[원본 텍스트]",
        "[原文]",
        "[번역 결과]",
        "[번역문]",
        "[译文]",
    ] {
        if let Some(pos) = s.rfind(marker) {
            let after = s[pos + marker.len()..].trim();
            if !after.is_empty() {
                s = after.to_string();
                break;
            }
        }
    }
    let src_has_arrow = source_text.contains("->") || source_text.contains('→');
    let mut kept = Vec::new();
    let mut last_arrow_rhs: Option<String> = None;
    for line in s.lines() {
        let mut l = line.trim();
        let lower = l.to_ascii_lowercase();
        let is_dynamic_meta_header = l.starts_with('[')
            && l.ends_with(']')
            && !source_text.contains(l)
            && [
                "에 대한 설명]",
                "에 대한 번역]",
                "에 관한 설명]",
                "의 설명]",
                "의 번역]",
                "번역 결과]",
            ]
            .iter()
            .any(|suf| l.ends_with(suf));
        if is_dynamic_meta_header
            || lower.starts_with("style:")
            || lower.starts_with("note:")
            || lower.starts_with("topic:")
            || l.starts_with("主题：")
            || l.starts_with("主题:")
            || l.starts_with("主题为")
            || l.starts_with("主題為")
            || l.starts_with("主題：")
            || l.starts_with("主題:")
            || l.starts_with("トピック：")
            || l.starts_with("トピック:")
            || l.starts_with("背景信息：")
            || l.starts_with("背景信息:")
            || l.starts_with("背景資訊：")
            || l.starts_with("背景資訊:")
            || l.starts_with("背景情報：")
            || l.starts_with("背景情報:")
            || l.starts_with("주제:")
            || l.starts_with("주제：")
            || l == "[원본 텍스트]"
            || l == "[원문 텍스트]"
            || lower == "[source text]"
            || l.starts_with("원본 텍스트:")
            || lower.starts_with("translate the following segment")
            || lower.starts_with("output only")
            || lower.starts_with("reference the following translations")
            || lower.starts_with("mandatory glossary")
            || lower.starts_with("glossary (")
            || lower.contains("translates to \"")
            || l.starts_with("参考下面的翻译")
            || l.starts_with("다음 번역을 참고")
            || l.contains("으로 번역할 것")
            || l.contains("로 번역할 것")
            || l.contains("으로 번역 할 것")
            || l.contains("로 번역 할 것")
            || l.contains("으로 번역하십시오")
            || l.contains("로 번역하십시오")
            || l.contains("do not translate")
        {
            continue;
        }
        for header in [
            "[Source Text]",
            "[출처 텍스트]",
            "[원문 텍스트]",
            "[원본 텍스트]",
            "[원문]",
            "[原文]",
            "[Background Information]",
            "[배경 정보]",
            "배경 정보:",
            "배경 정보：",
            "[背景信息]",
            "背景信息：",
            "背景信息:",
            "[背景情報]",
            "[背景資訊]",
            "背景資訊：",
            "背景資訊:",
            "[参考情報]",
            "[參考資訊]",
            "[背景 정보]",
            "[배경信息]",
            "[Translation]",
            "[번역 결과]",
            "[번역문]",
            "[译文]",
            "[譯文]",
            "[訳文]",
            "[翻訳]",
            "Translation:",
            "Translate into Korean:",
            "Korean translation:",
            "English translation:",
            "Japanese translation:",
            "Chinese translation:",
            "译文：",
            "译文:",
            "譯文：",
            "譯文:",
            "翻譯結果：",
            "翻譯結果:",
            "翻訳結果：",
            "翻訳結果:",
            "翻訳：",
            "翻訳:",
            "翻译结果：",
            "翻译结果:",
            "日本語訳：",
            "日本語訳:",
            "日本語翻訳：",
            "日本語翻訳:",
        ] {
            if let Some(rest) = l.strip_prefix(header) {
                l = rest.trim();
            }
        }
        if l.is_empty() {
            continue;
        }
        if !src_has_arrow && (l.contains(" -> ") || l.contains(" → ")) {
            if let Some((_, rhs)) = l.rsplit_once(" -> ").or_else(|| l.rsplit_once(" → ")) {
                let rhs_clean = rhs.trim();
                if !rhs_clean.is_empty() && !rhs_clean.contains("[배경 정보]") {
                    last_arrow_rhs = Some(rhs_clean.to_string());
                }
            }
            continue;
        }
        kept.push(l.to_string());
    }
    if kept.is_empty() {
        if let Some(fallback_rhs) = last_arrow_rhs {
            fallback_rhs
        } else {
            s.trim().to_string()
        }
    } else {
        kept.join("\n").trim().to_string()
    }
}

fn strip_hallucinated_marker_urls(source_text: &str, out: &mut String) {
    if source_text.contains("http://") || source_text.contains("https://") {
        return;
    }
    if !out.contains("http://") && !out.contains("https://") {
        return;
    }
    for pat in ["](https://", "](http://", "]https://", "]http://"] {
        while let Some(pos) = out.find(pat) {
            let url_start = pos + 1;
            let rest = &out[url_start..];
            let starts_with_paren = rest.starts_with('(');
            let scan_from = if starts_with_paren { 1 } else { 0 };
            let rel_end = rest[scan_from..]
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            ')' | ']' | '」' | '』' | '"' | '\'' | '’' | '”' | '<' | '>'
                        )
                        || !c.is_ascii()
                })
                .map(|i| scan_from + i)
                .unwrap_or(rest.len());
            let mut remove_end = url_start + rel_end;
            if rest[rel_end..].starts_with(')') {
                if starts_with_paren {
                    remove_end += 1;
                } else {
                    let before = &out[..url_start];
                    let opens = before.matches('(').count();
                    let closes = before.matches(')').count();
                    if opens <= closes {
                        remove_end += 1;
                    }
                }
            }
            out.replace_range(url_start..remove_end, "");
        }
    }
}

fn is_literal_code_marker_inner(inner: &str) -> bool {
    let t = inner.trim();
    if t.is_empty() || t.contains(char::is_whitespace) {
        return false;
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '\\'))
    {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    t.contains('_')
        || t.contains("::")
        || t.starts_with("CVE-")
        || (t.starts_with('-')
            && t.chars()
                .nth(1)
                .map(|c| c.is_ascii_alphanumeric())
                .unwrap_or(false))
        || [
            ".exe", ".dll", ".cfg", ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".cpp",
            ".cc", ".c", ".h", ".hpp", ".json", ".toml", ".yaml", ".yml", ".md", ".sh", ".sql",
            ".css", ".html", ".swift", ".kt", ".java", ".wasm", ".gguf", ".txt",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn repair_inline_markers(source_text: &str, out: &mut String) {
    if !source_text.contains("[[") || !source_text.contains("]]") {
        return;
    }
    let mut expected_ids = Vec::new();
    let mut literal_codes: Vec<(usize, String)> = Vec::new();
    let mut scan = source_text;
    while let Some(start) = scan.find("[[") {
        let rest = &scan[start + 2..];
        if let Some(end) = find_matching_double_bracket_close(rest) {
            let inner = &rest[..end];
            if let Some((id_str, body)) = inner.split_once('|') {
                if let Ok(id) = id_str.trim().parse::<usize>() {
                    expected_ids.push(id);
                    if is_literal_code_marker_inner(body) {
                        literal_codes.push((id, body.trim().to_string()));
                    }
                }
            }
            scan = &rest[end + 2..];
        } else {
            break;
        }
    }
    if expected_ids.is_empty() {
        return;
    }

    for &id in &expected_ids {
        let prefix = format!("[[{id}|");
        let is_footnote_src =
            source_text.contains(&format!("[[{id}|[")) && source_text.contains("]]]");
        let mut search_from = 0usize;
        while let Some(rel_pos) = out[search_from..].find(&prefix) {
            let abs_start = search_from + rel_pos;
            let content_start = abs_start + prefix.len();
            let tail = &out[content_start..];
            let next_open = tail.find("[[").unwrap_or(tail.len());
            let slice = &tail[..next_open];
            if is_footnote_src && slice.starts_with('[') && !slice.contains("]]]") {
                if let Some(d_close) = slice.find("]]") {
                    let close_abs = content_start + d_close;
                    out.replace_range(close_abs..close_abs + 2, "]]]");
                    search_from = close_abs + 3;
                    continue;
                }
            }
            if let Some(d_close) = slice.find("]]") {
                search_from = content_start + d_close + 2;
                continue;
            }
            if let Some(s_close) = slice.find(']') {
                let inner_end = content_start + s_close;
                if out[inner_end..].starts_with("]()]") {
                    out.replace_range(inner_end..inner_end + 4, "]]");
                } else {
                    out.replace_range(inner_end..inner_end + 1, "]]");
                }
                search_from = inner_end + 2;
            } else if let Some((rel_pos, cjk_ch)) = slice.char_indices().find(|&(_, ch)| {
                (ch == '》' && !slice.contains('《')) || (ch == '】' && !slice.contains('【'))
            }) {
                let inner_end = content_start + rel_pos;
                out.replace_range(inner_end..inner_end + cjk_ch.len_utf8(), "]]");
                search_from = inner_end + 2;
            } else {
                break;
            }
        }
    }

    for &id in &expected_ids {
        if expected_ids.iter().filter(|&&x| x == id).count() != 1 {
            continue;
        }
        let prefix = format!("[[{id}|");
        let first = out.find(&prefix);
        let last = out.rfind(&prefix);
        if let (Some(f), Some(l)) = (first, last) {
            if f != l {
                if let Some(rel_end) = out[f + prefix.len()..].find("]]") {
                    let close_start = f + prefix.len() + rel_end;
                    out.replace_range(close_start..close_start + 2, "");
                    out.replace_range(f..f + prefix.len(), "");
                }
            }
        }
    }

    if !source_text.contains('(') && out.contains("]](") {
        *out = out.replace("]](", "]]");
    }
    if !source_text.contains('】') && out.contains("]]】") {
        *out = out.replace("]]】", "]]");
    }
    if !source_text.contains('》') && out.contains("]]》") {
        *out = out.replace("]]》", "]]");
    }

    if out.contains("[[") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(open) = rest.find("[[") {
            fixed.push_str(&rest[..open]);
            let after_open = &rest[open + 2..];
            if let Some(close) = find_matching_double_bracket_close(after_open) {
                let inner = &after_open[..close];
                if inner.contains('|') || inner.starts_with("img") {
                    fixed.push_str("[[");
                    fixed.push_str(inner);
                    fixed.push_str("]]");
                } else {
                    fixed.push_str(inner);
                }
                rest = &after_open[close + 2..];
            } else {
                fixed.push_str(&rest[open..]);
                rest = "";
                break;
            }
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    for (id, expected_inner) in &literal_codes {
        if expected_ids.iter().filter(|&&x| x == *id).count() != 1 {
            continue;
        }
        let prefix = format!("[[{id}|");
        let first = out.find(&prefix);
        let last = out.rfind(&prefix);
        if let (Some(pos), Some(last_pos)) = (first, last) {
            if pos == last_pos {
                let content_start = pos + prefix.len();
                if let Some(rel_end) = find_matching_double_bracket_close(&out[content_start..]) {
                    if &out[content_start..content_start + rel_end] != expected_inner {
                        out.replace_range(content_start..content_start + rel_end, expected_inner);
                    }
                }
            }
        }
    }
}

fn preserve_outer_dialogue_quotes_for_target(
    source_text: &str,
    norm_target: &str,
    translated: String,
) -> String {
    let src = source_text.trim();
    let out = translated.trim();
    if src.is_empty() || out.is_empty() {
        return translated;
    }
    let quote_pair = if norm_target == "Korean" {
        [
            ('「', '」', '“', '”'),
            ('『', '』', '‘', '’'),
            ('“', '”', '“', '”'),
            ('"', '"', '“', '”'),
        ]
    } else if norm_target == "Japanese" {
        [
            ('「', '」', '「', '」'),
            ('『', '』', '『', '』'),
            ('“', '”', '「', '」'),
            ('"', '"', '「', '」'),
        ]
    } else {
        [
            ('「', '」', '"', '"'),
            ('『', '』', '\'', '\''),
            ('“', '”', '"', '"'),
            ('"', '"', '"', '"'),
        ]
    }
    .into_iter()
    .find(|&(src_o, src_c, _, _)| src.starts_with(src_o) && src.ends_with(src_c));

    if let Some((_, _, dst_o, dst_c)) = quote_pair {
        if !out.starts_with(dst_o) && !out.ends_with(dst_c) {
            let inner = out
                .trim_start_matches(['「', '『', '“', '‘', '"', '\''])
                .trim_end_matches(['」', '』', '”', '’', '"', '\''])
                .trim();
            if !inner.is_empty() {
                return format!("{dst_o}{inner}{dst_c}");
            }
        }
    }
    translated
}

fn has_korean_final_consonant(c: char) -> bool {
    let code = c as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return false;
    }
    (code - 0xAC00) % 28 != 0
}

fn has_korean_ss_batchim(c: char) -> bool {
    let code = c as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return false;
    }
    (code - 0xAC00) % 28 == 20
}

fn skip_trailing_inline_citations(after: &str) -> &str {
    let mut rest = after;
    while rest.starts_with('[') && !rest.starts_with("[[") {
        let close_rel = match rest[1..].find(']') {
            Some(i) => i,
            None => break,
        };
        let inner = &rest[1..1 + close_rel];
        if inner.is_empty() || inner.len() > 40 || inner.contains(['\n', '[']) {
            break;
        }
        rest = &rest[1 + close_rel + 1..];
    }
    rest
}

fn is_korean_sentence_boundary(after: &str) -> bool {
    let tail = skip_trailing_inline_citations(after);
    tail.is_empty()
        || tail.starts_with([
            '.', '!', '?', '…', ';', ':', ',', ')', '(', '”', '’', '"', '\'', ' ', '\n',
        ])
}

fn is_korean_hada_adjective_stem(prefix: &str) -> bool {
    const HADA_ADJ_MULTI_STEMS: &[&str] = &[
        "불가능",
        "불충분",
        "불안전",
        "불안정",
        "불완전",
        "불가피",
        "불분명",
        "불확실",
        "불적절",
        "부적절",
        "부적합",
        "부정확",
        "불편",
        "불리",
        "필요",
        "가능",
        "중요",
        "강력",
        "복잡",
        "정확",
        "단순",
        "간단",
        "명확",
        "분명",
        "명백",
        "적절",
        "적합",
        "유효",
        "무효",
        "안전",
        "안정",
        "완벽",
        "완전",
        "충분",
        "부족",
        "유명",
        "다양",
        "동일",
        "유사",
        "비슷",
        "독특",
        "고유",
        "특이",
        "특별",
        "투명",
        "엄격",
        "심각",
        "위험",
        "치명",
        "유용",
        "편리",
        "훌륭",
        "탁월",
        "신속",
        "원활",
        "빈번",
        "활발",
        "풍부",
        "유리",
        "익숙",
        "친숙",
        "건강",
        "신선",
        "깨끗",
        "조용",
        "친절",
        "민감",
        "취약",
        "견고",
        "유연",
        "뚜렷",
        "정밀",
        "미세",
        "거대",
        "방대",
        "막대",
        "철저",
        "신중",
        "과도",
        "타당",
        "정당",
        "부당",
        "상당",
        "무관",
        "유관",
        "유한",
        "무한",
        "급격",
        "극심",
        "현저",
        "미미",
        "희박",
        "순수",
        "온화",
        "완만",
        "당연",
        "필연",
        "우연",
        "공정",
        "평등",
        "확실",
        "유력",
        "긴급",
        "중대",
        "평범",
        "비범",
        "생생",
        "밀접",
        "긴밀",
        "느슨",
        "단단",
        "튼튼",
        "용이",
        "난해",
        "진지",
        "성실",
        "솔직",
        "겸손",
        "오만",
        "교만",
        "냉정",
        "침착",
        "치밀",
        "영리",
        "총명",
        "현명",
        "미묘",
        "기묘",
        "이상",
        "희귀",
        "진귀",
        "귀중",
        "소중",
        "막중",
        "다행",
        "불행",
        "행복",
        "유익",
        "무익",
        "유해",
        "무해",
        "무난",
        "미흡",
        "비참",
        "처참",
        "곤란",
        "불안",
        "편안",
        "유쾌",
        "불쾌",
        "대담",
        "용감",
        "과감",
        "담대",
        "능숙",
        "미숙",
        "노련",
        "미안",
        "죄송",
        "안타",
        "다정",
        "친밀",
        "긴박",
        "위급",
        "급박",
        "간절",
        "절실",
        "선명",
        "희미",
        "은은",
        "잔잔",
        "고요",
        "적막",
        "막막",
        "갑갑",
        "답답",
        "섭섭",
        "서운",
        "순진",
        "완고",
        "명쾌",
        "상쾌",
        "불길",
        "심심",
        "따뜻",
        "서늘",
        "시원",
        "한산",
        "번잡",
        "생소",
        "불균형",
    ];
    let trimmed = prefix.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(stem_with_i) = trimmed.strip_suffix("기도") {
        if stem_with_i.ends_with('이') && !is_korean_ida_verb_stem_before_gido(stem_with_i) {
            return true;
        }
    }
    if HADA_ADJ_MULTI_STEMS
        .iter()
        .any(|stem| trimmed.ends_with(stem))
    {
        return true;
    }
    const HADA_ADJ_SINGLE_WORD_STEMS: &[&str] = &["강", "약", "흔", "귀", "진", "순", "뻔"];
    HADA_ADJ_SINGLE_WORD_STEMS.iter().any(|stem| {
        if let Some(before) = trimmed.strip_suffix(stem) {
            before.is_empty()
                || before
                    .chars()
                    .next_back()
                    .map(|c| !('\u{AC00}'..='\u{D7A3}').contains(&c))
                    .unwrap_or(true)
        } else {
            false
        }
    })
}

fn is_korean_ida_verb_stem_before_gido(stem_with_i: &str) -> bool {
    let trimmed = stem_with_i.trim_end();
    if !trimmed.ends_with('이') {
        return false;
    }
    const LONG_IDA_VERBS: &[&str] = &[
        "움직이",
        "기울이",
        "망설이",
        "속삭이",
        "반짝이",
        "출렁이",
        "깜빡이",
        "들먹이",
        "설레이",
        "덧붙이",
    ];
    if LONG_IDA_VERBS.iter().any(|stem| trimmed.ends_with(stem)) {
        return true;
    }
    const SHORT_IDA_VERBS: &[&str] = &[
        "보이", "쓰이", "모이", "줄이", "늘이", "높이", "죽이", "먹이", "속이", "녹이", "끓이",
        "붙이", "숙이", "섞이", "묶이", "꺾이", "쌓이", "놓이", "짜이", "트이", "끼이", "치이",
        "고이", "조이", "죄이", "데이", "베이", "패이", "메이", "매이",
    ];
    SHORT_IDA_VERBS.iter().any(|stem| {
        if let Some(before) = trimmed.strip_suffix(stem) {
            before.is_empty()
                || before
                    .chars()
                    .next_back()
                    .map_or(true, |c| !('\u{AC00}'..='\u{D7A3}').contains(&c))
                || (*stem == "보이" && before.ends_with(['돋', '선', '내', '엿']))
        } else {
            false
        }
    })
}

fn replace_korean_copula_imnida(text: &str) -> String {
    const CLOSING_QUOTES: [char; 15] = [
        '’', '”', '"', '\'', ')', '』', '」', '》', '】', '〉', '»', '`', '*', '_', '~',
    ];
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("입니다") {
        let prefix = &rest[..pos];
        let after = &rest[pos + "입니다".len()..];
        let is_sentence_boundary = is_korean_sentence_boundary(after);
        let trimmed_prefix = prefix.trim_end_matches(CLOSING_QUOTES);
        let mut prev_char = trimmed_prefix.chars().last();
        if prev_char == Some(']') {
            if let Some(inner_start) = trimmed_prefix.rfind('|') {
                let inner = trimmed_prefix[inner_start + 1..].trim_end_matches(']');
                prev_char = inner.trim_end_matches(CLOSING_QUOTES).chars().last();
            }
        }
        result.push_str(prefix);
        if is_sentence_boundary {
            if let Some(ch) = prev_char {
                if (0xAC00..=0xD7A3).contains(&(ch as u32)) {
                    let stem_before = trimmed_prefix.strip_suffix(ch).unwrap_or("");
                    let is_passive_ida_verb = (ch == '쓰'
                        && stem_before
                            .chars()
                            .next_back()
                            .map_or(true, |p| !('\u{AC00}'..='\u{D7A3}').contains(&p)))
                        || (matches!(ch, '보' | '모' | '트' | '짜' | '끼')
                            && (stem_before
                                .chars()
                                .next_back()
                                .map_or(true, |p| !('\u{AC00}'..='\u{D7A3}').contains(&p))
                                || (ch == '보'
                                    && stem_before.ends_with(['돋', '선', '내', '엿']))));
                    if ch == '아' && trimmed_prefix.ends_with("아") {
                        result.push_str("입니다");
                    } else if is_passive_ida_verb {
                        result.push_str("인다");
                    } else if has_korean_final_consonant(ch) {
                        result.push_str("이다");
                    } else {
                        result.push('다');
                    }
                } else if trimmed_prefix.ends_with("]]") {
                    result.push_str("이다");
                } else if ch.is_ascii_alphanumeric() {
                    if matches!(ch, '2' | '4' | '5' | '9') {
                        result.push('다');
                    } else {
                        result.push_str("이다");
                    }
                } else {
                    result.push_str("입니다");
                }
            } else if trimmed_prefix.ends_with("]]") {
                result.push_str("이다");
            } else {
                result.push_str("입니다");
            }
        } else {
            result.push_str("입니다");
        }
        rest = after;
    }
    result.push_str(rest);
    result
}

fn normalize_korean_narration_endings(out: &mut String) {
    // 1. Explicit irregular/adjective formal -> plain endings
    for (formal, plain) in [
        ("있지 않습니다", "있지 않다"),
        ("그렇지 않습니다", "그렇지 않다"),
        ("많지 않습니다", "많지 않다"),
        ("좋지 않습니다", "좋지 않다"),
        ("높지 않습니다", "높지 않다"),
        ("크지 않습니다", "크지 않다"),
        ("작지 않습니다", "작지 않다"),
        ("곳이죠", "곳이다"),
        ("뿐이죠", "뿐이다"),
        ("거죠", "거다"),
        ("거예요", "거다"),
        ("싶습니다", "싶다"),
        ("아닙니다", "아니다"),
        ("힘듭니다", "힘들다"),
        ("올바릅니다", "올바르다"),
        ("남다릅니다", "남다르다"),
        ("다릅니다", "다르다"),
        ("빠릅니다", "빠르다"),
        ("푸릅니다", "푸르다"),
        ("게으릅니다", "게으르다"),
        ("고릅니다", "고르다"),
        ("큽니다", "크다"),
        ("나쁩니다", "나쁘다"),
        ("바쁩니다", "바쁘다"),
        ("기쁩니다", "기쁘다"),
        ("슬픕니다", "슬프다"),
        ("아픕니다", "아프다"),
        ("예쁩니다", "예쁘다"),
        ("고픕니다", "고프다"),
        ("비쌉니다", "비싸다"),
        ("값쌉니다", "값싸다"),
        ("짭니다", "짜다"),
        ("깁니다", "길다"),
        ("멉니다", "멀다"),
        ("거칩니다", "거칠다"),
        ("드뭅니다", "드물다"),
        ("가늡니다", "가늘다"),
        ("둥굽니다", "둥글다"),
        ("서툽니다", "서툴다"),
        ("있습니다", "있다"),
        ("없습니다", "없다"),
        ("같습니다", "같다"),
        ("많습니다", "많다"),
        ("적습니다", "적다"),
        ("작습니다", "작다"),
        ("높습니다", "높다"),
        ("낮습니다", "낮다"),
        ("좋습니다", "좋다"),
        ("나쁩니다", "나쁘다"),
        ("그렇습니다", "그렇다"),
        ("이렇습니다", "이렇다"),
        ("저렇습니다", "저렇다"),
        ("어떻습니다", "어떻다"),
        ("스럽습니다", "스럽다"),
        ("어렵습니다", "어렵다"),
        ("쉽습니다", "쉽다"),
        ("새롭습니다", "새롭다"),
        ("자유롭습니다", "자유롭다"),
        ("이롭습니다", "이롭다"),
        ("해롭습니다", "해롭다"),
        ("흥미롭습니다", "흥미롭다"),
        ("신비롭습니다", "신비롭다"),
        ("슬기롭습니다", "슬기롭다"),
        ("평화롭습니다", "평화롭다"),
        ("풍요롭습니다", "풍요롭다"),
        ("경이롭습니다", "경이롭다"),
        ("외롭습니다", "외롭다"),
        ("괴롭습니다", "괴롭다"),
        ("아름답습니다", "아름답다"),
        ("가깝습니다", "가깝다"),
        ("반갑습니다", "반갑다"),
        ("무겁습니다", "무겁다"),
        ("가볍습니다", "가볍다"),
        ("두껍습니다", "두껍다"),
        ("얇습니다", "얇다"),
        ("넓습니다", "넓다"),
        ("좁습니다", "좁다"),
        ("짧습니다", "짧다"),
        ("깊습니다", "깊다"),
        ("굵습니다", "굵다"),
        ("밝습니다", "밝다"),
        ("맑습니다", "맑다"),
        ("춥습니다", "춥다"),
        ("덥습니다", "덥다"),
        ("뜨겁습니다", "뜨겁다"),
        ("차갑습니다", "차갑다"),
        ("어둡습니다", "어둡다"),
        ("부드럽습니다", "부드럽다"),
        ("두렵습니다", "두렵다"),
        ("부럽습니다", "부럽다"),
        ("그립습니다", "그립다"),
        ("귀엽습니다", "귀엽다"),
        ("고맙습니다", "고맙다"),
        ("고달픕니다", "고달프다"),
        ("슬픕니다", "슬프다"),
        ("기쁩니다", "기쁘다"),
        ("바쁩니다", "바쁘다"),
        ("아픕니다", "아프다"),
        (" 큽니다", " 크다"),
        ("됩니다", "된다"),
        ("잡습니다", "잡는다"),
        ("찾습니다", "찾는다"),
        ("얻습니다", "얻는다"),
        ("받습니다", "받는다"),
        ("읽습니다", "읽는다"),
        ("남습니다", "남는다"),
        ("먹습니다", "먹는다"),
        ("닫습니다", "닫는다"),
        ("막습니다", "막는다"),
        ("줄어듭니다", "줄어든다"),
        ("늘어납니다", "늘어난다"),
    ] {
        if out.contains(formal) {
            let mut search_from = 0usize;
            while let Some(rel) = out[search_from..].find(formal) {
                let abs = search_from + rel;
                let after = &out[abs + formal.len()..];
                let tail = skip_trailing_inline_citations(after);
                let cited = tail.len() < after.len();
                let boundary_ok = tail.is_empty()
                    || tail.starts_with(['.', '!', '…', ';', ':', ',', ')', '”', '’'])
                    || (!cited
                        && (after.starts_with(" (")
                            || after.starts_with(" —")
                            || after.starts_with(" –")));
                if boundary_ok {
                    out.replace_range(abs..abs + formal.len(), plain);
                    search_from = abs + plain.len();
                } else {
                    search_from = abs + formal.len();
                }
            }
        }
    }

    // 2. Context-aware `~하지 않습니다` -> `~하지 않다` (adj) vs `~하지 않는다` (verb)
    if out.contains("하지 않습니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("하지 않습니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "하지 않습니다".len()..];
            fixed.push_str(prefix);
            if is_korean_sentence_boundary(after) {
                if is_korean_hada_adjective_stem(prefix) {
                    fixed.push_str("하지 않다");
                } else {
                    fixed.push_str("하지 않는다");
                }
            } else {
                fixed.push_str("하지 않습니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 3. Remaining `~지 않습니다` (되지 않습니다 등)
    if out.contains("지 않습니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("지 않습니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "지 않습니다".len()..];
            fixed.push_str(prefix);
            if is_korean_sentence_boundary(after) {
                fixed.push_str("지 않는다");
            } else {
                fixed.push_str("지 않습니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 4. Context-aware `<stem>합니다` -> `<stem>하다` (adjective) vs `<stem>한다` (verb)
    if out.contains("합니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("합니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "합니다".len()..];
            fixed.push_str(prefix);
            if is_korean_sentence_boundary(after) {
                if is_korean_hada_adjective_stem(prefix) {
                    fixed.push_str("하다");
                } else {
                    fixed.push_str("한다");
                }
            } else {
                fixed.push_str("합니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 5. General Unicode Hangul past/future `ㅆ` batchim + `습니다` -> `<syllable>다`
    if out.contains("습니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("습니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "습니다".len()..];
            fixed.push_str(prefix);
            if is_korean_sentence_boundary(after)
                && prefix
                    .chars()
                    .last()
                    .map(has_korean_ss_batchim)
                    .unwrap_or(false)
            {
                fixed.push('다');
            } else {
                fixed.push_str("습니다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 6. General copula `<noun>입니다` -> `<noun>이다` / `<noun>다`
    if out.contains("입니다") {
        *out = replace_korean_copula_imnida(out);
    }

    // 7. General Unicode Hangul `<syllable with ㅂ batchim>니다` -> `<syllable with ㄴ batchim>다`
    if out.contains("니다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("니다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "니다".len()..];
            if is_korean_sentence_boundary(after) {
                if let Some(last_ch) = prefix.chars().last() {
                    let code = last_ch as u32;
                    let ip_has_hangul_stem = last_ch != '입'
                        || prefix[..prefix.len() - last_ch.len_utf8()]
                            .chars()
                            .last()
                            .map_or(false, |p| ('\u{AC00}'..='\u{D7A3}').contains(&p));
                    if last_ch != '습'
                        && ip_has_hangul_stem
                        && (0xAC00..=0xD7A3).contains(&code)
                        && (code - 0xAC00) % 28 == 17
                    {
                        let prefix_without_last = &prefix[..prefix.len() - last_ch.len_utf8()];
                        let replaced_syllable = char::from_u32(code - 17 + 4).unwrap_or(last_ch);
                        fixed.push_str(prefix_without_last);
                        fixed.push(replaced_syllable);
                        fixed.push('다');
                        rest = after;
                        continue;
                    }
                }
            }
            fixed.push_str(prefix);
            fixed.push_str("니다");
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 8. Fix common Korean adjective `-ㄴ다` conjugation errors (`필요한다` -> `필요하다`)
    for (bad_adj, good_adj) in [
        ("필요한다", "필요하다"),
        ("중요한다", "중요하다"),
        ("불가능한다", "불가능하다"),
        ("가능한다", "가능하다"),
        ("유명한다", "유명하다"),
        ("다양한다", "다양하다"),
        ("동일한다", "동일하다"),
        ("유사한다", "유사하다"),
        ("적합한다", "적합하다"),
        ("간단한다", "간단하다"),
        ("복잡한다", "복잡하다"),
        ("정확한다", "정확하다"),
        ("안전한다", "안전하다"),
        ("완벽한다", "완벽하다"),
        ("충분한다", "충분하다"),
        ("부족한다", "부족하다"),
        ("투명한다", "투명하다"),
        ("특별한다", "특별하다"),
        ("유용한다", "유용하다"),
        ("불균형한다", "불균형하다"),
        ("불완전한다", "불완전하다"),
        ("부적절한다", "부적절하다"),
        ("필요하지 않는다", "필요하지 않다"),
        ("가능하지 않는다", "가능하지 않다"),
        ("충분하지 않는다", "충분하지 않다"),
    ] {
        if out.contains(bad_adj) {
            *out = out.replace(bad_adj, good_adj);
        }
    }

    // 8b. Copula `<noun>이기도 한다` -> `<noun>이기도 하다` (excluding true `-이-` verb stems)
    if out.contains("이기도 한다") {
        let mut fixed = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = rest.find("이기도 한다") {
            let prefix = &rest[..pos];
            let after = &rest[pos + "이기도 한다".len()..];
            fixed.push_str(prefix);
            let stem_with_i = format!("{prefix}이");
            if is_korean_sentence_boundary(after)
                && !is_korean_ida_verb_stem_before_gido(&stem_with_i)
            {
                fixed.push_str("이기도 하다");
            } else {
                fixed.push_str("이기도 한다");
            }
            rest = after;
        }
        fixed.push_str(rest);
        *out = fixed;
    }

    // 8c. Fix unambiguous dictionary-lemma verb endings emitted in narration (`받아들이다.`, `[을/를] 줄이다.`).
    for verb_dict in ["받아들이다", "줄이다", "높이다"] {
        if out.contains(verb_dict) {
            let mut fixed = String::with_capacity(out.len());
            let mut rest = out.as_str();
            let repl = match verb_dict {
                "받아들이다" => "받아들인다",
                "줄이다" => "줄인다",
                _ => "높인다",
            };
            while let Some(pos) = rest.find(verb_dict) {
                let prefix = &rest[..pos];
                let after = &rest[pos + verb_dict.len()..];
                let clause_start = prefix
                    .rfind(['.', '!', '?', '\n', ';', '“', '‘'])
                    .map(|idx| idx + prefix[idx..].chars().next().map_or(1, char::len_utf8))
                    .unwrap_or(0);
                let clause_prefix = &prefix[clause_start..];
                let ok_verb = if verb_dict == "받아들이다" {
                    true
                } else {
                    (clause_prefix.contains("을 ") || clause_prefix.contains("를 "))
                        && !clause_prefix.trim_end().ends_with("의")
                        && !(verb_dict == "줄이다"
                            && ["한", "두", "세", "네", "몇", "여러", "각", "마지막", "첫"]
                                .iter()
                                .any(|q| clause_prefix.trim_end().ends_with(q)))
                };
                fixed.push_str(prefix);
                if ok_verb
                    && is_korean_sentence_boundary(after)
                    && prefix
                        .chars()
                        .last()
                        .map_or(true, |c| !('\u{AC00}'..='\u{D7A3}').contains(&c))
                {
                    fixed.push_str(repl);
                } else {
                    fixed.push_str(verb_dict);
                }
                rest = after;
            }
            fixed.push_str(rest);
            *out = fixed;
        }
    }

    // 9. Quote-aware sentence-ending polite `~해요 / ~어요 / ~아요 / ~이야 / ~죠` normalization in non-dialogue prose
    let normalize_step9_chunk = |chunk: &str| -> String {
        let mut s = chunk.to_string();
        if s.contains("해요.") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("해요.") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "해요.".len()..];
                fixed.push_str(prefix);
                if is_korean_hada_adjective_stem(prefix) {
                    fixed.push_str("하다.");
                } else {
                    fixed.push_str("한다.");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        if s.contains("하지 않아요") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("하지 않아요") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "하지 않아요".len()..];
                fixed.push_str(prefix);
                if after.starts_with(['.', '!', '…', '\n', ')']) {
                    if is_korean_hada_adjective_stem(prefix) {
                        fixed.push_str("하지 않다");
                    } else {
                        fixed.push_str("하지 않는다");
                    }
                } else {
                    fixed.push_str("하지 않아요");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        for (non_plain, plain) in [
            ("아니에요.", "아니다."),
            ("싶어요.", "싶다."),
            ("했어요.", "했다."),
            ("됐어요.", "됐다."),
            ("왔어요.", "왔다."),
            ("갔어요.", "갔다."),
            ("났어요.", "났다."),
            ("졌어요.", "졌다."),
            ("렸어요.", "렸다."),
            ("있어요.", "있다."),
            ("없어요.", "없다."),
            ("같아요.", "같다."),
            ("많아요.", "많다."),
            ("적어요.", "적다."),
            ("좋아요.", "좋다."),
            ("작아요.", "작다."),
            ("높아요.", "높다."),
            ("낮아요.", "낮다."),
            ("넓어요.", "넓다."),
            ("좁아요.", "좁다."),
            ("길어요.", "길다."),
            ("짧아요.", "짧다."),
            ("돼요.", "된다."),
            ("봐요.", "본다."),
            ("와요.", "온다."),
            ("가요.", "간다."),
            ("이에요.", "이다."),
            ("예요.", "다."),
            ("네요.", "다."),
            ("군요.", "다."),
            ("것이죠.", "것이다."),
            ("거죠.", "거다."),
            ("이죠.", "이다."),
            ("있죠.", "있다."),
            ("없죠.", "없다."),
            ("같죠.", "같다."),
            ("맞죠.", "맞다."),
            ("하죠.", "한다."),
            ("되죠.", "된다."),
            ("이야.", "이다."),
            ("거야.", "거다."),
            ("처럼요.", "처럼 말이다."),
        ] {
            if s.contains(non_plain) {
                s = s.replace(non_plain, plain);
            }
        }
        // Generic `<ㅆ-batchim Hangul>어요` / `<ㅆ-batchim Hangul>죠` -> `<syllable>다` at sentence end
        for suffix in ["어요", "죠"] {
            if s.contains(suffix) {
                let mut fixed = String::with_capacity(s.len());
                let mut rest = s.as_str();
                while let Some(pos) = rest.find(suffix) {
                    let prefix = &rest[..pos];
                    let after = &rest[pos + suffix.len()..];
                    fixed.push_str(prefix);
                    if after.starts_with(['.', '!', '…', '\n', ')'])
                        && prefix.chars().last().map_or(false, has_korean_ss_batchim)
                    {
                        fixed.push('다');
                    } else {
                        fixed.push_str(suffix);
                    }
                    rest = after;
                }
                fixed.push_str(rest);
                s = fixed;
            }
        }
        // Generic copula `<cons>이에요.` -> `<cons>이다.` and `<vowel>예요.` -> `<vowel>다.`
        if s.contains("이에요") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("이에요") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "이에요".len()..];
                fixed.push_str(prefix);
                let has_cons = prefix.chars().last().map_or(false, |c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 != 0
                });
                if has_cons && after.starts_with(['.', '!', '…', '\n', ')']) {
                    fixed.push_str("이다");
                } else {
                    fixed.push_str("이에요");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        if s.contains("예요") {
            let mut fixed = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(pos) = rest.find("예요") {
                let prefix = &rest[..pos];
                let after = &rest[pos + "예요".len()..];
                fixed.push_str(prefix);
                let has_vowel = prefix.chars().last().map_or(false, |c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 0
                });
                if has_vowel && after.starts_with(['.', '!', '…', '\n', ')']) {
                    fixed.push('다');
                } else {
                    fixed.push_str("예요");
                }
                rest = after;
            }
            fixed.push_str(rest);
            s = fixed;
        }
        s
    };

    let mut rebuilt = String::with_capacity(out.len());
    let mut seg_buf = String::new();
    let mut dq_depth = 0usize;
    let mut sq_depth = 0usize;
    for ch in out.chars() {
        match ch {
            '“' | '「' => {
                if dq_depth == 0 && sq_depth == 0 && !seg_buf.is_empty() {
                    rebuilt.push_str(&normalize_step9_chunk(&seg_buf));
                    seg_buf.clear();
                }
                dq_depth += 1;
                rebuilt.push(ch);
            }
            '”' | '」' => {
                dq_depth = dq_depth.saturating_sub(1);
                rebuilt.push(ch);
            }
            '‘' | '『' => {
                if dq_depth == 0 && sq_depth == 0 && !seg_buf.is_empty() {
                    rebuilt.push_str(&normalize_step9_chunk(&seg_buf));
                    seg_buf.clear();
                }
                sq_depth += 1;
                rebuilt.push(ch);
            }
            '’' | '』' => {
                sq_depth = sq_depth.saturating_sub(1);
                rebuilt.push(ch);
            }
            _ if dq_depth == 0 && sq_depth == 0 => seg_buf.push(ch),
            _ => rebuilt.push(ch),
        }
    }
    if !seg_buf.is_empty() {
        rebuilt.push_str(&normalize_step9_chunk(&seg_buf));
    }
    *out = rebuilt;
}

fn enforce_casual_korean_dialogue(out: &mut String) {
    for (humble, casual) in [
        ("제가 ", "내가 "),
        ("저도 ", "나도 "),
        ("저는 ", "나는 "),
        ("저한테", "나한테"),
        ("저에게", "나에게"),
        ("제게 ", "내게 "),
        ("저희", "우리"),
    ] {
        if out.contains(humble) {
            *out = out.replace(humble, casual);
        }
    }

    for (polite_pat, casual_rep) in [
        ("말해 주세요", "말해 줘"),
        ("알려 주세요", "알려 줘"),
        ("해 주세요", "해 줘"),
        ("해주세요", "해 줘"),
        ("주세요", "줘"),
        ("할게요", "할게"),
        ("갈게요", "갈게"),
        ("볼게요", "볼게"),
        ("않아요", "않아"),
        ("같아요", "같아"),
        ("그렇군요", "그렇군"),
        ("그러네요", "그렇네"),
        ("건가요?", "거야?"),
        ("건가요", "거야"),
        ("인가요?", "이야?"),
        ("인가요", "인가"),
        ("일까요?", "일까?"),
        ("할까요?", "할까?"),
        ("될까요?", "될까?"),
        ("까요?", "까?"),
        ("거예요?", "거야?"),
        ("거예요", "거야"),
        ("이에요?", "이야?"),
        ("이에요", "이야"),
        ("예요?", "야?"),
        ("예요", "야"),
        ("거든요", "거든"),
        ("잖아요", "잖아"),
        ("네요", "네"),
        ("군요", "군"),
        ("지요?", "지?"),
        ("지요", "지"),
        ("죠?", "지?"),
        ("죠", "지"),
        ("아닙니다", "아니야"),
        ("입니다", "이야"),
        ("습니다", "다"),
    ] {
        if out.contains(polite_pat) {
            *out = out.replace(polite_pat, casual_rep);
        }
    }

    const HAECHE_VOWELS: &[char] = &[
        '아', '어', '여', '해', '워', '봐', '와', '돼', '춰', '줘', '둬', '서', '써', '떠', '커',
        '라', '마', '자', '네', '군', '지', '게', '데', '걸',
    ];
    for &v in HAECHE_VOWELS {
        for punct in [".", "?", "!", "…", "”", "’", "\"", "'"] {
            let pat = format!("{v}요{punct}");
            if out.contains(&pat) {
                let rep = format!("{v}{punct}");
                *out = out.replace(&pat, &rep);
            }
        }
        let end_pat = format!("{v}요");
        if out.ends_with(&end_pat) {
            out.pop();
        }
    }
}

fn strip_spurious_question_mark(source_text: &str, out: &mut String) {
    if source_text.contains('？') || source_text.contains('?') {
        return;
    }
    let trimmed = source_text.trim();
    for q_suffix in ["のか」", "かい」", "かね」", "の」", "かな」", "か」"] {
        if trimmed.ends_with(q_suffix) {
            return;
        }
    }
    if out.ends_with("?”") {
        let new_len = out.len() - "?”".len();
        out.truncate(new_len);
        out.push_str(".”");
    } else if out.ends_with("?’") {
        let new_len = out.len() - "?’".len();
        out.truncate(new_len);
        out.push_str(".’");
    } else if out.ends_with('?') {
        out.pop();
        out.push('.');
    }
}

fn strip_ipa_pronunciation_brackets(text: &str) -> String {
    if !text.contains('[') {
        return text.to_string();
    }
    const IPA_MARKERS: &[char] = &[
        'ʁ', 'ɛ', 'ʃ', 'ʒ', 'ɑ', 'ɔ', 'ø', 'œ', 'ɥ', 'ɲ', 'ŋ', 'ɪ', 'ʊ', 'ʌ', 'ə', 'θ', 'ð', 'ː',
        'ˈ', 'ˌ', 'ɡ', 'ʔ', 'ɾ', 'ç', 'ʝ', 'β', 'ɣ', 'χ', 'ħ', 'ʕ',
    ];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        if rest[open..].starts_with("[[") {
            out.push_str(&rest[..open + 2]);
            rest = &rest[open + 2..];
            continue;
        }
        let after = &rest[open + 1..];
        if let Some(close) = after.find(']') {
            let inner = &after[..close];
            let has_ipa = !inner.is_empty()
                && inner.chars().count() <= 40
                && !inner.contains('|')
                && inner.chars().any(|c| IPA_MARKERS.contains(&c));
            if has_ipa {
                out.push_str(rest[..open].trim_end_matches(' '));
                let tail = &after[close + 1..];
                if !out.is_empty()
                    && !out.ends_with(char::is_whitespace)
                    && !tail.is_empty()
                    && !tail.starts_with(char::is_whitespace)
                    && !tail.starts_with([',', '.', ';', ':', ')', '!', '?'])
                {
                    out.push(' ');
                }
                rest = tail;
                continue;
            }
        }
        out.push_str(&rest[..open + 1]);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn unwrap_soft_wrapped_prose(text: &str) -> String {
    if !text.contains('\n') || has_structured_multiline_entries(text) || is_dialogue_segment(text) {
        return text.to_string();
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for (idx, raw_line) in lines.iter().enumerate() {
        let trimmed = raw_line.trim();
        if idx == 0 {
            out.push_str(trimmed);
            continue;
        }
        let prev = out.trim_end();
        let prev_is_all_caps_heading = !prev.is_empty()
            && prev.chars().count() <= 40
            && prev.chars().any(|c| c.is_ascii_alphabetic())
            && !prev.chars().any(|c| c.is_ascii_lowercase());
        let prev_is_single_token = !prev.contains(' ') && prev.chars().count() < 24;
        let prev_ends_sentence = prev.ends_with([
            '.', '!', '?', ':', ';', '。', '！', '？', '”', '’', '」', '』', ')', ']',
        ]);
        let next_starts_continuation = trimmed
            .chars()
            .next()
            .map(|c| !matches!(c, '-' | '*' | '•' | '·' | '[' | '「' | '『'))
            .unwrap_or(false);
        let prev_was_prose = prev.contains(' ')
            && !prev_is_all_caps_heading
            && !prev_is_single_token
            && !prev_ends_sentence;
        if prev_was_prose && next_starts_continuation && !trimmed.is_empty() {
            out.push(' ');
            out.push_str(trimmed);
        } else {
            out.push('\n');
            out.push_str(trimmed);
        }
    }
    out
}

fn unwrap_markdown_links_for_translation(text: &str) -> String {
    if !text.contains('[') || (!text.contains("](http://") && !text.contains("](https://")) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        if rest[open..].starts_with("[[") {
            out.push_str(&rest[..open + 2]);
            rest = &rest[open + 2..];
            continue;
        }
        let after_open = &rest[open + 1..];
        let mut depth = 1usize;
        let mut mid_close: Option<usize> = None;
        for (idx, ch) in after_open.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        mid_close = Some(idx);
                        break;
                    }
                }
                '\n' => break,
                _ => {}
            }
        }
        if let Some(close_idx) = mid_close {
            let tail = &after_open[close_idx + 1..];
            if tail.starts_with("(http://") || tail.starts_with("(https://") {
                if let Some(url_close) = tail.find(')') {
                    let label = after_open[..close_idx].trim();
                    let url = &tail[1..url_close];
                    if !label.is_empty() && !url.contains(char::is_whitespace) {
                        let already_parenthesized = rest[..open].trim_end().ends_with('(')
                            && tail[url_close + 1..].trim_start().starts_with(')');
                        out.push_str(&rest[..open]);
                        out.push_str(label);
                        if already_parenthesized {
                            out.push_str(": ");
                            out.push_str(url);
                        } else {
                            out.push_str(" (");
                            out.push_str(url);
                            out.push(')');
                        }
                        rest = &tail[url_close + 1..];
                        continue;
                    }
                }
            }
        }
        out.push_str(&rest[..open + 1]);
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn normalize_tight_dashes_for_translation(text: &str) -> String {
    if !text.contains('—') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    let mut i = 0usize;
    let mut in_backticks = false;
    let mut marker_depth = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '`' {
            in_backticks = !in_backticks;
            out.push(ch);
            i += 1;
            continue;
        }
        if !in_backticks {
            if ch == '[' && i + 1 < chars.len() && chars[i + 1] == '[' {
                marker_depth += 1;
                out.push_str("[[");
                i += 2;
                continue;
            }
            if ch == ']' && marker_depth > 0 && i + 1 < chars.len() && chars[i + 1] == ']' {
                marker_depth -= 1;
                out.push_str("]]");
                i += 2;
                continue;
            }
        }
        if !in_backticks && marker_depth == 0 && ch == '—' {
            let prev_is_em = i > 0 && chars[i - 1] == '—';
            let next_is_em = i + 1 < chars.len() && chars[i + 1] == '—';
            if !prev_is_em && !next_is_em {
                let prev_needs_space = out
                    .chars()
                    .last()
                    .map_or(false, |p| !p.is_whitespace() && p != '\n');
                if prev_needs_space {
                    out.push(' ');
                }
                out.push('—');
                if let Some(&nxt) = chars.get(i + 1) {
                    if !nxt.is_whitespace() && nxt != '\n' {
                        out.push(' ');
                    }
                }
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn strip_japanese_hiragana_reading_glosses(text: &str) -> String {
    if (!text.contains('（') && !text.contains('(')) || !has_cjk_or_kana(text) {
        return text.to_string();
    }
    let is_kanji_or_title_close = |c: char| {
        ('\u{4E00}'..='\u{9FFF}').contains(&c)
            || ('\u{3400}'..='\u{4DBF}').contains(&c)
            || matches!(c, '』' | '」' | '》')
    };
    let is_pure_hiragana_reading = |seg: &str| {
        let trimmed = seg.trim();
        let no_sp: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        let count = no_sp.chars().count();
        let hira_cnt = no_sp
            .chars()
            .filter(|c| ('\u{3040}'..='\u{309F}').contains(c))
            .count();
        count >= 2
            && count <= 24
            && hira_cnt >= 2
            && no_sp.chars().all(|c| {
                ('\u{3040}'..='\u{309F}').contains(&c) || matches!(c, 'ー' | '・' | '〜' | '～')
            })
    };

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let next_open = rest
            .char_indices()
            .find(|&(_, c)| c == '（' || c == '(')
            .map(|(i, c)| (i, c));
        let Some((open_idx, open_ch)) = next_open else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..open_idx]);
        let close_ch = if open_ch == '（' { '）' } else { ')' };
        let after_open = &rest[open_idx + open_ch.len_utf8()..];
        let prev_is_headword = out.chars().last().map_or(false, is_kanji_or_title_close);
        if prev_is_headword {
            if let Some(close_idx) = after_open.find(close_ch) {
                if !after_open[..close_idx].contains('\n') {
                    let inner = &after_open[..close_idx];
                    if inner.contains('、') || is_pure_hiragana_reading(inner) {
                        let parts: Vec<&str> = inner.split('、').collect();
                        let mut kept = Vec::new();
                        let mut removed_any = false;
                        for p in parts {
                            if is_pure_hiragana_reading(p) {
                                removed_any = true;
                            } else if !p.trim().is_empty() {
                                kept.push(p.trim());
                            }
                        }
                        if removed_any {
                            if !kept.is_empty() {
                                out.push(open_ch);
                                out.push_str(&kept.join("、"));
                                out.push(close_ch);
                            }
                            rest = &after_open[close_idx + close_ch.len_utf8()..];
                            continue;
                        }
                    }
                }
            }
        }
        out.push(open_ch);
        rest = after_open;
    }
    out
}

fn normalize_japanese_modern_kana_titles(text: &str) -> String {
    if !text.contains('『') || !has_cjk_or_kana(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open_title) = rest.find('『') {
        out.push_str(&rest[..open_title]);
        let after_title = &rest[open_title + '『'.len_utf8()..];
        if let Some(close_title) = after_title.find('』') {
            let old_title = &after_title[..close_title];
            let old_chars = old_title.chars().count();
            let old_has_kana = old_title
                .chars()
                .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c));
            let after_close_title = &after_title[close_title + '』'.len_utf8()..];
            if (1..=24).contains(&old_chars)
                && !old_title.contains('\n')
                && old_has_kana
                && (after_close_title.starts_with('（') || after_close_title.starts_with('('))
            {
                let open_p = after_close_title.chars().next().unwrap();
                let close_p = if open_p == '（' { '）' } else { ')' };
                let after_open_p = &after_close_title[open_p.len_utf8()..];
                if let Some(close_p_idx) = after_open_p.find(close_p) {
                    let inner = &after_open_p[..close_p_idx];
                    if !inner.contains('\n') {
                        let inner_trim = inner.trim();
                        let modern_body =
                            ["新仮名:", "新仮名：", "現代仮名遣い:", "現代仮名遣い："]
                                .iter()
                                .find_map(|pfx| inner_trim.strip_prefix(pfx));
                        if let Some(body) = modern_body {
                            let (modern_raw, trailing) = if let Some((m, r)) = body.split_once('、')
                            {
                                (m, Some(r))
                            } else if let Some((m, r)) = body.split_once(',') {
                                (m, Some(r))
                            } else {
                                (body, None)
                            };
                            let modern = modern_raw.trim();
                            let m_chars = modern.chars().count();
                            if (1..=24).contains(&m_chars)
                                && !modern.contains(['（', '）', '(', ')', '『', '』'])
                            {
                                out.push('『');
                                out.push_str(modern);
                                out.push('』');
                                if let Some(rem) = trailing {
                                    let rem_t = rem.trim();
                                    if !rem_t.is_empty() {
                                        out.push(open_p);
                                        out.push_str(rem_t);
                                        out.push(close_p);
                                    }
                                }
                                rest = &after_open_p[close_p_idx + close_p.len_utf8()..];
                                continue;
                            }
                        }
                    }
                }
            }
        }
        out.push('『');
        rest = after_title;
    }
    out.push_str(rest);
    out
}

fn strip_wiki_pronunciation_parens(text: &str) -> String {
    if !text.contains("(,") && !text.contains("( ") && !text.contains('(') {
        return text.to_string();
    }
    const IPA_CHARS: &[char] = &[
        'ʁ', 'ɛ', 'ʃ', 'ʒ', 'ɑ', 'ɔ', 'ø', 'œ', 'ɥ', 'ɲ', 'ŋ', 'ɪ', 'ʊ', 'ʌ', 'ə', 'θ', 'ð', 'ː',
        'ˈ', 'ˌ', 'ɡ', 'ʔ', 'ɾ', 'ç', 'ʝ', 'β', 'ɣ', 'χ', 'ħ', 'ʕ',
    ];
    let is_respelling_head = |raw_head: &str| -> bool {
        let starts_with_gap = raw_head.starts_with(',') || raw_head.starts_with(' ');
        let trimmed = raw_head.trim_start_matches([',', ' ']).trim();
        if trimmed.is_empty() || trimmed.len() > 42 || trimmed.contains(' ') {
            return false;
        }
        let has_ipa = trimmed.chars().any(|c| IPA_CHARS.contains(&c));
        if has_ipa {
            return true;
        }
        if starts_with_gap && trimmed.contains('-') {
            let has_upper_syllable = trimmed
                .split('-')
                .any(|seg| seg.len() >= 2 && seg.chars().all(|c| c.is_ascii_uppercase()));
            let has_lower_syllable = trimmed
                .split('-')
                .any(|seg| seg.len() >= 2 && seg.chars().any(|c| c.is_ascii_lowercase()));
            return has_upper_syllable && has_lower_syllable;
        }
        false
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('(') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        if let Some(close) = after.find(')') {
            if !after[..close].contains('\n') && !after[..close].contains('(') {
                let inner = &after[..close];
                if let Some((head, tail_inner)) = inner.split_once(';') {
                    if is_respelling_head(head) {
                        let clean_tail = tail_inner.trim();
                        if !clean_tail.is_empty() {
                            out.push('(');
                            out.push_str(clean_tail);
                            out.push(')');
                        }
                        rest = &after[close + 1..];
                        continue;
                    }
                } else if is_respelling_head(inner) {
                    if out.ends_with(' ') {
                        let tail_after = &after[close + 1..];
                        if tail_after.starts_with([' ', ',', '.', ';', ':', '!', '?']) {
                            out.pop();
                        }
                    }
                    rest = &after[close + 1..];
                    continue;
                }
            }
        }
        out.push('(');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn normalize_all_caps_legal_prose(text: &str) -> String {
    if text.contains("[[") || text.contains('`') || text.contains("http") {
        return text.to_string();
    }
    let mut alpha_cnt = 0usize;
    let mut upper_cnt = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            alpha_cnt += 1;
            if ch.is_ascii_uppercase() {
                upper_cnt += 1;
            }
        }
    }
    if alpha_cnt < 80 || upper_cnt * 10 < alpha_cnt * 9 {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cap_next = true;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            let start = i;
            while i < text.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &text[start..i];
            let no_vowel_acronym = (2..=4).contains(&word.len())
                && !word
                    .bytes()
                    .any(|b| matches!(b, b'A' | b'E' | b'I' | b'O' | b'U' | b'Y'));
            if no_vowel_acronym {
                out.push_str(word);
                cap_next = false;
            } else {
                for (k, wch) in word.chars().enumerate() {
                    if k == 0 && cap_next {
                        out.push(wch.to_ascii_uppercase());
                    } else {
                        out.push(wch.to_ascii_lowercase());
                    }
                }
                cap_next = false;
            }
        } else {
            out.push(ch);
            if matches!(ch, '.' | '!' | '?' | '\n') {
                cap_next = true;
            }
            i += ch.len_utf8();
        }
    }
    out
}

fn preprocess_source_text(source_text: &str, norm_target: &str) -> String {
    let mut s = source_text
        .replace('\u{00A0}', " ")
        .replace('\u{202F}', " ");
    while s.contains(", )") {
        s = s.replace(", )", ")");
    }
    if s.contains(" , )") {
        s = s.replace(" , )", ")");
    }
    if !s.contains('\n') {
        if let Some((_, body)) = split_list_bullet_prefix(&s) {
            if let Some((_, rest)) = split_changelog_scope_prefix(body) {
                s = rest.to_string();
            } else {
                s = body.to_string();
            }
        }
    }
    s = strip_ipa_pronunciation_brackets(&s);
    s = strip_wiki_pronunciation_parens(&s);
    s = unwrap_markdown_links_for_translation(&s);
    s = unwrap_soft_wrapped_prose(&s);
    s = normalize_tight_dashes_for_translation(&s);
    s = normalize_all_caps_legal_prose(&s);

    if norm_target != "Japanese" {
        s = normalize_japanese_modern_kana_titles(&s);
        s = strip_japanese_hiragana_reading_glosses(&s);
        s = s
            .replace("人気が少ない", "人の気配が少ない")
            .replace("人気がない", "人の気配がない")
            .replace("文書をご注意ください", "文書をご参照ください");
    }

    s
}

fn fix_english_billion_to_korean(source_text: &str, out: &mut String) {
    let lower = source_text.to_ascii_lowercase();
    if !lower.contains("billion") || !out.contains('억') {
        return;
    }
    let mut scan = lower.as_str();
    while let Some(pos) = scan.find("billion") {
        let before = scan[..pos].trim_end();
        let num_start = before
            .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let num_str = before[num_start..].trim();
        if !num_str.is_empty() && num_str.chars().any(|c| c.is_ascii_digit()) {
            if let Ok(val) = num_str.parse::<f64>() {
                let eok_val = val * 10.0;
                let formatted_eok = if (eok_val - eok_val.round()).abs() < 1e-6 {
                    format!("{}", eok_val.round() as i64)
                } else {
                    let s = format!("{eok_val:.2}");
                    s.trim_end_matches('0').trim_end_matches('.').to_string()
                };
                let wrong_with_space = format!("{num_str} 억");
                let wrong_tight = format!("{num_str}억");
                let right_tight = format!("{formatted_eok}억");
                if out.contains(&wrong_with_space) {
                    *out = out.replace(&wrong_with_space, &right_tight);
                }
                if out.contains(&wrong_tight) {
                    *out = out.replace(&wrong_tight, &right_tight);
                }
            }
        }
        scan = &scan[pos + "billion".len()..];
    }
}

fn fix_korean_code_token_particles(out: &mut String) {
    const VOWEL_SUFFIXES: &[&str] = &[
        ".cpp", ".rs", ".py", ".js", ".ts", ".jsx", ".tsx", ".go", ".md", ".sh", ".css", ".txt",
        ".java", ".swift", ".kt", ".exe", ".wasm", "er]]", "or]]", "ash", "esh", "ish", "osh",
        "ush",
    ];
    for suffix in VOWEL_SUFFIXES {
        for (bad_p, good_p) in [("은", "는"), ("이", "가"), ("을", "를"), ("과", "와")] {
            let pat = format!("{suffix}{bad_p}");
            let mut search_from = 0usize;
            while let Some(rel) = out[search_from..].find(&pat) {
                let abs = search_from + rel;
                let after = &out[abs + pat.len()..];
                let ok_boundary = after.is_empty()
                    || after.starts_with(|c: char| {
                        c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                    });
                if ok_boundary {
                    let p_start = abs + suffix.len();
                    out.replace_range(p_start..abs + pat.len(), good_p);
                    search_from = p_start + good_p.len();
                } else {
                    search_from = abs + pat.len();
                }
            }
        }
    }
    const VOWEL_ACRONYMS: &[&str] = &[
        "API", "CLI", "UI", "UX", "CPU", "GPU", "URI", "OS", "JS", "TS", "CSS", "HTTPS", "TLS",
        "CORS", "DNS", "SaaS", "K8s",
    ];
    for acr in VOWEL_ACRONYMS {
        for paren_opt in ["", ")"] {
            let suffix = format!("{acr}{paren_opt}");
            for (bad_p, good_p) in [("은", "는"), ("이", "가"), ("을", "를"), ("과", "와")]
            {
                let pat = format!("{suffix}{bad_p}");
                let mut search_from = 0usize;
                while let Some(rel) = out[search_from..].find(&pat) {
                    let abs = search_from + rel;
                    let allow_lower_prefix = matches!(*acr, "OS" | "JS" | "TS" | "CSS");
                    let before_ok = abs == 0
                        || out[..abs].chars().last().map_or(false, |c| {
                            !c.is_ascii_alphanumeric()
                                || (allow_lower_prefix && c.is_ascii_lowercase())
                        });
                    let after = &out[abs + pat.len()..];
                    let ok_boundary = after.is_empty()
                        || after.starts_with(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                        });
                    if before_ok && ok_boundary {
                        let p_start = abs + suffix.len();
                        out.replace_range(p_start..abs + pat.len(), good_p);
                        search_from = p_start + good_p.len();
                    } else {
                        search_from = abs + pat.len();
                    }
                }
            }
        }
    }
    const BATCHIM_L_ACRONYMS: &[&str] = &[
        "SQL", "HTML", "XML", "YAML", "TOML", "URL", "SSL", "TTL", "ACL", "WSL",
    ];
    for acr in BATCHIM_L_ACRONYMS {
        for paren_opt in ["", ")"] {
            let suffix = format!("{acr}{paren_opt}");
            for (bad_p, good_p) in [("는", "은"), ("가", "이"), ("를", "을"), ("와", "과")]
            {
                let pat = format!("{suffix}{bad_p}");
                let mut search_from = 0usize;
                while let Some(rel) = out[search_from..].find(&pat) {
                    let abs = search_from + rel;
                    let allow_lower_prefix = *acr == "SQL";
                    let before_ok = abs == 0
                        || out[..abs].chars().last().map_or(false, |c| {
                            !c.is_ascii_alphanumeric()
                                || (allow_lower_prefix && c.is_ascii_lowercase())
                        });
                    let after = &out[abs + pat.len()..];
                    let ok_boundary = after.is_empty()
                        || after.starts_with(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                        });
                    if before_ok && ok_boundary {
                        let p_start = abs + suffix.len();
                        out.replace_range(p_start..abs + pat.len(), good_p);
                        search_from = p_start + good_p.len();
                    } else {
                        search_from = abs + pat.len();
                    }
                }
            }
        }
    }
    // Identifier/version digits attached to ASCII letters/punctuation (e.g. `(AV1)는` -> `(AV1)은`, `DDR5은` -> `DDR5는`).
    for (digit, is_batchim) in [
        ('0', true),
        ('1', true),
        ('3', true),
        ('6', true),
        ('7', true),
        ('8', true),
        ('2', false),
        ('4', false),
        ('5', false),
        ('9', false),
    ] {
        let pairs: &[(&str, &str)] = if is_batchim {
            &[("는", "은"), ("가", "이"), ("를", "을"), ("와", "과")]
        } else {
            &[("은", "는"), ("이", "가"), ("을", "를"), ("과", "와")]
        };
        for paren_opt in ["", ")"] {
            let suffix = format!("{digit}{paren_opt}");
            for (bad_p, good_p) in pairs {
                let pat = format!("{suffix}{bad_p}");
                let mut search_from = 0usize;
                while let Some(rel) = out[search_from..].find(&pat) {
                    let abs = search_from + rel;
                    let prev_is_ident_ascii = out[..abs].chars().last().map_or(false, |c| {
                        c.is_ascii_alphabetic() || matches!(c, '-' | '/' | '.')
                    });
                    let after = &out[abs + pat.len()..];
                    let ok_boundary = after.is_empty()
                        || after.starts_with(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ';' | ':')
                        });
                    if prev_is_ident_ascii && ok_boundary {
                        let p_start = abs + suffix.len();
                        out.replace_range(p_start..abs + pat.len(), good_p);
                        search_from = p_start + good_p.len();
                    } else {
                        search_from = abs + pat.len();
                    }
                }
            }
        }
    }
}

fn fix_korean_morphology_pure(out: &mut String) {
    if out.contains("습니다") {
        for (bad_rieul, good_rieul) in [
            ("길습니다", "깁니다"),
            ("멀습니다", "멉니다"),
            ("알습니다", "압니다"),
            ("만들습니다", "만듭니다"),
            ("열습니다", "엽니다"),
            ("살습니다", "삽니다"),
            ("팔습니다", "팝니다"),
            ("울습니다", "웁니다"),
            ("날습니다", "납니다"),
            ("달습니다", "답니다"),
            ("들습니다", "듭니다"),
            ("불습니다", "붑니다"),
            ("거칠습니다", "거칩니다"),
            ("드물습니다", "드뭅니다"),
            ("가늘습니다", "가늡니다"),
            ("둥글습니다", "둥굽니다"),
            ("서툴습니다", "서툽니다"),
        ] {
            for punct in [".", "!", "?", "…", ",", ";", ":", ")", "”", "’", " ", "\n"] {
                let pat = format!("{bad_rieul}{punct}");
                if out.contains(&pat) {
                    let rep = format!("{good_rieul}{punct}");
                    *out = out.replace(&pat, &rep);
                }
            }
            if out.ends_with(bad_rieul) {
                let new_len = out.len() - bad_rieul.len();
                out.truncate(new_len);
                out.push_str(good_rieul);
            }
        }
    }
    if out.contains("씨님") {
        *out = out.replace("씨님", "씨");
    }
    if out.contains("삼할 ") {
        for noun in ["수", "것", "때", "필요", "뿐"] {
            let pat = format!("삼할 {noun}");
            if out.contains(&pat) {
                let rep = format!("삼을 {noun}");
                *out = out.replace(&pat, &rep);
            }
        }
    }
    if out.contains("을 ") {
        const VERB_FOLLOWS: &[&str] = &[
            "활용", "사용", "처리", "저장", "입력", "출력", "제공", "수행", "전달", "유지", "생성",
            "변경", "관리", "보호", "추출", "분석", "개선", "구현",
        ];
        const SKIP_ROOT_LAST: &[char] = &['가', '마', '노', '이', '지', '나', '부', '그', '조'];
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find("을 ") {
            let abs = search_from + rel;
            let before = &out[..abs];
            let after = &out[abs + "을 ".len()..];
            let prev_word_len = before
                .chars()
                .rev()
                .take_while(|c| ('가'..='힣').contains(c))
                .count();
            let last_ch = before.chars().last();
            let vowel_end_ok = prev_word_len >= 2
                && last_ch.map_or(false, |c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code)
                        && (code - 0xAC00) % 28 == 0
                        && !SKIP_ROOT_LAST.contains(&c)
                });
            let verb_ok = VERB_FOLLOWS.iter().any(|v| after.starts_with(v));
            if vowel_end_ok && verb_ok {
                out.replace_range(abs..abs + "을".len(), "를");
                search_from = abs + "를 ".len();
            } else {
                search_from = abs + "을 ".len();
            }
        }
    }
    if out.contains("쓰다") {
        for (bad_dict, good_pass) in [
            ("라고도 쓰다", "라고도 쓰인다"),
            ("라고 쓰다", "라고 쓰인다"),
            ("로도 쓰다", "로도 쓰인다"),
        ] {
            for punct in [".", "!", "?", "…", "\n"] {
                let pat = format!("{bad_dict}{punct}");
                if out.contains(&pat) {
                    let rep = format!("{good_pass}{punct}");
                    *out = out.replace(&pat, &rep);
                }
            }
            if out.ends_with(bad_dict) {
                let new_len = out.len() - bad_dict.len();
                out.truncate(new_len);
                out.push_str(good_pass);
            }
        }
    }
    if out.contains("스러기") {
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find("스러기") {
            let abs = search_from + rel;
            let before = &out[..abs];
            let after = &out[abs + "스러기".len()..];
            let prev_ok = before
                .chars()
                .last()
                .map_or(false, |c| ('가'..='힣').contains(&c) && c != '부');
            let after_ok = after.is_empty()
                || after.starts_with([
                    ' ', '.', ',', '!', '?', '…', ')', '\n', '까', '때', '는', '도', '만', '가',
                    '라', '다', '에',
                ]);
            if prev_ok && after_ok {
                out.replace_range(abs..abs + "스러기".len(), "스럽기");
                search_from = abs + "스럽기".len();
            } else {
                search_from = abs + "스러기".len();
            }
        }
    }
    if out.contains("으로") {
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find("으로") {
            let abs = search_from + rel;
            let before = &out[..abs];
            let after = &out[abs + "으로".len()..];
            let prev_word_len = before
                .chars()
                .rev()
                .take_while(|c| ('가'..='힣').contains(c))
                .count();
            let last_is_rieul = before.chars().last().map_or(false, |c| {
                let code = c as u32;
                (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 8
            });
            let after_ok = after.is_empty()
                || after.starts_with([
                    ' ', '.', ',', '!', '?', '…', ')', '(', '”', '’', '"', '\'', '\n', ';', ':',
                    '서', '써', '만', '도', '는', '의', '부', '까',
                ]);
            if prev_word_len >= 2 && last_is_rieul && after_ok {
                out.replace_range(abs..abs + "으로".len(), "로");
                search_from = abs + "로".len();
            } else {
                search_from = abs + "으로".len();
            }
        }
    }
}

fn normalize_korean_japanese_interpunct(out: &mut String) {
    if !out.contains('・') {
        return;
    }
    let mut rebuilt = Vec::new();
    for line in out.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('・') {
            let indent = &line[..line.len() - trimmed.len()];
            let body = rest.trim_start();
            if body.is_empty() {
                rebuilt.push(line.replace('・', "·"));
            } else {
                rebuilt.push(format!("{indent}· {}", body.replace('・', "·")));
            }
        } else {
            rebuilt.push(line.replace('・', "·"));
        }
    }
    let trailing_nl = out.ends_with('\n');
    *out = rebuilt.join("\n");
    if trailing_nl {
        out.push('\n');
    }
}

fn fix_korean_inverted_rating_scale(source_text: &str, out: &mut String) {
    if !source_text.to_ascii_lowercase().contains("out of") || !out.contains("점 만점에 ") {
        return;
    }
    let marker = "점 만점에 ";
    let Some(pos) = out.find(marker) else {
        return;
    };
    let before = &out[..pos];
    let num1_start = before
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_ascii_digit() || c == '.')
        .last()
        .map(|(i, _)| i);
    let Some(n1_start) = num1_start else {
        return;
    };
    let num1_str = &before[n1_start..];
    let after = &out[pos + marker.len()..];
    let num2_len = after
        .char_indices()
        .take_while(|&(_, c)| c.is_ascii_digit() || c == '.')
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    if num2_len == 0 {
        return;
    }
    let num2_str = &after[..num2_len];
    if let (Ok(v1), Ok(v2)) = (num1_str.parse::<f64>(), num2_str.parse::<f64>()) {
        if v1 > 0.0 && v1 < v2 {
            let swapped = format!("{num2_str}{marker}{num1_str}");
            out.replace_range(n1_start..pos + marker.len() + num2_len, &swapped);
        }
    }
}

fn convert_korean_plain_clause_ending_to_polite(clause: &str) -> Option<String> {
    let trimmed = clause.trim_end();
    if !trimmed.ends_with('다') {
        return None;
    }
    if let Some(before_nida) = trimmed.strip_suffix("니다") {
        if before_nida.chars().last().map_or(false, |c| {
            let code = c as u32;
            (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 17
        }) {
            return None;
        }
    }
    for (plain_suf, polite_suf) in [
        ("아니다", "아닙니다"),
        ("한다", "합니다"),
        ("된다", "됩니다"),
        ("이다", "입니다"),
        ("있다", "있습니다"),
        ("없다", "없습니다"),
        ("같다", "같습니다"),
        ("좋다", "좋습니다"),
        ("많다", "많습니다"),
        ("적다", "적습니다"),
        ("작다", "작습니다"),
        ("높다", "높습니다"),
        ("낮다", "낮습니다"),
        ("넓다", "넓습니다"),
        ("좁다", "좁습니다"),
        ("않다", "않습니다"),
        ("본다", "봅니다"),
        ("온다", "옵니다"),
        ("간다", "갑니다"),
        ("준다", "줍니다"),
        ("난다", "납니다"),
        ("진다", "집니다"),
    ] {
        if let Some(stem) = trimmed.strip_suffix(plain_suf) {
            return Some(format!("{stem}{polite_suf}"));
        }
    }
    let before_da = trimmed.strip_suffix('다')?;
    let last_ch = before_da.chars().last()?;
    let code = last_ch as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return None;
    }
    let jong = (code - 0xAC00) % 28;
    if jong == 20 {
        return Some(format!("{before_da}습니다"));
    }
    if let Some(stem_before_neun) = before_da.strip_suffix('는') {
        if stem_before_neun
            .chars()
            .last()
            .map_or(false, has_korean_final_consonant)
        {
            return Some(format!("{stem_before_neun}습니다"));
        }
    }
    let stem_prefix = &before_da[..before_da.len() - last_ch.len_utf8()];
    if jong == 0 {
        let with_b = char::from_u32(code + 17)?;
        return Some(format!("{stem_prefix}{with_b}니다"));
    }
    if jong == 4 && !matches!(last_ch, '는' | '은' | '인' | '운') {
        let with_b = char::from_u32(code - 4 + 17)?;
        return Some(format!("{stem_prefix}{with_b}니다"));
    }
    None
}

fn convert_korean_plain_endings_to_polite(out: &mut String) {
    let mut result = String::with_capacity(out.len() + 16);
    let mut rest = out.as_str();
    while !rest.is_empty() {
        let next_delim = rest.char_indices().find(|&(idx, c)| {
            matches!(c, '.' | '!' | '\n')
                || rest[idx..].starts_with(" —")
                || rest[idx..].starts_with(" –")
        });
        match next_delim {
            Some((idx, ch)) => {
                let delim_len = if rest[idx..].starts_with(" —") || rest[idx..].starts_with(" –")
                {
                    rest[idx..]
                        .chars()
                        .take(2)
                        .map(|c| c.len_utf8())
                        .sum::<usize>()
                } else {
                    ch.len_utf8()
                };
                let chunk = &rest[..idx];
                if let Some(polite) = convert_korean_plain_clause_ending_to_polite(chunk) {
                    result.push_str(&polite);
                } else {
                    result.push_str(chunk);
                }
                result.push_str(&rest[idx..idx + delim_len]);
                rest = &rest[idx + delim_len..];
            }
            None => {
                if let Some(polite) = convert_korean_plain_clause_ending_to_polite(rest) {
                    result.push_str(&polite);
                } else {
                    result.push_str(rest);
                }
                break;
            }
        }
    }
    *out = result;
}

fn strip_redundant_english_gloss_parens(out: &mut String) {
    loop {
        let lower = out.to_ascii_lowercase();
        let Some(pos) = lower.find(" (english:") else {
            break;
        };
        let after_marker = pos + " (english:".len();
        let Some(rel_close) = out[after_marker..].find(')') else {
            break;
        };
        let close_idx = after_marker + rel_close;
        let inner = out[after_marker..close_idx].trim();
        let before_lower = out[..pos].trim_end().to_ascii_lowercase();
        let kept: Vec<&str> = inner
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty() && !before_lower.ends_with(&item.to_ascii_lowercase()))
            .collect();
        if kept.is_empty() {
            out.replace_range(pos..=close_idx, "");
        } else {
            let replacement = format!(" ({})", kept.join(", "));
            out.replace_range(pos..=close_idx, &replacement);
        }
    }
}

fn strip_redundant_japanese_gloss_parens(out: &mut String) {
    for (open_pat, close_ch) in [
        ("（日本語：", '）'),
        ("（日本語:", '）'),
        ("(日本語：", ')'),
        ("(日本語:", ')'),
        (" (Japanese:", ')'),
        ("（Japanese:", '）'),
        (" (japanese:", ')'),
        ("（japanese:", '）'),
    ] {
        loop {
            let Some(pos) = out.find(open_pat) else {
                break;
            };
            let after_marker = pos + open_pat.len();
            let Some(rel_close) = out[after_marker..].find(close_ch) else {
                break;
            };
            let close_idx = after_marker + rel_close;
            let inner = out[after_marker..close_idx].trim();
            let before_trimmed = out[..pos].trim_end();
            if !inner.is_empty()
                && (before_trimmed.ends_with(inner)
                    || before_trimmed
                        .to_ascii_lowercase()
                        .ends_with(&inner.to_ascii_lowercase()))
            {
                let close_end = close_idx + close_ch.len_utf8();
                out.replace_range(pos..close_end, "");
            } else {
                break;
            }
        }
    }
}

fn dedupe_tautological_korean_apposition(source_text: &str, out: &mut String) {
    const CONNECTORS: &[&str] = &[
        ", 즉 ",
        " 즉, ",
        ", 곧 ",
        ", 또는 ",
        " 또는 ",
        ", 혹은 ",
        " 혹은 ",
    ];
    for _ in 0..4 {
        let mut changed = false;
        'conn_loop: for conn in CONNECTORS {
            let mut search_from = 0usize;
            while let Some(rel) = out[search_from..].find(conn) {
                let conn_pos = search_from + rel;
                let before = &out[..conn_pos];
                let clause_start = before
                    .rfind(['.', '!', '?', '\n', ':', ';', '(', '“', '‘'])
                    .map(|idx| idx + before[idx..].chars().next().map_or(1, char::len_utf8))
                    .unwrap_or(0);
                let clause = before[clause_start..].trim_start();
                let rhs = &out[conn_pos + conn.len()..];

                let mut split_offsets = vec![0usize];
                for (b_idx, ch) in clause.char_indices() {
                    if ch == ' ' && b_idx + 1 < clause.len() {
                        split_offsets.push(b_idx + 1);
                    }
                }
                for offset in split_offsets {
                    let cand_lhs = clause[offset..].trim();
                    let lhs_chars = cand_lhs.chars().count();
                    let hangul_cnt = cand_lhs
                        .chars()
                        .filter(|c| ('가'..='힣').contains(c))
                        .count();
                    if (2..=32).contains(&lhs_chars)
                        && hangul_cnt >= 2
                        && !cand_lhs.contains(['"', '“', '”', '‘', '’', '(', ')', '[', ']', ','])
                        && !source_text.contains(cand_lhs)
                        && rhs.starts_with(cand_lhs)
                    {
                        let after_rhs = &rhs[cand_lhs.len()..];
                        let next_ok = after_rhs.chars().next().map_or(false, |c| {
                            matches!(
                                c,
                                '은' | '는' | '이' | '가' | '을' | '를' | '란' | '도' | ',' | ' '
                            )
                        });
                        if next_ok {
                            let lhs_trim_len = cand_lhs.len();
                            let before_trim_end = before.trim_end().len();
                            let replace_start = before_trim_end.saturating_sub(lhs_trim_len);
                            if out.is_char_boundary(replace_start)
                                && before[replace_start..before_trim_end] == *cand_lhs
                            {
                                let replace_end = conn_pos + conn.len() + lhs_trim_len;
                                let replacement = cand_lhs.to_string();
                                out.replace_range(replace_start..replace_end, &replacement);
                                changed = true;
                                break 'conn_loop;
                            }
                        }
                    }
                }
                search_from = conn_pos + conn.len();
            }
        }
        if !changed {
            break;
        }
    }
}

fn finalize_translated_unit(
    family: ModelFamily,
    source_text: &str,
    norm_target: &str,
    style: &str,
    raw: &str,
) -> String {
    let cleaned = clean_output_for_family(family, source_text, raw);
    if cleaned.is_empty() {
        return source_text.to_string();
    }
    let mut out = preserve_outer_dialogue_quotes_for_target(source_text, norm_target, cleaned);
    strip_hallucinated_marker_urls(source_text, &mut out);
    repair_inline_markers(source_text, &mut out);
    let src_trimmed = source_text.trim();

    if norm_target == "Korean" {
        normalize_korean_japanese_interpunct(&mut out);
        if !src_trimmed.contains(['"', '“', '”', '「', '」', '『', '』', '«', '»', '„'])
        {
            let t = out.trim();
            if t.chars().count() >= 25 {
                let unwrapped = if t.starts_with('“')
                    && t.ends_with('”')
                    && t.matches('“').count() == 1
                    && t.matches('”').count() == 1
                {
                    Some(&t['“'.len_utf8()..t.len() - '”'.len_utf8()])
                } else if t.starts_with('「')
                    && t.ends_with('」')
                    && t.matches('「').count() == 1
                    && t.matches('」').count() == 1
                {
                    Some(&t['「'.len_utf8()..t.len() - '」'.len_utf8()])
                } else if t.starts_with('"') && t.ends_with('"') && t.matches('"').count() == 2 {
                    Some(&t[1..t.len() - 1])
                } else {
                    None
                };
                if let Some(inner) = unwrapped {
                    out = inner.trim().to_string();
                }
            }
        }
        if out.starts_with("already ") {
            out = out.replacen("already ", "이미 ", 1);
        }
        if out.contains("ような") && !source_text.contains("ような") {
            out = out.replace("ような", "");
        } else if out.ends_with("ような?”") || out.ends_with("ような?」") {
            out = out.replace("ような", "것 같기도 하고");
        }
        if out.contains("上的") && !source_text.contains("上的") {
            out = out.replace("서버上的", "서버상의").replace("上的", "상의");
        }
        if out.contains("アワード") && !source_text.contains("アワード") {
            out = out.replace("アワード", "어워드");
        }
        if source_text.contains("移植") && out.contains("移植") {
            out = out.replace("에移植", "에 이식").replace("移植", "이식");
        }
        if source_text.to_ascii_lowercase().contains("hereby") && out.contains(" 본으로 ") {
            out = out.replace(" 본으로 ", " 이로써 ");
        }

        if src_trimmed.starts_with('「') && src_trimmed.ends_with('」') {
            let inner = out
                .trim()
                .trim_start_matches(['「', '“', '"', '‘', '«'])
                .trim_end_matches(['」', '”', '"', '’', '»']);
            if !inner.is_empty() {
                out = format!("“{inner}”");
            }
        } else if (src_trimmed.starts_with('（') && src_trimmed.ends_with('）'))
            || (src_trimmed.starts_with('『') && src_trimmed.ends_with('』'))
        {
            let inner = out
                .trim()
                .trim_start_matches(['（', '(', '『', '‘', '“', '"'])
                .trim_end_matches(['）', ')', '』', '’', '”', '"']);
            if !inner.is_empty() {
                out = format!("‘{inner}’");
            }
        }

        fix_english_billion_to_korean(source_text, &mut out);
        fix_korean_inverted_rating_scale(source_text, &mut out);
        fix_korean_code_token_particles(&mut out);
        dedupe_tautological_korean_apposition(source_text, &mut out);
        strip_spurious_question_mark(source_text, &mut out);
        fix_korean_morphology_pure(&mut out);

        let is_dlg = is_dialogue_segment(source_text);
        let is_bullet = split_list_bullet_prefix(source_text).is_some();
        let is_ui_polite = style.trim() == "ui_polite"
            || (!is_bullet && is_short_ui_polite_notice(source_text, &out, style));
        if is_dlg {
            if detect_dialogue_register(source_text) == DialogueRegister::Casual {
                enforce_casual_korean_dialogue(&mut out);
            }
        } else if is_ui_polite {
            convert_korean_plain_endings_to_polite(&mut out);
            fix_korean_morphology_pure(&mut out);
        } else {
            normalize_korean_narration_endings(&mut out);
            if style.trim() == "novel"
                && !source_has_prohibition_or_request(source_text)
                && out.contains("주세요")
            {
                let mut rebuilt = String::with_capacity(out.len());
                let mut dq_depth = 0usize;
                let mut sq_depth = 0usize;
                let mut idx = 0usize;
                while idx < out.len() {
                    let rest = &out[idx..];
                    let ch = rest.chars().next().unwrap();
                    match ch {
                        '“' | '「' => {
                            dq_depth += 1;
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        '”' | '」' => {
                            dq_depth = dq_depth.saturating_sub(1);
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        '‘' | '『' => {
                            sq_depth += 1;
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        '’' | '』' => {
                            sq_depth = sq_depth.saturating_sub(1);
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                        _ if dq_depth == 0
                            && sq_depth == 0
                            && rest.starts_with("주세요")
                            && rest["주세요".len()..].starts_with(['.', '!', '…']) =>
                        {
                            let prev_ch = rebuilt.chars().last();
                            if prev_ch == Some(' ') {
                                rebuilt.push_str("달라");
                            } else if prev_ch.map_or(false, |p| ('가'..='힣').contains(&p)) {
                                rebuilt.push_str(" 달라");
                            } else {
                                rebuilt.push_str("주세요");
                            }
                            idx += "주세요".len();
                        }
                        _ => {
                            rebuilt.push(ch);
                            idx += ch.len_utf8();
                        }
                    }
                }
                out = rebuilt;
            }
            if split_list_bullet_prefix(source_text).is_some()
                && !source_text.contains('\n')
                && !source_has_prohibition_or_request(source_text)
                && out.contains("하세요")
            {
                let mut fixed_bullet = String::with_capacity(out.len());
                let mut rest_b = out.as_str();
                while let Some(pos) = rest_b.find("하세요") {
                    let prefix = &rest_b[..pos];
                    let after = &rest_b[pos + "하세요".len()..];
                    fixed_bullet.push_str(prefix);
                    let ok_boundary = after.is_empty()
                        || after.starts_with(['.', '!', ' ', '(', '[', '\n', ',', ';']);
                    if ok_boundary {
                        if is_korean_hada_adjective_stem(prefix) {
                            fixed_bullet.push_str("하다");
                        } else {
                            fixed_bullet.push_str("한다");
                        }
                    } else {
                        fixed_bullet.push_str("하세요");
                    }
                    rest_b = after;
                }
                fixed_bullet.push_str(rest_b);
                out = fixed_bullet;
            }
            if split_list_bullet_prefix(source_text).is_some()
                && !source_text.contains('\n')
                && !source_has_prohibition_or_request(source_text)
                && out.contains("지 마세요")
            {
                let mut fixed_maseyo = String::with_capacity(out.len());
                let mut rest_m = out.as_str();
                while let Some(pos) = rest_m.find("지 마세요") {
                    let prefix = &rest_m[..pos];
                    let after = &rest_m[pos + "지 마세요".len()..];
                    fixed_maseyo.push_str(prefix);
                    let ok_boundary = after.is_empty()
                        || after.starts_with(['.', '!', ' ', '(', '[', '\n', ',', ';']);
                    if ok_boundary {
                        fixed_maseyo.push_str("지 않는다");
                    } else {
                        fixed_maseyo.push_str("지 마세요");
                    }
                    rest_m = after;
                }
                fixed_maseyo.push_str(rest_m);
                out = fixed_maseyo;
            }
            if split_list_bullet_prefix(source_text).is_some()
                && !source_text.contains('\n')
                && !source_has_prohibition_or_request(source_text)
                && out.contains("하기")
            {
                let mut fixed_hagi = String::with_capacity(out.len());
                let mut rest_h = out.as_str();
                while let Some(pos) = rest_h.find("하기") {
                    let prefix = &rest_h[..pos];
                    let after = &rest_h[pos + "하기".len()..];
                    fixed_hagi.push_str(prefix);
                    let mut rev = prefix.chars().rev();
                    let last_hangul = rev.next().map_or(false, |c| ('가'..='힣').contains(&c));
                    let prev_ok = rev
                        .next()
                        .map_or(true, |c| ('가'..='힣').contains(&c) || c.is_whitespace());
                    let after_after_dot = after.strip_prefix('.').unwrap_or(after);
                    let ok_after = after.is_empty()
                        || after == "."
                        || after_after_dot.starts_with(" (#")
                        || after_after_dot.starts_with(" ([#")
                        || after_after_dot.starts_with(" (http")
                        || after_after_dot.starts_with(" ([http")
                        || after_after_dot.starts_with(" (@")
                        || after_after_dot.starts_with(" [")
                        || (after_after_dot.starts_with(" (")
                            && strip_parenthetical_metadata_for_audit(after_after_dot)
                                .trim_end_matches(['.', '!', '\n', ' '])
                                .is_empty());
                    if last_hangul
                        && prev_ok
                        && !prefix.ends_with("더")
                        && !is_korean_hada_adjective_stem(prefix)
                        && ok_after
                    {
                        fixed_hagi.push_str("한다");
                    } else {
                        fixed_hagi.push_str("하기");
                    }
                    rest_h = after;
                }
                fixed_hagi.push_str(rest_h);
                out = fixed_hagi;
            }
            fix_korean_morphology_pure(&mut out);
        }
    }

    strip_hallucinated_marker_urls(source_text, &mut out);
    if norm_target == "English" {
        if out.contains("slot slots") {
            out = out.replace("slot slots", "slots");
        }
        strip_redundant_english_gloss_parens(&mut out);
    } else if norm_target == "Japanese" {
        strip_redundant_japanese_gloss_parens(&mut out);
    }
    repair_inline_markers(source_text, &mut out);
    strip_hallucinated_marker_urls(source_text, &mut out);
    strip_spurious_question_mark(source_text, &mut out);

    if !src_trimmed.starts_with(['"', '“', '”', '‘', '’', '「', '」', '『', '』']) {
        let trimmed_start = out.trim_start();
        if let Some(first_ch) = trimmed_start.chars().next() {
            let remove_stray = matches!(first_ch, '”' | '’' | '」' | '』')
                || (first_ch == '“' && out.matches('“').count() > out.matches('”').count())
                || (first_ch == '"' && out.matches('"').count() % 2 == 1);
            if remove_stray {
                out = trimmed_start[first_ch.len_utf8()..]
                    .trim_start()
                    .to_string();
            }
        }
    }

    let mut result = out.trim().to_string();
    if !source_text.contains('\n') {
        if let Some((bullet, src_body)) = split_list_bullet_prefix(source_text) {
            let ko_bullet = if norm_target == "Korean" && bullet.trim() == "・" {
                "· "
            } else {
                bullet
            };
            let trimmed_out = result.trim_start();
            if let Some((scope_prefix, _)) = split_changelog_scope_prefix(src_body) {
                let mut clean_out = trimmed_out
                    .strip_prefix("- ")
                    .or_else(|| trimmed_out.strip_prefix("* "))
                    .or_else(|| trimmed_out.strip_prefix("• "))
                    .or_else(|| trimmed_out.strip_prefix("· "))
                    .or_else(|| trimmed_out.strip_prefix("・ "))
                    .or_else(|| trimmed_out.strip_prefix('・'))
                    .unwrap_or(trimmed_out)
                    .trim_start();
                let scope_tag = scope_prefix.trim();
                if clean_out.len() >= scope_tag.len()
                    && clean_out.is_char_boundary(scope_tag.len())
                    && clean_out[..scope_tag.len()].eq_ignore_ascii_case(scope_tag)
                {
                    let after_scope = &clean_out[scope_tag.len()..];
                    if after_scope.is_empty() || after_scope.starts_with(char::is_whitespace) {
                        clean_out = after_scope.trim_start();
                    }
                }
                if !clean_out.is_empty() {
                    result = format!("{ko_bullet}{scope_prefix}{clean_out}");
                }
            } else if !trimmed_out.is_empty() && split_list_bullet_prefix(trimmed_out).is_none() {
                result = format!("{ko_bullet}{trimmed_out}");
            }
        }
    }
    result
}

fn looks_like_prompt_echo(source_text: &str, out: &str) -> bool {
    const ECHO_PHRASES: &[&str] = &[
        "마커를 그대로 유지",
        "마커는 그대로 유지",
        "마커도 보존한",
        "배경 정보를 고려하여",
        "추가 설명 없이",
        "preserving [[0|...]]",
        "Preserve [[0|...]]",
        "without additional explanation",
        "Reference the following translations",
        "Mandatory Glossary",
        "\" translates to \"",
        "translates to \"",
        "다음 번역을 참고",
        "번역할 것",
        "번역 할 것",
        "으로 번역할",
        "로 번역할",
        "do NOT translate",
        "keep verbatim",
        "参考下面的翻译",
        "翻译成",
        "으로 번역할 것",
        "로 번역할 것",
        "으로 번역 할 것",
        "로 번역 할 것",
        "으로 번역하십시오",
        "로 번역하십시오",
        "do not translate",
        "topic:",
        "主题：",
        "主题:",
        "主题为",
        "主題為",
        "主題：",
        "主題:",
        "トピック：",
        "トピック:",
        "背景信息：",
        "背景信息:",
        "背景資訊：",
        "背景資訊:",
        "背景情報：",
        "背景情報:",
        "[背景情報]",
        "[背景資訊]",
        "[background information]",
        "翻訳結果：",
        "翻譯結果：",
        "譯文：",
        "[訳文]",
        "[背景 정보]",
        "[배경 정보]",
    ];
    let out_lower = out.to_ascii_lowercase();
    let src_lower = source_text.to_ascii_lowercase();
    ECHO_PHRASES.iter().any(|phrase| {
        let pl = phrase.to_ascii_lowercase();
        out_lower.contains(&pl) && !src_lower.contains(&pl)
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct ConfidenceSummary {
    avg_logprob: f32,
    min_win4_logprob: f32,
    token_count: u32,
}

impl ConfidenceSummary {
    fn is_low_confidence(self, source_chars: usize) -> bool {
        source_chars >= 24
            && self.token_count >= 12
            && (self.avg_logprob < -0.19 || self.min_win4_logprob < -0.98)
    }

    fn quality_score(self) -> f32 {
        self.avg_logprob + 0.30 * self.min_win4_logprob
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct OutputQualityReport {
    script_glitch: bool,
    marker_or_numeric_loss: bool,
    korean_grammar_or_register_defect: bool,
    repetition_or_truncation: bool,
    untranslated_prose_residue: bool,
}

impl OutputQualityReport {
    fn defect_count(self) -> u8 {
        (self.script_glitch as u8) * 3
            + (self.marker_or_numeric_loss as u8) * 2
            + (self.korean_grammar_or_register_defect as u8) * 2
            + (self.repetition_or_truncation as u8) * 2
            + (self.untranslated_prose_residue as u8) * 2
    }

    fn has_any_defect(self) -> bool {
        self.defect_count() > 0
    }
}

#[derive(Debug, Default)]
struct ConfidenceTracker {
    sum_logprob: f32,
    count: u32,
    win4: [f32; 4],
    min_win4: f32,
}

impl ConfidenceTracker {
    fn new() -> Self {
        Self {
            sum_logprob: 0.0,
            count: 0,
            win4: [0.0; 4],
            min_win4: 0.0,
        }
    }

    fn push(&mut self, log_prob: f32) {
        if !log_prob.is_finite() {
            return;
        }
        let lp = log_prob.min(0.0);
        self.sum_logprob += lp;
        self.win4[(self.count as usize) % 4] = lp;
        self.count += 1;
        if self.count >= 4 {
            let avg4 = self.win4.iter().sum::<f32>() * 0.25;
            if self.count == 4 || avg4 < self.min_win4 {
                self.min_win4 = avg4;
            }
        }
    }

    fn summary(&self) -> ConfidenceSummary {
        let avg_logprob = if self.count > 0 {
            self.sum_logprob / (self.count as f32)
        } else {
            0.0
        };
        let min_win4_logprob = if self.count >= 4 {
            self.min_win4
        } else {
            avg_logprob
        };
        ConfidenceSummary {
            avg_logprob,
            min_win4_logprob,
            token_count: self.count,
        }
    }
}

fn token_log_prob(logits: &[f32], chosen: LlamaToken) -> f32 {
    let idx = chosen.0;
    if idx < 0 || (idx as usize) >= logits.len() {
        return 0.0;
    }
    let chosen_logit = logits[idx as usize];
    if !chosen_logit.is_finite() {
        return 0.0;
    }
    let mut max_logit = f32::NEG_INFINITY;
    for &x in logits {
        if x > max_logit {
            max_logit = x;
        }
    }
    if !max_logit.is_finite() {
        return 0.0;
    }
    let mut sum_exp = 0.0f32;
    for &x in logits {
        let diff = x - max_logit;
        if diff > -20.0 {
            sum_exp += diff.exp();
        }
    }
    (chosen_logit - max_logit) - sum_exp.max(1e-12).ln()
}

fn has_hanzi_chars(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

fn has_orphan_lowercase_ascii_word(source_text: &str, candidate: &str) -> bool {
    let clean_cand = strip_urls_and_marker_ids_for_numbers(candidate);
    let src_lower = source_text.to_ascii_lowercase();
    let chars: Vec<char> = clean_cand.chars().collect();
    let mut i = 0usize;
    let mut in_backticks = false;
    while i < chars.len() {
        if chars[i] == '`' {
            in_backticks = !in_backticks;
            i += 1;
            continue;
        }
        if in_backticks || !chars[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let prev_sep = i > 0 && matches!(chars[i - 1], '-' | '_' | '.' | '/' | '@' | ':');
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_alphanumeric() {
            j += 1;
        }
        let next_sep = j < chars.len() && matches!(chars[j], '-' | '_' | '.' | '/' | '@');
        if !prev_sep && !next_sep && (j - i) >= 4 {
            let slice = &chars[i..j];
            if slice.iter().all(|c| c.is_ascii_lowercase()) {
                let word: String = slice.iter().collect();
                if !src_lower.contains(&word) {
                    return true;
                }
            }
        }
        i = j;
    }
    false
}

fn find_unparenthesized_hanzi_glitch_chars(candidate: &str) -> Vec<char> {
    let mut bad = Vec::new();
    let mut run = Vec::new();
    let mut in_bt = false;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let flush_run = |run: &mut Vec<char>, bad: &mut Vec<char>| {
        if run.len() >= 2 {
            for &ch in run.iter() {
                if !bad.contains(&ch) {
                    bad.push(ch);
                }
            }
        }
        run.clear();
    };
    for ch in candidate.chars() {
        if ch == '`' {
            flush_run(&mut run, &mut bad);
            in_bt = !in_bt;
            continue;
        }
        if in_bt {
            continue;
        }
        match ch {
            '(' | '（' => {
                flush_run(&mut run, &mut bad);
                paren_depth += 1;
                continue;
            }
            ')' | '）' => {
                flush_run(&mut run, &mut bad);
                paren_depth = paren_depth.saturating_sub(1);
                continue;
            }
            '[' => {
                flush_run(&mut run, &mut bad);
                bracket_depth += 1;
                continue;
            }
            ']' => {
                flush_run(&mut run, &mut bad);
                bracket_depth = bracket_depth.saturating_sub(1);
                continue;
            }
            _ => {}
        }
        if paren_depth == 0
            && bracket_depth == 0
            && (('\u{4E00}'..='\u{9FFF}').contains(&ch) || ('\u{3400}'..='\u{4DBF}').contains(&ch))
        {
            run.push(ch);
        } else {
            flush_run(&mut run, &mut bad);
        }
    }
    flush_run(&mut run, &mut bad);
    bad
}

fn has_unexpected_script_glitch(source_text: &str, candidate: &str, norm_target: &str) -> bool {
    if candidate.contains('\u{FFFD}') {
        return true;
    }
    let src_has_cyrillic = source_text
        .chars()
        .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let src_has_arabic = source_text
        .chars()
        .any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
    let src_has_thai = source_text
        .chars()
        .any(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c));
    for ch in candidate.chars() {
        if ('\u{0400}'..='\u{04FF}').contains(&ch) && !src_has_cyrillic {
            return true;
        }
        if ('\u{0600}'..='\u{06FF}').contains(&ch) && !src_has_arabic {
            return true;
        }
        if ('\u{0E00}'..='\u{0E7F}').contains(&ch) && !src_has_thai {
            return true;
        }
    }

    if matches!(
        norm_target,
        "Korean" | "Japanese" | "Chinese" | "Traditional Chinese"
    ) && has_orphan_lowercase_ascii_word(source_text, candidate)
    {
        return true;
    }

    if norm_target == "Korean" {
        let src_has_hanzi = has_hanzi_chars(source_text);
        let chars: Vec<char> = candidate.chars().collect();
        for (idx, &ch) in chars.iter().enumerate() {
            if ('\u{3040}'..='\u{30FA}').contains(&ch)
                || ('\u{30FC}'..='\u{30FF}').contains(&ch)
                || ('\u{FF65}'..='\u{FF9F}').contains(&ch)
            {
                return true;
            }
            if ('\u{4E00}'..='\u{9FFF}').contains(&ch) || ('\u{3400}'..='\u{4DBF}').contains(&ch) {
                let adj_hangul = (idx > 0 && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx - 1]))
                    || (idx + 1 < chars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx + 1]));
                if !src_has_hanzi || adj_hangul {
                    return true;
                }
            }
        }
        let clean_for_hybrid =
            unwrap_inline_markers_for_shortcut(&strip_urls_and_marker_ids_for_numbers(candidate));
        let src_lower_words: std::collections::HashSet<String> = source_text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_ascii_lowercase())
            .collect();
        for raw_tok in clean_for_hybrid.split_whitespace() {
            if raw_tok.contains('`') || raw_tok.contains("[[") {
                continue;
            }
            let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric());
            if tok.is_empty()
                || tok
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '.'))
            {
                continue;
            }
            let tchars: Vec<char> = tok.chars().collect();
            let mut k = 0usize;
            while k < tchars.len() {
                if ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    && k + 2 < tchars.len()
                    && tchars[k + 1].is_ascii_lowercase()
                    && tchars[k + 2].is_ascii_lowercase()
                {
                    return true;
                }
                if tchars[k].is_ascii_lowercase() {
                    let start = k;
                    while k < tchars.len() && tchars[k].is_ascii_lowercase() {
                        k += 1;
                    }
                    if start == 0
                        && k - start >= 2
                        && k < tchars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    {
                        let prefix: String = tchars[start..k].iter().collect();
                        let tail: String = tchars[k..].iter().collect();
                        let is_ko_particle = [
                            "은", "는", "이", "가", "을", "를", "의", "에", "로", "으로", "과",
                            "와", "도", "만", "라", "다", "야", "랑", "이랑", "까지", "부터",
                            "처럼", "보다", "이나", "나", "서", "께",
                        ]
                        .iter()
                        .any(|p| tail == *p || tail.starts_with(p));
                        if !is_ko_particle && !src_lower_words.contains(&prefix) {
                            return true;
                        }
                    }
                    continue;
                }
                k += 1;
            }
        }
        if !find_unparenthesized_hanzi_glitch_chars(candidate).is_empty() {
            return true;
        }
    } else if norm_target == "English" {
        if candidate
            .chars()
            .any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c))
        {
            return true;
        }
    } else if norm_target == "Japanese" {
        let src_has_hangul = source_text
            .chars()
            .any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        if !src_has_hangul
            && candidate
                .chars()
                .any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c))
        {
            return true;
        }
        let chars: Vec<char> = candidate.chars().collect();
        let mut i = 0usize;
        while i + 3 < chars.len() {
            if ('\u{30A0}'..='\u{30FF}').contains(&chars[i]) && chars[i + 1].is_ascii_uppercase() {
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_ascii_uppercase() {
                    j += 1;
                }
                if j - (i + 1) >= 2
                    && j < chars.len()
                    && ('\u{30A0}'..='\u{30FF}').contains(&chars[j])
                {
                    let slice: String = chars[i + 1..j].iter().collect();
                    if !source_text.contains(&slice) {
                        return true;
                    }
                }
            }
            i += 1;
        }
    } else if matches!(norm_target, "Chinese" | "Traditional Chinese") {
        let src_has_hangul = source_text
            .chars()
            .any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        let src_has_kana = source_text.chars().any(|c| {
            ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{FF65}'..='\u{FF9F}').contains(&c)
        });
        for ch in candidate.chars() {
            if ('\u{AC00}'..='\u{D7A3}').contains(&ch) && !src_has_hangul {
                return true;
            }
            if (('\u{3040}'..='\u{30FF}').contains(&ch) || ('\u{FF65}'..='\u{FF9F}').contains(&ch))
                && !src_has_kana
            {
                return true;
            }
        }
    }
    false
}

fn strip_urls_and_marker_ids_for_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '>' | '」' | '』')
                })
                .unwrap_or(rest.len());
            out.push(' ');
            rest = &rest[end..];
            continue;
        }
        if rest.starts_with("[[") {
            if let Some(pipe) = rest[2..].find('|') {
                let id_part = &rest[2..2 + pipe];
                if !id_part.is_empty() && id_part.chars().all(|c| c.is_ascii_digit()) {
                    out.push(' ');
                    rest = &rest[2 + pipe + 1..];
                    continue;
                }
            }
            if let Some(img_end) = rest[2..].find("]]") {
                let inner = &rest[2..2 + img_end];
                if inner.starts_with("img") {
                    out.push(' ');
                    rest = &rest[2 + img_end + 2..];
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn has_numeric_or_marker_loss(source_text: &str, candidate: &str) -> bool {
    let mut scan = source_text;
    while let Some(start) = scan.find("[[") {
        let after = &scan[start + 2..];
        if let Some(end) = find_matching_double_bracket_close(after) {
            let inner = &after[..end];
            if let Some((id_str, _)) = inner.split_once('|') {
                let id_t = id_str.trim();
                if !id_t.is_empty() && id_t.chars().all(|c| c.is_ascii_digit()) {
                    let needle = format!("[[{id_t}|");
                    if !candidate.contains(&needle) {
                        return true;
                    }
                }
            } else if inner.starts_with("img") {
                let token = format!("[[{inner}]]");
                if !candidate.contains(&token) {
                    return true;
                }
            }
            scan = &after[end + 2..];
        } else {
            break;
        }
    }

    let clean_src = strip_urls_and_marker_ids_for_numbers(source_text);
    let cand_flat: String = strip_urls_and_marker_ids_for_numbers(candidate)
        .chars()
        .filter(|&c| c != ',')
        .collect();
    let bytes = clean_src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut end = i;
            while end < bytes.len()
                && (bytes[end].is_ascii_digit()
                    || ((bytes[end] == b'.' || bytes[end] == b',')
                        && end + 1 < bytes.len()
                        && bytes[end + 1].is_ascii_digit()))
            {
                end += 1;
            }
            let raw_tok = &clean_src[start..end];
            let norm_tok: String = raw_tok.chars().filter(|&c| c != ',').collect();
            let digit_len = norm_tok.chars().filter(|c| c.is_ascii_digit()).count();
            if digit_len >= 2 || norm_tok.contains('.') {
                if !cand_flat.contains(&norm_tok) {
                    let tail_lower = clean_src[end..].trim_start().to_ascii_lowercase();
                    let scaled_ok = if let Ok(val) = norm_tok.parse::<f64>() {
                        if tail_lower.starts_with("billion") {
                            let eok = (val * 10.0).round() as u64;
                            cand_flat.contains(&format!("{eok}억"))
                                || cand_flat.contains(&format!("{eok} 억"))
                        } else if tail_lower.starts_with("million") {
                            let man = (val * 100.0).round() as u64;
                            cand_flat.contains(&format!("{man}만"))
                        } else if !norm_tok.contains('.') {
                            if let Ok(n_int) = norm_tok.parse::<u64>() {
                                (n_int >= 10_000
                                    && n_int % 10_000 == 0
                                    && (cand_flat.contains(&format!("{}만", n_int / 10_000))
                                        || cand_flat.contains(&format!("{} 만", n_int / 10_000))
                                        || cand_flat.contains(&format!("{}万", n_int / 10_000))))
                                    || (n_int >= 1_000_000
                                        && n_int % 1_000_000 == 0
                                        && cand_flat
                                            .contains(&format!("{}백만", n_int / 1_000_000)))
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !scaled_ok {
                        return true;
                    }
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    false
}

fn strip_double_and_single_quotes_for_audit(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_dq = false;
    let mut in_sq = false;
    for ch in text.chars() {
        match ch {
            '“' | '「' => {
                in_dq = true;
            }
            '”' | '」' => {
                in_dq = false;
            }
            '‘' | '『' => {
                in_sq = true;
            }
            '’' | '』' => {
                in_sq = false;
            }
            _ if !in_dq && !in_sq => out.push(ch),
            _ => {}
        }
    }
    out
}

fn source_has_prohibition_or_request(source_text: &str) -> bool {
    if let Some((_, body)) = split_list_bullet_prefix(source_text) {
        let is_changelog_bullet = split_changelog_scope_prefix(body).is_some()
            || body.starts_with('[')
            || body.starts_with("\\[")
            || source_text.contains("(#")
            || source_text.contains("([#")
            || source_text.contains("/pull/")
            || source_text.contains("/issues/")
            || source_text.contains("/commit/");
        if is_changelog_bullet {
            return false;
        }
    }
    let src_lower = source_text.to_ascii_lowercase();
    [
        "please",
        "do not",
        "don't",
        "never use",
        "never do",
        "never run",
        "never call",
        "avoid ",
        "must not",
        "ください",
        "下さい",
        "请勿",
        "请不要",
        "请立即",
        "请重试",
        "请检查",
        "请确认",
        "請勿",
        "請不要",
        "請立即",
        "不要",
    ]
    .iter()
    .any(|cue| src_lower.contains(cue) || source_text.contains(cue))
}

fn is_short_ui_polite_notice(source_text: &str, candidate: &str, style: &str) -> bool {
    let max_chars = if source_has_prohibition_or_request(source_text) {
        420
    } else {
        240
    };
    if matches!(style.trim(), "novel" | "auto:novel" | "literal")
        || is_dialogue_segment(source_text)
        || source_text.chars().count() > max_chars
    {
        return false;
    }
    if let Some((_, body)) = split_list_bullet_prefix(source_text) {
        if split_changelog_scope_prefix(body).is_some()
            || source_text.contains("(#")
            || source_text.contains("/pull/")
            || source_text.contains("/issues/")
            || source_text.contains("/commit/")
        {
            return false;
        }
    }
    candidate.contains("하세요")
        || candidate.contains("해 보세요")
        || candidate.contains("해 주세요")
        || candidate.contains("주시기 바랍니다")
        || candidate.contains("마시기 바랍니다")
        || candidate.contains("마세요")
        || candidate.contains("하십시오")
        || candidate.contains("읽어보세요")
        || candidate.contains("시겠습니까")
        || candidate.contains("습니까?")
        || candidate.contains("신가요?")
        || candidate.contains("나요?")
        || candidate.contains("인가요?")
}

fn strip_parenthetical_metadata_for_audit(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '(' {
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    '\n' => break,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let inner: String = chars[i + 1..j - 1].iter().collect();
                let inner_has_hangul = inner.chars().any(|c| ('가'..='힣').contains(&c));
                if !inner_has_hangul
                    || inner.contains("http://")
                    || inner.contains("https://")
                    || inner.contains('#')
                {
                    out.push(' ');
                    i = j;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[allow(dead_code)]
fn has_korean_grammar_or_register_defect(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> bool {
    has_korean_grammar_or_register_defect_with_style(source_text, candidate, norm_target, "auto")
}

fn has_korean_grammar_or_register_defect_with_style(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
    style: &str,
) -> bool {
    if norm_target != "Korean" {
        return false;
    }
    for bad in [
        "길습니다",
        "멀습니다",
        "알습니다",
        "만들습니다",
        "열습니다",
        "살습니다",
        "팔습니다",
        "습닙니다",
        "합닙니다",
        "됩닙니다",
        "입닙니다",
        "랍닙니다",
        "삼할 수",
        "삼할 것",
        "삼할 때",
        "삼할 필요",
        " –는",
        " —는",
        " –은",
        " —은",
        " –가",
        " —가",
        " –이",
        " —이",
        " –를",
        " —를",
        " –을",
        " —을",
    ] {
        if candidate.contains(bad) {
            return true;
        }
    }
    if !is_dialogue_segment(source_text) {
        let src_has_prohibition_or_request = source_has_prohibition_or_request(source_text);
        let is_bullet = split_list_bullet_prefix(source_text).is_some();
        let is_ui_polite = style.trim() == "ui_polite"
            || (!is_bullet && is_short_ui_polite_notice(source_text, candidate, style));

        let src_quote_stats = |txt: &str| -> (usize, usize, usize) {
            let mut ascii_dq = 0usize;
            let mut open_dq = 0usize;
            let mut close_dq = 0usize;
            let mut in_bt = false;
            let chars: Vec<char> = txt.chars().collect();
            for (idx, &ch) in chars.iter().enumerate() {
                if ch == '`' {
                    in_bt = !in_bt;
                    continue;
                }
                if in_bt {
                    continue;
                }
                match ch {
                    '"' => {
                        let is_inch = idx > 0 && chars[idx - 1].is_ascii_digit();
                        if !is_inch {
                            ascii_dq += 1;
                        }
                    }
                    '“' => open_dq += 1,
                    '”' => close_dq += 1,
                    _ => {}
                }
            }
            (ascii_dq, open_dq, close_dq)
        };
        let (s_aq, s_oq, s_cq) = src_quote_stats(source_text);
        if s_aq % 2 == 0 && s_oq == s_cq {
            let clean_c_q = strip_urls_and_marker_ids_for_numbers(candidate);
            let (c_aq, c_oq, c_cq) = src_quote_stats(&clean_c_q);
            if c_aq % 2 != 0 || c_oq != c_cq {
                return true;
            }
        }

        let unquoted =
            strip_parenthetical_metadata_for_audit(&strip_double_and_single_quotes_for_audit(
                &strip_urls_and_marker_ids_for_numbers(candidate),
            ));
        let mut plain_count = 0usize;
        let mut formal_count = 0usize;
        for part in unquoted.split(['.', '!', '?', '\n']) {
            let clean = part.trim().trim_end_matches([')', '…', ' ', '"', '\'']);
            let hangul_cnt = clean.chars().filter(|c| ('가'..='힣').contains(c)).count();
            if hangul_cnt < 5 {
                continue;
            }
            if !is_ui_polite
                && (is_bullet || !src_has_prohibition_or_request)
                && (clean.ends_with("마세요")
                    || clean.ends_with("하세요")
                    || clean.ends_with("세요")
                    || clean.ends_with("십시오"))
            {
                return true;
            }
            let is_b_nida = clean.strip_suffix("니다").map_or(false, |stem| {
                stem.chars().last().map_or(false, |c| {
                    let code = c as u32;
                    (0xAC00..=0xD7A3).contains(&code) && (code - 0xAC00) % 28 == 17
                })
            });
            if is_b_nida
                || clean.ends_with("습니다")
                || clean.ends_with("합니다")
                || clean.ends_with("입니다")
                || clean.ends_with("됩니다")
                || clean.ends_with("깁니다")
                || clean.ends_with("멉니다")
                || clean.ends_with("해요")
                || clean.ends_with("어요")
                || clean.ends_with("아요")
                || clean.ends_with("예요")
                || clean.ends_with("군요")
                || clean.ends_with("세요")
                || clean.ends_with("십시오")
                || clean.ends_with("죠")
                || clean.ends_with("지요")
            {
                formal_count += 1;
            } else if clean.ends_with('다') {
                plain_count += 1;
            }
        }
        if is_ui_polite {
            if plain_count >= 1 {
                return true;
            }
        } else {
            if is_bullet && !src_has_prohibition_or_request && formal_count >= 1 {
                return true;
            }
            if plain_count >= 1 && formal_count >= 1 {
                return true;
            }
        }
    }
    false
}

fn has_repetition_or_truncation(source_text: &str, candidate: &str, norm_target: &str) -> bool {
    let src_chars = source_text.trim().chars().count();
    let cand_chars = candidate.trim().chars().count();
    if src_chars >= 60 {
        let min_pct = if matches!(norm_target, "Chinese" | "Traditional Chinese") {
            10
        } else {
            14
        };
        if cand_chars * 100 < src_chars * min_pct {
            return true;
        }
    }
    let cand_no_bt = strip_backtick_and_prefix_for_residue(candidate);
    let mut seen: Vec<String> = Vec::new();
    for raw_clause in cand_no_bt.split(['.', '!', '?', '。', '\n']) {
        let trimmed_q = raw_clause.trim().trim_matches(|c: char| {
            matches!(c, '"' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』')
        });
        let clause = trimmed_q.split_whitespace().collect::<Vec<_>>().join(" ");
        if clause.chars().count() < 14 {
            continue;
        }
        if seen.contains(&clause) && !source_text.contains(&clause) {
            return true;
        }
        seen.push(clause);
    }
    let src_lines_norm: Vec<String> = source_text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    let mut seen_lines: Vec<String> = Vec::new();
    for raw_line in candidate.lines() {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.chars().count() < 10 {
            continue;
        }
        if seen_lines.contains(&line) {
            let src_line_dups = src_lines_norm
                .iter()
                .filter(|sl| sl.eq_ignore_ascii_case(&line))
                .count();
            if src_line_dups < 2 {
                return true;
            }
        }
        seen_lines.push(line);
    }

    // Detect consecutive word stutters (`도쿄 도쿄`, `도쿄 도쿄도`, `the the`) outside quotes/markers.
    let unquoted =
        strip_double_and_single_quotes_for_audit(&strip_urls_and_marker_ids_for_numbers(candidate));
    let src_lower = source_text.to_ascii_lowercase();
    let words: Vec<&str> = unquoted.split_whitespace().collect();
    for pair in words.windows(2) {
        if pair[0].contains("[[") || pair[1].contains("[[") {
            continue;
        }
        let a = pair[0].trim_matches(|c: char| !c.is_alphanumeric());
        let b = pair[1].trim_matches(|c: char| !c.is_alphanumeric());
        let a_chars = a.chars().count();
        let b_chars = b.chars().count();
        if a_chars < 2 || b_chars < 2 {
            continue;
        }
        if a.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let a_lower = a.to_ascii_lowercase();
        let b_lower = b.to_ascii_lowercase();
        if a_lower == b_lower {
            let adj = format!("{a_lower} {b_lower}");
            if !src_lower.contains(&adj) {
                return true;
            }
        }
        if a.chars().all(|c| ('가'..='힣').contains(&c))
            && b.chars().all(|c| ('가'..='힣').contains(&c))
            && b_chars > a_chars
            && b_chars <= a_chars + 2
            && b.starts_with(a)
        {
            return true;
        }
    }

    false
}

fn strip_backtick_and_prefix_for_residue(text: &str) -> String {
    let trimmed = text.trim();
    let body = if let Some((_, b)) = split_list_bullet_prefix(trimmed) {
        if let Some((_, rest)) = split_changelog_scope_prefix(b) {
            rest
        } else {
            b
        }
    } else {
        trimmed
    };
    let mut out = String::with_capacity(body.len());
    let mut in_bt = false;
    for ch in body.chars() {
        if ch == '`' {
            in_bt = !in_bt;
            continue;
        }
        if !in_bt {
            out.push(ch);
        }
    }
    out
}

fn has_untranslated_prose_residue(source_text: &str, candidate: &str, norm_target: &str) -> bool {
    if norm_target == "English" || has_cjk_or_kana(source_text) {
        return false;
    }
    let clean_src_prose = strip_parenthetical_metadata_for_audit(
        &strip_urls_and_marker_ids_for_numbers(&strip_backtick_and_prefix_for_residue(source_text)),
    );
    let clean_cand = unwrap_inline_markers_for_shortcut(&strip_urls_and_marker_ids_for_numbers(
        &strip_backtick_and_prefix_for_residue(candidate),
    ));
    let track_ascii_dq = clean_cand.chars().filter(|&c| c == '"').count() % 2 == 0;
    let mut unquoted = String::with_capacity(clean_cand.len());
    let mut in_ascii_dq = false;
    let mut dq_depth = 0usize;
    let mut sq_depth = 0usize;
    let mut paren_depth = 0usize;
    for ch in clean_cand.chars() {
        match ch {
            '"' if track_ascii_dq => in_ascii_dq = !in_ascii_dq,
            '“' | '「' => dq_depth += 1,
            '”' | '」' => dq_depth = dq_depth.saturating_sub(1),
            '‘' | '『' | '《' => sq_depth += 1,
            '’' | '』' | '》' => sq_depth = sq_depth.saturating_sub(1),
            '(' | '（' => paren_depth += 1,
            ')' | '）' => paren_depth = paren_depth.saturating_sub(1),
            _ if !in_ascii_dq && dq_depth == 0 && sq_depth == 0 && paren_depth == 0 => {
                unquoted.push(ch);
            }
            _ => {}
        }
    }
    let src_lower = clean_src_prose.to_ascii_lowercase();
    let mut streak = Vec::new();
    for raw_tok in unquoted.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| !c.is_ascii_alphabetic());
        let has_upper_only = !tok.is_empty() && tok.chars().all(|c| c.is_ascii_uppercase());
        if tok.len() >= 2 && tok.chars().all(|c| c.is_ascii_alphabetic()) && !has_upper_only {
            streak.push(tok.to_ascii_lowercase());
            if streak.len() >= 4 {
                let phrase = streak.join(" ");
                if src_lower.contains(&phrase) {
                    return true;
                }
            }
        } else {
            streak.clear();
        }
    }

    if matches!(
        norm_target,
        "Korean" | "Japanese" | "Chinese" | "Traditional Chinese"
    ) {
        let has_target_script = match norm_target {
            "Korean" => unquoted.chars().any(|c| ('가'..='힣').contains(&c)),
            "Japanese" => unquoted.chars().any(|c| {
                ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{4E00}'..='\u{9FFF}').contains(&c)
            }),
            _ => unquoted.chars().any(|c| {
                ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
            }),
        };
        if !has_target_script {
            let src_lower_words: Vec<String> = clean_src_prose
                .split_whitespace()
                .map(|t| t.trim_matches(|c: char| !c.is_ascii_alphabetic()))
                .filter(|t| {
                    t.len() >= 2
                        && t.chars().all(|c| c.is_ascii_alphabetic())
                        && t.chars().any(|c| c.is_ascii_lowercase())
                })
                .map(|t| t.to_ascii_lowercase())
                .collect();
            if src_lower_words.len() >= 2 {
                let cand_lower = unquoted.to_ascii_lowercase();
                if src_lower_words
                    .iter()
                    .any(|w| w.len() >= 3 && cand_lower.contains(w.as_str()))
                {
                    return true;
                }
            }
        }

        let mut lower_streak: Vec<String> = Vec::new();
        for raw_tok in unquoted.split_whitespace() {
            if raw_tok.contains("[[")
                || raw_tok
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '@' | '/' | '.' | '_' | ':'))
            {
                lower_streak.clear();
                continue;
            }
            let trimmed = raw_tok.trim_matches(|c: char| !c.is_alphanumeric());
            let ascii_end = trimmed
                .char_indices()
                .find(|&(_, c)| !c.is_ascii())
                .map(|(i, _)| i)
                .unwrap_or(trimmed.len());
            let tok = trimmed[..ascii_end].trim_matches('-');
            let ascii_letters = tok.chars().filter(|c| c.is_ascii_lowercase()).count();
            let valid_lower_prose = ascii_letters >= 3
                && !tok.contains("--")
                && tok.chars().all(|c| c.is_ascii_lowercase() || c == '-')
                && tok.split('-').all(|seg| !seg.is_empty());
            if valid_lower_prose {
                lower_streak.push(tok.to_string());
                if lower_streak.len() >= 2 {
                    let a = &lower_streak[lower_streak.len() - 2];
                    let b = &lower_streak[lower_streak.len() - 1];
                    let pair_letters = a.chars().filter(|c| c.is_ascii_lowercase()).count()
                        + b.chars().filter(|c| c.is_ascii_lowercase()).count();
                    if pair_letters >= 8 {
                        let phrase = format!("{a} {b}");
                        if src_lower.contains(&phrase) {
                            return true;
                        }
                    }
                }
            } else {
                lower_streak.clear();
            }
        }
    }

    false
}

fn evaluate_translation_quality(
    source_text: &str,
    candidate: &str,
    norm_target: &str,
    style: &str,
) -> OutputQualityReport {
    OutputQualityReport {
        script_glitch: has_unexpected_script_glitch(source_text, candidate, norm_target),
        marker_or_numeric_loss: has_numeric_or_marker_loss(source_text, candidate),
        korean_grammar_or_register_defect: has_korean_grammar_or_register_defect_with_style(
            source_text,
            candidate,
            norm_target,
            style,
        ),
        repetition_or_truncation: has_repetition_or_truncation(source_text, candidate, norm_target),
        untranslated_prose_residue: has_untranslated_prose_residue(
            source_text,
            candidate,
            norm_target,
        ),
    }
}

fn is_sane_retry_candidate(source_text: &str, candidate: &str, norm_target: &str) -> bool {
    let c_trimmed = candidate.trim();
    if c_trimmed.is_empty() || looks_like_prompt_echo(source_text, c_trimmed) {
        return false;
    }
    let src_chars = source_text.trim().chars().count();
    let cand_chars = c_trimmed.chars().count();
    if src_chars >= 30 && (cand_chars < 4 || cand_chars > src_chars * 4) {
        return false;
    }
    if norm_target != "English"
        && src_chars >= 20
        && source_text.trim().eq_ignore_ascii_case(c_trimmed)
    {
        return false;
    }
    true
}

#[allow(dead_code)]
fn should_prefer_retry_candidate(
    source_text: &str,
    norm_target: &str,
    first: &str,
    first_conf: ConfidenceSummary,
    cand2: &str,
    cand2_conf: ConfidenceSummary,
) -> bool {
    let rep1 = evaluate_translation_quality(source_text, first, norm_target, "auto");
    should_prefer_retry_candidate_with_report(
        source_text,
        norm_target,
        "auto",
        first,
        first_conf,
        rep1,
        cand2,
        cand2_conf,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn should_prefer_retry_candidate_with_report(
    source_text: &str,
    norm_target: &str,
    style: &str,
    best_text: &str,
    best_conf: ConfidenceSummary,
    best_report: OutputQualityReport,
    cand_text: &str,
    cand_conf: ConfidenceSummary,
    is_stochastic_retry: bool,
) -> bool {
    if !is_sane_retry_candidate(source_text, cand_text, norm_target) {
        return false;
    }
    let _ = best_text;
    let cand_report = evaluate_translation_quality(source_text, cand_text, norm_target, style);
    let best_defects = best_report.defect_count();
    let cand_defects = cand_report.defect_count();
    if cand_defects < best_defects {
        return true;
    }
    if cand_defects > best_defects {
        return false;
    }
    if best_defects == 0 {
        let _ = is_stochastic_retry;
        let heavily_uncertain = best_conf.min_win4_logprob < -0.98 || best_conf.avg_logprob < -0.19;
        let threshold = if heavily_uncertain { 0.045 } else { 0.065 };
        return cand_conf.quality_score() > best_conf.quality_score() + threshold;
    }
    cand_conf.quality_score() > best_conf.quality_score() + 0.015
}

fn looks_untranslated(source_text: &str, out: &str, norm_target: &str) -> bool {
    let clean_src_buf = unwrap_inline_markers_for_shortcut(source_text);
    let clean_src = clean_src_buf.trim();
    if clean_src.is_empty() || shortcut_translation(source_text, norm_target).is_some() {
        return false;
    }
    let clean_out_buf = unwrap_inline_markers_for_shortcut(out);
    let clean_out = clean_out_buf.trim();
    if clean_out.is_empty() {
        return true;
    }

    if clean_src.chars().count() >= 8 && clean_out == clean_src {
        return true;
    }

    if norm_target == "Korean" {
        let out_hangul = clean_out
            .chars()
            .filter(|c| {
                ('\u{AC00}'..='\u{D7A3}').contains(c) || ('\u{3131}'..='\u{318E}').contains(c)
            })
            .count();
        let src_has_kana = clean_src
            .chars()
            .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c));
        let src_has_hanzi = clean_src
            .chars()
            .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
        let src_ascii_words = clean_src
            .split_whitespace()
            .filter(|w| w.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 3)
            .count();
        if (src_has_kana || src_has_hanzi || src_ascii_words >= 3) && out_hangul == 0 {
            return true;
        }
    }

    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetryMode {
    Primary,
    Stage1Retry,
    Stage2Clean,
}

fn build_sampler_for_mode_ios(
    n_vocab: i32,
    family: ModelFamily,
    style: &str,
    mode: RetryMode,
    banned_tokens: &[LlamaToken],
) -> LlamaSampler {
    let is_polished = style.trim().eq_ignore_ascii_case("polished");
    let biases: Vec<LlamaLogitBias> = banned_tokens
        .iter()
        .map(|&tok| LlamaLogitBias::new(tok, -10_000.0))
        .collect();
    let mut chain = Vec::with_capacity(8);
    if !biases.is_empty() {
        chain.push(LlamaSampler::logit_bias(n_vocab, &biases));
    }
    match (family, mode) {
        (ModelFamily::HyMt3, RetryMode::Primary) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(20),
                LlamaSampler::top_p(0.85, 1),
                LlamaSampler::temp(0.10),
                LlamaSampler::dist(42),
            ]);
        }
        (ModelFamily::Qwen35, RetryMode::Primary) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(20),
                LlamaSampler::top_p(0.85, 1),
                LlamaSampler::min_p(0.05, 1),
                LlamaSampler::temp(0.20),
                LlamaSampler::dist(42),
            ]);
        }
        (ModelFamily::Gemma4, RetryMode::Primary) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(40),
                LlamaSampler::top_p(0.90, 1),
                LlamaSampler::min_p(0.05, 1),
                LlamaSampler::temp(0.15),
                LlamaSampler::dist(42),
            ]);
        }
        (_, RetryMode::Primary) => {
            if is_polished {
                chain.extend([
                    LlamaSampler::penalties(n_vocab, 64, 1.01, 0.0, 0.0),
                    LlamaSampler::top_k(20),
                    LlamaSampler::top_p(0.80, 1),
                    LlamaSampler::temp(0.22),
                    LlamaSampler::dist(42),
                ]);
            } else {
                chain.push(LlamaSampler::greedy());
            }
        }
        (ModelFamily::Qwen35 | ModelFamily::Gemma4, RetryMode::Stage1Retry) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(24),
                LlamaSampler::min_p(0.06, 1),
                LlamaSampler::temp(0.16),
                LlamaSampler::dist(17),
            ]);
        }
        (_, RetryMode::Stage1Retry) => {
            if is_polished {
                chain.push(LlamaSampler::greedy());
            } else {
                chain.extend([
                    LlamaSampler::penalties(n_vocab, 64, 1.02, 0.0, 0.0),
                    LlamaSampler::top_k(24),
                    LlamaSampler::min_p(0.06, 1),
                    LlamaSampler::temp(0.16),
                    LlamaSampler::dist(17),
                ]);
            }
        }
        (ModelFamily::Qwen35 | ModelFamily::Gemma4, RetryMode::Stage2Clean) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.05, 0.0, 0.0),
                LlamaSampler::top_k(40),
                LlamaSampler::min_p(0.01, 1),
                LlamaSampler::temp(0.35),
                LlamaSampler::dist(73),
            ]);
        }
        (_, RetryMode::Stage2Clean) => {
            chain.extend([
                LlamaSampler::penalties(n_vocab, 64, 1.04, 0.0, 0.0),
                LlamaSampler::top_k(40),
                LlamaSampler::min_p(0.01, 1),
                LlamaSampler::temp(0.35),
                LlamaSampler::dist(73),
            ]);
        }
    }
    LlamaSampler::chain_simple(chain)
}

#[allow(dead_code)]
fn build_retry_sampler(n_vocab: i32, style: &str) -> LlamaSampler {
    build_sampler_for_mode_ios(
        n_vocab,
        ModelFamily::HyMt2,
        style,
        RetryMode::Stage1Retry,
        &[],
    )
}

fn piece_produces_utf8_error(pending: &[u8], piece: &[u8]) -> bool {
    if pending.is_empty() && std::str::from_utf8(piece).is_ok() {
        return false;
    }
    let mut combined = Vec::with_capacity(pending.len() + piece.len());
    combined.extend_from_slice(pending);
    combined.extend_from_slice(piece);
    match std::str::from_utf8(&combined) {
        Ok(_) => false,
        Err(e) => e.error_len().is_some(),
    }
}

fn update_pending_utf8(pending: &mut Vec<u8>, piece: &[u8]) {
    if pending.is_empty() {
        match std::str::from_utf8(piece) {
            Ok(_) => return,
            Err(e) if e.error_len().is_none() => {
                pending.extend_from_slice(&piece[e.valid_up_to()..]);
                return;
            }
            Err(_) => {}
        }
    }
    let mut combined = Vec::with_capacity(pending.len() + piece.len());
    combined.extend_from_slice(pending);
    combined.extend_from_slice(piece);
    pending.clear();
    let mut slice = combined.as_slice();
    while !slice.is_empty() {
        match std::str::from_utf8(slice) {
            Ok(_) => break,
            Err(e) => {
                if let Some(err_len) = e.error_len() {
                    let next = e.valid_up_to() + err_len;
                    slice = &slice[next.min(slice.len())..];
                } else {
                    pending.extend_from_slice(&slice[e.valid_up_to()..]);
                    break;
                }
            }
        }
    }
}

fn output_tail_forms_ko_latin_hybrid(existing_output: &str, piece: &str) -> bool {
    if piece.is_empty() || !piece.chars().any(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let tail_prev: String = existing_output
        .chars()
        .rev()
        .take(24)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tail_prev.contains('`') {
        let bt_count = existing_output.chars().filter(|&c| c == '`').count();
        if bt_count % 2 == 1 {
            return false;
        }
    }
    let combined = format!("{tail_prev}{piece}");
    let Some(last_tok) = combined.split_whitespace().last() else {
        return false;
    };
    if last_tok.contains("[[")
        || last_tok.contains("http")
        || last_tok
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '.'))
    {
        return false;
    }
    let tchars: Vec<char> = last_tok.chars().collect();
    for k in 0..tchars.len() {
        if ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
            && k + 2 < tchars.len()
            && tchars[k + 1].is_ascii_lowercase()
            && tchars[k + 2].is_ascii_lowercase()
        {
            return true;
        }
    }
    false
}

fn piece_violates_clean_step_script(
    pending_utf8: &[u8],
    piece: &[u8],
    existing_output: &str,
    norm_target: &str,
    src_has_cyrillic: bool,
    src_has_arabic: bool,
    src_has_thai: bool,
) -> bool {
    let mut combined = Vec::with_capacity(pending_utf8.len() + piece.len());
    combined.extend_from_slice(pending_utf8);
    combined.extend_from_slice(piece);

    let (valid_str, tail_incomplete): (&str, &[u8]) = match std::str::from_utf8(&combined) {
        Ok(s) => (s, &[]),
        Err(e) => {
            if e.error_len().is_some() {
                return false;
            }
            let valid = std::str::from_utf8(&combined[..e.valid_up_to()]).unwrap_or("");
            (valid, &combined[e.valid_up_to()..])
        }
    };

    if !tail_incomplete.is_empty() {
        let b0 = tail_incomplete[0];
        if !src_has_cyrillic && (0xD0..=0xD3).contains(&b0) {
            return true;
        }
        if !src_has_arabic && (0xD8..=0xDB).contains(&b0) {
            return true;
        }
        if !src_has_thai
            && tail_incomplete.len() >= 2
            && b0 == 0xE0
            && (0xB8..=0xB9).contains(&tail_incomplete[1])
        {
            return true;
        }
        if norm_target == "Korean"
            && tail_incomplete.len() >= 2
            && b0 == 0xE3
            && (0x81..=0x83).contains(&tail_incomplete[1])
        {
            return true;
        }
        if norm_target == "English"
            && ((b0 == 0xEA && tail_incomplete.len() >= 2 && tail_incomplete[1] >= 0xB0)
                || (0xEB..=0xEC).contains(&b0)
                || (b0 == 0xED && tail_incomplete.len() >= 2 && tail_incomplete[1] <= 0x9E))
        {
            return true;
        }
    }

    for ch in valid_str.chars() {
        if ('\u{0400}'..='\u{04FF}').contains(&ch) && !src_has_cyrillic {
            return true;
        }
        if ('\u{0600}'..='\u{06FF}').contains(&ch) && !src_has_arabic {
            return true;
        }
        if ('\u{0E00}'..='\u{0E7F}').contains(&ch) && !src_has_thai {
            return true;
        }
        if norm_target == "English" && ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
            return true;
        }
    }
    if norm_target == "Korean" {
        if valid_str.chars().any(|ch| {
            ('\u{3040}'..='\u{30FA}').contains(&ch)
                || ('\u{30FC}'..='\u{30FF}').contains(&ch)
                || ('\u{FF65}'..='\u{FF9F}').contains(&ch)
        }) {
            return true;
        }
        if output_tail_forms_ko_latin_hybrid(existing_output, valid_str) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn sample_valid_utf8_token(
    ctx: &llama_cpp_2::context::LlamaContext<'_>,
    model: &LlamaModel,
    sampler: &mut LlamaSampler,
    logit_idx: i32,
    pending_utf8: &[u8],
    piece_buf: &mut Vec<u8>,
    existing_output: &str,
    enforce_clean_script: bool,
    norm_target: &str,
    src_has_cyrillic: bool,
    src_has_arabic: bool,
    src_has_thai: bool,
) -> (LlamaToken, Option<LlamaToken>) {
    let vocab = model.vocab();
    let token = sampler.sample(ctx, logit_idx);
    if vocab.is_eog(token) {
        return (token, None);
    }
    piece_buf.clear();
    let _ = vocab.token_to_piece_into(token, piece_buf, false, None);
    let is_bad = |buf: &[u8]| {
        piece_produces_utf8_error(pending_utf8, buf)
            || (enforce_clean_script
                && piece_violates_clean_step_script(
                    pending_utf8,
                    buf,
                    existing_output,
                    norm_target,
                    src_has_cyrillic,
                    src_has_arabic,
                    src_has_thai,
                ))
    };
    if !is_bad(piece_buf) {
        sampler.accept(token);
        return (token, None);
    }
    let first_bad = token;
    let first_bad_utf8 = piece_produces_utf8_error(pending_utf8, piece_buf).then_some(first_bad);
    let n_vocab = vocab.n_tokens();
    let mut step_banned = vec![first_bad];
    for _ in 0..24 {
        let mut data_array = ctx.token_data_array_ith(logit_idx);
        let biases: Vec<LlamaLogitBias> = step_banned
            .iter()
            .map(|&t| LlamaLogitBias::new(t, -10_000.0))
            .collect();
        let mut bias_sampler = LlamaSampler::logit_bias(n_vocab, &biases);
        bias_sampler.apply(&mut data_array);
        let alt = data_array.sample_token_greedy();
        if vocab.is_eog(alt) {
            sampler.accept(alt);
            return (alt, first_bad_utf8);
        }
        piece_buf.clear();
        let _ = vocab.token_to_piece_into(alt, piece_buf, false, None);
        if !is_bad(piece_buf) {
            sampler.accept(alt);
            return (alt, first_bad_utf8);
        }
        if !step_banned.contains(&alt) {
            step_banned.push(alt);
        } else {
            break;
        }
    }
    sampler.accept(token);
    piece_buf.clear();
    let _ = vocab.token_to_piece_into(token, piece_buf, false, None);
    (token, first_bad_utf8)
}

fn collect_script_glitch_ban_tokens(
    model: &LlamaModel,
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> Vec<LlamaToken> {
    let mut bad_chars: Vec<char> = Vec::new();
    let mut bad_hybrid_tails: Vec<String> = Vec::new();
    let push_unique = |list: &mut Vec<char>, ch: char| {
        if !list.contains(&ch) {
            list.push(ch);
        }
    };
    if norm_target == "Korean" {
        let src_has_hanzi = has_hanzi_chars(source_text);
        let chars: Vec<char> = candidate.chars().collect();
        for (idx, &ch) in chars.iter().enumerate() {
            if ('\u{3040}'..='\u{30FA}').contains(&ch)
                || ('\u{30FC}'..='\u{30FF}').contains(&ch)
                || ('\u{FF65}'..='\u{FF9F}').contains(&ch)
            {
                push_unique(&mut bad_chars, ch);
            } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            {
                let adj_hangul = (idx > 0 && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx - 1]))
                    || (idx + 1 < chars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&chars[idx + 1]));
                if !src_has_hanzi || adj_hangul {
                    push_unique(&mut bad_chars, ch);
                }
            }
        }
        for ch in find_unparenthesized_hanzi_glitch_chars(candidate) {
            push_unique(&mut bad_chars, ch);
        }
        let clean_for_hybrid =
            unwrap_inline_markers_for_shortcut(&strip_urls_and_marker_ids_for_numbers(candidate));
        let src_lower_words: std::collections::HashSet<String> = source_text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_ascii_lowercase())
            .collect();
        for raw_tok in clean_for_hybrid.split_whitespace() {
            if raw_tok.contains('`') || raw_tok.contains("[[") {
                continue;
            }
            let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric());
            if tok.is_empty()
                || tok
                    .chars()
                    .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '.'))
            {
                continue;
            }
            let tchars: Vec<char> = tok.chars().collect();
            let mut k = 0usize;
            while k < tchars.len() {
                if ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    && k + 2 < tchars.len()
                    && tchars[k + 1].is_ascii_lowercase()
                    && tchars[k + 2].is_ascii_lowercase()
                {
                    let start_tail = k + 1;
                    let mut end_tail = start_tail;
                    while end_tail < tchars.len() && tchars[end_tail].is_ascii_lowercase() {
                        end_tail += 1;
                    }
                    let tail: String = tchars[start_tail..end_tail].iter().collect();
                    if tail.len() >= 2 && !bad_hybrid_tails.contains(&tail) {
                        bad_hybrid_tails.push(tail);
                    }
                    k = end_tail;
                    continue;
                }
                if tchars[k].is_ascii_lowercase() {
                    let start = k;
                    while k < tchars.len() && tchars[k].is_ascii_lowercase() {
                        k += 1;
                    }
                    if start == 0
                        && k - start >= 2
                        && k < tchars.len()
                        && ('\u{AC00}'..='\u{D7A3}').contains(&tchars[k])
                    {
                        let prefix: String = tchars[start..k].iter().collect();
                        let tail: String = tchars[k..].iter().collect();
                        let is_ko_particle = [
                            "은", "는", "이", "가", "을", "를", "의", "에", "로", "으로", "과",
                            "와", "도", "만", "라", "다", "야", "랑", "이랑", "까지", "부터",
                            "처럼", "보다", "이나", "나", "서", "께",
                        ]
                        .iter()
                        .any(|p| tail == *p || tail.starts_with(p));
                        if !is_ko_particle
                            && !src_lower_words.contains(&prefix)
                            && !bad_hybrid_tails.contains(&prefix)
                        {
                            bad_hybrid_tails.push(prefix);
                        }
                    }
                    continue;
                }
                k += 1;
            }
        }
    } else if norm_target == "English" {
        for ch in candidate.chars() {
            if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
                push_unique(&mut bad_chars, ch);
            }
        }
    } else if norm_target == "Japanese" {
        let src_has_hangul = source_text
            .chars()
            .any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        if !src_has_hangul {
            for ch in candidate.chars() {
                if ('\u{AC00}'..='\u{D7A3}').contains(&ch) {
                    push_unique(&mut bad_chars, ch);
                }
            }
        }
    } else if matches!(norm_target, "Chinese" | "Traditional Chinese") {
        let src_has_hangul = source_text
            .chars()
            .any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c));
        let src_has_kana = source_text.chars().any(|c| {
            ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{FF65}'..='\u{FF9F}').contains(&c)
        });
        for ch in candidate.chars() {
            if (!src_has_hangul && ('\u{AC00}'..='\u{D7A3}').contains(&ch))
                || (!src_has_kana
                    && (('\u{3040}'..='\u{30FF}').contains(&ch)
                        || ('\u{FF65}'..='\u{FF9F}').contains(&ch)))
            {
                push_unique(&mut bad_chars, ch);
            }
        }
    }
    if bad_chars.is_empty() && bad_hybrid_tails.is_empty() {
        return Vec::new();
    }
    let vocab = model.vocab();
    let n_vocab = vocab.n_tokens();
    let mut out = Vec::new();
    let mut buf = Vec::with_capacity(32);
    for id in 0..n_vocab {
        buf.clear();
        let tok = LlamaToken(id);
        let _ = vocab.token_to_piece_into(tok, &mut buf, false, None);
        if let Ok(piece) = std::str::from_utf8(&buf) {
            let char_hit = !bad_chars.is_empty() && piece.chars().any(|c| bad_chars.contains(&c));
            let hybrid_hit = !bad_hybrid_tails.is_empty()
                && bad_hybrid_tails.iter().any(|suf| {
                    piece == suf
                        || (piece
                            .chars()
                            .next()
                            .map_or(false, |c| ('\u{AC00}'..='\u{D7A3}').contains(&c))
                            && piece.ends_with(suf.as_str()))
                });
            if char_hit || hybrid_hit {
                out.push(tok);
                if out.len() >= 512 {
                    break;
                }
            }
        }
    }
    out
}

fn collect_untranslated_residue_ban_tokens(
    model: &LlamaModel,
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> Vec<LlamaToken> {
    if !matches!(
        norm_target,
        "Korean" | "Japanese" | "Chinese" | "Traditional Chinese"
    ) || norm_target == "English"
        || has_cjk_or_kana(source_text)
    {
        return Vec::new();
    }
    let clean_src_prose = strip_parenthetical_metadata_for_audit(
        &strip_urls_and_marker_ids_for_numbers(&strip_backtick_and_prefix_for_residue(source_text)),
    );
    let clean_cand = unwrap_inline_markers_for_shortcut(&strip_urls_and_marker_ids_for_numbers(
        &strip_backtick_and_prefix_for_residue(candidate),
    ));
    let track_ascii_dq = clean_cand.chars().filter(|&c| c == '"').count() % 2 == 0;
    let mut unquoted = String::with_capacity(clean_cand.len());
    let mut in_ascii_dq = false;
    let mut dq_depth = 0usize;
    let mut sq_depth = 0usize;
    let mut paren_depth = 0usize;
    for ch in clean_cand.chars() {
        match ch {
            '"' if track_ascii_dq => in_ascii_dq = !in_ascii_dq,
            '“' | '「' => dq_depth += 1,
            '”' | '」' => dq_depth = dq_depth.saturating_sub(1),
            '‘' | '『' | '《' => sq_depth += 1,
            '’' | '』' | '》' => sq_depth = sq_depth.saturating_sub(1),
            '(' | '（' => paren_depth += 1,
            ')' | '）' => paren_depth = paren_depth.saturating_sub(1),
            _ if !in_ascii_dq && dq_depth == 0 && sq_depth == 0 && paren_depth == 0 => {
                unquoted.push(ch);
            }
            _ => {}
        }
    }
    let src_lower = clean_src_prose.to_ascii_lowercase();
    let has_target_script = match norm_target {
        "Korean" => unquoted.chars().any(|c| ('가'..='힣').contains(&c)),
        "Japanese" => unquoted.chars().any(|c| {
            ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{4E00}'..='\u{9FFF}').contains(&c)
        }),
        _ => has_hanzi_chars(&unquoted),
    };
    let mut bad_words: Vec<String> = Vec::new();
    let mut lower_streak: Vec<String> = Vec::new();
    for raw_tok in unquoted.split_whitespace() {
        if raw_tok.contains("[[")
            || raw_tok
                .chars()
                .any(|c| c.is_ascii_digit() || matches!(c, '@' | '/' | '.' | '_' | ':'))
        {
            lower_streak.clear();
            continue;
        }
        let tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        let valid_lower = tok.len() >= 3
            && tok.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            && tok.chars().any(|c| c.is_ascii_lowercase())
            && !tok.contains("--");
        if valid_lower && src_lower.contains(tok) {
            if !has_target_script && !bad_words.contains(&tok.to_string()) {
                bad_words.push(tok.to_string());
            }
            lower_streak.push(tok.to_string());
            if lower_streak.len() >= 2 {
                let a = &lower_streak[lower_streak.len() - 2];
                let b = &lower_streak[lower_streak.len() - 1];
                let phrase = format!("{a} {b}");
                if src_lower.contains(&phrase) {
                    for w in [a, b] {
                        if !bad_words.contains(w) {
                            bad_words.push(w.clone());
                        }
                    }
                }
            }
            if bad_words.len() >= 6 {
                break;
            }
        } else {
            lower_streak.clear();
        }
    }
    if bad_words.is_empty() {
        return Vec::new();
    }
    let vocab = model.vocab();
    let n_vocab = vocab.n_tokens();
    let mut out = Vec::new();
    let mut buf = Vec::with_capacity(32);
    for id in 0..n_vocab {
        buf.clear();
        let tok = LlamaToken(id);
        let _ = vocab.token_to_piece_into(tok, &mut buf, false, None);
        if let Ok(piece) = std::str::from_utf8(&buf) {
            let trimmed = piece.strip_prefix(' ').unwrap_or(piece);
            if bad_words.iter().any(|w| trimmed.eq_ignore_ascii_case(w)) {
                out.push(tok);
                if out.len() >= 128 {
                    break;
                }
            }
        }
    }
    out
}

fn collect_repeated_line_ban_tokens(
    model: &LlamaModel,
    source_text: &str,
    candidate: &str,
    norm_target: &str,
) -> Vec<LlamaToken> {
    let mut duplicated_spans: Vec<String> = Vec::new();
    let cand_no_bt = strip_backtick_and_prefix_for_residue(candidate);
    let mut seen_clauses: Vec<String> = Vec::new();
    for raw_clause in cand_no_bt.split(['.', '!', '?', '。', '\n']) {
        let trimmed_q = raw_clause.trim().trim_matches(|c: char| {
            matches!(c, '"' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』')
        });
        let clause = trimmed_q.split_whitespace().collect::<Vec<_>>().join(" ");
        if clause.chars().count() < 14 {
            continue;
        }
        if seen_clauses.contains(&clause) && !source_text.contains(&clause) {
            if !duplicated_spans.contains(&clause) {
                duplicated_spans.push(clause.clone());
            }
        } else {
            seen_clauses.push(clause);
        }
    }
    let src_lines_norm: Vec<String> = source_text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    let mut seen_lines: Vec<String> = Vec::new();
    for raw_line in candidate.lines() {
        let line = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.chars().count() < 10 {
            continue;
        }
        if seen_lines.contains(&line) {
            let src_line_dups = src_lines_norm
                .iter()
                .filter(|sl| sl.eq_ignore_ascii_case(&line))
                .count();
            if src_line_dups < 2 && !duplicated_spans.contains(&line) {
                duplicated_spans.push(line.clone());
            }
        } else {
            seen_lines.push(line);
        }
    }
    if duplicated_spans.is_empty() {
        return Vec::new();
    }

    let src_lower = source_text.to_ascii_lowercase();
    let mut distinctive: Vec<String> = Vec::new();
    for span in &duplicated_spans {
        if norm_target == "Korean" {
            for raw_tok in span.split_whitespace() {
                if raw_tok.contains("[[") || raw_tok.contains('`') {
                    continue;
                }
                let clean = raw_tok.trim_matches(|c: char| {
                    matches!(
                        c,
                        '`' | '\''
                            | '"'
                            | '“'
                            | '”'
                            | '‘'
                            | '’'
                            | '('
                            | ')'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | ':'
                            | ';'
                            | ','
                            | '.'
                            | '!'
                            | '?'
                            | '-'
                    )
                });
                let hangul_cnt = clean
                    .chars()
                    .filter(|c| ('\u{AC00}'..='\u{D7A3}').contains(c))
                    .count();
                if hangul_cnt >= 2
                    && !source_text.contains(clean)
                    && !distinctive.contains(&clean.to_string())
                {
                    distinctive.push(clean.to_string());
                }
            }
        } else if matches!(norm_target, "Japanese" | "Chinese" | "Traditional Chinese") {
            let mut run = String::new();
            let push_run = |r: &mut String, out: &mut Vec<String>| {
                if r.chars().count() >= 2 && !source_text.contains(r.as_str()) && !out.contains(r) {
                    out.push(r.clone());
                }
                r.clear();
            };
            for ch in span.chars() {
                if ('\u{3040}'..='\u{30FF}').contains(&ch)
                    || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
                {
                    run.push(ch);
                } else {
                    push_run(&mut run, &mut distinctive);
                }
            }
            push_run(&mut run, &mut distinctive);
        } else {
            for raw_tok in span.split_whitespace() {
                let clean = raw_tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                if clean.len() >= 4
                    && clean.chars().all(|c| c.is_ascii_alphabetic())
                    && !src_lower.contains(&clean.to_ascii_lowercase())
                    && !distinctive.contains(&clean.to_string())
                {
                    distinctive.push(clean.to_string());
                }
            }
        }
    }
    if distinctive.is_empty() {
        return Vec::new();
    }
    distinctive.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()));
    distinctive.truncate(4);

    let vocab = model.vocab();
    let n_vocab = vocab.n_tokens();
    let mut exact_or_long: Vec<LlamaToken> = Vec::new();
    let mut short_stem: Vec<LlamaToken> = Vec::new();
    let mut buf = Vec::with_capacity(32);
    for id in 0..n_vocab {
        buf.clear();
        let tok = LlamaToken(id);
        let _ = vocab.token_to_piece_into(tok, &mut buf, false, None);
        if let Ok(piece) = std::str::from_utf8(&buf) {
            let trimmed = piece.strip_prefix(' ').unwrap_or(piece);
            let t_chars = trimmed.chars().count();
            if t_chars < 2 {
                continue;
            }
            let long_hit = distinctive.iter().any(|w| {
                if norm_target == "English" {
                    trimmed.eq_ignore_ascii_case(w)
                } else {
                    trimmed == w || (w.starts_with(trimmed) && t_chars >= 3)
                }
            });
            if long_hit {
                exact_or_long.push(tok);
                if exact_or_long.len() >= 128 {
                    break;
                }
            } else if norm_target != "English"
                && distinctive
                    .iter()
                    .any(|w| w.starts_with(trimmed) && t_chars == 2)
                && short_stem.len() < 48
            {
                short_stem.push(tok);
            }
        }
    }
    if !exact_or_long.is_empty() {
        exact_or_long
    } else {
        short_stem
    }
}

fn strip_echoed_history_pairs_ios(
    raw: &str,
    orig_source: &str,
    history_pairs: &[(String, String)],
) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() || history_pairs.is_empty() {
        return s;
    }
    let src_t = orig_source.trim();
    let src_prefix: String = src_t.chars().take(16).collect();
    let src_prefix_len = src_prefix.chars().count();
    let recent_tgts: Vec<String> = history_pairs
        .iter()
        .rev()
        .take(6)
        .filter(|(prev_s, _)| {
            let ps = prev_s.trim();
            !ps.is_empty() && ps != src_t && !(src_prefix_len >= 16 && ps.starts_with(&src_prefix))
        })
        .map(|(_, prev_t)| prev_t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if recent_tgts.is_empty() {
        return s;
    }
    let kept_lines: Vec<&str> = s
        .lines()
        .map(str::trim)
        .filter(|line| {
            if line.is_empty() {
                return false;
            }
            let l_chars = line.chars().count();
            if l_chars >= 10
                && recent_tgts
                    .iter()
                    .any(|prev| prev == line || prev.lines().any(|pl| pl.trim() == *line))
            {
                return false;
            }
            if l_chars >= 18
                && recent_tgts.iter().any(|prev| {
                    prev.chars().count() >= 14
                        && (prev == line || prev.contains(line) || line.starts_with(prev.as_str()))
                })
            {
                return false;
            }
            true
        })
        .collect();
    if !kept_lines.is_empty() {
        s = kept_lines.join("\n").trim().to_string();
    }
    for _ in 0..3 {
        let mut stripped = false;
        for prev in &recent_tgts {
            if prev.chars().count() < 14 {
                continue;
            }
            if s.starts_with(prev.as_str()) && s.len() > prev.len() + 6 {
                s = s[prev.len()..].trim().to_string();
                stripped = true;
                break;
            }
            for sent in prev.split_inclusive(['.', '!', '?', '…']) {
                let st = sent.trim();
                if st.chars().count() >= 20 && s.starts_with(st) && s.len() > st.len() + 6 {
                    s = s[st.len()..].trim().to_string();
                    stripped = true;
                    break;
                }
            }
            if stripped {
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    s
}

fn normalize_echo_cmp_ios(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| {
            matches!(c, '"' | '“' | '”' | '‘' | '’' | '「' | '」' | '『' | '』')
        })
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_clauses_for_echo_check_ios(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        let is_delim = if ch == '.' {
            let prev_digit = idx > 0 && bytes[idx - 1].is_ascii_digit();
            let next_digit = idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit();
            !(prev_digit && next_digit)
        } else {
            matches!(ch, '!' | '?' | '。' | '…' | '\n')
        };
        if is_delim {
            let part = normalize_echo_cmp_ios(&text[start..idx]);
            if !part.is_empty() {
                out.push(part);
            }
            start = idx + ch.len_utf8();
        }
    }
    if start < text.len() {
        let tail = normalize_echo_cmp_ios(&text[start..]);
        if !tail.is_empty() {
            out.push(tail);
        }
    }
    out
}

fn has_history_echo_in_translation_ios(
    source_text: &str,
    candidate: &str,
    history_pairs: &[(String, String)],
) -> bool {
    if history_pairs.is_empty() || candidate.trim().is_empty() {
        return false;
    }
    let src_t = source_text.trim();
    let src_prefix: String = src_t.chars().take(16).collect();
    let recent_tgts: Vec<&str> = history_pairs
        .iter()
        .rev()
        .take(6)
        .filter(|(prev_s, _)| {
            let prev_src = prev_s.trim();
            if prev_src.is_empty() || prev_src == src_t {
                return false;
            }
            if src_prefix.chars().count() >= 16 && prev_src.starts_with(&src_prefix) {
                return false;
            }
            if prev_src.chars().count() >= 8 && src_t.contains(prev_src) {
                return false;
            }
            if src_t.chars().count() >= 8 && prev_src.contains(src_t) {
                return false;
            }
            true
        })
        .map(|(_, prev_t)| prev_t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if recent_tgts.is_empty() {
        return false;
    }
    let src_norm = normalize_echo_cmp_ios(source_text);
    let cand_norm = normalize_echo_cmp_ios(candidate);
    let cand_lines: Vec<String> = candidate
        .lines()
        .map(normalize_echo_cmp_ios)
        .filter(|l| !l.is_empty())
        .collect();
    for prev_tgt in recent_tgts {
        let prev_lines: Vec<String> = prev_tgt
            .lines()
            .map(normalize_echo_cmp_ios)
            .filter(|l| !l.is_empty())
            .collect();
        let prev_full = normalize_echo_cmp_ios(prev_tgt);
        for cl in &cand_lines {
            let cl_chars = cl.chars().count();
            if cl_chars >= 7
                && (cand_lines.len() >= 2 || cl_chars >= 12)
                && !src_norm.contains(cl.as_str())
                && (prev_full == *cl || prev_lines.iter().any(|pl| pl == cl))
            {
                return true;
            }
        }
        for clause in split_clauses_for_echo_check_ios(prev_tgt) {
            if clause.chars().count() >= 14
                && cand_norm.contains(clause.as_str())
                && !src_norm.contains(clause.as_str())
            {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn run_completion_once(
    loaded: &LoadedModel,
    orig_source: &str,
    prompt_source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    seg_glossary: &[&IosGlossaryRule],
    history_pairs: &[(String, String)],
    omit_marker_clause: bool,
    retry_mode: RetryMode,
    banned_tokens: &[LlamaToken],
    mut utf8_suspects_out: Option<&mut Vec<LlamaToken>>,
) -> Result<(String, ConfidenceSummary), String> {
    let vocab = loaded.model.vocab();
    let src_toks = vocab.tokenize(prompt_source.as_bytes(), false, false).len() as u32;
    let (prompt, add_bos) = build_prompt_for_family_with_history(
        &loaded.model,
        loaded.family,
        prompt_source,
        norm_target,
        style,
        page_title,
        "",
        omit_marker_clause,
        history_pairs,
    );
    let parse_special = prompt.contains("<｜hy_")
        || prompt.contains("<|")
        || prompt.contains("[|")
        || prompt.contains("<turn|>");
    let tokens = vocab.tokenize(prompt.as_bytes(), add_bos, parse_special);
    if tokens.is_empty() {
        return Ok((orig_source.to_string(), ConfidenceSummary::default()));
    }

    let max_new_tokens =
        estimate_max_output_tokens_for_prompt(src_toks, prompt_source, norm_target, loaded.n_ctx);
    let needed_ctx = ((tokens.len() as u32) + max_new_tokens + 64)
        .min(loaded.n_ctx)
        .max(1024);

    let caps = loaded.family.capabilities();
    let base_ctx_params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(needed_ctx))
        .with_n_batch(512)
        .with_n_ubatch(512)
        .with_n_seq_max(1)
        .with_no_perf(true)
        .with_n_threads(4)
        .with_n_threads_batch(4);

    let mut ctx = if caps.supports_kv_q8 && caps.supports_flash_attn {
        let q8_params = base_ctx_params
            .clone()
            .with_type_k(KvCacheType::Q8_0)
            .with_type_v(KvCacheType::Q8_0)
            .with_flash_attention_policy(1 as _);
        match loaded.model.new_context(&loaded.backend, q8_params) {
            Ok(c) => c,
            Err(_) => loaded
                .model
                .new_context(&loaded.backend, base_ctx_params)
                .map_err(|e| format!("Context creation failed: {e}"))?,
        }
    } else {
        loaded
            .model
            .new_context(&loaded.backend, base_ctx_params)
            .map_err(|e| format!("Context creation failed: {e}"))?
    };

    let mut batch = LlamaBatch::new(512, 1);
    let total_prompt = tokens.len();
    for (chunk_idx, chunk) in tokens.chunks(512).enumerate() {
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            return Err("Translation cancelled".to_string());
        }
        batch.clear();
        let base_pos = chunk_idx * 512;
        for (offset, &tok) in chunk.iter().enumerate() {
            let pos = (base_pos + offset) as i32;
            let is_last = base_pos + offset + 1 == total_prompt;
            batch
                .add(tok, pos, &[0], is_last)
                .map_err(|e| format!("Batch add failed: {e}"))?;
        }
        ctx.decode(&mut batch)
            .map_err(|e| format!("Prompt decode failed: {e}"))?;
    }

    let mut sampler = build_sampler_for_mode_ios(
        vocab.n_tokens(),
        loaded.family,
        style,
        retry_mode,
        banned_tokens,
    );
    let enforce_clean_script = matches!(retry_mode, RetryMode::Stage2Clean);
    let src_has_cyrillic = orig_source
        .chars()
        .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let src_has_arabic = orig_source
        .chars()
        .any(|c| ('\u{0600}'..='\u{06FF}').contains(&c));
    let src_has_thai = orig_source
        .chars()
        .any(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c));

    let mut rep_guard = RepetitionGuard::new();
    let mut conf_tracker = ConfidenceTracker::new();
    let mut decoder = encoding_rs::UTF_8.new_decoder();
    let mut pending_utf8: Vec<u8> = Vec::new();
    let mut pending_utf8_tokens: Vec<LlamaToken> = Vec::new();
    let mut piece_buf = Vec::<u8>::with_capacity(32);
    let mut output = String::with_capacity((prompt_source.len() * 2).min(4096));
    let mut cur_pos = total_prompt as i32;
    let max_pos = (total_prompt as u32)
        .saturating_add(max_new_tokens)
        .min(needed_ctx.saturating_sub(4));

    while (cur_pos as u32) < max_pos {
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            return Err("Translation cancelled".to_string());
        }
        let logit_idx = batch.n_tokens() - 1;
        let (token, bad_opt) = sample_valid_utf8_token(
            &ctx,
            &loaded.model,
            &mut sampler,
            logit_idx,
            &pending_utf8,
            &mut piece_buf,
            &output,
            enforce_clean_script,
            norm_target,
            src_has_cyrillic,
            src_has_arabic,
            src_has_thai,
        );
        if let Some(bad_tok) = bad_opt {
            if let Some(suspects) = utf8_suspects_out.as_deref_mut() {
                if !suspects.contains(&bad_tok) {
                    suspects.push(bad_tok);
                }
                for &ptok in &pending_utf8_tokens {
                    if !suspects.contains(&ptok) {
                        suspects.push(ptok);
                    }
                }
            }
        }
        if vocab.is_eog(token) {
            break;
        }
        let lp = token_log_prob(ctx.get_logits_ith(logit_idx), token);
        conf_tracker.push(lp);
        let pre_len = output.len();
        if !piece_buf.is_empty() {
            update_pending_utf8(&mut pending_utf8, &piece_buf);
            if pending_utf8.is_empty() {
                pending_utf8_tokens.clear();
            } else {
                pending_utf8_tokens.push(token);
            }
            if let Some(cap) = decoder.max_utf8_buffer_length(piece_buf.len()) {
                output.reserve(cap);
            }
            let _ = decoder.decode_to_string(&piece_buf, &mut output, false);
            if output[pre_len..].contains('\u{FFFD}') {
                if let Some(suspects) = utf8_suspects_out.as_deref_mut() {
                    if !suspects.contains(&token) {
                        suspects.push(token);
                    }
                }
            }
        }

        if piece_might_complete_stop_marker(&piece_buf)
            && has_stop_marker_for_family(loaded.family, &output)
        {
            break;
        }
        if let Some(trim_len) = rep_guard.push_and_check(token, pre_len) {
            output.truncate(trim_len);
            break;
        }

        batch.clear();
        batch
            .add(token, cur_pos, &[0], true)
            .map_err(|e| format!("Token batch add failed: {e}"))?;
        cur_pos += 1;
        ctx.decode(&mut batch)
            .map_err(|e| format!("Token decode failed: {e}"))?;
    }

    let _ = decoder.decode_to_string(&[], &mut output, true);
    let output_for_finalize = if history_pairs.is_empty() {
        output
    } else {
        let cleaned = clean_output_for_family(loaded.family, orig_source, &output);
        strip_echoed_history_pairs_ios(&cleaned, orig_source, history_pairs)
    };
    let mut finalized = finalize_translated_unit(
        loaded.family,
        orig_source,
        norm_target,
        style,
        &output_for_finalize,
    );
    apply_ios_glossary_post_enforce(orig_source, &mut finalized, seg_glossary);
    Ok((finalized, conf_tracker.summary()))
}

#[allow(clippy::too_many_arguments)]
fn translate_paragraph_sentence_by_sentence_ios(
    loaded: &LoadedModel,
    sentences: &[String],
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    all_rules: &[IosGlossaryRule],
    base_history: &[(String, String)],
) -> Result<(String, ConfidenceSummary), String> {
    let mut sent_history = base_history.to_vec();
    let mut out_parts = Vec::with_capacity(sentences.len());
    let mut sum_lp = 0.0f32;
    let mut min_w4 = 0.0f32;
    let mut total_toks = 0u32;

    for sent in sentences {
        if CANCEL_REQUESTED.load(Ordering::Relaxed) {
            return Err("Translation cancelled".to_string());
        }
        let (out_sent, sent_conf) = translate_single_unit_core_ios(
            loaded,
            sent,
            norm_target,
            style,
            page_title,
            all_rules,
            &sent_history,
            false,
        )?;
        if sent_conf.token_count > 0 {
            sum_lp += sent_conf.avg_logprob * (sent_conf.token_count as f32);
            if total_toks == 0 || sent_conf.min_win4_logprob < min_w4 {
                min_w4 = sent_conf.min_win4_logprob;
            }
            total_toks += sent_conf.token_count;
        }
        let s_t = sent.trim();
        let o_t = out_sent.trim();
        let sent_dnt: Vec<&str> = all_rules
            .iter()
            .filter(|r| r.do_not_translate)
            .map(|r| r.source.as_str())
            .collect();
        let sent_poll =
            inspect_translation_pollution(loaded.family, s_t, o_t, o_t, norm_target, &sent_dnt);
        let sent_qual = evaluate_translation_quality(s_t, o_t, norm_target, style);
        if !s_t.is_empty()
            && !o_t.is_empty()
            && !looks_like_prompt_echo(s_t, o_t)
            && !sent_poll.needs_retry()
            && !sent_qual.has_any_defect()
        {
            sent_history.push((s_t.to_string(), o_t.to_string()));
            if sent_history.len() > 16 {
                let drop_n = sent_history.len() - 16;
                sent_history.drain(..drop_n);
            }
        }
        out_parts.push(out_sent);
    }

    let joined = join_translated_sentences(&out_parts, norm_target);
    let agg = ConfidenceSummary {
        avg_logprob: if total_toks > 0 {
            sum_lp / (total_toks as f32)
        } else {
            0.0
        },
        min_win4_logprob: min_w4,
        token_count: total_toks,
    };
    Ok((joined, agg))
}

fn translate_single_unit(
    loaded: &LoadedModel,
    source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    all_rules: &[IosGlossaryRule],
) -> Result<String, String> {
    let (translated, _) = translate_single_unit_core_ios(
        loaded,
        source,
        norm_target,
        style,
        page_title,
        all_rules,
        &[],
        true,
    )?;
    Ok(translated)
}

#[allow(clippy::too_many_arguments)]
fn translate_single_unit_core_ios(
    loaded: &LoadedModel,
    source: &str,
    norm_target: &str,
    style: &str,
    page_title: Option<&str>,
    all_rules: &[IosGlossaryRule],
    history_pairs: &[(String, String)],
    allow_sentence_split: bool,
) -> Result<(String, ConfidenceSummary), String> {
    if let Some(shortcut) = shortcut_translation(source, norm_target) {
        return Ok((shortcut, ConfidenceSummary::default()));
    }
    let seg_rules = filter_ios_glossary(source, all_rules);
    if let Some(gloss_shortcut) = glossary_exact_segment_shortcut(source, &seg_rules) {
        return Ok((gloss_shortcut, ConfidenceSummary::default()));
    }
    let preprocessed = preprocess_source_text(source, norm_target);
    let prompt_src = apply_ios_glossary_pre_substitute(&preprocessed, &seg_rules);

    let mut utf8_suspects: Vec<LlamaToken> = Vec::new();
    let (first, first_conf) = run_completion_once(
        loaded,
        source,
        &prompt_src,
        norm_target,
        style,
        page_title,
        &seg_rules,
        history_pairs,
        false,
        RetryMode::Primary,
        &[],
        Some(&mut utf8_suspects),
    )?;
    if looks_like_prompt_echo(source, &first) || looks_untranslated(source, &first, norm_target) {
        let (retried, ret_conf) = run_completion_once(
            loaded,
            source,
            &prompt_src,
            norm_target,
            style,
            None,
            &seg_rules,
            &[],
            true,
            RetryMode::Primary,
            &[],
            None,
        )?;
        if !looks_untranslated(source, &retried, norm_target) {
            return Ok((retried, ret_conf));
        }
        if source.contains("[[") && source.contains("]]") {
            let plain = unwrap_inline_markers_for_shortcut(source);
            let plain_trimmed = plain.trim();
            if !plain_trimmed.is_empty() && plain_trimmed != source.trim() {
                let plain_rules = filter_ios_glossary(plain_trimmed, all_rules);
                let plain_pre = preprocess_source_text(plain_trimmed, norm_target);
                let plain_prompt = apply_ios_glossary_pre_substitute(&plain_pre, &plain_rules);
                if let Ok((plain_tr, plain_conf)) = run_completion_once(
                    loaded,
                    plain_trimmed,
                    &plain_prompt,
                    norm_target,
                    style,
                    None,
                    &plain_rules,
                    &[],
                    true,
                    RetryMode::Primary,
                    &[],
                    None,
                ) {
                    if !plain_tr.trim().is_empty()
                        && !looks_like_prompt_echo(plain_trimmed, &plain_tr)
                    {
                        return Ok((plain_tr, plain_conf));
                    }
                }
            }
        }
        if !retried.trim().is_empty() {
            return Ok((retried, ret_conf));
        }
        return Ok((first, first_conf));
    }

    let mut best_text = first;
    let mut best_conf = first_conf;
    let mut had_history_echo = false;
    if !history_pairs.is_empty()
        && has_history_echo_in_translation_ios(source, &best_text, history_pairs)
    {
        if let Ok((retried, ret_conf)) = run_completion_once(
            loaded,
            source,
            &prompt_src,
            norm_target,
            style,
            page_title,
            &seg_rules,
            &[],
            false,
            RetryMode::Primary,
            &[],
            Some(&mut utf8_suspects),
        ) {
            if is_sane_retry_candidate(source, &retried, norm_target)
                && !has_history_echo_in_translation_ios(source, &retried, history_pairs)
            {
                best_text = retried;
                best_conf = ret_conf;
                had_history_echo = true;
            }
        }
    }
    let retry_history: &[(String, String)] = if had_history_echo { &[] } else { history_pairs };
    let mut best_report = evaluate_translation_quality(source, &best_text, norm_target, style);
    let mut dnt_miss = has_missing_dnt_glossary_term_ios(&best_text, &seg_rules);
    let src_chars = source.chars().count();
    let needs_retry =
        best_conf.is_low_confidence(src_chars) || best_report.has_any_defect() || dnt_miss;
    if !needs_retry {
        return Ok((best_text, best_conf));
    }

    if let Ok((cand2, cand2_conf)) = run_completion_once(
        loaded,
        source,
        &prompt_src,
        norm_target,
        style,
        page_title,
        &seg_rules,
        retry_history,
        false,
        RetryMode::Stage1Retry,
        &[],
        Some(&mut utf8_suspects),
    ) {
        if should_prefer_retry_candidate_with_report(
            source,
            norm_target,
            style,
            &best_text,
            best_conf,
            best_report,
            &cand2,
            cand2_conf,
            true,
        ) {
            best_report = evaluate_translation_quality(source, &cand2, norm_target, style);
            best_text = cand2;
            best_conf = cand2_conf;
            dnt_miss = has_missing_dnt_glossary_term_ios(&best_text, &seg_rules);
        }
    }

    if best_report.has_any_defect()
        || dnt_miss
        || (src_chars >= 28
            && best_conf.token_count >= 14
            && (best_conf.min_win4_logprob < -1.08 || best_conf.avg_logprob < -0.205))
    {
        let mut ban_tokens = std::mem::take(&mut utf8_suspects);
        if best_report.script_glitch {
            let extra =
                collect_script_glitch_ban_tokens(&loaded.model, source, &best_text, norm_target);
            for t in extra {
                if !ban_tokens.contains(&t) {
                    ban_tokens.push(t);
                }
            }
        }
        if best_report.untranslated_prose_residue {
            let extra = collect_untranslated_residue_ban_tokens(
                &loaded.model,
                source,
                &best_text,
                norm_target,
            );
            for t in extra {
                if !ban_tokens.contains(&t) {
                    ban_tokens.push(t);
                }
            }
        }
        if best_report.repetition_or_truncation {
            let extra =
                collect_repeated_line_ban_tokens(&loaded.model, source, &best_text, norm_target);
            for t in extra {
                if !ban_tokens.contains(&t) {
                    ban_tokens.push(t);
                }
            }
        }
        if let Ok((cand3, cand3_conf)) = run_completion_once(
            loaded,
            source,
            &prompt_src,
            norm_target,
            style,
            page_title,
            &seg_rules,
            &[],
            false,
            RetryMode::Stage2Clean,
            &ban_tokens,
            Some(&mut utf8_suspects),
        ) {
            if should_prefer_retry_candidate_with_report(
                source,
                norm_target,
                style,
                &best_text,
                best_conf,
                best_report,
                &cand3,
                cand3_conf,
                true,
            ) {
                best_report = evaluate_translation_quality(source, &cand3, norm_target, style);
                best_text = cand3;
                best_conf = cand3_conf;
            }
        }
    }

    if allow_sentence_split
        && (best_report.has_any_defect()
            || best_conf.min_win4_logprob < -1.15
            || best_conf.avg_logprob < -0.22)
    {
        if let Some(sentences) = split_paragraph_sentences_for_refinement(source) {
            if let Ok((sdr_text, sdr_conf)) = translate_paragraph_sentence_by_sentence_ios(
                loaded,
                &sentences,
                norm_target,
                style,
                page_title,
                all_rules,
                retry_history,
            ) {
                if should_prefer_retry_candidate_with_report(
                    source,
                    norm_target,
                    style,
                    &best_text,
                    best_conf,
                    best_report,
                    &sdr_text,
                    sdr_conf,
                    false,
                ) {
                    best_text = sdr_text;
                    best_conf = sdr_conf;
                }
            }
        }
    }

    Ok((best_text, best_conf))
}

fn translate_with_model(
    loaded: &LoadedModel,
    source: &str,
    target_lang: &str,
    style: &str,
    glossary_hint: &str,
) -> Result<String, String> {
    if source.trim().is_empty() {
        return Ok(source.to_string());
    }
    let norm_target = normalize_target_lang(target_lang);
    if let Some(shortcut) = shortcut_translation(source, &norm_target) {
        return Ok(shortcut);
    }
    let (page_title, all_rules) = parse_ios_glossary_hint(glossary_hint);
    let top_rules = filter_ios_glossary(source, &all_rules);
    if let Some(gloss_shortcut) = glossary_exact_segment_shortcut(source, &top_rules) {
        return Ok(gloss_shortcut);
    }

    if segment_needs_line_split(source) {
        let lines: Vec<&str> = source.lines().collect();
        let list_has_scope = lines.iter().any(|l| {
            split_list_bullet_prefix(l)
                .and_then(|(_, b)| split_changelog_scope_prefix(b))
                .is_some()
        });
        let bullet_total = lines
            .iter()
            .filter(|l| split_list_bullet_prefix(l).is_some())
            .count();
        let list_polite_help = norm_target == "Korean"
            && !is_dialogue_segment(source)
            && !list_has_scope
            && (bullet_total >= 2 || (lines.len() >= 2 && source.chars().count() <= 480))
            && lines.iter().any(|l| source_has_prohibition_or_request(l))
            && !matches!(
                style.trim(),
                "literal" | "novel" | "auto:novel" | "auto:casual"
            );
        let unit_style = if list_polite_help { "ui_polite" } else { style };
        let mut out_lines = Vec::with_capacity(lines.len());
        for line in lines {
            if CANCEL_REQUESTED.load(Ordering::Relaxed) {
                return Err("Translation cancelled".to_string());
            }
            if line.trim().is_empty() {
                out_lines.push(line.to_string());
            } else {
                out_lines.push(translate_single_unit(
                    loaded,
                    line,
                    &norm_target,
                    unit_style,
                    page_title.as_deref(),
                    &all_rules,
                )?);
            }
        }
        return Ok(out_lines.join("\n"));
    }

    if let Some(chunks) = split_long_paragraph_sentences(source) {
        let mut out_parts = Vec::with_capacity(chunks.len());
        let mut sent_history: Vec<(String, String)> = Vec::new();
        for chunk in chunks {
            if CANCEL_REQUESTED.load(Ordering::Relaxed) {
                return Err("Translation cancelled".to_string());
            }
            let (out_chunk, _) = translate_single_unit_core_ios(
                loaded,
                &chunk,
                &norm_target,
                style,
                page_title.as_deref(),
                &all_rules,
                &sent_history,
                false,
            )?;
            let c_t = chunk.trim();
            let o_t = out_chunk.trim();
            let chunk_dnt: Vec<&str> = all_rules
                .iter()
                .filter(|r| r.do_not_translate)
                .map(|r| r.source.as_str())
                .collect();
            let chunk_poll = inspect_translation_pollution(
                loaded.family,
                c_t,
                o_t,
                o_t,
                &norm_target,
                &chunk_dnt,
            );
            let chunk_qual = evaluate_translation_quality(c_t, o_t, &norm_target, style);
            if !c_t.is_empty()
                && !o_t.is_empty()
                && !looks_like_prompt_echo(c_t, o_t)
                && !chunk_poll.needs_retry()
                && !chunk_qual.has_any_defect()
            {
                sent_history.push((c_t.to_string(), o_t.to_string()));
                if sent_history.len() > 16 {
                    let drop_n = sent_history.len() - 16;
                    sent_history.drain(..drop_n);
                }
            }
            out_parts.push(out_chunk);
        }
        return Ok(join_translated_sentences(&out_parts, &norm_target));
    }

    translate_single_unit(
        loaded,
        source,
        &norm_target,
        style,
        page_title.as_deref(),
        &all_rules,
    )
}

#[no_mangle]
pub extern "C" fn fluo_load_model(model_path: *const c_char, n_gpu_layers: i32, n_ctx: u32) -> i32 {
    let Some(path_str) = cstr_to_string(model_path) else {
        set_last_error("Invalid UTF-8 model path");
        return -1;
    };
    let path = PathBuf::from(&path_str);
    if !path.is_file() {
        set_last_error("Model file does not exist on disk");
        return -2;
    }

    let mut magic = [0u8; 4];
    match File::open(&path).and_then(|mut f| f.read_exact(&mut magic)) {
        Ok(()) if &magic == b"GGUF" => {}
        Ok(()) => {
            set_last_error("Invalid GGUF file header (download may be corrupted — please delete and re-download)");
            return -5;
        }
        Err(e) => {
            set_last_error(&format!("Cannot read model file: {e}"));
            return -2;
        }
    }

    let safe_ctx = n_ctx.clamp(1024, 4096);
    let mut guard = match active_slot().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(existing) = guard.as_ref() {
        if existing.model_path == path_str && existing.n_ctx == safe_ctx {
            return 0;
        }
    }
    *guard = None;

    let backend = match get_backend() {
        Ok(b) => b,
        Err(e) => {
            set_last_error(&e);
            return -3;
        }
    };
    let ngl = if n_gpu_layers < 0 {
        99
    } else {
        n_gpu_layers as u32
    };
    let attempts: Vec<(u32, bool, &str)> = if ngl > 0 {
        vec![
            (ngl, true, "metal-mmap"),
            (0, true, "cpu-mmap"),
            (0, false, "cpu-read"),
        ]
    } else {
        vec![(0, true, "cpu-mmap"), (0, false, "cpu-read")]
    };

    let mut last_err = String::new();
    let mut loaded_model = None;
    for (layers, use_mmap, label) in attempts {
        let model_params = LlamaModelParams::default()
            .with_n_gpu_layers(layers)
            .with_use_mmap(use_mmap);
        match LlamaModel::load_from_file(&backend, &path, &model_params) {
            Ok(model) => {
                loaded_model = Some(model);
                break;
            }
            Err(e) => {
                last_err = format!("{label}: {e}");
            }
        }
    }

    let Some(model) = loaded_model else {
        set_last_error(&last_err);
        return -4;
    };
    let family = ModelFamily::detect(&model, &path_str);
    set_last_error("");
    *guard = Some(LoadedModel {
        model_path: path_str,
        n_ctx: safe_ctx,
        family,
        backend,
        model,
    });
    0
}

#[no_mangle]
pub extern "C" fn fluo_last_error() -> *mut c_char {
    let lock = LAST_LOAD_ERROR.get_or_init(|| Mutex::new(String::new()));
    let msg = lock.lock().map(|g| g.clone()).unwrap_or_default();
    CString::new(msg)
        .unwrap_or_else(|_| CString::new("").unwrap())
        .into_raw()
}

#[no_mangle]
pub extern "C" fn fluo_translate_text(
    text: *const c_char,
    target_lang: *const c_char,
    style: *const c_char,
) -> *mut c_char {
    fluo_translate_with_glossary(text, target_lang, style, std::ptr::null())
}

#[no_mangle]
pub extern "C" fn fluo_translate_with_glossary(
    text: *const c_char,
    target_lang: *const c_char,
    style: *const c_char,
    glossary_hint: *const c_char,
) -> *mut c_char {
    let Some(source) = cstr_to_string(text) else {
        return json_err("Invalid UTF-8 text pointer");
    };
    let target = cstr_to_string(target_lang).unwrap_or_else(|| "Korean".to_string());
    let style_str = cstr_to_string(style).unwrap_or_else(|| "auto".to_string());
    let glossary = cstr_to_string(glossary_hint).unwrap_or_default();

    CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    let guard = match active_slot().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if CANCEL_REQUESTED.load(Ordering::Relaxed) {
        return json_err("Translation cancelled");
    }
    let Some(loaded) = guard.as_ref() else {
        return json_err("No on-device model loaded");
    };

    match translate_with_model(loaded, &source, &target, &style_str, &glossary) {
        Ok(tr) => json_ok(&tr),
        Err(err) => json_err(&err),
    }
}

#[no_mangle]
pub extern "C" fn fluo_cancel_translation() {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
}

#[no_mangle]
pub extern "C" fn fluo_unload_model() {
    CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    let mut guard = match active_slot().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    *guard = None;
}

#[no_mangle]
pub extern "C" fn fluo_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

fn json_c_string(val: &serde_json::Value) -> *mut c_char {
    let s = serde_json::to_string(val)
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"json serialize failed\"}".to_string());
    CString::new(s)
        .unwrap_or_else(|_| CString::new("{\"ok\":false,\"error\":\"nul byte\"}").unwrap())
        .into_raw()
}

fn prepare_request_json_impl(req_str: &str) -> serde_json::Value {
    let v: serde_json::Value = match serde_json::from_str(req_str) {
        Ok(val) => val,
        Err(e) => return serde_json::json!({ "ok": false, "error": format!("Invalid JSON: {e}") }),
    };
    let source = v.get("source").and_then(|x| x.as_str()).unwrap_or("");
    let target_lang = v
        .get("target_lang")
        .and_then(|x| x.as_str())
        .unwrap_or("Korean");
    let style = v.get("style").and_then(|x| x.as_str()).unwrap_or("auto");
    let model_id = v.get("model_id").and_then(|x| x.as_str()).unwrap_or("");
    let runtime_id = v
        .get("runtime_id")
        .and_then(|x| x.as_str())
        .unwrap_or("litert-lm");
    let glossary_hint = v
        .get("glossary_hint")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let page_title_opt = v
        .get("page_title")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let norm_target = normalize_target_lang(target_lang);
    let source_lang = detect_source_lang_tag(source);
    let (hint_title, all_rules) = parse_ios_glossary_hint(glossary_hint);
    let effective_title = page_title_opt.or(hint_title.as_deref());
    let seg_rules = filter_ios_glossary(source, &all_rules);
    let glossary_sig = seg_rules
        .iter()
        .map(|r| format!("{}={}:{}", r.source, r.target, r.do_not_translate))
        .collect::<Vec<_>>()
        .join("|");
    let glossary_hash = sha256_hex_ios(&glossary_sig);
    let cache_key = build_ios_cache_key(
        source,
        model_id,
        runtime_id,
        IOS_PROMPT_VERSION,
        source_lang,
        &norm_target,
        style,
        &glossary_hash,
    );

    if let Some(shortcut) = glossary_exact_segment_shortcut(source, &seg_rules)
        .or_else(|| shortcut_translation(source, &norm_target))
    {
        return serde_json::json!({
            "ok": true,
            "shortcut": shortcut,
            "family": "shortcut",
            "system_prompt": "",
            "user_prompt": "",
            "formatted_raw_prompt": "",
            "max_output_tokens": 48,
            "temperature": 0.0,
            "top_p": 1.0,
            "top_k": 1,
            "repeat_penalty": 1.0,
            "cache_key": cache_key,
            "source_lang": source_lang,
            "prompt_version": IOS_PROMPT_VERSION,
        });
    }

    let mut history_pairs: Vec<(String, String)> = Vec::new();
    if let Some(arr) = v.get("history").and_then(|x| x.as_array()) {
        for item in arr {
            let s = item
                .get("source")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            let t = item
                .get("translation")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            if !s.is_empty() && !t.is_empty() {
                history_pairs.push((s.to_string(), t.to_string()));
            }
        }
    }

    let family = ModelFamily::detect_from_meta("", model_id, "");
    let (sys_prompt, user_prompt, raw_prompt, add_bos) = build_pure_family_prompts(
        family,
        source,
        &norm_target,
        style,
        effective_title,
        &seg_rules,
        &history_pairs,
        false,
    );
    let src_tokens = estimate_approx_tokens(source) as u32;
    let ctx_len = v
        .get("context_length")
        .and_then(|x| x.as_u64())
        .map(|n| n as u32)
        .unwrap_or(1024);
    let max_out = estimate_max_output_tokens_for_prompt(src_tokens, source, &norm_target, ctx_len);
    let (temp, top_p, top_k, rep) = family_sampling_defaults(family);
    let family_name = match family {
        ModelFamily::HyMt2 => "hy_mt2",
        ModelFamily::HyMt3 => "hy_mt3",
        ModelFamily::Qwen35 => "qwen35",
        ModelFamily::Gemma4 => "gemma4",
    };

    serde_json::json!({
        "ok": true,
        "shortcut": serde_json::Value::Null,
        "family": family_name,
        "system_prompt": sys_prompt,
        "user_prompt": user_prompt,
        "formatted_raw_prompt": raw_prompt,
        "add_bos": add_bos,
        "max_output_tokens": max_out,
        "temperature": temp,
        "top_p": top_p,
        "top_k": top_k,
        "repeat_penalty": rep,
        "cache_key": cache_key,
        "source_lang": source_lang,
        "prompt_version": IOS_PROMPT_VERSION,
    })
}

fn postprocess_json_impl(req_str: &str) -> serde_json::Value {
    let v: serde_json::Value = match serde_json::from_str(req_str) {
        Ok(val) => val,
        Err(e) => return serde_json::json!({ "ok": false, "error": format!("Invalid JSON: {e}") }),
    };
    let source = v.get("source").and_then(|x| x.as_str()).unwrap_or("");
    let raw_output = v.get("raw_output").and_then(|x| x.as_str()).unwrap_or("");
    let target_lang = v
        .get("target_lang")
        .and_then(|x| x.as_str())
        .unwrap_or("Korean");
    let style = v.get("style").and_then(|x| x.as_str()).unwrap_or("auto");
    let model_id = v.get("model_id").and_then(|x| x.as_str()).unwrap_or("");
    let glossary_hint = v
        .get("glossary_hint")
        .and_then(|x| x.as_str())
        .unwrap_or("");

    let norm_target = normalize_target_lang(target_lang);
    let family = ModelFamily::detect_from_meta("", model_id, "");
    let (_, all_rules) = parse_ios_glossary_hint(glossary_hint);
    let seg_rules = filter_ios_glossary(source, &all_rules);
    let dnt_terms: Vec<&str> = seg_rules
        .iter()
        .filter(|r| r.do_not_translate)
        .map(|r| r.source.as_str())
        .collect();

    let mut finalized = finalize_translated_unit(family, source, &norm_target, style, raw_output);
    apply_ios_glossary_post_enforce(source, &mut finalized, &seg_rules);
    let poll = inspect_translation_pollution(
        family,
        source,
        raw_output,
        &finalized,
        &norm_target,
        &dnt_terms,
    );
    let quality = evaluate_translation_quality(source, &finalized, &norm_target, style);
    let needs_retry = poll.needs_retry() || quality.has_any_defect();
    let split_sentences = if needs_retry {
        if poll.line_count_mismatch && count_non_empty_lines(source) >= 2 {
            source
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        } else {
            split_paragraph_sentences_for_refinement(source)
                .unwrap_or_else(|| vec![source.to_string()])
        }
    } else {
        Vec::new()
    };

    serde_json::json!({
        "ok": true,
        "translation": finalized,
        "needs_clean_retry": needs_retry,
        "meta_leaked": poll.meta_leaked,
        "markers_corrupted": poll.markers_corrupted,
        "excess_ja_cjk_residue": poll.excess_ja_cjk_residue,
        "ja_cjk_residue_ratio": poll.ja_cjk_residue_ratio,
        "line_count_mismatch": poll.line_count_mismatch,
        "safe_for_history": !needs_retry,
        "split_sentences": split_sentences,
    })
}

fn pack_short_paragraphs_ios(items: &[(String, String, String)]) -> Vec<Vec<(String, String)>> {
    let mut batches: Vec<Vec<(String, String)>> = Vec::new();
    let mut current: Vec<(String, String)> = Vec::new();
    let mut current_chars = 0usize;

    for (key, text, kind) in items {
        let trimmed = text.trim();
        let char_len = trimmed.chars().count();
        let eligible = kind == "paragraph"
            && !trimmed.is_empty()
            && !trimmed.contains('\n')
            && char_len <= 95
            && !trimmed.contains("<p0>");
        if !eligible {
            if !current.is_empty() {
                batches.push(std::mem::take(&mut current));
                current_chars = 0;
            }
            batches.push(vec![(key.clone(), text.clone())]);
            continue;
        }
        if !current.is_empty() && (current.len() >= 4 || current_chars + char_len > 200) {
            batches.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        current.push((key.clone(), text.clone()));
        current_chars += char_len;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn unpack_short_paragraph_batch_ios(
    sources: &[String],
    raw_output: &str,
    norm_target: &str,
    family: ModelFamily,
    style: &str,
    dnt_terms: &[&str],
) -> Option<Vec<String>> {
    if sources.is_empty() {
        return Some(Vec::new());
    }
    let cleaned_full = clean_output_for_family(family, "", raw_output);
    let mut out = Vec::with_capacity(sources.len());
    let mut cursor = 0usize;
    for (idx, src) in sources.iter().enumerate() {
        let open_tag = format!("<p{idx}>");
        let close_tag = format!("</p{idx}>");
        let rel_open = cleaned_full[cursor..].find(&open_tag)?;
        let body_start = cursor + rel_open + open_tag.len();
        let rel_close = cleaned_full[body_start..].find(&close_tag)?;
        let body_end = body_start + rel_close;
        let body = cleaned_full[body_start..body_end].trim();
        if body.is_empty() {
            return None;
        }
        let poll = inspect_translation_pollution(family, src, body, body, norm_target, dnt_terms);
        if poll.markers_corrupted || poll.meta_leaked || poll.excess_ja_cjk_residue {
            return None;
        }
        let finalized = finalize_translated_unit(family, src, norm_target, style, body);
        if finalized.trim().is_empty() {
            return None;
        }
        out.push(finalized);
        cursor = body_end + close_tag.len();
    }
    // Reject extra unexpected <pN> tag after expected items
    let extra_tag = format!("<p{}>", sources.len());
    if cleaned_full[cursor..].contains(&extra_tag) {
        return None;
    }
    Some(out)
}

#[no_mangle]
pub extern "C" fn fluo_prepare_translation_request(request_json: *const c_char) -> *mut c_char {
    let Some(req_str) = cstr_to_string(request_json) else {
        return json_err("Invalid UTF-8 request JSON");
    };
    json_c_string(&prepare_request_json_impl(&req_str))
}

#[no_mangle]
pub extern "C" fn fluo_postprocess_translation(request_json: *const c_char) -> *mut c_char {
    let Some(req_str) = cstr_to_string(request_json) else {
        return json_err("Invalid UTF-8 request JSON");
    };
    json_c_string(&postprocess_json_impl(&req_str))
}

#[no_mangle]
pub extern "C" fn fluo_pack_short_paragraph_batch(segments_json: *const c_char) -> *mut c_char {
    let Some(req_str) = cstr_to_string(segments_json) else {
        return json_err("Invalid UTF-8 segments JSON");
    };
    let arr: Vec<serde_json::Value> = match serde_json::from_str(&req_str) {
        Ok(v) => v,
        Err(e) => return json_err(&format!("Invalid segments JSON: {e}")),
    };
    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let key = entry
            .get("key")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let text = entry
            .get("text")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let kind = entry
            .get("kind")
            .and_then(|x| x.as_str())
            .unwrap_or("paragraph")
            .to_string();
        if !key.is_empty() && !text.trim().is_empty() {
            items.push((key, text, kind));
        }
    }
    let packed = pack_short_paragraphs_ios(&items);
    let out_batches: Vec<serde_json::Value> = packed
        .into_iter()
        .map(|batch| {
            let keys: Vec<String> = batch.iter().map(|(k, _)| k.clone()).collect();
            let sources: Vec<String> = batch.iter().map(|(_, t)| t.clone()).collect();
            let packed_prompt = if batch.len() > 1 {
                batch
                    .iter()
                    .enumerate()
                    .map(|(i, (_, t))| format!("<p{i}>{t}</p{i}>"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                batch[0].1.clone()
            };
            serde_json::json!({
                "keys": keys,
                "sources": sources,
                "is_batch": batch.len() > 1,
                "packed_text": packed_prompt,
            })
        })
        .collect();
    json_c_string(&serde_json::json!({ "ok": true, "batches": out_batches }))
}

#[no_mangle]
pub extern "C" fn fluo_unpack_short_paragraph_batch(
    batch_output_json: *const c_char,
) -> *mut c_char {
    let Some(req_str) = cstr_to_string(batch_output_json) else {
        return json_err("Invalid UTF-8 batch output JSON");
    };
    let v: serde_json::Value = match serde_json::from_str(&req_str) {
        Ok(val) => val,
        Err(e) => return json_err(&format!("Invalid batch output JSON: {e}")),
    };
    let sources: Vec<String> = v
        .get("sources")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let raw_output = v.get("raw_output").and_then(|x| x.as_str()).unwrap_or("");
    let target_lang = v
        .get("target_lang")
        .and_then(|x| x.as_str())
        .unwrap_or("Korean");
    let model_id = v.get("model_id").and_then(|x| x.as_str()).unwrap_or("");
    let style = v.get("style").and_then(|x| x.as_str()).unwrap_or("auto");
    let glossary_hint = v
        .get("glossary_hint")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let norm_target = normalize_target_lang(target_lang);
    let family = ModelFamily::detect_from_meta("", model_id, "");
    let (_, all_rules) = parse_ios_glossary_hint(glossary_hint);
    let dnt_terms: Vec<&str> = all_rules
        .iter()
        .filter(|r| r.do_not_translate)
        .map(|r| r.source.as_str())
        .collect();

    match unpack_short_paragraph_batch_ios(
        &sources,
        raw_output,
        &norm_target,
        family,
        style,
        &dnt_terms,
    ) {
        Some(translations) => json_c_string(&serde_json::json!({
            "ok": true,
            "fallback_required": false,
            "translations": translations,
        })),
        None => json_c_string(&serde_json::json!({
            "ok": true,
            "fallback_required": true,
            "translations": [],
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ios_cache_key_separation() {
        let k_gemma = build_ios_cache_key(
            "Hello world",
            "gemma-4-E2B-it.litertlm",
            "litert-lm",
            IOS_PROMPT_VERSION,
            "en",
            "Korean",
            "auto",
            "gh1",
        );
        let k_hymt3 = build_ios_cache_key(
            "Hello world",
            "Hy-MT3-1.8B-Q4_K_M.gguf",
            "llama-cpp",
            IOS_PROMPT_VERSION,
            "en",
            "Korean",
            "auto",
            "gh1",
        );
        let k_src_lang = build_ios_cache_key(
            "Hello world",
            "gemma-4-E2B-it.litertlm",
            "litert-lm",
            IOS_PROMPT_VERSION,
            "ja",
            "Korean",
            "auto",
            "gh1",
        );
        let k_gloss = build_ios_cache_key(
            "Hello world",
            "gemma-4-E2B-it.litertlm",
            "litert-lm",
            IOS_PROMPT_VERSION,
            "en",
            "Korean",
            "auto",
            "gh2",
        );
        assert_ne!(k_gemma, k_hymt3);
        assert_ne!(k_gemma, k_src_lang);
        assert_ne!(k_gemma, k_gloss);
        assert_eq!(k_gemma.len(), 64);
    }

    #[test]
    fn test_ios_cabi_prepare_and_postprocess() {
        let req = serde_json::json!({
            "source": "「[[0|アルカディア]]の結界が発動した。」[[img0]]",
            "target_lang": "Korean",
            "style": "novel",
            "model_id": "gemma-4-E2B-it.litertlm",
            "runtime_id": "litert-lm",
            "page_title": "Test Novel",
            "glossary_hint": "アルカディア\tアルカディア",
            "history": [
                { "source": "彼は静かに剣を抜いた。", "translation": "그는 조용히 검을 뽑았다." }
            ],
            "context_length": 1024
        });
        let prep = prepare_request_json_impl(&req.to_string());
        assert_eq!(prep["ok"], true);
        assert_eq!(prep["family"], "gemma4");
        assert!(prep["system_prompt"]
            .as_str()
            .unwrap()
            .contains("polite vs. casual"));
        assert!(prep["system_prompt"]
            .as_str()
            .unwrap()
            .contains("proper nouns consistent"));
        assert!(prep["user_prompt"].as_str().unwrap().contains("[[0|"));
        assert!(prep["user_prompt"].as_str().unwrap().contains("[[img0]]"));

        let qwen_req = serde_json::json!({
            "source": "Hello [[0|world]].",
            "target_lang": "Korean",
            "style": "auto",
            "model_id": "Qwen3.5-2B-Q4_K_M.gguf",
            "runtime_id": "llama-cpp",
            "page_title": "Guide",
            "history": [{ "source": "Previous sentence.", "translation": "이전 문장." }]
        });
        let qwen_prep = prepare_request_json_impl(&qwen_req.to_string());
        assert_eq!(qwen_prep["family"], "qwen35");
        let qwen_user = qwen_prep["user_prompt"].as_str().unwrap();
        assert!(qwen_user.contains("<context>"));
        assert!(qwen_user.contains("<source>"));
        assert!(!qwen_user.contains("[Background Information]"));
        assert!(qwen_prep["formatted_raw_prompt"]
            .as_str()
            .unwrap()
            .ends_with("<|im_start|>assistant\n<think>\n\n</think>\n"));

        let post_ok = postprocess_json_impl(
            &serde_json::json!({
                "source": "See [[0|link]] and [[img0]].",
                "raw_output": "<thought>check</thought>\n번역: [[0|링크]]와 [[img0]]를 확인하세요.",
                "target_lang": "Korean",
                "style": "auto",
                "model_id": "gemma-4-E2B-it.litertlm"
            })
            .to_string(),
        );
        assert_eq!(post_ok["ok"], true);
        assert_eq!(
            post_ok["translation"],
            "[[0|링크]]와 [[img0]]를 확인하세요."
        );
        assert_eq!(post_ok["needs_clean_retry"], false);
        assert_eq!(post_ok["safe_for_history"], true);

        let post_leak = postprocess_json_impl(
            &serde_json::json!({
                "source": "アルカディアの魔法が発動した。",
                "raw_output": "[Background Information]\nアルカディアの魔法が発動した。",
                "target_lang": "Korean",
                "style": "novel",
                "model_id": "Qwen3.5-2B-Q4_K_M.gguf"
            })
            .to_string(),
        );
        assert_eq!(post_leak["meta_leaked"], true);
        assert_eq!(post_leak["excess_ja_cjk_residue"], true);
        assert_eq!(post_leak["needs_clean_retry"], true);
        assert_eq!(post_leak["safe_for_history"], false);
    }

    #[test]
    fn test_ios_short_paragraph_batching_and_fallback() {
        let items = vec![
            ("k0".into(), "First short line.".into(), "paragraph".into()),
            ("k1".into(), "Second [[0|line]].".into(), "paragraph".into()),
            (
                "k2".into(),
                "Third [[img0]] line.".into(),
                "paragraph".into(),
            ),
            ("h0".into(), "Chapter Title".into(), "heading".into()),
        ];
        let packed = pack_short_paragraphs_ios(&items);
        assert_eq!(packed.len(), 2);
        assert_eq!(packed[0].len(), 3);
        assert_eq!(packed[1].len(), 1);

        let sources = vec![
            "First short line.".into(),
            "Second [[0|line]].".into(),
            "Third [[img0]] line.".into(),
        ];
        let good = unpack_short_paragraph_batch_ios(
            &sources,
            "<p0>첫 번째 짧은 줄.</p0>\n<p1>두 번째 [[0|줄]].</p1>\n<p2>세 번째 [[img0]] 줄.</p2>",
            "Korean",
            ModelFamily::Gemma4,
            "auto",
            &[],
        );
        assert!(good.is_some());
        assert_eq!(good.unwrap().len(), 3);

        // Missing </p2> tag must trigger fallback (None)
        let bad_count = unpack_short_paragraph_batch_ios(
            &sources,
            "<p0>첫 번째 줄.</p0>\n<p1>두 번째 [[0|줄]].</p1>",
            "Korean",
            ModelFamily::Gemma4,
            "auto",
            &[],
        );
        assert!(bad_count.is_none());

        // Dropped inline marker [[img0]] must trigger fallback (None)
        let bad_marker = unpack_short_paragraph_batch_ios(
            &sources,
            "<p0>첫 번째 줄.</p0>\n<p1>두 번째 [[0|줄]].</p1>\n<p2>세 번째 줄.</p2>",
            "Korean",
            ModelFamily::Gemma4,
            "auto",
            &[],
        );
        assert!(bad_marker.is_none());
    }

    #[test]
    fn test_ios_dynamic_max_tokens_and_hymt3_line_mismatch() {
        assert_eq!(
            estimate_max_output_tokens_for_prompt(10, "hi", "Korean", 1024),
            48
        );
        assert_eq!(
            estimate_max_output_tokens_for_prompt(100, "long", "Korean", 1024),
            240
        );
        let rep = inspect_translation_pollution(
            ModelFamily::HyMt3,
            "Line A.\nLine B.",
            "줄 A와 B.",
            "줄 A와 B.",
            "Korean",
            &[],
        );
        assert!(rep.line_count_mismatch);
        assert!(rep.needs_retry());
    }
}
