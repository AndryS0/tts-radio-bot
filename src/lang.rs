//! Picks a voice language for every part of a message.
//!
//! Text is split into runs of one writing system (Latin, Cyrillic, CJK, ...) and each
//! run gets a language. Cyrillic is told apart as Russian or Ukrainian, CJK is read as
//! Japanese, and Latin goes to a multilingual voice that recognizes English, German,
//! Spanish, Polish, etc. by itself.

use std::{cmp::Ordering, sync::LazyLock};

use whatlang::{Detector, Lang as Whatlang};

/// Latin runs of at most this many words inside other text ("ok", a brand name, a
/// link) are read by the surrounding voice instead of switching voices.
const MAX_EMBEDDED_LATIN_WORDS: usize = 2;

static RU_UK: LazyLock<Detector> =
    LazyLock::new(|| Detector::with_allowlist(vec![Whatlang::Rus, Whatlang::Ukr]));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Ru,
    Uk,
    Ja,
    Ko,
    Zh,
    El,
    Ar,
    He,
    Th,
    Hi,
    Ka,
}

impl Lang {
    pub const ALL: [Lang; 12] = [
        Lang::En,
        Lang::Ru,
        Lang::Uk,
        Lang::Ja,
        Lang::Ko,
        Lang::Zh,
        Lang::El,
        Lang::Ar,
        Lang::He,
        Lang::Th,
        Lang::Hi,
        Lang::Ka,
    ];

    /// ISO 639-1 code.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ru => "ru",
            Lang::Uk => "uk",
            Lang::Ja => "ja",
            Lang::Ko => "ko",
            Lang::Zh => "zh",
            Lang::El => "el",
            Lang::Ar => "ar",
            Lang::He => "he",
            Lang::Th => "th",
            Lang::Hi => "hi",
            Lang::Ka => "ka",
        }
    }

    pub fn from_code(code: &str) -> Option<Lang> {
        Lang::ALL
            .into_iter()
            .find(|lang| lang.code().eq_ignore_ascii_case(code))
    }

    /// The language's name in that language.
    pub fn name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Ru => "Русский",
            Lang::Uk => "Українська",
            Lang::Ja => "日本語",
            Lang::Ko => "한국어",
            Lang::Zh => "中文",
            Lang::El => "Ελληνικά",
            Lang::Ar => "العربية",
            Lang::He => "עברית",
            Lang::Th => "ไทย",
            Lang::Hi => "हिन्दी",
            Lang::Ka => "ქართული",
        }
    }
}

/// A piece of a message to be read by one voice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub lang: Lang,
    pub text: String,
}

/// What a user wrote before, for messages that are ambiguous on their own.
#[derive(Debug, Default)]
pub struct LangHint {
    last: Option<Lang>,
    last_cyrillic: Option<Lang>,
}

/// Splits `text` into segments, each with the language it should be read in.
/// `forced` skips detection. Returns nothing if there is nothing to say.
pub fn plan(text: &str, forced: Option<Lang>, hint: &mut LangHint) -> Vec<Segment> {
    let text = text.trim();
    if !is_speakable(text) {
        return Vec::new();
    }
    if let Some(lang) = forced {
        return vec![Segment {
            lang,
            text: text.to_owned(),
        }];
    }

    let runs = split_runs(text);
    if runs.is_empty() {
        // Only digits and symbols: keep the voice of the previous message.
        return vec![Segment {
            lang: hint.last.unwrap_or(Lang::En),
            text: text.to_owned(),
        }];
    }

    // Russian vs Ukrainian is decided once for the whole message: a short phrase
    // without telltale letters usually sits next to one that has them.
    let cyrillic: String = runs
        .iter()
        .filter(|run| run.script == Script::Cyrillic)
        .map(|run| run.text.as_str())
        .collect();
    let cyrillic_lang = if cyrillic.is_empty() {
        Lang::Ru
    } else {
        detect_cyrillic(&cyrillic, hint)
    };

    let mut segments: Vec<Segment> = runs
        .into_iter()
        .map(|run| Segment {
            lang: run.script.lang().unwrap_or(cyrillic_lang),
            text: run.text,
        })
        .collect();
    absorb_short_latin(&mut segments);
    let segments: Vec<Segment> = merge_same_lang(segments)
        .into_iter()
        .map(|segment| Segment {
            lang: segment.lang,
            text: segment.text.trim().to_owned(),
        })
        .collect();

    hint.last = segments.last().map(|segment| segment.lang);
    segments
}

/// Puts a speaker's name in front of their message. The name is read by the
/// message's first voice when that voice can pronounce it, otherwise by its own.
pub fn prepend_speaker(name: &str, segments: &mut Vec<Segment>) {
    let mut name_segments = plan(name, None, &mut LangHint::default());
    if let ([name_segment], Some(first)) = (name_segments.as_slice(), segments.first_mut()) {
        if can_pronounce(first.lang, name_segment.lang) {
            first.text = format!("{}. {}", name_segment.text, first.text);
            return;
        }
    }
    if let Some(last) = name_segments.last_mut() {
        last.text.push('.');
    }
    segments.splice(0..0, name_segments);
}

/// Every voice copes with Latin names; the Russian and Ukrainian voices can read
/// each other's.
fn can_pronounce(voice: Lang, text: Lang) -> bool {
    voice == text
        || text == Lang::En
        || matches!((voice, text), (Lang::Ru | Lang::Uk, Lang::Ru | Lang::Uk))
}

fn is_speakable(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Script {
    Latin,
    Cyrillic,
    Cjk,
    Hangul,
    Greek,
    Arabic,
    Hebrew,
    Thai,
    Devanagari,
    Georgian,
}

impl Script {
    /// Script of a letter; `None` for digits, spaces, punctuation, emoji, etc.
    fn of(c: char) -> Option<Script> {
        Some(match u32::from(c) {
            0x41..=0x5A | 0x61..=0x7A | 0xC0..=0xD6 | 0xD8..=0xF6 | 0xF8..=0x24F => Script::Latin,
            0x1E00..=0x1EFF => Script::Latin,
            0x400..=0x52F | 0x1C80..=0x1C8F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F => Script::Cyrillic,
            // Kana (incl. half-width) and CJK ideographs.
            0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => Script::Cjk,
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3134F => Script::Cjk,
            0xAC00..=0xD7AF | 0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F => Script::Hangul,
            0xD7B0..=0xD7FF => Script::Hangul,
            0x370..=0x3FF | 0x1F00..=0x1FFF => Script::Greek,
            0x600..=0x6FF | 0x750..=0x77F | 0x8A0..=0x8FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
                Script::Arabic
            }
            0x590..=0x5FF | 0xFB1D..=0xFB4F => Script::Hebrew,
            0xE00..=0xE7F => Script::Thai,
            0x900..=0x97F => Script::Devanagari,
            0x10A0..=0x10FF | 0x1C90..=0x1CBF | 0x2D00..=0x2D2F => Script::Georgian,
            _ => return None,
        })
    }

    /// Language to read this script in; `None` for Cyrillic, which needs detection.
    fn lang(self) -> Option<Lang> {
        Some(match self {
            Script::Latin => Lang::En,
            Script::Cyrillic => return None,
            // Kanji-only text could be Chinese, but Japanese is the likelier guess here.
            Script::Cjk => Lang::Ja,
            Script::Hangul => Lang::Ko,
            Script::Greek => Lang::El,
            Script::Arabic => Lang::Ar,
            Script::Hebrew => Lang::He,
            Script::Thai => Lang::Th,
            Script::Devanagari => Lang::Hi,
            Script::Georgian => Lang::Ka,
        })
    }
}

struct Run {
    script: Script,
    text: String,
}

/// Splits text into runs of one script. Digits, spaces, punctuation and emoji stick
/// to the run before them (at the very start, to the first run).
fn split_runs(text: &str) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut leading = String::new();
    for c in text.chars() {
        match (Script::of(c), runs.last_mut()) {
            (Some(script), Some(run)) if run.script == script => run.text.push(c),
            (Some(script), _) => {
                let mut text = std::mem::take(&mut leading);
                text.push(c);
                runs.push(Run { script, text });
            }
            (None, Some(run)) => run.text.push(c),
            (None, None) => leading.push(c),
        }
    }
    runs
}

/// Hands short Latin runs to a neighboring voice, but only in messages that are
/// mostly non-Latin: "I said こんにちは to them" stays English around the Japanese.
fn absorb_short_latin(segments: &mut Vec<Segment>) {
    let (latin, other): (Vec<&Segment>, Vec<&Segment>) = segments
        .iter()
        .partition(|segment| segment.lang == Lang::En);
    let latin_words: usize = latin.iter().map(|segment| word_count(segment)).sum();
    let other_words: usize = other.iter().map(|segment| word_count(segment)).sum();
    if latin.is_empty() || other.is_empty() || other_words < latin_words {
        return;
    }

    let mut i = 0;
    while i < segments.len() {
        let absorb = segments[i].lang == Lang::En
            && segments[i].text.split_whitespace().count() <= MAX_EMBEDDED_LATIN_WORDS;
        if absorb && i > 0 {
            let latin = segments.remove(i);
            segments[i - 1].text.push_str(&latin.text);
        } else if absorb {
            let latin = segments.remove(i);
            segments[i].text.insert_str(0, &latin.text);
        } else {
            i += 1;
        }
    }
}

fn word_count(segment: &Segment) -> usize {
    match segment.lang {
        // Written without spaces; count about two characters per word.
        Lang::Ja | Lang::Zh | Lang::Th => segment
            .text
            .chars()
            .filter(|c| c.is_alphabetic())
            .count()
            .div_ceil(2),
        _ => segment.text.split_whitespace().count(),
    }
}

fn merge_same_lang(segments: Vec<Segment>) -> Vec<Segment> {
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for segment in segments {
        match merged.last_mut() {
            Some(last) if last.lang == segment.lang => last.text.push_str(&segment.text),
            _ => merged.push(segment),
        }
    }
    merged
}

/// Russian or Ukrainian? Letters unique to one alphabet decide first, then a trigram
/// model if it is confident, then whatever this user wrote last time.
fn detect_cyrillic(text: &str, hint: &mut LangHint) -> Lang {
    let (mut uk, mut ru) = (0usize, 0usize);
    for c in text.chars().flat_map(char::to_lowercase) {
        match c {
            'і' | 'ї' | 'є' | 'ґ' => uk += 1,
            'ы' | 'э' | 'ъ' | 'ё' => ru += 1,
            _ => {}
        }
    }
    let confident = match uk.cmp(&ru) {
        Ordering::Greater => Some(Lang::Uk),
        Ordering::Less => Some(Lang::Ru),
        Ordering::Equal => RU_UK
            .detect(text)
            .filter(|info| info.is_reliable())
            .map(|info| from_whatlang(info.lang())),
    };
    if let Some(lang) = confident {
        hint.last_cyrillic = Some(lang);
        return lang;
    }
    hint.last_cyrillic
        .or_else(|| RU_UK.detect_lang(text).map(from_whatlang))
        .unwrap_or(Lang::Ru)
}

fn from_whatlang(lang: Whatlang) -> Lang {
    if lang == Whatlang::Ukr {
        Lang::Uk
    } else {
        Lang::Ru
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(text: &str) -> Vec<(Lang, String)> {
        detect_with(text, &mut LangHint::default())
    }

    fn detect_with(text: &str, hint: &mut LangHint) -> Vec<(Lang, String)> {
        plan(text, None, hint)
            .into_iter()
            .map(|segment| (segment.lang, segment.text))
            .collect()
    }

    fn lang_of(text: &str) -> Lang {
        let segments = detect(text);
        assert_eq!(segments.len(), 1, "{text:?} -> {segments:?}");
        segments[0].0
    }

    #[test]
    fn detects_single_language_messages() {
        assert_eq!(lang_of("Hello, how are you?"), Lang::En);
        assert_eq!(lang_of("Привіт, як справи?"), Lang::Uk);
        assert_eq!(lang_of("Это тест"), Lang::Ru);
        assert_eq!(lang_of("こんにちは、元気ですか"), Lang::Ja);
        assert_eq!(lang_of("今日"), Lang::Ja);
        assert_eq!(lang_of("안녕하세요"), Lang::Ko);
        assert_eq!(lang_of("Γειά σου"), Lang::El);
    }

    #[test]
    fn tells_russian_from_ukrainian_without_telltale_letters() {
        assert_eq!(lang_of("Привет, как дела?"), Lang::Ru);
        assert_eq!(lang_of("Что ты сейчас делаешь"), Lang::Ru);
        assert_eq!(lang_of("Що робиш зараз"), Lang::Uk);
        assert_eq!(lang_of("Як справи, друже"), Lang::Uk);
    }

    #[test]
    fn ambiguous_cyrillic_follows_previous_messages() {
        let mut hint = LangHint::default();
        detect_with("Привіт, як справи?", &mut hint);
        assert_eq!(detect_with("так", &mut hint)[0].0, Lang::Uk);

        let mut hint = LangHint::default();
        detect_with("Это тест", &mut hint);
        assert_eq!(detect_with("так", &mut hint)[0].0, Lang::Ru);
    }

    #[test]
    fn splits_mixed_language_messages() {
        assert_eq!(
            detect("Привет! How are you doing today?"),
            [
                (Lang::Ru, "Привет!".to_owned()),
                (Lang::En, "How are you doing today?".to_owned())
            ]
        );
        assert_eq!(
            detect("I said こんにちは to them"),
            [
                (Lang::En, "I said".to_owned()),
                (Lang::Ja, "こんにちは".to_owned()),
                (Lang::En, "to them".to_owned())
            ]
        );
    }

    #[test]
    fn short_latin_stays_with_the_surrounding_voice() {
        assert_eq!(
            detect("今日はmeetingがある"),
            [(Lang::Ja, "今日はmeetingがある".to_owned())]
        );
        assert_eq!(
            detect("ok, зрозумів"),
            [(Lang::Uk, "ok, зрозумів".to_owned())]
        );
        assert_eq!(
            detect("Глянь youtube.com, там всё есть"),
            [(Lang::Ru, "Глянь youtube.com, там всё есть".to_owned())]
        );
        let text = "Я вчера купил iPhone, AirPods и MacBook, это круто";
        assert_eq!(detect(text), [(Lang::Ru, text.to_owned())]);
    }

    #[test]
    fn forced_language_skips_detection() {
        let segments = plan("Hello there", Some(Lang::Ja), &mut LangHint::default());
        assert_eq!(
            segments,
            [Segment {
                lang: Lang::Ja,
                text: "Hello there".to_owned()
            }]
        );
    }

    #[test]
    fn digits_only_reuse_the_previous_language() {
        let mut hint = LangHint::default();
        detect_with("Это тест", &mut hint);
        assert_eq!(
            detect_with("123", &mut hint),
            [(Lang::Ru, "123".to_owned())]
        );
        assert_eq!(detect("42"), [(Lang::En, "42".to_owned())]);
    }

    #[test]
    fn speaker_names_use_a_voice_that_can_pronounce_them() {
        let with_speaker = |name: &str, text: &str| {
            let mut segments = plan(text, None, &mut LangHint::default());
            prepend_speaker(name, &mut segments);
            segments
                .into_iter()
                .map(|segment| (segment.lang, segment.text))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            with_speaker("Andrii", "Привіт, як справи?"),
            [(Lang::Uk, "Andrii. Привіт, як справи?".to_owned())]
        );
        assert_eq!(
            with_speaker("Андрій", "Это тест"),
            [(Lang::Ru, "Андрій. Это тест".to_owned())]
        );
        assert_eq!(
            with_speaker("たろう", "Hello there"),
            [
                (Lang::Ja, "たろう.".to_owned()),
                (Lang::En, "Hello there".to_owned())
            ]
        );
    }

    #[test]
    fn nothing_to_say() {
        assert!(detect("?!").is_empty());
        assert!(detect("😂😂 👍").is_empty());
        assert!(detect("   ").is_empty());
    }
}
