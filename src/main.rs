mod config;
mod discord;
mod format;
mod state;
mod whatsapp;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serenity::all::Http;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::Config;
use crate::discord::DiscordHandler;
use crate::state::BridgeState;
use crate::whatsapp::{WaInbound, WaOutbound};

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    Config::init_logging();

    let cfg = Config::from_env().context("configuration error")?;
    log::info!("configuration loaded");
    log::debug!("{cfg:?}");

    let state = Arc::new(BridgeState::open(cfg).context("opening bridge state")?);
    log::info!(
        "bridge DB ready: {}",
        state.cfg.bridge_db_path.display()
    );

    // WA -> Discord (single consumer preserves message order).
    let (wa_in_tx, wa_in_rx) = mpsc::channel::<WaInbound>(256);
    // Discord -> WA (single consumer serialises sends and echo registration).
    let (wa_out_tx, wa_out_rx) = mpsc::channel::<WaOutbound>(64);

    // Build the Discord client first so an invalid token fails before pairing.
    let handler = DiscordHandler {
        state: state.clone(),
        wa_out_tx: wa_out_tx.clone(),
    };
    let mut discord_client = discord::build_client(&state, handler).await?;
    let bot_user = discord_client
        .http
        .get_current_user()
        .await
        .context("validating DISCORD_TOKEN with Discord")?;
    log::info!(
        "Discord bot token OK: {} ({})",
        bot_user.name,
        bot_user.id
    );
    let http: Arc<Http> = discord_client.http.clone();
    let shard_manager = discord_client.shard_manager.clone();

    // Start WhatsApp (prints a pairing QR code if this is the first run).
    let bot_handle = whatsapp::spawn_bot(state.clone(), wa_in_tx)
        .await
        .context("starting WhatsApp bot")?;
    let wa_client = bot_handle.client();

    let wa_to_discord = tokio::spawn(discord::bridge::run_wa_to_discord(
        state.clone(),
        http.clone(),
        wa_client.clone(),
        wa_in_rx,
    ));
    let wa_sender = tokio::spawn(whatsapp::run_send_worker(
        wa_client.clone(),
        state.clone(),
        wa_out_rx,
    ));

    let mut discord_task = tokio::spawn(async move {
        if let Err(e) = discord_client.start().await {
            log::error!("Discord gateway stopped with an error: {e}");
        }
    });

    tokio::select! {
        _ = whatsapp_rust::shutdown_signal() => {
            log::info!("shutdown signal received; stopping bridge");
        }
        joined = &mut discord_task => {
            match joined {
                Ok(()) => log::error!("Discord gateway task exited unexpectedly; stopping bridge"),
                Err(e) => log::error!("Discord gateway task failed: {e}; stopping bridge"),
            }
        }
    }

    // Graceful shutdown: stop the Discord gateway, then flush and close WhatsApp.
    shard_manager.shutdown_all().await;
    match tokio::time::timeout(Duration::from_secs(15), bot_handle.shutdown()).await {
        Ok(report) => log::info!("WhatsApp bot shut down (clean: {})", report.is_clean()),
        Err(_) => log::warn!("WhatsApp bot shutdown timed out"),
    }
    stop_task("WA -> Discord worker", wa_to_discord).await;
    stop_task("WhatsApp send worker", wa_sender).await;

    log::info!("bridge stopped");
    Ok(())
}

async fn stop_task(name: &str, mut task: JoinHandle<()>) {
    task.abort();
    match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
        Ok(Ok(())) => log::debug!("{name} stopped"),
        Ok(Err(e)) if e.is_cancelled() => log::debug!("{name} cancelled"),
        Ok(Err(e)) => log::warn!("{name} failed: {e}"),
        Err(_) => log::warn!("{name} did not stop in time"),
    }
}
