# WhatsApp ↔ Discord bridge (Rust) — LOCKED PLAN

Locked: 2026-12-24
Project dir: `D:\projects\whatsapp_to_discord` (currently empty)

## 1. Goal

Personal WhatsApp ↔ Discord messaging bridge, messaging only:

- Incoming WhatsApp messages (DMs + groups) appear in a private Discord channel, one thread per chat, with the sender's name/avatar (webhook).
- Replying to a bridged message in Discord sends that reply on WhatsApp (with a WhatsApp quote).
- Messages sent from the phone appear in the thread too.
- Text + media both ways. Runs on the user's Windows PC as a single binary.

## 2. Locked decisions

| Topic | Decision |
|---|---|
| Language | Rust (stable; rustc/cargo 1.99.1 already installed) |
| WhatsApp | `whatsapp-rust` **pinned** `=0.9.0` — pure-Rust unofficial WhatsApp Web client, SQLite session store built in. Unofficial → ToS/ban risk accepted by user. |
| Discord | `serenity` 0.12.x (rustls backend, default features) |
| Layout | One private text channel `#whatsapp`; one thread per WhatsApp chat; bridged messages via a channel webhook with per-message username/avatar override |
| Scope | All chats incl. groups; mirror phone-sent messages; Discord Reply → WhatsApp with quote; echo dedupe |
| Host | User's Windows PC; `cargo build --release` → `wa-discord-bridge.exe`; run from terminal (no service/autostart in v1) |
| Test client | **Sunbird** (Discord Phoenix mod) preferred; Equicord / vanilla Discord as fallback. Bridge is client-agnostic (server-side bot + webhook). No Sunbird/Equicord plugin needed. |

## 3. Non-goals (v1)

Official WhatsApp Business Cloud API; reaction sync; edits/deletes; polls, locations, contacts, status/stories, newsletters, broadcast lists; calls; slash commands; autostart/Windows service; Docker; multi-user/multi-channel.

## 4. Crates (resolve latest compatible versions with `cargo add` at M1)

- `whatsapp-rust = "=0.9.0"` (default features: sqlite-storage, sqlite-storage-bundled, tokio-runtime/transport, ureq-client, ring, signal)
- `tokio` (macros, rt-multi-thread, sync, signal, time)
- `serenity = "0.12"`
- `rusqlite` (features = ["bundled"]) — bridge mapping DB (`data/bridge.db`)
- `qrcode` — render the QR string from `on_qr_code` to the terminal (unicode half blocks; also print raw code as fallback)
- `dotenvy`, `serde` (derive), `serde_json`
- `log`, `env_logger`, `anyhow`

## 5. Architecture

Single process, tokio multi-thread runtime. Tasks:

1. **Discord gateway task** — serenity `Client` + `EventHandler` (intents: `GUILDS | GUILD_MESSAGES | MESSAGE_CONTENT`).
2. **WhatsApp bot task** — `whatsapp-rust` `Bot::builder()` + `bot.spawn()` → `BotHandle`.
3. **WA→Discord worker** — single consumer of `mpsc::Receiver<WaInbound>`; sequential posting preserves order.
4. **WA send worker** — single consumer of `mpsc::Receiver<WaOutbound>` using `BotHandle.client()`.
5. **Shutdown** — `whatsapp_rust::shutdown_signal()`; then `bot_handle.shutdown().await` + Discord shard shutdown.

Channels: `mpsc` for both directions. Shared state: `Arc<BridgeState>` (config + `Mutex<Connection>` + caches for webhook ID, avatar URLs, thread presence).

### whatsapp-rust API (from official docs, verify exact names against docs/source during M2)

- `Bot::builder().with_backend(SqliteStore::open(path).await?).on_qr_code(|code, timeout| …).on_connected(…).on_logged_out(…).on_message(|ctx| …).build().await?`
- `bot.run().await` or `bot.spawn()` → `BotHandle` with `client()`, `shutdown()`, `abort()`
- `MessageContext`: `ctx.message`, `ctx.info` (id, source.chat, source.sender, …), `ctx.message.text_content()`, `ctx.reply()`, `ctx.reply_quoting()`, `ctx.send_message()`, `ctx.build_quote_context()`, `ctx.react()`
- `client.send_text(jid, text)`; raw sends via `wa::Message` (`wa::Message::text_with_context(text, quote_context)`); media upload/download per `guides/sending-messages` + `guides/media-handling`
- Docs index: `https://whatsapp-rust.jlucaso.com/llms.txt`

### Data flow

**WA → Discord**
1. `on_message` → normalize into `WaInbound` → filter junk → `mpsc` send.
2. Worker: look up `chats` row by JID. If missing (or thread deleted) → create thread in `DISCORD_CHANNEL_ID`, persist row. If archived → unarchive.
3. Download media (if any); check size.
4. Post via webhook (`thread_id` = thread) with `username` + `avatar_url` + content + attachments + `allowed_mentions` none.
5. Record `messages` row (discord_message_id ↔ wa_message_id, direction `in`/`self`, chat_jid) + a serialized WA quote-context blob when available.

**Discord → WA**
1. `EventHandler::message`: accept only if author == `OWNER_DISCORD_ID`, not bot, not webhook, in a thread mapped in `chats`.
2. If `msg.reference.message_id` maps via `messages` → target chat + `quoted_wa_id`/context. If no reference: only send if `ANY_MESSAGE_IN_THREAD=true`; otherwise ignore.
3. React ⏳ → send via WA (text and/or attachments) → on success: record `out` row, react ✅; on failure: react ❌ + short error reply.
4. Echo dedupe: outbound WA message ID (returned by send API, or matched from `from_me` event within 60 s) is recorded; when WhatsApp echoes it back as `from_me`, it's ignored instead of posted.

**Phone-sent messages** (`from_me`, not matched as echo) → posted to thread as `self` (username like `You (WhatsApp)`).

### Message rendering rules

- Thread name: group subject / contact push name / formatted phone (`+<digits>`); sanitize: strip control chars, collapse whitespace, max 100 chars, fallback `WhatsApp chat`.
- Webhook username: sender name (group: participant; DM: contact; self: `You (WhatsApp)`); sanitize, max 80 chars, fallback `WhatsApp`. Special chars like `discord`/`clyde` avoided by appending `(WhatsApp)` if needed.
- Avatar: per-sender profile picture URL (cached; failures → omit).
- Quote: `> ↪ **{sender}:** {text ≤120 chars, single line}` then blank line + content.
- Text: split at ≤1900 chars on newline/space boundaries into multiple webhook messages. Mention escaping: `@everyone`, `@here`, `<@…>`, `<@&…>` get a zero-width space / backslash so webhooks can't ping; plus `allowed_mentions` disabled.
- Media kinds: image, video, audio/voice note (`.ogg`), document (original filename), sticker (attach as file). Caption becomes content. Attach media to first chunk.
- Size limit: `MAX_UPLOAD_MB` (default 8 MiB to stay under Discord's 10 MiB default). Oversized → post content + `[media too large: {kind}, {size}]`. Download failure → `[media unavailable]`.
- Unsupported but notable types → short placeholders (`[location]`, `[contact card]`, `[poll]`); everything else silently skipped.
- Ignored inbound: `status@broadcast`, `@newsletter`, broadcasts, protocol/empty messages, group membership system messages, reactions.

### Discord → WA attachments (M6)

Download from Discord CDN via HTTP client, then send by kind: image ≤5 MiB → image; video ≤16 MiB → video; audio ≤16 MiB → audio; anything else / other sizes → document ≤100 MiB; over limit → ❌ + note. Filenames preserved where possible.

## 6. State — `data/bridge.db` (rusqlite, bundled, WAL)

```sql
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
  quote_blob         BLOB,              -- serialized WA context for re-quoting from Discord (if API supports)
  created_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_wa   ON messages(wa_message_id);
CREATE INDEX IF NOT EXISTS idx_messages_chat ON messages(chat_jid, created_at);
```

WhatsApp session lives separately in `data/whatsapp.db` (owned by `whatsapp-rust`'s `SqliteStore`).

## 7. Config — `.env` (template in `.env.example`)

```
DISCORD_TOKEN=
DISCORD_CHANNEL_ID=        # private #whatsapp text channel id
OWNER_DISCORD_ID=          # your Discord user id; only this user can send
WHATSAPP_DB_PATH=data/whatsapp.db
BRIDGE_DB_PATH=data/bridge.db
ANY_MESSAGE_IN_THREAD=false
MAX_UPLOAD_MB=8
RUST_LOG=info
```

`.gitignore`: `.env`, `data/`, `target/`, `*.db*`.

## 8. Files

```
Cargo.toml
.env.example  .gitignore  README.md
src/
  main.rs            # init, task wiring, graceful shutdown
  config.rs          # env loading + validation
  state.rs           # bridge.db schema + queries
  whatsapp.rs        # Bot builder, QR, inbound normalize, send worker, echo map
  format.rs          # sanitize names, chunk text, quote lines, mention escaping, phone format
  discord/
    mod.rs           # serenity client, EventHandler, owner/thread filtering
    bridge.rs        # inbound: thread + webhook + rendering + media
    replies.rs       # outbound: Discord reply → WaOutbound, reactions
data/                # runtime (gitignored)
```

## 9. Discord setup (one-time, documented in README)

1. Developer Portal → New Application → Bot → Reset Token → `DISCORD_TOKEN`.
2. Bot → Privileged Gateway Intents → enable **Message Content Intent**.
3. Invite with scopes `bot` (+ `applications.commands` optional) and perms: View Channels, Send Messages, Send Messages in Threads, Create Public Threads, Manage Threads, Manage Webhooks, Attach Files, Embed Links, Read Message History, Add Reactions.
4. Create private `#whatsapp`; add the bot member/role with those perms; copy channel ID → `DISCORD_CHANNEL_ID`.
5. Copy own user ID → `OWNER_DISCORD_ID`.
6. `cargo run --release` → scan QR (WhatsApp → Linked Devices) → test.

Sunbird/Phoenix & Equicord: nothing to install for the bridge; it's a bot + webhooks, so every client sees the same server-side state. If Phoenix/Sunbird shows a threads/webhook rendering quirk, sanity-check with Equicord/vanilla; bridge code doesn't change.

## 10. Milestones (each has a checkpoint)

- **M1 — Scaffold:** Cargo project, deps, config, logger, `.env.example`, `.gitignore`, README stub. ✔ `cargo build` OK; missing config → clear error.
- **M2 — WhatsApp connect:** `whatsapp.rs`: `SqliteStore`, QR render in terminal, `on_connected`/`on_logged_out`, `on_message` logging to console only. ✔ QR scans, `Connected`, test DM logged; restart → no QR.
- **M3 — State + Discord online:** `state.rs`, serenity client, `ready` log, channel permission check, webhook ensure. ✔ bot online, log shows channel + webhook OK.
- **M4 — WA → Discord:** threads, webhook posting, names/avatars, groups, self-messages, quote lines, chunking, mention safety. ✔ DM + group appear in own threads; restart reuses threads; archived thread auto-unarchives.
- **M5 — Discord → WA:** reply handling, owner gate, send, ✅/❌, WhatsApp quote (or documented fallback `(replying to …)` prefix if quote reconstruction infeasible with the 0.9 API), echo dedupe. ✔ reply arrives on phone; no duplicate in thread; phone message appears once.
- **M6 — Media + edge cases:** WA media → Discord attachments with limits/fallbacks; Discord attachments → WA; unsupported placeholders; deleted-thread recovery; graceful Ctrl+C. ✔ image round-trip both ways; big file placeholder; clean shutdown.
- **M7 — README:** setup, env table, run, troubleshooting (QR invisible, logged out, perms, size limits, ban disclaimer).

## 11. Verification

- Live test with a real DM + a test group (and a second chat/contact for quoting).
- Primary UI: Sunbird (Phoenix). Fallback check: Equicord/vanilla if a UI oddity appears.
- Restart-persistence checks at M4/M5 (threads, session, mapping, dedupe after restart).
- Logs at info for lifecycle events, debug for message details.

## 12. Risks / mitigations

- `whatsapp-rust` pre-1.0: pinned exact version; verify API against current docs/source before each WhatsApp milestone; fallback = adapt code to the pinned API (or upgrade deliberately), last resort = swap transport.
- Unofficial WhatsApp client → ban risk (accepted). Keep usage human; no bulk sends.
- Long first build on Windows → expected; release profile + optional strip.
- Discord upload limits / WA media limits → size checks + placeholders.
- Thread/avatar/webhook API failures → logged, non-fatal; worker never panics.

## 13. Verify-while-implementing list (non-blocking)

- Exact `whatsapp-rust` 0.9 names for: group subject lookup, sender push name, `from_me` flag, quote context build + reuse (`build_quote_context` / `text_with_context`), media download + upload, what send returns (message id?).
- Whether offline-synced messages fire `on_message` after connect (expected yes).
- Whether `from_me` events fire for API-sent messages (echo dedupe relies on it; send-return-id preferred).
- Serenity 0.12 names for: create public thread, edit thread (archive/unarchive, rename), webhook execute with `thread_id`/`username`/`avatar_url`/`allowed_mentions`, `CreateAttachment::bytes`.
