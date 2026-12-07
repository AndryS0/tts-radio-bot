//! Discord bot that joins a voice channel, reads people's messages aloud and plays
//! internet radio.

mod bot;
mod config;
mod lang;
mod radio;
mod text;
mod tts;

use anyhow::{Context as _, Result, bail};
use serenity::{
    Client,
    all::{ApplicationFlags, GatewayIntents, Permissions},
    gateway::GatewayError,
    http::{Http, HttpError},
};
use songbird::Songbird;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::{bot::Bot, config::Config, lang::LangHint, tts::Tts};

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    // A missing .env file is fine: the variables can come from the environment.
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("warn,discord_tts_bot=info")),
        )
        .init();
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = Config::from_env()?;
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("say") => return say(&config, args).await,
        Some("check") => return check(&discord_token()?).await,
        _ => {}
    }

    let token = discord_token()?;
    // Mixes in stereo (the default) for the radio; mono speech costs next to nothing more.
    let songbird = Songbird::serenity();
    let bot = Bot::new(config, songbird.clone())?;
    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;
    let mut client = Client::builder(&token, intents)
        .event_handler(bot.clone())
        .voice_manager_arc(songbird)
        .await
        .context("failed to create the Discord client")?;

    let shard_manager = client.shard_manager.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        info!("Shutting down");
        bot.leave_all().await;
        shard_manager.shutdown_all().await;
    });

    if let Err(err) = client.start().await {
        if matches!(
            err,
            serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents)
        ) {
            bail!(
                "Discord refused the Message Content intent. Enable \"Message Content Intent\" \
                 under Bot → Privileged Gateway Intents in the Developer Portal."
            );
        }
        return Err(err).context("Discord connection failed");
    }
    Ok(())
}

/// The bot token, from `DISCORD_TOKEN` (or `BOT_TOKEN`).
fn discord_token() -> Result<String> {
    let token = std::env::var("DISCORD_TOKEN")
        .or_else(|_| std::env::var("BOT_TOKEN"))
        .context("set DISCORD_TOKEN (or BOT_TOKEN) in the environment or in .env")?;
    Ok(token.trim().to_owned())
}

/// `discord-tts-bot check`: verifies the token and the bot's Discord-side setup without
/// going online. Never prints the token itself.
async fn check(token: &str) -> Result<()> {
    if serenity::utils::validate_token(token).is_err() {
        bail!(
            "The token doesn't look like a bot token (three dot-separated parts). Copy it from \
             Developer Portal → your app → Bot → Reset Token, not the Client Secret or Public Key."
        );
    }
    let http = Http::new(token);
    let user = match http.get_current_user().await {
        Ok(user) => user,
        Err(serenity::Error::Http(HttpError::UnsuccessfulRequest(response)))
            if response.status_code.as_u16() == 401 =>
        {
            bail!(
                "Discord rejected the token. Reset it under Developer Portal → Bot and update .env."
            )
        }
        Err(err) => return Err(err).context("couldn't reach Discord"),
    };
    let app = http.get_current_application_info().await?;
    println!("✔ Token works: {} (application id {})", user.tag(), app.id);

    let content_intent = ApplicationFlags::GATEWAY_MESSAGE_CONTENT
        | ApplicationFlags::GATEWAY_MESSAGE_CONTENT_LIMITED;
    if app
        .flags
        .is_some_and(|flags| flags.intersects(content_intent))
    {
        println!("✔ Message Content intent is enabled");
    } else {
        println!(
            "✘ Message Content intent is off: enable it under Bot → Privileged Gateway Intents"
        );
    }

    let guilds = http.get_guilds(None, None).await?;
    if guilds.is_empty() {
        println!("✘ The bot isn't in any server yet: open the invite link below");
    } else {
        let names: Vec<&str> = guilds.iter().map(|guild| guild.name.as_str()).collect();
        println!("✔ In {} server(s): {}", guilds.len(), names.join(", "));
    }
    let permissions = Permissions::VIEW_CHANNEL | Permissions::CONNECT | Permissions::SPEAK;
    println!(
        "Invite link: https://discord.com/oauth2/authorize?client_id={}&scope=bot+applications.commands&permissions={}",
        app.id,
        permissions.bits()
    );
    Ok(())
}

/// `discord-tts-bot say <text> [out.mp3]`: synthesizes speech without Discord, to try
/// voices and language detection.
async fn say(config: &Config, mut args: impl Iterator<Item = String>) -> Result<()> {
    let text = args
        .next()
        .context("usage: discord-tts-bot say <text> [output.mp3]")?;
    let path = args.next().unwrap_or_else(|| "say.mp3".to_owned());
    let tts = Tts::new(config)?;
    let gender = config.default_gender;
    let speech = text::to_speech(&text, |_| None, config.max_chars);
    let mut audio = Vec::new();
    for segment in lang::plan(&speech, None, &mut LangHint::default()) {
        let voice = tts.voice(segment.lang, gender);
        println!("[{}] {voice}: {}", segment.lang.code(), segment.text);
        audio.extend(tts.synthesize(&segment.text, segment.lang, gender).await?);
    }
    std::fs::write(&path, &audio).with_context(|| format!("failed to write {path}"))?;
    println!("Wrote {} bytes to {path}", audio.len());
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        // Docker and systemd stop services with SIGTERM.
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
