# Discord TTS bot

Joins a voice channel and reads people's messages aloud: Russian, Ukrainian,
English, Japanese and more, detected per message (mixed-language messages switch
voices mid-message). Uses Microsoft Edge's free neural voices, with Google Translate
TTS as a fallback. It also plays internet radio, with 25 Ukrainian and 17 Russian
stations built in.
Written in Rust ([serenity] + [songbird], which implements Discord's DAVE voice
encryption, mandatory since March 2026).

## Setup

1. In the [Developer Portal](https://discord.com/developers/applications): create an
   application → **Bot** → **Reset Token**, and turn on **Message Content Intent**
   (Bot → Privileged Gateway Intents).
2. Copy `.env.example` to `.env` and set `DISCORD_TOKEN` (or `BOT_TOKEN`).
3. Run `discord-tts-bot check`. It verifies the token and the intent, lists the servers
   the bot is in, and prints the invite link (permissions: View Channels, Connect, Speak).
4. Start the bot: `cargo run --release`, or run the built binary.

## Commands

| Command | |
|---|---|
| `/tts start user:<person> [channel] [text_channel] [language] [voice]` | Read everything `user` writes. Run it again to add more people, or to change someone's settings. The bot joins `channel`, or stays where it is, or joins the voice channel you're in. `text_channel` limits reading that person to one channel; `language` forces one voice instead of auto-detection; `voice` is male/female. |
| `/tts remove user:<person>` | Stop reading one person (the bot leaves when nobody is left). |
| `/tts list` | Show who is being read, with their settings. |
| `/tts skip [all]` | Skip the message being read (`all`: also everything queued). |
| `/tts stop` | Stop reading everyone and leave (stays if the radio is on). |
| `/radio play station:<name or link> [channel]` | Play a station, or switch to another one. Start typing to pick from the built-in list (by name in any alphabet, by genre: `rock`, `jazz`, `news`, or by country: `ukraine`, `россия`), or paste a link to an MP3 or AAC stream. Joins like `/tts start`. |
| `/radio volume percent:<1-100>` | Set the radio's volume; 100 is as loud as the station sends it. |
| `/radio stop` | Stop the radio (leaves unless someone is being read). |

All messages of all people go into one queue per server and are read in order,
never on top of each other. While several people are being read, each message is
preceded by the author's name whenever the speaker changes (`TTS_ANNOUNCE_NAMES`).
The bot leaves when nobody is being read and the radio is off, or on its own after
`TTS_AUTO_LEAVE_SECS` alone in the channel.

## Radio

The radio plays alongside reading. While a message is read, it's turned down to a
quarter of its volume, then back up a second after the last message ends. If the
stream drops, the bot reconnects on its own, and keeps trying for about two minutes
(long enough for a router to switch to a backup line) before turning the radio off.

Built in (the list lives in `src/radio.rs`):

- **Ukraine:** Українське радіо, Радіо Промінь and Радіо Культура (Suspilne), Громадське
  радіо, Радіо НВ, Армія FM, Радіо Київ 98 FM, Hit FM, Kiss FM, Radio ROKS, Наше Радіо,
  Мелодія FM, Radio Relax, Radio Bayraktar, Radio Jazz, Classic Radio, Люкс FM, Радіо
  Максимум, Nostalgie, NRJ Ukraine, Авторадіо, Lounge FM, Радіо П'ятниця, Radio
  Skovoroda, Львівська хвиля.
- **Russia** (music only; its news stations are state-run and some are sanctioned):
  Европа Плюс, Русское Радио, Ретро FM, Радио Рекорд, DFM, Хит FM, Наше Радио, Rock FM,
  Радио Максимум, Радио Шансон, Дорожное радио, Радио 7, Радио Монте-Карло, Серебряный
  дождь, Радио Джаз, Studio 21, Новое Радио.

Suggestions show each station's country, since some names exist in both (Наше Радіо /
Наше Радио). Before you type, they show the first stations of each country; typing
finds any of them. From some networks (e.g. in Ukraine), traffic to Russian servers is
throttled below the streams' bitrate, so those stations keep cutting out there.

Links must point at the audio stream itself (Icecast/Shoutcast MP3 or AAC). Web pages,
`.m3u`/`.pls` playlists and HLS (`.m3u8`) don't work: open the playlist and use the
link inside it. Links to local network addresses are refused, so the command can't be
used to reach devices near the machine the bot runs on.

## What gets read

- **Language** is chosen per part of a message by writing system. Cyrillic is split into
  Russian or Ukrainian by letters only one alphabet has (і ї є ґ / ы э ъ ё), then by a
  trigram model, then by what the person wrote before. Kana/kanji are read as Japanese.
  Latin text goes to a multilingual voice that recognizes English, German, Spanish,
  Polish, etc. by itself. A word or two of English inside Russian or Japanese text is
  read by that voice instead of switching.
- Links become their domain, mentions and custom emoji become names, markdown is
  stripped. Code blocks, spoilers and emoji-only messages are skipped.
- Messages are queued per server, so nothing overlaps.

## Configuration

Environment variables (or `.env`); see `.env.example`. Voices can be changed per
language, e.g. `TTS_VOICE_EN=en-GB-RyanNeural`; list voices with
`edge-tts --list-voices` (Python package) or in the [Edge voice list][voices].

## Building

- **Windows**: Visual Studio's C++ tools and CMake are needed to compile libopus. VS 2022
  ships CMake; if `cmake` isn't on `PATH`, point `CMAKE` at it:
  `$env:CMAKE = "C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe"`.
  `rust-toolchain.toml` makes rustup use Rust 1.98 for this project.
- **Linux / Raspberry Pi**: `sudo apt install build-essential cmake pkg-config libopus-dev`.
- **Docker**: `docker build -t discord-tts-bot .` then
  `docker run -d --env-file .env --restart unless-stopped discord-tts-bot`.

## Testing without Discord

```sh
discord-tts-bot say "Привіт! How are you? 今日はいい天気" out.mp3   # prints the voice used per segment
cargo test                     # offline unit tests
cargo test -- --ignored        # also checks every voice and radio station live
```

Both TTS services are unofficial endpoints. If Edge TTS stops working, the bot falls
back to Google automatically; updating `EDGE_TTS_VERSION` to the value in
[edge-tts' constants.py][edge-consts] usually fixes Edge.

[serenity]: https://github.com/serenity-rs/serenity
[songbird]: https://github.com/serenity-rs/songbird
[voices]: https://speech.platform.bing.com/consumer/speech/synthesize/readaloud/voices/list?trustedclienttoken=6A5AA1D4EAFF4E9FB37E23D68491D6F4
[edge-consts]: https://github.com/rany2/edge-tts/blob/master/src/edge_tts/constants.py
