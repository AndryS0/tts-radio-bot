//! Turns a raw Discord message into text that sounds reasonable when read aloud.

use std::sync::LazyLock;

use regex::{Captures, Regex};

/// A mention in a message; the resolver passed to [`to_speech`] turns it into a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mention {
    User(u64),
    Role(u64),
    Channel(u64),
}

macro_rules! regex {
    ($re:literal) => {{
        static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new($re).unwrap());
        &*RE
    }};
}

/// Characters after which a line break needs no extra full stop.
const SENTENCE_END: &[char] = &['.', '!', '?', '…', ',', ';', ':', '。', '！', '？', '、'];

/// Rewrites Discord markup for speech: code blocks and spoilers are dropped, links
/// become their domain, mentions and custom emoji become names, markdown is removed
/// and each line becomes a sentence. The result is cut to `max_chars` characters.
pub fn to_speech(
    content: &str,
    resolve: impl Fn(Mention) -> Option<String>,
    max_chars: usize,
) -> String {
    let text = regex!(r"```[\s\S]*?```").replace_all(content, " ");
    let text = regex!(r"\|\|[\s\S]*?\|\|").replace_all(&text, " ");
    let text = regex!(r"\[([^\]\n]+)\]\(<?https?://[^)\s]*>?\)").replace_all(&text, "$1");
    let text = regex!(r"<?https?://(?:www\.)?([^/\s>?#:]+)[^\s>]*>?").replace_all(&text, "$1");
    let text = regex!(r"<a?:(\w+):\d+>").replace_all(&text, " $1 ");
    let text = regex!(r"<(@!?|@&|#)(\d+)>").replace_all(&text, |caps: &Captures| {
        let id = caps[2].parse().unwrap_or(0);
        let mention = match &caps[1] {
            "@&" => Mention::Role(id),
            "#" => Mention::Channel(id),
            _ => Mention::User(id),
        };
        resolve(mention).unwrap_or_default()
    });
    let text = regex!(r"</([^:>]+):\d+>").replace_all(&text, "$1");
    let text = regex!(r"<(?:t:-?\d+(?::[tTdDfFR])?|id:\w+)>").replace_all(&text, " ");
    let text = regex!(r"@(everyone|here)\b").replace_all(&text, "$1");
    let text = regex!(r"(?m)^[ \t]*(?:#{1,3}|-#|>{1,3}|[-•])[ \t]+").replace_all(&text, "");
    let text: String = text
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '~' | '|' | '\\'))
        .map(|c| if c == '_' { ' ' } else { c })
        .collect();

    let lines: Vec<String> = text
        .lines()
        .map(|line| collapse_repeats(&line.split_whitespace().collect::<Vec<_>>().join(" ")))
        .filter(|line| !line.is_empty())
        .collect();
    let mut speech = String::new();
    for (i, line) in lines.iter().enumerate() {
        speech.push_str(line);
        if i + 1 < lines.len() {
            if !line.ends_with(SENTENCE_END) {
                speech.push('.');
            }
            speech.push(' ');
        }
    }

    if let Some((cut, _)) = speech.char_indices().nth(max_chars) {
        speech.truncate(cut);
    }
    speech.trim_end().to_owned()
}

/// "ааааааа!!!!!!" -> "ааа!!!". Digits are left alone so numbers stay intact.
fn collapse_repeats(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev = None;
    let mut count = 0;
    for c in text.chars() {
        if prev == Some(c) {
            count += 1;
        } else {
            prev = Some(c);
            count = 1;
        }
        if count <= 3 || c.is_numeric() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech(content: &str) -> String {
        to_speech(content, |_| None, 2000)
    }

    #[test]
    fn strips_markdown() {
        assert_eq!(
            speech("hello **world** and __you__ ~~not~~ `code`"),
            "hello world and you not code"
        );
        assert_eq!(
            speech("# Title\n> quoted\n-# small\n- item"),
            "Title. quoted. small. item"
        );
    }

    #[test]
    fn skips_code_blocks_and_spoilers() {
        assert_eq!(speech("look ```rust\nfn main() {}\n``` ok"), "look ok");
        assert_eq!(
            speech("the killer is ||the butler|| lol"),
            "the killer is lol"
        );
    }

    #[test]
    fn links_become_domains() {
        assert_eq!(
            speech("check https://www.youtube.com/watch?v=abc now"),
            "check youtube.com now"
        );
        assert_eq!(speech("<https://discord.gg/xyz>"), "discord.gg");
        assert_eq!(
            speech("read [the docs](https://example.com/a/b) first"),
            "read the docs first"
        );
    }

    #[test]
    fn mentions_and_emoji_become_names() {
        let resolve = |mention| match mention {
            Mention::User(1) => Some("Bob".to_owned()),
            Mention::Role(2) => Some("Admins".to_owned()),
            Mention::Channel(3) => Some("general".to_owned()),
            _ => None,
        };
        assert_eq!(
            to_speech("<@1> <@!1> ask <@&2> in <#3> or <@9>", resolve, 100),
            "Bob Bob ask Admins in general or"
        );
        assert_eq!(
            speech("lol <:pepe_laugh:123456789> <a:dance:42>"),
            "lol pepe laugh dance"
        );
        assert_eq!(
            speech("@everyone use </tts start:123> at <t:1700000000:R>"),
            "everyone use tts start at"
        );
    }

    #[test]
    fn lines_become_sentences() {
        assert_eq!(
            speech("first line\nsecond line!\n\nthird"),
            "first line. second line! third"
        );
    }

    #[test]
    fn collapses_repeated_characters_but_not_numbers() {
        assert_eq!(speech("аааааааа!!!!!! 1000000"), "ааа!!! 1000000");
    }

    #[test]
    fn truncates_to_max_chars() {
        assert_eq!(to_speech("Привіт, як справи?", |_| None, 6), "Привіт");
    }
}
