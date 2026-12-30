# WhatsApp ↔ Discord Bridge — Project Guide

Project is a personal, single-binary Rust bridge. It mirrors WhatsApp chats into Discord threads and sends owner replies from Discord back to WhatsApp.

## Architecture

```text
                     WhatsApp phone(s)
                            │  linked-device protocol (QR pairing)
                            ▼
                     WhatsApp servers
                            ▲  │
              whatsapp-rust client
                            │  │
┌───────────────────────────┴──┴──────────────────────────────────┐
│                    wa-discord-bridge (Rust)                     │
│                                                                 │
│  ┌────────────────────┐  WaInbound    ┌──────────────────────┐  │
│  │ WhatsApp client    ├──mpsc(256)───►│ WA → Discord worker  │  │
│  │ on_message/filter  │               │ threads, media, quote│  │
│  └─────────▲──────────┘               └──────────┬───────────┘  │
│            │ WaOutbound                          │ webhook post │
│  ┌─────────┴──────────┐   mpsc(64)     ┌─────────▼───────────┐  │
│  │ WhatsApp send      │◄───────────────┤ Discord gateway bot │  │
│  │ worker             │                │ owner/thread filter │  │
│  └────────────────────┘                └─────────▲───────────┘  │
│            ▲                                     │              │
│            └─────── BridgeState (shared) ─────────┘             │
│                    SQLite + caches + echo dedupe                │
└─────────────────────────────────────────────────────────────────┘
          │                                              ▲
          └────────────► Discord private channel ◄───────┘
                         #whatsapp
                         ├─ thread: Alice
                         ├─ thread: Work group
                         └─ one thread per WhatsApp chat
```

Two protocol clients run in one process:

- **whatsapp-rust** acts as a linked WhatsApp device. It handles QR pairing, encryption, transport, groups, media upload/download and message events.
- **serenity** runs Discord bot gateway connection. The bot creates threads, sets reactions and manages the webhook.
- **Webhook** posts mirrored WhatsApp messages into threads. This gives each sender their own displayed name and avatar without needing one Discord account per contact.

## Tech stack

| Layer | Tool | Role |
|---|---|---|
| Language | Rust, edition 2024, MSRV 1.95 | Single native binary |
| Async runtime | Tokio | Tasks, channels, timers, signal handling |
| WhatsApp | `whatsapp-rust = "=0.9.0"` | Unofficial linked-device protocol, QR login, messages, media, groups |
| Discord | `serenity = "0.12"` | Gateway WebSocket, REST calls, webhooks, threads, reactions |
| Storage | SQLite via `rusqlite` bundled | Chat/thread mapping, message mapping, quote data |
| WhatsApp session store | `whatsapp-rust-sqlite-storage` | Keeps linked-device session so QR is not needed each restart |
| HTTP downloads | `reqwest` + rustls | Streamed Discord attachment downloads |
| QR display | `qrcode` | Unicode terminal QR code |
| Config | `dotenvy` + `std::env` | `.env` variables |
| Logging | `log` + `env_logger` | `RUST_LOG` filtering |
| Errors | `anyhow` | Context-rich startup and per-message errors |
| Serialization | `serde`, `serde_json`, generated protobuf | Config/data and WhatsApp `ContextInfo` blobs |
| Build | Cargo | Debug and release builds |

## Startup workflow

1. Load `.env` with `dotenvy`.
2. Initialize logging from `RUST_LOG`.
3. Validate required variables: `DISCORD_TOKEN`, `DISCORD_CHANNEL_ID`, `OWNER_DISCORD_ID`.
4. Open `data/bridge.db`. Enable WAL mode and 5-second busy timeout.
5. Create Discord client and call `get_current_user()` to validate token before pairing starts.
6. Open WhatsApp session store at `data/whatsapp.db`.
7. Start WhatsApp bot. On first run, it prints a terminal QR code.
8. Scan QR from WhatsApp: Settings → Linked Devices → Link a Device.
9. Start three tasks: WA→Discord worker, WhatsApp send worker, Discord gateway task.
10. Wait for Ctrl+C or Discord task exit.
11. Gracefully stop Discord gateway, WhatsApp bot (15s timeout), then abort workers.

First run has no saved session, so pairing is required. Later runs reuse `data/whatsapp.db`.

## WhatsApp → Discord flow

1. WhatsApp delivers a message to the linked-device client.
2. `handle_incoming` filters out:
   - statuses, newsletters, broadcast lists
   - edited messages and revocations
3. If message is `is_from_me`, check echo suppression. Bridge-sent echoes are dropped.
4. Cache sender push name for later quote attribution.
5. Serialize WhatsApp `ContextInfo` into a protobuf blob. This is stored so a later Discord reply can quote this message on WhatsApp.
6. Send `WaInbound` into bounded `mpsc` queue.
7. Single worker processes messages in order:
   - **Classify payload**: text, image, video, video note, audio, document, sticker; location/contact/poll become placeholders.
   - **Ensure thread**: lookup by WhatsApp JID. Create thread if missing. Unarchive archived thread. Rename weak placeholder names. Recreate deleted threads.
   - **Download media**: bounded by `MAX_UPLOAD_MB` default 8 MiB. Oversized or unavailable media posts a text placeholder.
   - **Build Discord content**:
     - Optional quote line: `> ↪ **Sender:** excerpt`
     - Caption/body text
     - Split long text into chunks ≤1900 chars, preferring newline/space boundaries
     - Attach file to first chunk only
     - Escape mentions with zero-width spaces
     - Sanitize thread name and webhook username
   - **Post webhook** with `wait=true`, `allowed_mentions` disabled, sender avatar and username.
   - **Record mapping**: `discord_message_id ↔ wa_message_id, chat_jid, direction, quote_blob`.

If the phone sends a message itself, bridge mirrors it as `You (WhatsApp)`.

Discord failure recovery handles:

- `10003` deleted thread → recreate thread and retry
- `50083` archived thread → unarchive and retry
- `10015` deleted webhook → recreate webhook and retry

## Discord → WhatsApp flow

1. Discord gateway delivers `MESSAGE_CREATE`.
2. Handler accepts message only if:
   - author is `OWNER_DISCORD_ID`
   - author is not a bot or webhook
   - message is in a server, not a bot DM
   - message is a normal message or inline reply
   - channel is a thread mapped to a WhatsApp chat
3. Reply rule:
   - Default: message must be a Discord Reply to a bridged message.
   - `ANY_MESSAGE_IN_THREAD=true`: plain thread message also sends, without quote.
4. Resolve target from SQLite:
   - Reply to bridged message → find chat and stored `quote_blob`.
   - Plain thread message → use thread's chat, no quote.
5. Add `⏳` reaction.
6. Reject empty messages.
7. Download **all** attachments before sending anything:
   - Streamed HTTP download with absolute 100 MiB cap.
   - Any failure rejects whole send, so no partial attachment send.
8. Choose WhatsApp attachment type by MIME and size:
   - Image ≤5 MiB → native image
   - Video/audio ≤16 MiB → native video/audio
   - Everything else, or larger, → document ≤100 MiB
   - Over 100 MiB → reject before upload
9. Send `WaOutbound` to single send worker. Wait for result with one-shot channel.
10. Worker:
    - Build text message, with real WhatsApp quoted reply if `ContextInfo` exists.
    - Upload attachments through `whatsapp-rust`.
    - Put caption on first caption-capable attachment; audio cannot carry caption, so send text separately first.
    - Pre-generate WhatsApp message IDs and register them in echo set before sending.
    - Send using explicit message ID.
    - Build and store quote context for the sent message.
11. On success:
    - Record `discord_message_id → wa_message_id, direction='out', quote_blob`.
    - Remove `⏳`, add `✅`.
12. On failure:
    - Remove `⏳`, add `❌`.
    - Reply: `❌ WhatsApp send failed: <short error>`.

## Echo loop prevention

WhatsApp sends your own sent messages back to linked devices. Without dedupe, this would create a loop.

Bridge uses three layers:

1. Pre-generate WhatsApp message ID before send.
2. Register ID in in-memory `expected_echoes` map with 10-minute TTL.
3. Store outbound message in SQLite with `direction='out'`.

Incoming `is_from_me` message is ignored if ID is in either place.

The bridge also handles the case where WhatsApp returns a different actual message ID than requested.

## Quoting model

| Direction | How quote works |
|---|---|
| WhatsApp → Discord | Quote rendered as Markdown line: `> ↪ **Alice:** excerpt`. Not a native Discord reply. |
| Discord → WhatsApp | Real WhatsApp quoted reply using stored protobuf `ContextInfo` (`quote_blob`). |

Quote sender attribution checks, in order:

- Self JID match against PN/LID → `You`
- Same sender as current message → current push name
- Push-name cache
- DM chat name
- Group fallback → formatted phone number or `Unknown`
- Quoted message stanza ID lookup in SQLite

## Data model

`data/bridge.db`:

```sql
chats (
  jid TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  name TEXT NOT NULL,
  is_group INTEGER NOT NULL,
  avatar_url TEXT,
  updated_at INTEGER NOT NULL
)

messages (
  discord_message_id TEXT PRIMARY KEY,
  wa_message_id TEXT NOT NULL,
  chat_jid TEXT NOT NULL,
  direction TEXT CHECK(direction IN ('in','out','self')),
  quote_blob BLOB,
  created_at INTEGER NOT NULL
)
```

In-memory state inside `BridgeState`:

- Cached Discord webhook
- `expected_echoes: HashMap<String, Instant>` with 10-minute TTL
- Avatar URL cache: 6 hours for hit, 10 minutes for miss
- Push-name cache capped at 5000 entries
- SQLite connection behind mutex

`data/whatsapp.db` is separate. It stores WhatsApp protocol session state through `SqliteStore`.

## Concurrency design

- `#[tokio::main]` multi-threaded runtime.
- Shared `Arc<BridgeState>`.
- Bounded `mpsc` channels provide backpressure:
  - `WaInbound` queue size 256
  - `WaOutbound` queue size 64
- One consumer for WA→Discord preserves message order.
- One consumer for WhatsApp sends serializes uploads and echo-ID registration.
- Discord handler spawns task per accepted owner message.
- Outbound send waits on `oneshot` result so Discord message can get correct reaction.
- Startup uses `tokio::select!` on shutdown signal vs Discord task.
- Shutdown aborts workers only after Discord and WhatsApp cleanup.

## Robustness and safety choices

- Owner allowlist only.
- Bots and webhooks ignored.
- Mention neutralization uses zero-width spaces.
- `allowed_mentions` explicitly disables all pings.
- Download and upload limits capped in memory.
- Filenames sanitized and clamped.
- Attachment download all-or-nothing.
- Thread/webhook auto-repair on known Discord error codes.
- Clear startup validation for missing/invalid config.
- Secrets kept in `.env`; `data/`, `.env`, databases gitignored.
- No live message edits, deletes, reactions, or status sync.

## Code map

| File | Responsibility |
|---|---|
| `src/main.rs` | Wiring, task startup, signal handling, graceful shutdown |
| `src/config.rs` | Env parsing, defaults, validation, logging init |
| `src/state.rs` | SQLite schema, queries, caches, echo dedupe |
| `src/whatsapp.rs` | WhatsApp bot setup, QR printing, inbound filter, send worker, uploads |
| `src/discord/mod.rs` | Gateway handler, owner/thread filter, permissions, webhook management |
| `src/discord/bridge.rs` | WA→Discord rendering, threads, media, quotes, retries |
| `src/discord/replies.rs` | Discord→WA replies, attachments, reactions, failures |
| `src/format.rs` | Text cleaning, chunking, mention escaping, filename/thread/username sanitizing |
| `README.md` | Setup, usage, troubleshooting, limitations |
| `.env.example` | Config template |

## Resume pitch

> Built a single-binary Rust bridge that syncs WhatsApp DMs and groups into per-chat Discord threads and forwards Discord replies back to WhatsApp.

Resume bullets:

- Developed async Rust service integrating WhatsApp linked-device protocol and Discord bot/webhook APIs using Tokio.
- Designed two-way message pipeline with bounded MPSC channels, single-consumer workers, and graceful shutdown.
- Built media bridge with MIME/size classification, streamed downloads, bounded memory, filename sanitization and placeholder fallbacks.
- Prevented echo loops using pre-generated WhatsApp message IDs, TTL dedupe map, and SQLite outbound ledger.
- Persisted chat/thread and message mappings in SQLite WAL mode to support quoted replies, thread recovery and quote attribution.
- Added 14 unit tests covering formatting, chunking, payload classification, attachment boundaries, quote encoding and state roundtrip.

## Be ready for interview questions

- Why webhook? Sender name/avatar per message without one Discord bot identity.
- Why SQLite? Durable JID↔thread mapping and Discord message↔WhatsApp message mapping survive restarts.
- Why channels and single workers? Message order and safe echo-ID registration.
- How avoid duplicate/lost sends? Pre-generated IDs, echo set, DB ledger, oneshot acknowledgements.
- What is main risk? Unofficial WhatsApp linked-device library can break or get number banned.
- What is out of scope? Edit/delete/reaction sync, multi-user access, official Cloud API.
