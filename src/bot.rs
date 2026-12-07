//! Discord side: the /tts and /radio commands, one voice session per server, and
//! playback.

use std::{
    collections::HashMap,
    fmt::Write as _,
    num::NonZeroU64,
    ops::Deref,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use futures::{StreamExt, stream};
use serenity::{
    all::{
        ChannelId, ChannelType, CommandInteraction, CommandOptionType, Context,
        CreateAllowedMentions, CreateAutocompleteResponse, CreateCommand, CreateCommandOption,
        CreateInteractionResponse, CreateInteractionResponseMessage, EditInteractionResponse,
        EventHandler, Guild, GuildId, Interaction, InteractionContext, Message, MessageId, Ready,
        ResolvedOption, ResolvedValue, RoleId, UserId, VoiceState,
    },
    async_trait,
};
use songbird::{
    Event, EventContext, Songbird, TrackEvent,
    error::JoinError,
    events::EventData,
    input::Input,
    tracks::{Track, TrackHandle},
};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    config::{AnnounceNames, Config},
    lang::{self, Lang, LangHint},
    radio,
    text::{self, Mention},
    tts::{Gender, Tts},
};

/// How many parts of one message (one per language) are synthesized at once.
const PARALLEL_SEGMENTS: usize = 3;
/// Discord nicknames are at most 32 characters.
const MAX_NAME_CHARS: usize = 32;
/// Discord shows at most this many autocomplete suggestions.
const MAX_SUGGESTIONS: usize = 25;
/// The radio's volume while a message is read over it, relative to its own.
const DUCKED_VOLUME: f32 = 0.25;
/// The radio stays turned down this long after speech, so it doesn't jump up and
/// down between messages.
const UNDUCK_DELAY: Duration = Duration::from_secs(1);
/// Attempts in a row to reconnect a dropped radio stream before giving up...
const RADIO_RETRIES: u32 = 10;
/// ...each after waiting this long times the attempt number: about two minutes in
/// all, enough for a router to switch to a backup line.
const RADIO_RETRY_DELAY: Duration = Duration::from_secs(2);
/// A stream that played this long was working, so reconnecting starts afresh.
const RADIO_STABLE: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Bot(Arc<Inner>);

pub struct Inner {
    config: Config,
    tts: Tts,
    radio: radio::Client,
    songbird: Arc<Songbird>,
    sessions: Mutex<HashMap<GuildId, Session>>,
}

impl Deref for Bot {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

/// The bot in one server's voice channel: who is read, one queue for all of their
/// messages, and the radio. It leaves when nobody is read and the radio is off.
struct Session {
    /// People being read, in the order they were added.
    targets: Vec<(UserId, Target)>,
    utterances: mpsc::UnboundedSender<Utterance>,
    /// Messages whose snowflake id is at most this are dropped (see `/tts skip`).
    skip_upto: Arc<AtomicU64>,
    radio: Option<Radio>,
    /// Bumped on every voice state change in the server; an auto-leave timer only
    /// acts if nothing changed while it waited.
    voice_epoch: u64,
}

impl Session {
    fn target(&self, user_id: UserId) -> Option<&Target> {
        self.targets
            .iter()
            .find(|(id, _)| *id == user_id)
            .map(|(_, target)| target)
    }

    fn is_idle(&self) -> bool {
        self.targets.is_empty() && self.radio.is_none()
    }
}

/// A radio stream playing next to the speech.
struct Radio {
    /// How replies call it: the station's name, or where the stream comes from.
    name: String,
    url: String,
    track: TrackHandle,
    /// Set with `/radio volume`.
    volume: f32,
    /// Turned down while messages are read.
    ducked: bool,
    started: Instant,
    /// Connection attempts in a row that failed or didn't last (see `reconnect_radio`).
    failures: u32,
}

impl Radio {
    fn level(&self) -> f32 {
        radio_level(self.volume, self.ducked)
    }

    fn apply_volume(&self) {
        let _ = self.track.set_volume(self.level());
    }
}

fn radio_level(volume: f32, ducked: bool) -> f32 {
    if ducked {
        volume * DUCKED_VOLUME
    } else {
        volume
    }
}

/// A person whose messages are read aloud.
#[derive(Clone, Copy)]
struct Target {
    /// Only their messages sent here are read; `None` means every channel.
    text_channel: Option<ChannelId>,
    voice: VoiceSettings,
}

#[derive(Clone, Copy)]
struct VoiceSettings {
    /// `None` = detect per message.
    language: Option<Lang>,
    gender: Gender,
}

struct Utterance {
    id: MessageId,
    author: UserId,
    /// Said first if the previous message came from someone else.
    name: Option<String>,
    text: String,
    voice: VoiceSettings,
}

impl Bot {
    pub fn new(config: Config, songbird: Arc<Songbird>) -> Result<Self> {
        let tts = Tts::new(&config)?;
        Ok(Self(Arc::new(Inner {
            config,
            tts,
            radio: radio::Client::new()?,
            songbird,
            sessions: Mutex::default(),
        })))
    }

    /// Leaves every voice channel; used on shutdown.
    pub async fn leave_all(&self) {
        let guilds: Vec<GuildId> = self.lock_sessions().keys().copied().collect();
        for guild_id in guilds {
            self.end_session(guild_id).await;
        }
    }

    fn lock_sessions(&self) -> MutexGuard<'_, HashMap<GuildId, Session>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn start(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
        args: &[ResolvedOption<'_>],
    ) -> Result<()> {
        let mut user = None;
        let mut channel = None;
        let mut target = Target {
            text_channel: None,
            voice: VoiceSettings {
                language: None,
                gender: self.config.default_gender,
            },
        };
        for arg in args {
            match (arg.name, &arg.value) {
                ("user", ResolvedValue::User(value, _)) => user = Some(*value),
                ("channel", ResolvedValue::Channel(value)) => channel = Some(value.id),
                ("text_channel", ResolvedValue::Channel(value)) => {
                    target.text_channel = Some(value.id);
                }
                ("language", ResolvedValue::String(code)) => {
                    target.voice.language = Lang::from_code(code);
                }
                ("voice", ResolvedValue::String(gender)) => {
                    target.voice.gender = if *gender == "female" {
                        Gender::Female
                    } else {
                        Gender::Male
                    };
                }
                _ => {}
            }
        }
        let Some(user) = user else {
            return respond(ctx, command, "Pick whose messages to read.", true).await;
        };
        if user.bot {
            return respond(ctx, command, "That's a bot; pick a person.", true).await;
        }

        // Without an explicit channel, stay where the bot already is, so adding a
        // second person doesn't drag it away from the first.
        let current = self.current_channel(guild_id).await;
        let channel = channel
            .or(current)
            .or_else(|| voice_channel_of(ctx, guild_id, command.user.id))
            .or_else(|| voice_channel_of(ctx, guild_id, user.id));
        let Some(channel) = channel else {
            let text = "Join a voice channel first, or choose one with the `channel` option.";
            return respond(ctx, command, text, true).await;
        };

        // Joining can take longer than the 3 seconds Discord allows for a reply.
        command.defer(&ctx.http).await?;
        if let Err(text) = self.join_if_needed(guild_id, current, channel).await {
            return edit_response(ctx, command, text).await;
        }

        let reading = self.add_target(guild_id, user.id, target);
        let mut text = format!(
            "🔊 Reading <@{}> {} in <#{channel}>",
            user.id,
            describe(&target)
        );
        if reading > 1 {
            let _ = write!(text, "\n{reading} people are being read; see `/tts list`.");
        }
        edit_response(ctx, command, text).await?;
        self.check_alone(ctx.clone(), guild_id);
        Ok(())
    }

    /// Joins `channel` unless the bot is there already. If joining fails, the session
    /// ends and the error is the reply explaining why.
    async fn join_if_needed(
        &self,
        guild_id: GuildId,
        current: Option<ChannelId>,
        channel: ChannelId,
    ) -> Result<(), String> {
        if current == Some(channel) {
            return Ok(());
        }
        if let Err(err) = self.join(guild_id, channel).await {
            self.end_session(guild_id).await;
            return Err(format!(
                "❌ Couldn't join <#{channel}>: {err}. \
                 Check that I have **Connect** and **Speak** permissions there."
            ));
        }
        Ok(())
    }

    async fn join(&self, guild_id: GuildId, channel: ChannelId) -> Result<(), JoinError> {
        let call = self.songbird.join(guild_id, channel).await?;
        // The bot never listens, so there is no point in receiving audio.
        if let Err(err) = call.lock().await.deafen(true).await {
            warn!(%guild_id, "couldn't self-deafen: {err}");
        }
        Ok(())
    }

    async fn current_channel(&self, guild_id: GuildId) -> Option<ChannelId> {
        let call = self.songbird.get(guild_id)?;
        let channel = call.lock().await.current_channel()?;
        Some(ChannelId::from(channel.0))
    }

    /// Starts reading `user_id`, or updates their settings. Returns how many people
    /// are read in the server now.
    fn add_target(&self, guild_id: GuildId, user_id: UserId, target: Target) -> usize {
        let mut sessions = self.lock_sessions();
        let session = sessions
            .entry(guild_id)
            .or_insert_with(|| self.new_session(guild_id));
        match session.targets.iter_mut().find(|(id, _)| *id == user_id) {
            Some((_, existing)) => *existing = target,
            None => session.targets.push((user_id, target)),
        }
        session.targets.len()
    }

    /// A session with nobody to read yet, and its task that reads messages aloud.
    fn new_session(&self, guild_id: GuildId) -> Session {
        let (utterances, receiver) = mpsc::unbounded_channel();
        let skip_upto = Arc::new(AtomicU64::new(0));
        tokio::spawn(self.clone().speak(guild_id, receiver, skip_upto.clone()));
        Session {
            targets: Vec::new(),
            utterances,
            skip_upto,
            radio: None,
            voice_epoch: 0,
        }
    }

    /// Turns queued messages into audio, in order, and adds it to the voice queue.
    /// Runs until the session ends.
    async fn speak(
        self,
        guild_id: GuildId,
        mut utterances: mpsc::UnboundedReceiver<Utterance>,
        skip_upto: Arc<AtomicU64>,
    ) {
        let tts = &self.tts;
        // Russian/Ukrainian guesses follow each person's own earlier messages.
        let mut hints: HashMap<UserId, LangHint> = HashMap::new();
        let mut last_author = None;
        while let Some(utterance) = utterances.recv().await {
            let skipped = || utterance.id.get() <= skip_upto.load(Ordering::Relaxed);
            // Messages of someone removed with `/tts remove` after they were queued.
            let removed = !self
                .lock_sessions()
                .get(&guild_id)
                .is_some_and(|session| session.target(utterance.author).is_some());
            if skipped() || removed {
                continue;
            }

            let hint = hints.entry(utterance.author).or_default();
            let mut segments = lang::plan(&utterance.text, utterance.voice.language, hint);
            if let Some(name) = &utterance.name {
                if last_author != Some(utterance.author) {
                    lang::prepend_speaker(name, &mut segments);
                }
            }
            last_author = Some(utterance.author);

            let gender = utterance.voice.gender;
            let mut audio = stream::iter(segments)
                .map(|segment| async move {
                    let result = tts.synthesize(&segment.text, segment.lang, gender).await;
                    (segment, result)
                })
                .buffered(PARALLEL_SEGMENTS);
            while let Some((segment, result)) = audio.next().await {
                let mp3 = match result {
                    Ok(mp3) => mp3,
                    Err(err) => {
                        warn!(%guild_id, lang = segment.lang.code(), "TTS failed: {err:#}");
                        continue;
                    }
                };
                if skipped() {
                    break;
                }
                let Some(call) = self.songbird.get(guild_id) else {
                    break;
                };
                let mut track = Track::new_with_data(mp3.into(), Arc::new(utterance.id))
                    .volume(self.config.volume);
                on_end(
                    &mut track,
                    SpeechEnded {
                        bot: self.clone(),
                        guild_id,
                    },
                );
                // Under the call's lock, so `SpeechEnded` can't turn the radio back up
                // between the two.
                let mut call = call.lock().await;
                self.duck_radio(guild_id, true);
                call.enqueue(track).await;
            }
        }
    }

    /// Turns the radio down while messages are read, or back up.
    fn duck_radio(&self, guild_id: GuildId, ducked: bool) {
        let mut sessions = self.lock_sessions();
        let radio = sessions
            .get_mut(&guild_id)
            .and_then(|session| session.radio.as_mut());
        if let Some(radio) = radio.filter(|radio| radio.ducked != ducked) {
            radio.ducked = ducked;
            radio.apply_volume();
        }
    }

    async fn remove(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
        args: &[ResolvedOption<'_>],
    ) -> Result<()> {
        let Some(user_id) = args.iter().find_map(|arg| match arg.value {
            ResolvedValue::User(user, _) => Some(user.id),
            _ => None,
        }) else {
            return respond(ctx, command, "Pick whom to stop reading.", true).await;
        };
        let idle = self.lock_sessions().get_mut(&guild_id).and_then(|session| {
            let index = session.targets.iter().position(|(id, _)| *id == user_id)?;
            session.targets.remove(index);
            Some(session.is_idle())
        });
        match idle {
            None => respond(ctx, command, format!("I'm not reading <@{user_id}>."), true).await,
            Some(true) => {
                self.end_session(guild_id).await;
                let text = format!("🔇 Stopped reading <@{user_id}>. Nobody is left, so I left.");
                respond(ctx, command, text, false).await
            }
            Some(false) => {
                let text = format!("🔇 Stopped reading <@{user_id}>.");
                respond(ctx, command, text, false).await
            }
        }
    }

    async fn list(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
    ) -> Result<()> {
        let targets = self
            .lock_sessions()
            .get(&guild_id)
            .map(|session| session.targets.clone())
            .unwrap_or_default();
        if targets.is_empty() {
            let text = "I'm not reading anyone. Add someone with `/tts start`.";
            return respond(ctx, command, text, true).await;
        }
        let mut text = match self.current_channel(guild_id).await {
            Some(channel) => format!("🔊 Reading in <#{channel}>:"),
            None => "Reading:".to_owned(),
        };
        for (user_id, target) in &targets {
            let _ = write!(text, "\n• <@{user_id}> {}", describe(target));
        }
        respond(ctx, command, text, true).await
    }

    async fn skip(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
        args: &[ResolvedOption<'_>],
    ) -> Result<()> {
        let all = args
            .iter()
            .any(|arg| arg.name == "all" && matches!(arg.value, ResolvedValue::Boolean(true)));
        let skip_upto = self
            .lock_sessions()
            .get(&guild_id)
            .map(|session| session.skip_upto.clone());
        let (Some(skip_upto), Some(call)) = (skip_upto, self.songbird.get(guild_id)) else {
            return respond(ctx, command, "I'm not reading anything right now.", true).await;
        };

        let call = call.lock().await;
        let queue = call.queue();
        let reply = if all {
            // Drops everything sent before this command, including messages that
            // are still being synthesized.
            skip_upto.fetch_max(command.id.get(), Ordering::Relaxed);
            queue.stop();
            "⏹️ Skipped all queued messages."
        } else if let Some(current) = queue.current() {
            let message_id = current.data::<MessageId>().get();
            skip_upto.fetch_max(message_id, Ordering::Relaxed);
            // A message in several languages is several tracks; drop the rest of it.
            queue.modify_queue(|tracks| {
                let mut i = 1;
                while i < tracks.len() {
                    if tracks[i].data::<MessageId>().get() <= message_id {
                        if let Some(track) = tracks.remove(i) {
                            let _ = track.stop();
                        }
                    } else {
                        i += 1;
                    }
                }
            });
            let _ = queue.skip();
            "⏭️ Skipped."
        } else {
            "Nothing is being read right now."
        };
        drop(call);
        respond(ctx, command, reply, true).await
    }

    async fn stop(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
    ) -> Result<()> {
        // While the radio plays, stay for it and only stop reading.
        let radio_on = self
            .lock_sessions()
            .get_mut(&guild_id)
            .is_some_and(|session| {
                if session.radio.is_none() {
                    return false;
                }
                session.targets.clear();
                session
                    .skip_upto
                    .fetch_max(command.id.get(), Ordering::Relaxed);
                true
            });
        if radio_on {
            if let Some(call) = self.songbird.get(guild_id) {
                call.lock().await.queue().stop();
            }
            let text = "🔇 Stopped reading everyone. The radio keeps playing (`/radio stop`).";
            return respond(ctx, command, text, false).await;
        }
        if self.end_session(guild_id).await {
            let text = "👋 Stopped reading everyone and left the voice channel.";
            respond(ctx, command, text, false).await
        } else {
            respond(ctx, command, "I'm not in a voice channel.", true).await
        }
    }

    async fn radio_play(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
        args: &[ResolvedOption<'_>],
    ) -> Result<()> {
        let mut query = "";
        let mut channel = None;
        for arg in args {
            match (arg.name, &arg.value) {
                ("station", ResolvedValue::String(value)) => query = value.trim(),
                ("channel", ResolvedValue::Channel(value)) => channel = Some(value.id),
                _ => {}
            }
        }
        let (name, url) = if radio::is_link(query) {
            let name = radio::host(query).map_or_else(
                || "that link".to_owned(),
                |host| format!("the stream from {host}"),
            );
            (name, query)
        } else if let Some(station) = radio::find(query) {
            (format!("**{}**", station.name), station.url)
        } else {
            let text = format!(
                "There's no station called “{query}”. \
                 Pick one from the list, or paste a link to an MP3 or AAC stream."
            );
            return respond(ctx, command, text, true).await;
        };

        let current = self.current_channel(guild_id).await;
        let channel = channel
            .or(current)
            .or_else(|| voice_channel_of(ctx, guild_id, command.user.id));
        let Some(channel) = channel else {
            let text = "Join a voice channel first, or choose one with the `channel` option.";
            return respond(ctx, command, text, true).await;
        };

        // Connecting to the stream and joining can take longer than the 3 seconds
        // Discord allows for a reply.
        command.defer(&ctx.http).await?;
        let input = match self.radio.open(url).await {
            Ok(input) => input,
            Err(err) => {
                let text = format!("❌ Couldn't play {name}: {err:#}");
                return edit_response(ctx, command, text).await;
            }
        };
        if let Err(text) = self.join_if_needed(guild_id, current, channel).await {
            return edit_response(ctx, command, text).await;
        }
        let text = if self
            .play_radio(guild_id, name.clone(), url.to_owned(), input)
            .await
        {
            format!("📻 Playing {name} in <#{channel}>")
        } else {
            "❌ I got disconnected from the voice channel; try again.".to_owned()
        };
        edit_response(ctx, command, text).await?;
        self.check_alone(ctx.clone(), guild_id);
        Ok(())
    }

    /// Plays `input` as the server's radio, in place of the station playing before.
    /// Returns false if the bot isn't in a voice channel.
    async fn play_radio(&self, guild_id: GuildId, name: String, url: String, input: Input) -> bool {
        let Some(call) = self.songbird.get(guild_id) else {
            return false;
        };
        let mut call = call.lock().await;
        let mut sessions = self.lock_sessions();
        let session = sessions
            .entry(guild_id)
            .or_insert_with(|| self.new_session(guild_id));
        let old = session.radio.take();
        // Switching stations keeps the volume.
        let volume = old
            .as_ref()
            .map_or(self.config.radio_volume, |old| old.volume);
        // A message may be being read right now.
        let ducked = !call.queue().is_empty();
        let track = self.radio_track(guild_id, input, radio_level(volume, ducked));
        session.radio = Some(Radio {
            name,
            url,
            track: call.play(track),
            volume,
            ducked,
            started: Instant::now(),
            failures: 0,
        });
        if let Some(old) = old {
            let _ = old.track.stop();
        }
        true
    }

    /// A track playing a radio stream; when it ends, `reconnect_radio` takes over.
    fn radio_track(&self, guild_id: GuildId, input: Input, volume: f32) -> Track {
        let mut track = Track::from(input).volume(volume);
        on_end(
            &mut track,
            RadioEnded {
                bot: self.clone(),
                guild_id,
            },
        );
        track
    }

    /// Runs when the radio track `ended` ends. Unless the radio was stopped or
    /// switched to another station meanwhile, its stream dropped: reconnects, and
    /// turns the radio off after `RADIO_RETRIES` attempts in a row that failed or
    /// didn't last.
    async fn reconnect_radio(self, guild_id: GuildId, ended: Uuid) {
        let mut first_attempt = true;
        loop {
            let (url, attempt, idle) = {
                let mut sessions = self.lock_sessions();
                let Some(session) = sessions.get_mut(&guild_id) else {
                    return;
                };
                let Some(radio) = radio_playing(session, ended) else {
                    return;
                };
                if first_attempt && radio.started.elapsed() >= RADIO_STABLE {
                    radio.failures = 0;
                }
                radio.failures += 1;
                let (url, attempt) = (radio.url.clone(), radio.failures);
                if attempt > RADIO_RETRIES {
                    session.radio = None;
                }
                (url, attempt, session.is_idle())
            };
            first_attempt = false;
            if attempt > RADIO_RETRIES {
                warn!(%guild_id, "the radio stream keeps dropping; turned the radio off");
                if idle {
                    self.end_session(guild_id).await;
                }
                return;
            }

            tokio::time::sleep(RADIO_RETRY_DELAY * attempt).await;
            let input = match self.radio.open(&url).await {
                Ok(input) => input,
                Err(err) => {
                    warn!(%guild_id, "couldn't reconnect the radio: {err:#}");
                    continue;
                }
            };
            let Some(call) = self.songbird.get(guild_id) else {
                return;
            };
            let mut call = call.lock().await;
            let mut sessions = self.lock_sessions();
            if let Some(radio) = sessions
                .get_mut(&guild_id)
                .and_then(|session| radio_playing(session, ended))
            {
                radio.track = call.play(self.radio_track(guild_id, input, radio.level()));
                radio.started = Instant::now();
                info!(%guild_id, "reconnected the radio");
            }
            return;
        }
    }

    async fn radio_volume(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
        args: &[ResolvedOption<'_>],
    ) -> Result<()> {
        let percent = args
            .iter()
            .find_map(|arg| match arg.value {
                ResolvedValue::Integer(percent) => Some(percent.clamp(1, 100)),
                _ => None,
            })
            .unwrap_or(100);
        let playing = self
            .lock_sessions()
            .get_mut(&guild_id)
            .and_then(|session| session.radio.as_mut())
            .map(|radio| {
                radio.volume = percent as f32 / 100.0;
                radio.apply_volume();
            })
            .is_some();
        if playing {
            respond(ctx, command, format!("🔊 Radio volume: {percent}%"), true).await
        } else {
            respond(ctx, command, "The radio isn't playing.", true).await
        }
    }

    async fn radio_stop(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
        guild_id: GuildId,
    ) -> Result<()> {
        let stopped = self.lock_sessions().get_mut(&guild_id).and_then(|session| {
            let radio = session.radio.take()?;
            let _ = radio.track.stop();
            Some((radio.name, session.is_idle()))
        });
        match stopped {
            None => respond(ctx, command, "The radio isn't playing.", true).await,
            Some((name, true)) => {
                self.end_session(guild_id).await;
                let text = format!("⏹️ Stopped {name} and left the voice channel.");
                respond(ctx, command, text, false).await
            }
            Some((name, false)) => {
                respond(ctx, command, format!("⏹️ Stopped {name}."), false).await
            }
        }
    }

    /// Forgets the server's session and leaves voice. Returns whether there was
    /// anything to end.
    async fn end_session(&self, guild_id: GuildId) -> bool {
        let had_session = self.lock_sessions().remove(&guild_id).is_some();
        let in_voice = self.songbird.get(guild_id).is_some();
        if in_voice {
            if let Err(err) = self.songbird.remove(guild_id).await {
                warn!(%guild_id, "error while leaving voice: {err}");
            }
        }
        had_session || in_voice
    }

    /// Starts the auto-leave timer if nobody but bots is left in the bot's channel.
    fn check_alone(&self, ctx: Context, guild_id: GuildId) {
        let Some(delay) = self.config.auto_leave else {
            return;
        };
        let epoch = {
            let mut sessions = self.lock_sessions();
            let Some(session) = sessions.get_mut(&guild_id) else {
                return;
            };
            session.voice_epoch += 1;
            session.voice_epoch
        };
        if !is_alone(&ctx, guild_id) {
            return;
        }
        let bot = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let unchanged = bot
                .lock_sessions()
                .get(&guild_id)
                .is_some_and(|session| session.voice_epoch == epoch);
            if unchanged && is_alone(&ctx, guild_id) && bot.end_session(guild_id).await {
                info!(%guild_id, "left voice: nobody else in the channel");
            }
        });
    }
}

#[async_trait]
impl EventHandler for Bot {
    async fn ready(&self, ctx: Context, ready: Ready) {
        info!(
            "Logged in as {} ({} servers)",
            ready.user.name,
            ready.guilds.len()
        );
        for guild in &ready.guilds {
            register_commands(&ctx, guild.id).await;
        }
    }

    async fn guild_create(&self, ctx: Context, guild: Guild, is_new: Option<bool>) {
        if is_new == Some(true) {
            register_commands(&ctx, guild.id).await;
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        let command = match interaction {
            Interaction::Command(command) => command,
            Interaction::Autocomplete(interaction) => {
                if let Err(err) = suggest_stations(&ctx, &interaction).await {
                    warn!("couldn't suggest radio stations: {err:#}");
                }
                return;
            }
            _ => return,
        };
        let Some(guild_id) = command.guild_id else {
            return;
        };
        let options = command.data.options();
        let Some(ResolvedOption {
            name: subcommand,
            value: ResolvedValue::SubCommand(args),
            ..
        }) = options.first()
        else {
            return;
        };
        let name = command.data.name.as_str();
        let result = match (name, *subcommand) {
            ("tts", "start") => self.start(&ctx, &command, guild_id, args).await,
            ("tts", "remove") => self.remove(&ctx, &command, guild_id, args).await,
            ("tts", "list") => self.list(&ctx, &command, guild_id).await,
            ("tts", "skip") => self.skip(&ctx, &command, guild_id, args).await,
            ("tts", "stop") => self.stop(&ctx, &command, guild_id).await,
            ("radio", "play") => self.radio_play(&ctx, &command, guild_id, args).await,
            ("radio", "volume") => self.radio_volume(&ctx, &command, guild_id, args).await,
            ("radio", "stop") => self.radio_stop(&ctx, &command, guild_id).await,
            _ => Ok(()),
        };
        if let Err(err) = result {
            error!(%guild_id, "/{name} {subcommand} failed: {err:#}");
        }
    }

    async fn message(&self, ctx: Context, message: Message) {
        let Some(guild_id) = message.guild_id else {
            return;
        };
        let (utterances, voice, announce) = {
            let sessions = self.lock_sessions();
            let Some(session) = sessions.get(&guild_id) else {
                return;
            };
            let Some(target) = session.target(message.author.id) else {
                return;
            };
            if target
                .text_channel
                .is_some_and(|channel| channel != message.channel_id)
            {
                return;
            }
            let announce = match self.config.announce_names {
                AnnounceNames::Auto => session.targets.len() > 1,
                AnnounceNames::Always => true,
                AnnounceNames::Never => false,
            };
            (session.utterances.clone(), target.voice, announce)
        };
        let text = text::to_speech(
            &message.content,
            |mention| resolve_mention(&ctx, &message, guild_id, mention),
            self.config.max_chars,
        );
        if text.is_empty() {
            return;
        }
        let name = announce
            .then(|| text::to_speech(&display_name(&message), |_| None, MAX_NAME_CHARS))
            .filter(|name| !name.is_empty());
        let _ = utterances.send(Utterance {
            id: message.id,
            author: message.author.id,
            name,
            text,
            voice,
        });
    }

    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        let Some(guild_id) = new.guild_id else {
            return;
        };
        let bot_id = ctx.cache.current_user().id;
        if new.user_id == bot_id && new.channel_id.is_none() {
            // Disconnected (possibly by a moderator): the session is over.
            if self.end_session(guild_id).await {
                info!(%guild_id, "disconnected from voice, session ended");
            }
            return;
        }
        self.check_alone(ctx, guild_id);
    }
}

/// Makes `handler` run when `track` ends: finished, stopped or failed.
fn on_end(track: &mut Track, handler: impl songbird::EventHandler + 'static) {
    let event = EventData::new(Event::Track(TrackEvent::End), handler);
    track.events.add_event(event, Duration::ZERO);
}

/// Turns the radio back up once nothing is left to read.
struct SpeechEnded {
    bot: Bot,
    guild_id: GuildId,
}

#[async_trait]
impl songbird::EventHandler for SpeechEnded {
    async fn act(&self, _: &EventContext<'_>) -> Option<Event> {
        let (bot, guild_id) = (self.bot.clone(), self.guild_id);
        tokio::spawn(async move {
            tokio::time::sleep(UNDUCK_DELAY).await;
            if let Some(call) = bot.songbird.get(guild_id) {
                let call = call.lock().await;
                if call.queue().is_empty() {
                    bot.duck_radio(guild_id, false);
                }
            }
        });
        None
    }
}

/// Reconnects the radio when its stream drops.
struct RadioEnded {
    bot: Bot,
    guild_id: GuildId,
}

#[async_trait]
impl songbird::EventHandler for RadioEnded {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track([(_, track), ..]) = ctx {
            tokio::spawn(
                self.bot
                    .clone()
                    .reconnect_radio(self.guild_id, track.uuid()),
            );
        }
        None
    }
}

/// The session's radio, if it still plays `track`: it wasn't stopped or switched to
/// another station.
fn radio_playing(session: &mut Session, track: Uuid) -> Option<&mut Radio> {
    session
        .radio
        .as_mut()
        .filter(|radio| radio.track.uuid() == track)
}

/// Suggests stations for what is typed into `/radio play station:`.
async fn suggest_stations(ctx: &Context, interaction: &CommandInteraction) -> Result<()> {
    let Some(option) = interaction
        .data
        .autocomplete()
        .filter(|option| interaction.data.name == "radio" && option.name == "station")
    else {
        return Ok(());
    };
    let mut suggestions = CreateAutocompleteResponse::new();
    for station in radio::suggest(option.value, MAX_SUGGESTIONS) {
        suggestions = suggestions.add_string_choice(station.label(), station.name);
    }
    interaction
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Autocomplete(suggestions),
        )
        .await?;
    Ok(())
}

/// "from any channel · language: auto-detect · voice: male"
fn describe(target: &Target) -> String {
    let scope = target.text_channel.map_or_else(
        || "from any channel".to_owned(),
        |channel| format!("from <#{channel}>"),
    );
    let language = target.voice.language.map_or("auto-detect", Lang::name);
    format!(
        "{scope} · language: {language} · voice: {}",
        target.voice.gender
    )
}

async fn register_commands(ctx: &Context, guild_id: GuildId) {
    let commands = vec![tts_command(), radio_command()];
    if let Err(err) = guild_id.set_commands(&ctx.http, commands).await {
        error!(%guild_id, "failed to register /tts and /radio: {err}");
    }
}

fn tts_command() -> CreateCommand {
    let mut language = CreateCommandOption::new(
        CommandOptionType::String,
        "language",
        "Voice language (default: detected for every message)",
    )
    .add_string_choice("Auto-detect", "auto");
    for lang in [Lang::En, Lang::Ru, Lang::Uk, Lang::Ja, Lang::Ko, Lang::Zh] {
        language = language.add_string_choice(lang.name(), lang.code());
    }
    let start = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "start",
        "Read someone's messages aloud (run again to add more people)",
    )
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::User, "user", "Whose messages to read")
            .required(true),
    )
    .add_sub_option(voice_channel_option())
    .add_sub_option(
        CreateCommandOption::new(
            CommandOptionType::Channel,
            "text_channel",
            "Only read their messages sent here (default: every channel)",
        )
        .channel_types(vec![
            ChannelType::Text,
            ChannelType::News,
            ChannelType::Voice,
            ChannelType::Stage,
            ChannelType::PublicThread,
            ChannelType::PrivateThread,
            ChannelType::NewsThread,
        ]),
    )
    .add_sub_option(language)
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::String, "voice", "Male or female voice")
            .add_string_choice("Male", "male")
            .add_string_choice("Female", "female"),
    );
    let remove = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "remove",
        "Stop reading one person",
    )
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::User, "user", "Whom to stop reading")
            .required(true),
    );
    let list = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "list",
        "Show whose messages are being read",
    );
    let skip = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "skip",
        "Skip the message being read",
    )
    .add_sub_option(CreateCommandOption::new(
        CommandOptionType::Boolean,
        "all",
        "Also skip every queued message",
    ));
    let stop = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "stop",
        "Stop reading everyone and leave the voice channel (unless the radio is on)",
    );
    CreateCommand::new("tts")
        .description("Read people's messages aloud in a voice channel")
        .contexts(vec![InteractionContext::Guild])
        .add_option(start)
        .add_option(remove)
        .add_option(list)
        .add_option(skip)
        .add_option(stop)
}

fn radio_command() -> CreateCommand {
    let play = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "play",
        "Play a radio station (or switch to another one)",
    )
    .add_sub_option(
        CreateCommandOption::new(
            CommandOptionType::String,
            "station",
            "Type a name, genre or country (Ukraine, Russia), or paste an MP3/AAC stream link",
        )
        .required(true)
        .set_autocomplete(true),
    )
    .add_sub_option(voice_channel_option());
    let volume = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "volume",
        "Set the radio's volume (it also quiets down on its own while messages are read)",
    )
    .add_sub_option(
        CreateCommandOption::new(
            CommandOptionType::Integer,
            "percent",
            "1-100, where 100 is as loud as the station",
        )
        .min_int_value(1)
        .max_int_value(100)
        .required(true),
    );
    let stop = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "stop",
        "Stop the radio (and leave the voice channel, unless someone is being read)",
    );
    CreateCommand::new("radio")
        .description("Play internet radio in a voice channel")
        .contexts(vec![InteractionContext::Guild])
        .add_option(play)
        .add_option(volume)
        .add_option(stop)
}

fn voice_channel_option() -> CreateCommandOption {
    CreateCommandOption::new(
        CommandOptionType::Channel,
        "channel",
        "Voice channel to join (default: where I am, or where you are)",
    )
    .channel_types(vec![ChannelType::Voice, ChannelType::Stage])
}

async fn respond(
    ctx: &Context,
    command: &CommandInteraction,
    content: impl Into<String>,
    ephemeral: bool,
) -> Result<()> {
    let message = CreateInteractionResponseMessage::new()
        .content(content)
        .ephemeral(ephemeral)
        .allowed_mentions(CreateAllowedMentions::new());
    command
        .create_response(&ctx.http, CreateInteractionResponse::Message(message))
        .await?;
    Ok(())
}

async fn edit_response(
    ctx: &Context,
    command: &CommandInteraction,
    content: impl Into<String>,
) -> Result<()> {
    let edit = EditInteractionResponse::new()
        .content(content)
        .allowed_mentions(CreateAllowedMentions::new());
    command.edit_response(&ctx.http, edit).await?;
    Ok(())
}

/// Server nickname, else display name, else username.
fn display_name(message: &Message) -> String {
    message
        .member
        .as_ref()
        .and_then(|member| member.nick.clone())
        .or_else(|| message.author.global_name.clone())
        .unwrap_or_else(|| message.author.name.clone())
}

fn voice_channel_of(ctx: &Context, guild_id: GuildId, user_id: UserId) -> Option<ChannelId> {
    ctx.cache
        .guild(guild_id)?
        .voice_states
        .get(&user_id)?
        .channel_id
}

/// True if the bot is in a voice channel where everyone else (if anyone) is a bot.
fn is_alone(ctx: &Context, guild_id: GuildId) -> bool {
    let bot_id = ctx.cache.current_user().id;
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return false;
    };
    let Some(channel) = guild
        .voice_states
        .get(&bot_id)
        .and_then(|state| state.channel_id)
    else {
        return false;
    };
    !guild.voice_states.values().any(|state| {
        let is_bot = state
            .member
            .as_ref()
            .map(|member| member.user.bot)
            .or_else(|| {
                guild
                    .members
                    .get(&state.user_id)
                    .map(|member| member.user.bot)
            })
            .unwrap_or(false);
        state.channel_id == Some(channel) && state.user_id != bot_id && !is_bot
    })
}

fn resolve_mention(
    ctx: &Context,
    message: &Message,
    guild_id: GuildId,
    mention: Mention,
) -> Option<String> {
    match mention {
        Mention::User(id) => {
            let id = UserId::from(NonZeroU64::new(id)?);
            if let Some(user) = message.mentions.iter().find(|user| user.id == id) {
                let nick = user.member.as_ref().and_then(|member| member.nick.clone());
                return Some(
                    nick.or_else(|| user.global_name.clone())
                        .unwrap_or_else(|| user.name.clone()),
                );
            }
            let guild = ctx.cache.guild(guild_id)?;
            guild
                .members
                .get(&id)
                .map(|member| member.display_name().to_owned())
        }
        Mention::Role(id) => {
            let id = RoleId::from(NonZeroU64::new(id)?);
            let guild = ctx.cache.guild(guild_id)?;
            guild.roles.get(&id).map(|role| role.name.clone())
        }
        Mention::Channel(id) => {
            let id = ChannelId::from(NonZeroU64::new(id)?);
            let guild = ctx.cache.guild(guild_id)?;
            let channel = guild
                .channels
                .get(&id)
                .or_else(|| guild.threads.iter().find(|thread| thread.id == id));
            channel.map(|channel| channel.name.clone())
        }
    }
}
