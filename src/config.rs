//! Settings read from environment variables (a `.env` file works too).

use std::{collections::HashMap, env, str::FromStr, time::Duration};

use anyhow::{Context, Result, bail, ensure};

use crate::{lang::Lang, tts::Gender};

/// Edge browser version presented to the TTS service (kept in sync with edge-tts).
pub const DEFAULT_EDGE_VERSION: &str = "143.0.3650.75";

/// When to say who is talking before their message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnounceNames {
    /// When reading several people and the speaker changes.
    Auto,
    /// Whenever the speaker changes.
    Always,
    Never,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Speech rate, e.g. "+0%" or "+15%".
    pub rate: String,
    /// Voice pitch, e.g. "+0Hz" or "-5Hz".
    pub pitch: String,
    /// Playback volume, 1.0 = unchanged.
    pub volume: f32,
    /// Volume the radio starts at in a server, 1.0 = as loud as the station.
    pub radio_volume: f32,
    /// Longer messages are cut off.
    pub max_chars: usize,
    /// Leave voice after being the only one in the channel this long; `None` = never.
    pub auto_leave: Option<Duration>,
    pub default_gender: Gender,
    pub announce_names: AnnounceNames,
    pub voice_overrides: HashMap<Lang, String>,
    pub edge_version: String,
    pub google_fallback: bool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let rate = var("TTS_RATE", "+0%");
        ensure!(
            is_signed(&rate, "%"),
            "TTS_RATE must look like +10% or -5%, got {rate:?}"
        );
        let pitch = var("TTS_PITCH", "+0Hz");
        ensure!(
            is_signed(&pitch, "Hz"),
            "TTS_PITCH must look like +10Hz or -5Hz, got {pitch:?}"
        );

        let volume: f32 = parse("TTS_VOLUME", 1.0)?;
        ensure!(
            (0.0..=2.0).contains(&volume),
            "TTS_VOLUME must be between 0 and 2"
        );
        let radio_volume: f32 = parse("TTS_RADIO_VOLUME", 0.5)?;
        ensure!(
            (0.0..=1.0).contains(&radio_volume),
            "TTS_RADIO_VOLUME must be between 0 and 1"
        );
        let max_chars: usize = parse("TTS_MAX_CHARS", 2000)?;
        ensure!(max_chars > 0, "TTS_MAX_CHARS must be positive");
        let auto_leave_secs: u64 = parse("TTS_AUTO_LEAVE_SECS", 60)?;

        let default_gender = match var("TTS_DEFAULT_VOICE", "male").to_lowercase().as_str() {
            "male" => Gender::Male,
            "female" => Gender::Female,
            other => bail!("TTS_DEFAULT_VOICE must be male or female, got {other:?}"),
        };
        let announce_names = match var("TTS_ANNOUNCE_NAMES", "auto").to_lowercase().as_str() {
            "auto" => AnnounceNames::Auto,
            "always" => AnnounceNames::Always,
            "never" => AnnounceNames::Never,
            other => bail!("TTS_ANNOUNCE_NAMES must be auto, always or never, got {other:?}"),
        };

        let mut voice_overrides = HashMap::new();
        for lang in Lang::ALL {
            let key = format!("TTS_VOICE_{}", lang.code().to_uppercase());
            if let Ok(voice) = env::var(&key) {
                ensure!(
                    !voice.is_empty()
                        && voice.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                    "{key} must be an Edge voice name like ru-RU-SvetlanaNeural, got {voice:?}"
                );
                voice_overrides.insert(lang, voice);
            }
        }

        let edge_version = var("EDGE_TTS_VERSION", DEFAULT_EDGE_VERSION);
        ensure!(
            !edge_version.is_empty()
                && edge_version.chars().all(|c| c.is_ascii_digit() || c == '.'),
            "EDGE_TTS_VERSION must look like {DEFAULT_EDGE_VERSION}, got {edge_version:?}"
        );

        Ok(Self {
            rate,
            pitch,
            volume,
            radio_volume,
            max_chars,
            auto_leave: (auto_leave_secs > 0).then(|| Duration::from_secs(auto_leave_secs)),
            default_gender,
            announce_names,
            voice_overrides,
            edge_version,
            google_fallback: parse("TTS_GOOGLE_FALLBACK", true)?,
        })
    }
}

fn var(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_owned())
}

fn parse<T: FromStr>(key: &str, default: T) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match env::var(key) {
        Ok(value) => value
            .trim()
            .parse()
            .with_context(|| format!("invalid {key}: {value:?}")),
        Err(_) => Ok(default),
    }
}

/// "+10%", "-5Hz": sign, 1-3 digits, unit.
fn is_signed(value: &str, unit: &str) -> bool {
    value
        .strip_suffix(unit)
        .and_then(|number| number.strip_prefix(['+', '-']))
        .is_some_and(|digits| {
            (1..=3).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit())
        })
}
