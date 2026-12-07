//! Client for Microsoft Edge's free "Read aloud" neural TTS service. It speaks the same
//! protocol as the `edge-tts` Python package: https://github.com/rany2/edge-tts

use std::{
    sync::atomic::{AtomicI64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        handshake::client::Request,
        http::{HeaderValue, StatusCode, header},
    },
};
use uuid::Uuid;

const TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const WSS_URL: &str = "wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1";
/// Seconds between 1601-01-01 (Windows file time epoch) and 1970-01-01.
const WIN_EPOCH_OFFSET: u64 = 11_644_473_600;
/// Largest escaped text sent in one request, in bytes (same limit as edge-tts).
const MAX_CHUNK_BYTES: usize = 4096;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(30);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct EdgeTts {
    /// Edge browser version to present as, e.g. "143.0.3650.75".
    browser_version: String,
    rate: String,
    pitch: String,
    /// Correction for a wrong system clock, learned from the server's `Date` header.
    clock_skew_secs: AtomicI64,
}

impl EdgeTts {
    pub fn new(browser_version: String, rate: String, pitch: String) -> Self {
        Self {
            browser_version,
            rate,
            pitch,
            clock_skew_secs: AtomicI64::new(0),
        }
    }

    /// Returns MP3 audio (24 kHz mono) of `text` read by `voice`, e.g. "uk-UA-OstapNeural".
    pub async fn synthesize(&self, text: &str, voice: &str) -> Result<Vec<u8>> {
        let escaped = escape_xml(&strip_control_chars(text));
        let voice = long_voice_name(voice);
        let mut audio = Vec::new();
        for chunk in split_by_bytes(&escaped, MAX_CHUNK_BYTES) {
            let ssml = format!(
                "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='en-US'>\
                 <voice name='{voice}'><prosody pitch='{}' rate='{}' volume='+0%'>{chunk}</prosody>\
                 </voice></speak>",
                self.pitch, self.rate
            );
            audio.extend(self.request(&ssml).await?);
        }
        Ok(audio)
    }

    async fn request(&self, ssml: &str) -> Result<Vec<u8>> {
        let mut socket = self.connect().await?;
        let timestamp = chrono::Utc::now()
            .format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
            .to_string();
        socket
            .send(Message::text(format!(
                "X-Timestamp:{timestamp}\r\n\
                 Content-Type:application/json; charset=utf-8\r\n\
                 Path:speech.config\r\n\r\n\
                 {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\
                 \"sentenceBoundaryEnabled\":\"true\",\"wordBoundaryEnabled\":\"false\"}},\
                 \"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n"
            )))
            .await?;
        // The trailing "Z" after the timestamp is intentional; Edge sends it too.
        socket
            .send(Message::text(format!(
                "X-RequestId:{}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{timestamp}Z\r\n\
                 Path:ssml\r\n\r\n{ssml}",
                Uuid::new_v4().simple()
            )))
            .await?;

        let mut audio = Vec::new();
        loop {
            let message = timeout(RECEIVE_TIMEOUT, socket.next())
                .await
                .context("Edge TTS stopped responding")?
                .ok_or_else(|| anyhow!("Edge TTS closed the connection early"))??;
            match message {
                Message::Text(text) => {
                    if header_value(&text, "Path") == Some("turn.end") {
                        break;
                    }
                }
                Message::Binary(data) => {
                    // Binary frames: 2-byte big-endian header length, headers, audio.
                    ensure!(data.len() >= 2, "Edge TTS sent a truncated frame");
                    let header_len = usize::from(u16::from_be_bytes([data[0], data[1]]));
                    ensure!(
                        data.len() >= 2 + header_len,
                        "Edge TTS sent a truncated frame"
                    );
                    let headers = String::from_utf8_lossy(&data[2..2 + header_len]);
                    if header_value(&headers, "Path") == Some("audio") {
                        audio.extend_from_slice(&data[2 + header_len..]);
                    }
                }
                Message::Close(frame) => bail!("Edge TTS closed the connection: {frame:?}"),
                _ => {}
            }
        }
        let _ = socket.close(None).await;
        ensure!(
            !audio.is_empty(),
            "Edge TTS returned no audio (is the voice name right?)"
        );
        Ok(audio)
    }

    async fn connect(&self) -> Result<Socket> {
        let mut retried = false;
        loop {
            let result = timeout(CONNECT_TIMEOUT, connect_async(self.handshake_request()?))
                .await
                .context("timed out connecting to Edge TTS")?;
            match result {
                Ok((socket, _)) => return Ok(socket),
                // The Sec-MS-GEC token is derived from the current time, so a wrong
                // system clock gets 403. Learn the server's time and retry once.
                Err(tungstenite::Error::Http(response))
                    if response.status() == StatusCode::FORBIDDEN && !retried =>
                {
                    retried = true;
                    self.sync_clock(response.headers().get(header::DATE));
                }
                Err(err) => return Err(err).context("failed to connect to Edge TTS"),
            }
        }
    }

    fn handshake_request(&self) -> Result<Request> {
        let url = format!(
            "{WSS_URL}?TrustedClientToken={TRUSTED_CLIENT_TOKEN}&ConnectionId={}\
             &Sec-MS-GEC={}&Sec-MS-GEC-Version=1-{}",
            Uuid::new_v4().simple(),
            self.sec_ms_gec(),
            self.browser_version
        );
        let major = self.browser_version.split('.').next().unwrap_or_default();
        let user_agent = format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/{major}.0.0.0 Safari/537.36 Edg/{major}.0.0.0"
        );
        let muid = Uuid::new_v4().simple().to_string().to_uppercase();

        let mut request = url.into_client_request()?;
        let headers = request.headers_mut();
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold"),
        );
        headers.insert(header::USER_AGENT, HeaderValue::from_str(&user_agent)?);
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip, deflate, br, zstd"),
        );
        headers.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9"),
        );
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("muid={muid};"))?,
        );
        Ok(request)
    }

    /// SHA-256 of the current Windows file time (rounded down to 5 minutes) followed
    /// by the client token, as uppercase hex.
    fn sec_ms_gec(&self) -> String {
        let now = unix_now() + self.clock_skew_secs.load(Ordering::Relaxed);
        let secs = u64::try_from(now).unwrap_or_default() + WIN_EPOCH_OFFSET;
        let ticks = u128::from(secs - secs % 300) * 10_000_000;
        Sha256::digest(format!("{ticks}{TRUSTED_CLIENT_TOKEN}"))
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect()
    }

    fn sync_clock(&self, date: Option<&HeaderValue>) {
        let server_time = date
            .and_then(|value| value.to_str().ok())
            .and_then(|value| httpdate::parse_http_date(value).ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        if let Some(server_time) = server_time {
            let skew = i64::try_from(server_time.as_secs()).unwrap_or_default() - unix_now();
            self.clock_skew_secs.store(skew, Ordering::Relaxed);
        }
    }
}

fn unix_now() -> i64 {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since_epoch.as_secs()).unwrap_or_default()
}

/// "en-US-AndrewNeural" -> "Microsoft Server Speech Text to Speech Voice (en-US, AndrewNeural)".
fn long_voice_name(short: &str) -> String {
    let mut parts = short.splitn(3, '-');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(lang), Some(region), Some(name)) if name.ends_with("Neural") => {
            // Voices like "zh-CN-liaoning-XiaobeiNeural" have a sub-region.
            let (region, name) = match name.split_once('-') {
                Some((subregion, name)) => (format!("{region}-{subregion}"), name),
                None => (region.to_owned(), name),
            };
            format!("Microsoft Server Speech Text to Speech Voice ({lang}-{region}, {name})")
        }
        _ => short.to_owned(),
    }
}

/// The service rejects some control characters (e.g. vertical tab).
fn strip_control_chars(text: &str) -> String {
    text.chars()
        .map(|c| match u32::from(c) {
            0..=8 | 11..=12 | 14..=31 => ' ',
            _ => c,
        })
        .collect()
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Splits text into chunks of at most `limit` bytes, preferring newlines and spaces,
/// and never cutting a UTF-8 character or an XML entity like `&amp;` in half.
fn split_by_bytes(text: &str, limit: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = text.trim();
    while rest.len() > limit {
        let hard_limit = floor_char_boundary(rest, limit);
        let mut at = rest[..hard_limit].rfind(['\n', ' ']).unwrap_or(hard_limit);
        if let Some(amp) = rest[..at].rfind('&') {
            if !rest[amp..at].contains(';') {
                at = amp;
            }
        }
        if at == 0 {
            // Cannot split nicely; take one character to guarantee progress.
            at = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let (chunk, tail) = rest.split_at(at);
        if !chunk.trim().is_empty() {
            chunks.push(chunk.trim());
        }
        rest = tail.trim_start();
    }
    if !rest.is_empty() {
        chunks.push(rest);
    }
    chunks
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    (0..=index.min(text.len()))
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0)
}

/// Value of a `Name:value` header in a frame's CRLF-separated header block.
fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers
        .split("\r\n")
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_short_voice_names() {
        assert_eq!(
            long_voice_name("uk-UA-OstapNeural"),
            "Microsoft Server Speech Text to Speech Voice (uk-UA, OstapNeural)"
        );
        assert_eq!(
            long_voice_name("zh-CN-liaoning-XiaobeiNeural"),
            "Microsoft Server Speech Text to Speech Voice (zh-CN-liaoning, XiaobeiNeural)"
        );
    }

    #[test]
    fn splits_long_text_safely() {
        assert_eq!(split_by_bytes("aaa bbb ccc", 7), ["aaa", "bbb ccc"]);
        // Never inside an entity...
        assert_eq!(split_by_bytes("abc&amp;def", 6), ["abc", "&amp;d", "ef"]);
        // ...or a multi-byte character (Cyrillic letters are 2 bytes).
        assert_eq!(split_by_bytes("привіт", 5), ["пр", "ив", "іт"]);
    }

    #[test]
    fn parses_headers() {
        let frame = "X-RequestId:abc\r\nPath:turn.end\r\n\r\n{}";
        assert_eq!(header_value(frame, "path"), Some("turn.end"));
        assert_eq!(header_value(frame, "Content-Type"), None);
    }

    #[tokio::test]
    #[ignore = "needs network access to Microsoft's TTS service"]
    async fn synthesizes_speech() {
        let tts = EdgeTts::new(
            crate::config::DEFAULT_EDGE_VERSION.to_owned(),
            "+0%".to_owned(),
            "+0Hz".to_owned(),
        );
        let audio = tts
            .synthesize("Привіт! Як справи?", "uk-UA-OstapNeural")
            .await
            .unwrap();
        // 48 kbit/s MP3: even a short phrase is several kilobytes.
        assert!(audio.len() > 4000, "only {} bytes", audio.len());
    }
}
