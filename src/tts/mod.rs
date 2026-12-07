//! Text-to-speech: Microsoft Edge neural voices, with Google Translate as a fallback.

mod edge;
mod google;

use std::{collections::HashMap, fmt};

use anyhow::Result;
use tracing::warn;

use crate::{config::Config, lang::Lang};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gender {
    Male,
    Female,
}

impl fmt::Display for Gender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Gender::Male => "male",
            Gender::Female => "female",
        })
    }
}

pub struct Tts {
    edge: edge::EdgeTts,
    google: Option<google::GoogleTts>,
    voice_overrides: HashMap<Lang, String>,
}

impl Tts {
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            edge: edge::EdgeTts::new(
                config.edge_version.clone(),
                config.rate.clone(),
                config.pitch.clone(),
            ),
            google: config
                .google_fallback
                .then(google::GoogleTts::new)
                .transpose()?,
            voice_overrides: config.voice_overrides.clone(),
        })
    }

    /// Edge voice used for `lang`: the `TTS_VOICE_<LANG>` override, or the built-in one.
    pub fn voice(&self, lang: Lang, gender: Gender) -> &str {
        self.voice_overrides
            .get(&lang)
            .map_or_else(|| default_voice(lang, gender), String::as_str)
    }

    /// Returns MP3 audio of `text` spoken in `lang`.
    pub async fn synthesize(&self, text: &str, lang: Lang, gender: Gender) -> Result<Vec<u8>> {
        let result = self.edge.synthesize(text, self.voice(lang, gender)).await;
        match (result, &self.google) {
            (Err(err), Some(google)) => {
                warn!("Edge TTS failed, falling back to Google: {err:#}");
                google.synthesize(text, lang).await
            }
            (result, _) => result,
        }
    }
}

fn default_voice(lang: Lang, gender: Gender) -> &'static str {
    use Gender::{Female, Male};
    match (lang, gender) {
        // Multilingual voices also recognize and read German, Spanish, Polish, etc.
        (Lang::En, Male) => "en-US-AndrewMultilingualNeural",
        (Lang::En, Female) => "en-US-AvaMultilingualNeural",
        (Lang::Ru, Male) => "ru-RU-DmitryNeural",
        (Lang::Ru, Female) => "ru-RU-SvetlanaNeural",
        (Lang::Uk, Male) => "uk-UA-OstapNeural",
        (Lang::Uk, Female) => "uk-UA-PolinaNeural",
        (Lang::Ja, Male) => "ja-JP-KeitaNeural",
        (Lang::Ja, Female) => "ja-JP-NanamiNeural",
        (Lang::Ko, Male) => "ko-KR-InJoonNeural",
        (Lang::Ko, Female) => "ko-KR-SunHiNeural",
        (Lang::Zh, Male) => "zh-CN-YunxiNeural",
        (Lang::Zh, Female) => "zh-CN-XiaoxiaoNeural",
        (Lang::El, Male) => "el-GR-NestorasNeural",
        (Lang::El, Female) => "el-GR-AthinaNeural",
        (Lang::Ar, Male) => "ar-SA-HamedNeural",
        (Lang::Ar, Female) => "ar-SA-ZariyahNeural",
        (Lang::He, Male) => "he-IL-AvriNeural",
        (Lang::He, Female) => "he-IL-HilaNeural",
        (Lang::Th, Male) => "th-TH-NiwatNeural",
        (Lang::Th, Female) => "th-TH-PremwadeeNeural",
        (Lang::Hi, Male) => "hi-IN-MadhurNeural",
        (Lang::Hi, Female) => "hi-IN-SwaraNeural",
        (Lang::Ka, Male) => "ka-GE-GiorgiNeural",
        (Lang::Ka, Female) => "ka-GE-EkaNeural",
    }
}

#[cfg(test)]
mod tests {
    use songbird::input::{
        Input,
        codecs::{get_codec_registry, get_probe},
    };

    use super::*;

    /// The bot hands this audio to songbird, so it must decode there, for every voice.
    #[tokio::test]
    #[ignore = "needs network access to Microsoft's TTS service"]
    async fn every_voice_produces_audio_songbird_can_play() {
        let tts = Tts::new(&Config::from_env().unwrap()).unwrap();
        for lang in Lang::ALL {
            for gender in [Gender::Male, Gender::Female] {
                let mp3 = tts
                    .edge
                    .synthesize("1, 2, 3", tts.voice(lang, gender))
                    .await
                    .unwrap();
                let mut input = Input::from(mp3)
                    .make_playable_async(get_codec_registry(), get_probe())
                    .await
                    .unwrap();
                let parsed = input.parsed_mut().unwrap();
                let mut frames = 0;
                while let Ok(packet) = parsed.format.next_packet() {
                    frames += parsed.decoder.decode(&packet).unwrap().frames();
                }
                // At 24 kHz, anything under half a second means broken audio.
                assert!(frames > 12_000, "{lang:?} {gender}: only {frames} frames");
            }
        }
    }
}
