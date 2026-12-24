use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serenity::model::id::{ChannelId, UserId};

/// Runtime configuration loaded from environment variables (`.env` + process env).
#[derive(Debug, Clone)]
pub struct Config {
    pub discord_token: String,
    pub discord_channel_id: ChannelId,
    pub owner_discord_id: UserId,
    pub whatsapp_db_path: PathBuf,
    pub bridge_db_path: PathBuf,
    pub any_message_in_thread: bool,
    pub max_upload_bytes: u64,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let mut missing = Vec::new();

        let discord_token = required("DISCORD_TOKEN", &mut missing);
        let channel_raw = required("DISCORD_CHANNEL_ID", &mut missing);
        let owner_raw = required("OWNER_DISCORD_ID", &mut missing);

        if !missing.is_empty() {
            bail!(
                "missing required configuration: {}.\nCopy .env.example to .env and fill in the values.",
                missing.join(", ")
            );
        }

        let discord_channel_id = parse_id("DISCORD_CHANNEL_ID", &channel_raw)?;
        let owner_discord_id = parse_id("OWNER_DISCORD_ID", &owner_raw)?;

        let whatsapp_db_path = env_or("WHATSAPP_DB_PATH", "data/whatsapp.db");
        let bridge_db_path = env_or("BRIDGE_DB_PATH", "data/bridge.db");
        let any_message_in_thread = parse_bool("ANY_MESSAGE_IN_THREAD", false)?;

        let max_upload_mb: u64 = match optional("MAX_UPLOAD_MB") {
            Some(raw) => raw
                .parse()
                .with_context(|| format!("MAX_UPLOAD_MB must be a whole number, got {raw:?}"))?,
            None => 8,
        };
        if max_upload_mb == 0 || max_upload_mb > 500 {
            bail!("MAX_UPLOAD_MB must be between 1 and 500 (got {max_upload_mb})");
        }

        Ok(Self {
            discord_token,
            discord_channel_id: ChannelId::new(discord_channel_id),
            owner_discord_id: UserId::new(owner_discord_id),
            whatsapp_db_path: PathBuf::from(whatsapp_db_path),
            bridge_db_path: PathBuf::from(bridge_db_path),
            any_message_in_thread,
            max_upload_bytes: max_upload_mb * 1024 * 1024,
        })
    }

    /// Initialize logging from `RUST_LOG` (defaults to `info`).
    pub fn init_logging() {
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .format_timestamp_millis()
            .init();
    }
}

fn optional(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => None,
    }
}

fn env_or(key: &str, default: &str) -> String {
    optional(key).unwrap_or_else(|| default.to_string())
}

fn required(key: &str, missing: &mut Vec<String>) -> String {
    match optional(key) {
        Some(v) => v,
        None => {
            missing.push(key.to_string());
            String::new()
        }
    }
}

fn parse_id(key: &str, raw: &str) -> Result<u64> {
    let value: u64 = raw
        .parse()
        .with_context(|| format!("{key} must be a numeric Discord ID, got {raw:?}"))?;
    if value == 0 {
        bail!("{key} must be a non-zero Discord ID");
    }
    Ok(value)
}

fn parse_bool(key: &str, default: bool) -> Result<bool> {
    match optional(key) {
        None => Ok(default),
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => bail!("{key} must be true or false, got {raw:?}"),
        },
    }
}
