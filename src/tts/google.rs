//! Google Translate's TTS endpoint: lower quality than Edge, used as a fallback.

use std::time::Duration;

use anyhow::{Result, ensure};

use crate::lang::Lang;

const URL: &str = "https://translate.google.com/translate_tts";
/// The endpoint rejects longer requests.
const MAX_CHUNK_CHARS: usize = 200;

pub struct GoogleTts {
    http: reqwest::Client,
}

impl GoogleTts {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("Mozilla/5.0")
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self { http })
    }

    /// Returns MP3 audio of `text` read in `lang`.
    pub async fn synthesize(&self, text: &str, lang: Lang) -> Result<Vec<u8>> {
        let tl = match lang {
            Lang::Zh => "zh-CN",
            other => other.code(),
        };
        let chunks = split_chars(text, MAX_CHUNK_CHARS);
        let total = chunks.len().to_string();
        let mut audio = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let idx = i.to_string();
            let textlen = chunk.chars().count().to_string();
            let response = self
                .http
                .get(URL)
                .query(&[
                    ("ie", "UTF-8"),
                    ("client", "tw-ob"),
                    ("tl", tl),
                    ("q", chunk),
                    ("idx", &idx),
                    ("total", &total),
                    ("textlen", &textlen),
                ])
                .send()
                .await?
                .error_for_status()?;
            audio.extend_from_slice(&response.bytes().await?);
        }
        ensure!(!audio.is_empty(), "Google TTS returned no audio");
        Ok(audio)
    }
}

/// Splits text into chunks of at most `max` characters, preferring to break after
/// spaces and punctuation (Japanese has no spaces).
fn split_chars(text: &str, max: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    let mut last_break = None;
    for c in text.chars() {
        current.push(c);
        count += 1;
        if c.is_whitespace() || matches!(c, '.' | ',' | '!' | '?' | '。' | '、' | '！' | '？') {
            last_break = Some(current.len());
        }
        if count >= max {
            let at = last_break.unwrap_or(current.len());
            let tail = current.split_off(at);
            chunks.push(std::mem::replace(&mut current, tail));
            count = current.chars().count();
            last_break = None;
        }
    }
    chunks.push(current);
    chunks
        .into_iter()
        .map(|chunk| chunk.trim().to_owned())
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_at_word_boundaries() {
        assert_eq!(split_chars("one two three", 8), ["one two", "three"]);
        assert_eq!(split_chars("今日は、いい天気", 5), ["今日は、", "いい天気"]);
        assert_eq!(split_chars("abcdef", 3), ["abc", "def"]);
    }
}
