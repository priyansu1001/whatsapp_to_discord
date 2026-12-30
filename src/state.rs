use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serenity::model::webhook::Webhook;

use crate::config::Config;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS chats (
  jid        TEXT PRIMARY KEY,
  thread_id  TEXT NOT NULL,
  name       TEXT NOT NULL,
  is_group   INTEGER NOT NULL DEFAULT 0,
  avatar_url TEXT,
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
  discord_message_id TEXT PRIMARY KEY,
  wa_message_id      TEXT NOT NULL,
  chat_jid           TEXT NOT NULL,
  direction          TEXT NOT NULL CHECK (direction IN ('in','out','self')),
  quote_blob         BLOB,
  created_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_wa   ON messages(wa_message_id);
CREATE INDEX IF NOT EXISTS idx_messages_chat ON messages(chat_jid, created_at);
CREATE TABLE IF NOT EXISTS media_replacements (
  parent_wa_id       TEXT PRIMARY KEY,
  discord_message_id TEXT NOT NULL,
  updated_at         INTEGER NOT NULL
);
"#;

const ECHO_TTL: Duration = Duration::from_secs(10 * 60);
const AVATAR_OK_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const AVATAR_MISS_TTL: Duration = Duration::from_secs(10 * 60);
const PUSH_NAME_CAP: usize = 5000;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_TIMEOUT: Duration = Duration::from_secs(300);

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct ChatRow {
    pub jid: String,
    pub thread_id: u64,
    pub name: String,
    pub is_group: bool,
    pub avatar_url: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub chat_jid: String,
    pub direction: String,
    pub quote_blob: Option<Vec<u8>>,
}

struct AvatarEntry {
    url: Option<String>,
    expires_at: Instant,
}

/// Shared runtime state: config, bridge SQLite database, caches and dedupe maps.
pub struct BridgeState {
    pub cfg: Config,
    /// Shared HTTP client for Discord attachments, CDN links and custom emoji.
    /// Redirects are disabled so downloads cannot leave the validated host.
    pub http: reqwest::Client,
    db: Mutex<Connection>,
    /// Single incoming webhook used to post WhatsApp messages into Discord threads.
    pub webhook: tokio::sync::Mutex<Option<Webhook>>,
    /// WhatsApp message IDs generated for bridge-sent messages, waiting for their echo.
    expected_echoes: Mutex<HashMap<String, Instant>>,
    /// Profile picture URL cache (`Some(None)` = known missing).
    avatars: Mutex<HashMap<String, AvatarEntry>>,
    /// Sender JID -> most recent push name, used to label quoted messages.
    push_names: Mutex<HashMap<String, String>>,
}

impl BridgeState {
    pub fn open(cfg: Config) -> Result<Self> {
        if let Some(parent) = cfg.bridge_db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("creating directory for bridge DB {}", parent.display())
                })?;
            }
        }
        let conn = open_db(&cfg.bridge_db_path)
            .with_context(|| format!("opening bridge DB {}", cfg.bridge_db_path.display()))?;
        let http = reqwest::Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!(
                "whatsapp-discord-bridge/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .context("building shared HTTP client")?;

        Ok(Self {
            cfg,
            http,
            db: Mutex::new(conn),
            webhook: tokio::sync::Mutex::new(None),
            expected_echoes: Mutex::new(HashMap::new()),
            avatars: Mutex::new(HashMap::new()),
            push_names: Mutex::new(HashMap::new()),
        })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- chats ----

    pub fn get_chat_by_jid(&self, jid: &str) -> Option<ChatRow> {
        let conn = self.db();
        let res = conn
            .query_row(
                "SELECT jid, thread_id, name, is_group, avatar_url, updated_at FROM chats WHERE jid = ?1",
                params![jid],
                row_to_chat,
            )
            .optional();
        match res {
            Ok(row) => row,
            Err(e) => {
                log::error!("bridge DB: failed to read chat {jid}: {e}");
                None
            }
        }
    }

    pub fn get_chat_by_thread(&self, thread_id: u64) -> Option<ChatRow> {
        let conn = self.db();
        let res = conn
            .query_row(
                "SELECT jid, thread_id, name, is_group, avatar_url, updated_at FROM chats WHERE thread_id = ?1",
                params![thread_id.to_string()],
                row_to_chat,
            )
            .optional();
        match res {
            Ok(row) => row,
            Err(e) => {
                log::error!("bridge DB: failed to read chat for thread {thread_id}: {e}");
                None
            }
        }
    }

    pub fn upsert_chat(&self, chat: &ChatRow) -> Result<()> {
        let conn = self.db();
        conn.execute(
            r#"
            INSERT INTO chats (jid, thread_id, name, is_group, avatar_url, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(jid) DO UPDATE SET
                thread_id  = excluded.thread_id,
                name       = excluded.name,
                is_group   = excluded.is_group,
                avatar_url = COALESCE(excluded.avatar_url, chats.avatar_url),
                updated_at = excluded.updated_at
            "#,
            params![
                chat.jid,
                chat.thread_id.to_string(),
                chat.name,
                chat.is_group as i64,
                chat.avatar_url,
                chat.updated_at
            ],
        )
        .context("upsert chat")?;
        Ok(())
    }

    pub fn update_chat_name(&self, jid: &str, name: &str) -> Result<()> {
        let conn = self.db();
        conn.execute(
            "UPDATE chats SET name = ?2, updated_at = ?3 WHERE jid = ?1",
            params![jid, name, now_unix()],
        )
        .context("update chat name")?;
        Ok(())
    }

    /// Forget a mapped chat (used when its Discord thread was deleted).
    pub fn delete_chat(&self, jid: &str) -> Result<()> {
        let conn = self.db();
        conn.execute("DELETE FROM chats WHERE jid = ?1", params![jid])
            .context("delete chat")?;
        Ok(())
    }

    // ---- messages ----

    pub fn get_message(&self, discord_message_id: &str) -> Option<MessageRow> {
        let conn = self.db();
        let res = conn
            .query_row(
                "SELECT chat_jid, direction, quote_blob FROM messages WHERE discord_message_id = ?1",
                params![discord_message_id],
                row_to_message,
            )
            .optional();
        match res {
            Ok(row) => row,
            Err(e) => {
                log::error!("bridge DB: failed to read message {discord_message_id}: {e}");
                None
            }
        }
    }

    /// Find a bridged message by its WhatsApp message ID (latest mapping wins).
    pub fn get_message_by_wa_id(&self, wa_message_id: &str) -> Option<MessageRow> {
        let conn = self.db();
        let res = conn
            .query_row(
                "SELECT chat_jid, direction, quote_blob FROM messages WHERE wa_message_id = ?1 ORDER BY created_at DESC LIMIT 1",
                params![wa_message_id],
                row_to_message,
            )
            .optional();
        match res {
            Ok(row) => row,
            Err(e) => {
                log::error!("bridge DB: failed to read message for WA id {wa_message_id}: {e}");
                None
            }
        }
    }

    /// Find the latest Discord message ID posted for a WhatsApp message ID.
    pub fn get_discord_message_id_by_wa_id(&self, wa_message_id: &str) -> Option<String> {
        let conn = self.db();
        let res = conn
            .query_row(
                "SELECT discord_message_id FROM messages WHERE wa_message_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![wa_message_id],
                |row| row.get(0),
            )
            .optional();
        match res {
            Ok(id) => id,
            Err(e) => {
                log::error!(
                    "bridge DB: failed to read Discord message for WA id {wa_message_id}: {e}"
                );
                None
            }
        }
    }

    pub fn delete_message(&self, discord_message_id: &str) -> Result<()> {
        let conn = self.db();
        conn.execute(
            "DELETE FROM messages WHERE discord_message_id = ?1",
            params![discord_message_id],
        )
        .context("delete message mapping")?;
        Ok(())
    }

    /// Latest Discord post for a WhatsApp media message after quality replacements.
    pub fn get_media_replacement(&self, parent_wa_id: &str) -> Option<String> {
        let conn = self.db();
        let res = conn
            .query_row(
                "SELECT discord_message_id FROM media_replacements WHERE parent_wa_id = ?1",
                params![parent_wa_id],
                |row| row.get(0),
            )
            .optional();
        match res {
            Ok(row) => row,
            Err(e) => {
                log::error!(
                    "bridge DB: failed to read media replacement for WA id {parent_wa_id}: {e}"
                );
                None
            }
        }
    }

    /// Remember the newest Discord post for a WhatsApp media parent so a later
    /// quality child (e.g. HD then Original) can replace it too.
    pub fn record_media_replacement(
        &self,
        parent_wa_id: &str,
        discord_message_id: &str,
    ) -> Result<()> {
        let conn = self.db();
        conn.execute(
            r#"
            INSERT INTO media_replacements (parent_wa_id, discord_message_id, updated_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(parent_wa_id) DO UPDATE SET
                discord_message_id = excluded.discord_message_id,
                updated_at         = excluded.updated_at
            "#,
            params![parent_wa_id, discord_message_id, now_unix()],
        )
        .context("upsert media replacement")?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_message(
        &self,
        discord_message_id: &str,
        wa_message_id: &str,
        chat_jid: &str,
        direction: &str,
        quote_blob: Option<&[u8]>,
    ) -> Result<()> {
        let conn = self.db();
        conn.execute(
            r#"
            INSERT INTO messages (discord_message_id, wa_message_id, chat_jid, direction, quote_blob, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(discord_message_id) DO UPDATE SET
                wa_message_id = excluded.wa_message_id,
                chat_jid      = excluded.chat_jid,
                direction     = excluded.direction,
                quote_blob    = excluded.quote_blob,
                created_at    = excluded.created_at
            "#,
            params![
                discord_message_id,
                wa_message_id,
                chat_jid,
                direction,
                quote_blob,
                now_unix()
            ],
        )
        .context("insert message mapping")?;
        Ok(())
    }

    /// True if `wa_message_id` was sent by the bridge itself (echo must be ignored).
    pub fn is_outbound_wa_message(&self, wa_message_id: &str) -> bool {
        let conn = self.db();
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE wa_message_id = ?1 AND direction = 'out')",
            params![wa_message_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|v| v != 0)
        .unwrap_or(false)
    }

    // ---- echo dedupe ----

    /// Register a WhatsApp message ID that the bridge is about to send.
    pub fn expect_echo(&self, wa_message_id: &str) {
        let mut map = self
            .expected_echoes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, at| now.duration_since(*at) < ECHO_TTL);
        map.insert(wa_message_id.to_string(), now);
    }

    /// If `wa_message_id` is one of our pending outbound sends, consume and return true.
    pub fn take_expected_echo(&self, wa_message_id: &str) -> bool {
        let mut map = self
            .expected_echoes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match map.remove(wa_message_id) {
            Some(at) => Instant::now().duration_since(at) < ECHO_TTL,
            None => false,
        }
    }

    // ---- avatar cache ----

    pub fn avatar_get(&self, key: &str) -> Option<Option<String>> {
        let mut cache = self.avatars.lock().unwrap_or_else(|e| e.into_inner());
        match cache.get(key) {
            Some(entry) if Instant::now() < entry.expires_at => Some(entry.url.clone()),
            Some(_) => {
                cache.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn avatar_put(&self, key: &str, url: Option<String>) {
        let mut cache = self.avatars.lock().unwrap_or_else(|e| e.into_inner());
        let ttl = if url.is_some() {
            AVATAR_OK_TTL
        } else {
            AVATAR_MISS_TTL
        };
        if cache.len() > 2000 {
            let now = Instant::now();
            cache.retain(|_, e| now < e.expires_at);
        }
        cache.insert(
            key.to_string(),
            AvatarEntry {
                url,
                expires_at: Instant::now() + ttl,
            },
        );
    }

    // ---- push-name cache ----

    pub fn remember_push_name(&self, jid: &str, name: &str) {
        let name = name.trim();
        if jid.is_empty() || name.is_empty() {
            return;
        }
        let mut map = self.push_names.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= PUSH_NAME_CAP && !map.contains_key(jid) {
            map.clear();
        }
        map.insert(jid.to_string(), name.to_string());
    }

    pub fn get_push_name(&self, jid: &str) -> Option<String> {
        let map = self.push_names.lock().unwrap_or_else(|e| e.into_inner());
        map.get(jid).cloned()
    }
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        chat_jid: row.get(0)?,
        direction: row.get(1)?,
        quote_blob: row.get(2)?,
    })
}

fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

fn row_to_chat(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatRow> {
    let thread_raw: String = row.get(1)?;
    let thread_id = thread_raw.parse::<u64>().unwrap_or(0);
    let is_group: i64 = row.get(3)?;
    Ok(ChatRow {
        jid: row.get(0)?,
        thread_id,
        name: row.get(2)?,
        is_group: is_group != 0,
        avatar_url: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serenity::model::id::{ChannelId, UserId};

    fn temp_state(tag: &str) -> (BridgeState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wa-bridge-state-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = Config {
            discord_token: "test".to_string(),
            discord_channel_id: ChannelId::new(1),
            owner_discord_id: UserId::new(2),
            whatsapp_db_path: dir.join("wa.db"),
            bridge_db_path: dir.join("bridge.db"),
            any_message_in_thread: false,
            max_upload_bytes: 8 * 1024 * 1024,
        };
        (BridgeState::open(cfg).unwrap(), dir)
    }

    #[test]
    fn chats_messages_and_dedupe_roundtrip() {
        let (state, dir) = temp_state("roundtrip");
        let jid = "15551234567@s.whatsapp.net";

        state
            .upsert_chat(&ChatRow {
                jid: jid.to_string(),
                thread_id: 555,
                name: "Alice".to_string(),
                is_group: false,
                avatar_url: None,
                updated_at: 1,
            })
            .unwrap();
        assert_eq!(state.get_chat_by_jid(jid).unwrap().thread_id, 555);
        assert_eq!(state.get_chat_by_thread(555).unwrap().jid, jid);

        state.update_chat_name(jid, "Alice Smith").unwrap();
        assert_eq!(state.get_chat_by_jid(jid).unwrap().name, "Alice Smith");

        state
            .record_message("d-out", "w-out", jid, "out", Some(&[1, 2, 3]))
            .unwrap();
        let row = state.get_message("d-out").unwrap();
        assert_eq!(row.chat_jid, jid);
        assert_eq!(row.quote_blob.as_deref(), Some(&[1, 2, 3][..]));
        assert!(state.is_outbound_wa_message("w-out"));

        state
            .record_message("d-in", "w-in", jid, "in", None)
            .unwrap();
        assert!(!state.is_outbound_wa_message("w-in"));
        assert_eq!(state.get_message_by_wa_id("w-in").unwrap().direction, "in");
        assert!(state.get_message("missing").is_none());

        state
            .record_message("d-parent", "w-parent", jid, "in", None)
            .unwrap();
        assert_eq!(
            state.get_discord_message_id_by_wa_id("w-parent").as_deref(),
            Some("d-parent")
        );
        state.delete_message("d-parent").unwrap();
        assert!(state.get_message("d-parent").is_none());
        assert!(state.get_discord_message_id_by_wa_id("w-parent").is_none());

        assert!(state.get_media_replacement("w-parent").is_none());
        state.record_media_replacement("w-parent", "d-hd").unwrap();
        assert_eq!(
            state.get_media_replacement("w-parent").as_deref(),
            Some("d-hd")
        );
        state
            .record_media_replacement("w-parent", "d-original")
            .unwrap();
        assert_eq!(
            state.get_media_replacement("w-parent").as_deref(),
            Some("d-original")
        );

        assert!(!state.take_expected_echo("echo-1"));
        state.expect_echo("echo-1");
        assert!(state.take_expected_echo("echo-1"));
        assert!(!state.take_expected_echo("echo-1"));

        state.remember_push_name(jid, " Alice ");
        assert_eq!(state.get_push_name(jid).as_deref(), Some("Alice"));
        assert!(state.get_push_name("unknown").is_none());

        state.delete_chat(jid).unwrap();
        assert!(state.get_chat_by_jid(jid).is_none());

        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }
}
