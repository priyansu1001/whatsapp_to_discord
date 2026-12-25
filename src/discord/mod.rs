//! Discord gateway client, event handler and webhook management.

pub mod bridge;
pub mod replies;

use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use serenity::all::{
    Channel, ChannelType, CreateWebhook, GatewayIntents, Http, Message, MessageType, Permissions,
    Ready, Webhook,
};
use serenity::async_trait;
use serenity::client::{Client, Context, EventHandler};
use serenity::model::id::GuildId;
use tokio::sync::mpsc;

use crate::state::BridgeState;
use crate::whatsapp::WaOutbound;

/// Name of the channel webhook used to mirror WhatsApp messages.
pub const WEBHOOK_NAME: &str = "WhatsApp Bridge";

/// Handler for Discord gateway events. Only the owner's messages in mapped
/// threads are ever acted upon.
pub struct DiscordHandler {
    pub state: Arc<BridgeState>,
    pub wa_out_tx: mpsc::Sender<WaOutbound>,
}

#[async_trait]
impl EventHandler for DiscordHandler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        log::info!(
            "Discord connected as {} ({}), {} guild(s)",
            ready.user.name,
            ready.user.id,
            ready.guilds.len()
        );
        run_startup_checks(&ctx, &ready, &self.state).await;
    }

    async fn message(&self, ctx: Context, msg: Message) {
        // Only the owner may talk to WhatsApp through the bridge.
        if msg.author.id != self.state.cfg.owner_discord_id {
            return;
        }
        // Never react to bots or webhook posts (including our own mirrors).
        if msg.author.bot || msg.webhook_id.is_some() {
            return;
        }
        // Ignore DMs to the bot; only server threads are bridged.
        if msg.guild_id.is_none() {
            return;
        }
        // Only plain messages / replies are bridged (not system messages).
        if !matches!(msg.kind, MessageType::Regular | MessageType::InlineReply) {
            return;
        }
        // The message must live in a thread that maps to a WhatsApp chat.
        if self
            .state
            .get_chat_by_thread(msg.channel_id.get())
            .is_none()
        {
            return;
        }

        let has_reference = msg
            .message_reference
            .as_ref()
            .and_then(|r| r.message_id)
            .is_some();
        if !has_reference && !self.state.cfg.any_message_in_thread {
            log::debug!(
                "ignoring Discord message {} in thread {}: not a reply and ANY_MESSAGE_IN_THREAD=false",
                msg.id,
                msg.channel_id
            );
            return;
        }

        let state = self.state.clone();
        let wa_tx = self.wa_out_tx.clone();
        let http = ctx.http.clone();
        tokio::spawn(async move {
            if let Err(e) = replies::handle_owner_message(state, http, wa_tx, msg).await {
                log::warn!("failed to handle Discord message: {e:#}");
            }
        });
    }
}

fn required_permissions() -> Permissions {
    Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::SEND_MESSAGES_IN_THREADS
        | Permissions::CREATE_PUBLIC_THREADS
        | Permissions::MANAGE_THREADS
        | Permissions::MANAGE_WEBHOOKS
        | Permissions::ATTACH_FILES
        | Permissions::EMBED_LINKS
        | Permissions::READ_MESSAGE_HISTORY
        | Permissions::ADD_REACTIONS
}

/// Log channel details and verify the bot has the permissions the bridge needs.
async fn run_startup_checks(ctx: &Context, ready: &Ready, state: &Arc<BridgeState>) {
    let http = ctx.http.as_ref();
    let channel_id = state.cfg.discord_channel_id;

    match http.get_channel(channel_id).await {
        Ok(Channel::Guild(gc)) => {
            log::info!(
                "Bridge channel: #{} ({}) in guild {}",
                gc.name,
                gc.id,
                gc.guild_id
            );
            if gc.kind != ChannelType::Text {
                log::warn!(
                    "DISCORD_CHANNEL_ID {} is a {:?} channel; a regular text channel is expected",
                    channel_id,
                    gc.kind
                );
            }
            check_permissions(http, &gc, gc.guild_id, ready).await;
        }
        Ok(_) => {
            log::error!(
                "DISCORD_CHANNEL_ID {} is not a server channel; the bridge needs a private text channel in a server",
                channel_id
            );
        }
        Err(e) => {
            log::error!(
                "Could not access DISCORD_CHANNEL_ID {}: {e}. Check the channel ID and that the bot was invited to the server.",
                channel_id
            );
        }
    }

    match ensure_webhook(state, http).await {
        Ok(w) => log::info!(
            "Webhook OK: '{}' ({}), channel {}, token {}",
            WEBHOOK_NAME,
            w.id,
            channel_id,
            if w.token.is_some() {
                "present"
            } else {
                "missing"
            }
        ),
        Err(e) => log::error!(
            "Webhook setup failed: {e:#}. Check MANAGE_WEBHOOKS permission and channel access."
        ),
    }
}

async fn check_permissions(
    http: &Http,
    channel: &serenity::model::channel::GuildChannel,
    guild_id: GuildId,
    ready: &Ready,
) {
    let guild = match http.get_guild(guild_id).await {
        Ok(g) => g,
        Err(e) => {
            log::warn!("Could not fetch guild for permission check: {e}");
            return;
        }
    };
    let member = match http.get_member(guild_id, ready.user.id).await {
        Ok(m) => m,
        Err(e) => {
            log::warn!("Could not fetch bot member for permission check: {e}");
            return;
        }
    };
    let perms = guild.user_permissions_in(channel, &member);
    let required = required_permissions();
    if perms.administrator() || perms.contains(required) {
        log::info!("Channel permissions OK (all required permissions present)");
    } else {
        let missing = required & !perms;
        log::warn!(
            "Bot is missing permissions in #{}: {}",
            channel.name,
            missing.get_permission_names().join(", ")
        );
    }
}

/// Return the channel webhook, creating it if needed. The resolved webhook is
/// cached in `state.webhook` so every mirror post reuses the same one.
pub async fn ensure_webhook(state: &BridgeState, http: &Http) -> Result<Webhook> {
    let mut guard = state.webhook.lock().await;
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }

    let channel_id = state.cfg.discord_channel_id;
    let hooks = channel_id
        .webhooks(http)
        .await
        .with_context(|| format!("listing webhooks of channel {channel_id}"))?;

    let reusable = hooks.into_iter().find(|w| {
        w.name.as_deref() == Some(WEBHOOK_NAME)
            && w.token.is_some()
            && w.channel_id == Some(channel_id)
    });

    let webhook = match reusable {
        Some(w) => {
            log::info!(
                "Reusing webhook '{}' ({}) in channel {}",
                WEBHOOK_NAME,
                w.id,
                channel_id
            );
            w
        }
        None => {
            let w = channel_id
                .create_webhook(http, CreateWebhook::new(WEBHOOK_NAME))
                .await
                .with_context(|| format!("creating webhook in channel {channel_id}"))?;
            log::info!(
                "Created webhook '{}' ({}) in channel {}",
                WEBHOOK_NAME,
                w.id,
                channel_id
            );
            w
        }
    };

    if webhook.token.is_none() {
        bail!(
            "webhook '{}' ({}) has no token and cannot be executed",
            WEBHOOK_NAME,
            webhook.id
        );
    }

    *guard = Some(webhook.clone());
    Ok(webhook)
}

/// Build the Discord gateway client with the intents the bridge needs.
pub async fn build_client(state: &Arc<BridgeState>, handler: DiscordHandler) -> Result<Client> {
    let intents =
        GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    Client::builder(&state.cfg.discord_token, intents)
        .event_handler(handler)
        .await
        .context("building Discord client")
}

/// Extract Discord's JSON error code from a serenity error, if any.
pub fn discord_error_code(err: &serenity::Error) -> Option<isize> {
    match err {
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(resp)) => {
            Some(resp.error.code)
        }
        _ => None,
    }
}
