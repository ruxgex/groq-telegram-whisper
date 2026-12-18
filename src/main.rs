mod bot;
mod deepgram;
mod groq;
mod retry;
mod telegram;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::bot::{Bot, Config};
use crate::deepgram::Deepgram;
use crate::groq::Groq;
use crate::telegram::Telegram;

const POLL_TIMEOUT_SECS: u64 = 50;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let token = env("TELEGRAM_BOT_TOKEN").context("TELEGRAM_BOT_TOKEN is not set")?;
    let groq_enabled = match env("GROQ_ENABLED").as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(other) => bail!("GROQ_ENABLED must be true or false, not {other:?}"),
    };
    let deepgram_key = env("DEEPGRAM_API_KEY");
    if deepgram_key.is_none() && !groq_enabled {
        bail!("DEEPGRAM_API_KEY is not set (or set GROQ_ENABLED=true to use Groq instead)");
    }
    let language = env("WHISPER_LANGUAGE");
    let allowed_users = env("ALLOWED_USER_IDS")
        .map(|v| {
            v.split(',')
                .map(|id| id.trim().parse::<i64>())
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
        .context("ALLOWED_USER_IDS must be a comma-separated list of numeric user IDs")?
        .unwrap_or_default();

    // One pooled client for everything: connections to each service stay
    // open between requests, so only the first one pays for TCP + TLS.
    let http = reqwest::Client::builder()
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(300))
        .connect_timeout(Duration::from_secs(10))
        .build()?;

    let tg = Telegram::new(http.clone(), token);
    let groq = if groq_enabled {
        let key = env("GROQ_API_KEY").context("GROQ_API_KEY is not set")?;
        let model = env("GROQ_MODEL").unwrap_or_else(|| "whisper-large-v3-turbo".into());
        let groq = Groq::new(http.clone(), key, model, language.clone());
        groq.warm_up().await?;
        Some(groq)
    } else {
        None
    };
    let deepgram = deepgram_key
        .map(|key| Deepgram::new(http, key, language.as_deref()))
        .transpose()?;
    if let Some(deepgram) = &deepgram
        && let Err(e) = deepgram.warm_up().await
    {
        if groq.is_none() {
            return Err(e);
        }
        tracing::warn!("Deepgram is unavailable, messages will fall back to Groq: {e:#}");
    }
    let (engine, fallback) = match (&deepgram, &groq) {
        (Some(_), Some(_)) => ("deepgram", "groq"),
        (Some(_), None) => ("deepgram", "none"),
        _ => ("groq", "none"),
    };
    tg.delete_webhook().await?;

    let bot = Arc::new(Bot {
        tg: tg.clone(),
        deepgram,
        groq,
        config: Config { allowed_users },
    });
    tracing::info!(engine, fallback, "bot started");

    // Docker stops containers with SIGTERM, which PID 1 ignores unless handled.
    let mut sigterm = signal(SignalKind::terminate())?;
    tokio::select! {
        res = poll(tg, bot) => res,
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutting down");
            Ok(())
        }
        _ = sigterm.recv() => {
            tracing::info!("shutting down");
            Ok(())
        }
    }
}

async fn poll(tg: Telegram, bot: Arc<Bot>) -> Result<()> {
    let mut offset = 0;
    loop {
        let updates = match tg.get_updates(offset, POLL_TIMEOUT_SECS).await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!("getUpdates failed: {e:#}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        for update in updates {
            offset = offset.max(update.update_id + 1);
            if let Some(msg) = update.message {
                tokio::spawn(bot.clone().handle(msg));
            }
        }
    }
}
