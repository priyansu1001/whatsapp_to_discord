# WhatsApp ↔ Discord Bridge

Personal bridge that mirrors your WhatsApp chats (DMs and groups) into a private
Discord channel — one thread per chat — and lets you reply from Discord back to
WhatsApp.

It is a single Rust binary that runs in a terminal. Your WhatsApp account is
linked as a companion device (QR code, like WhatsApp Web), and a Discord bot plus
a channel webhook do the mirroring. No Discord client plugin is needed: Sunbird
(Phoenix), Equicord and vanilla Discord all see the same server-side threads.

> **Unofficial WhatsApp client — ban risk.** This uses `whatsapp-rust 0.9.0`, an
> unofficial implementation of the WhatsApp Web multi-device protocol. It is not
> affiliated with or endorsed by WhatsApp/Meta. Linked-device automation can
> violate WhatsApp's Terms of Service, and your phone number **can be banned**.
> Use it only with your own personal number, at your own risk. Keep usage
> human-like (no bulk sending, no spam).

---

## What it does

**WhatsApp → Discord**

- Every incoming WhatsApp DM and group message is posted into a Discord thread
  named after the chat (group subject or contact push name, falling back to
  `+<phone>`), inside `DISCORD_CHANNEL_ID`.
- Messages appear through a channel webhook under the sender's name and profile
  picture, so each person is visually distinct. Messages you send from your phone
  appear as `You (WhatsApp)`.
- Replies on WhatsApp are shown with a quote line:
  `> ↪ **Sender:** quoted text` followed by the message body.
- Text longer than 1900 characters is split across multiple messages. Attachments
  go on the first chunk.
- Media is attached to the Discord message: images, videos, audio/voice notes
  (`.ogg`), documents (original filename) and stickers (as `.webp`). Captions
  become the message content.
- HD photos and videos from WhatsApp arrive as a standard-quality copy plus an
  HD copy. The bridge posts the standard copy first, then uploads the HD copy
  at full quality and deletes the standard post after HD succeeds. If HD
  download or upload fails, the standard post stays.
- Shared locations are posted as text: `**Location**`, optional name, address
  and comment, then a Google Maps link. Live locations post a one-time snapshot
  titled `**Live location**` with optional caption and map link. Missing or
  invalid coordinates fall back to `[location]`.
- Contact cards are posted as text: `**Contact**` (or `**Contacts**` for
  multiple contacts), the vCard `FN` name or display name, and phone numbers
  from vCard `TEL` lines. Unusable contacts fall back to `[contact card]`.
- Placeholders are posted for things the bridge does not download:
  `[media too large: …]`, `[media unavailable]`, `[poll]`.
- Mentions in WhatsApp text (`@everyone`, `@here`, `<@…>`, `<@&…>`) are broken
  with zero-width spaces so mirrored messages can never ping anyone; webhook
  `allowed_mentions` is disabled as well.
- Archived threads are unarchived automatically, deleted threads are recreated on
  the next message, and weak names (e.g. `WhatsApp chat` or `+number`) are
  upgraded when a real name is learned.

**Discord → WhatsApp**

- Only `OWNER_DISCORD_ID` can send. Messages from bots and webhooks are ignored.
- Default mode (`ANY_MESSAGE_IN_THREAD=false`): use Discord's **Reply** on a
  bridged message in its thread. The reply is sent to the matching WhatsApp chat
  as a real WhatsApp quoted reply to the original message.
- With `ANY_MESSAGE_IN_THREAD=true`, any plain message you post in a bridged
  thread is also sent to that chat (unquoted).
- Discord replies can include text and attachments: images ≤ 5 MiB are sent as
  WhatsApp images, videos and audio ≤ 16 MiB as native video/audio; anything
  larger (or other file types) is sent as a raw document. Files up to
  `MAX_UPLOAD_MB` (default 8 MiB; `.env.example` sets 100) are accepted;
  over-cap files fail with a short explanation.
- Discord custom emoji (`<:name:id>` and `<a:name:id>`) are downloaded from
  Discord's CDN as PNG and sent as real WhatsApp images (`image/png`), not raw
  markup. No bridge-side resizing is applied. Animated custom emoji arrive as
  static PNG because WhatsApp does not display `image/gif` images. Emoji-only
  messages send images with no text; text plus emoji uses the cleaned text as
  the caption on the first image. Failed downloads fall back to `:name:` text.
  Up to 20 custom emoji occurrences per message are fetched; duplicates are
  kept.
- Direct Discord CDN image/GIF links in message text
  (`https://cdn.discordapp.com/attachments/...` or
  `https://media.discordapp.net/attachments/...`, up to 4 per message) are
  downloaded at original size, sent as attachments, and removed from the
  caption. If download fails, the link stays as text.
- Normal Discord GIF/image attachments and CDN links keep their original bytes.
- Discord PNG stickers are downloaded from Discord's CDN and sent as WhatsApp
  images. Animated (APNG/GIF) and Lottie stickers are not bridged yet.
- The bridge reacts ⏳ while sending, then ✅ on success or ❌ plus a short reply
  with the error on failure.
- Echoes of bridge-sent WhatsApp messages are suppressed, so a Discord reply
  appears on WhatsApp once and never bounces back into the thread as a duplicate.
- Messages sent from your phone appear in the thread once.

**Not bridged (by design):** message edits/deletes/reactions, polls (placeholder
only), live location updates, calls, WhatsApp statuses,
newsletters, broadcast lists, group membership/system events, animated
(APNG/GIF) and Lottie Discord stickers, and embed-only content such as
Discord's GIF-picker embed (normal GIF attachments and direct Discord CDN image
links are bridged). Multi-user setups are not supported.

---

## Requirements

- Windows 10/11 (also builds on macOS/Linux); a terminal with UTF-8 and a
  monospace font (Windows Terminal recommended for the pairing QR code).
- Rust **1.95 or newer** (`whatsapp-rust 0.9.0` requires it). Edition 2024.
- A Discord server where you can create a private text channel and invite a bot.
- Your phone with WhatsApp installed and internet access during pairing.

The pinned dependency is `whatsapp-rust = "=0.9.0"`; `serenity 0.12` (Discord),
`rusqlite` (bundled SQLite) and `reqwest` (rustls) are used for the bridge.

---

## Discord setup (one-time)

1. Go to the [Discord Developer Portal](https://discord.com/developers/applications)
   → **New Application** → name it (e.g. `WhatsApp Bridge`).
2. Open **Bot**:
   - Click **Reset Token** and copy it → `DISCORD_TOKEN`.
   - Under **Privileged Gateway Intents**, enable **Message Content Intent**.
     (Required: without it the bot cannot read your replies.)
3. Invite the bot to your server. In **OAuth2 → URL Generator**, select scopes
   `bot` (optionally `applications.commands`) and these permissions:

   - View Channels
   - Send Messages
   - Send Messages in Threads
   - Create Public Threads
   - Manage Threads
   - Manage Webhooks
   - Attach Files
   - Embed Links
   - Read Message History
   - Add Reactions

   Open the generated URL, pick your server, and authorize. (Giving the bot
   `Administrator` in your private server also works, but the list above is the
   least privilege it needs.)
4. Create a private text channel, e.g. `#whatsapp`. Make sure the bot (or its
   role) can see it and has the permissions above **on this channel**. This is
   where all WhatsApp chats will be mirrored as threads.
5. Copy the channel ID (Discord → User Settings → Advanced → Developer Mode,
   then right-click the channel → **Copy Channel ID**) → `DISCORD_CHANNEL_ID`.
6. Copy your own Discord user ID (right-click your avatar → **Copy User ID**) →
   `OWNER_DISCORD_ID`. Only this user can send WhatsApp messages through the
   bridge.

Tip: keep this channel private; anyone who can read it can read your mirrored
WhatsApp messages.

---

## Configuration

Copy `.env.example` to `.env` in the project root and fill in the values:

```powershell
Copy-Item .env.example .env
```

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `DISCORD_TOKEN` | yes | — | Bot token from the Developer Portal. Keep secret. |
| `DISCORD_CHANNEL_ID` | yes | — | Numeric ID of the private `#whatsapp` text channel. |
| `OWNER_DISCORD_ID` | yes | — | Numeric ID of the only Discord user allowed to send to WhatsApp. |
| `WHATSAPP_DB_PATH` | no | `data/whatsapp.db` | WhatsApp linked-device session store (owned by `whatsapp-rust`). |
| `BRIDGE_DB_PATH` | no | `data/bridge.db` | Bridge mapping DB: chats ↔ threads, Discord ↔ WhatsApp message IDs, quote contexts. |
| `ANY_MESSAGE_IN_THREAD` | no | `false` | `false`: only Discord replies to bridged messages are sent. `true`: every message you post in a bridged thread is sent. |
| `MAX_UPLOAD_MB` | no | `8` | Max attachment/media size in MiB, applied in both directions (WhatsApp media mirrored to Discord; Discord attachments, CDN image links and custom emoji sent to WhatsApp). Whole number ≥ 1. `.env.example` sets `100`. |
| `RUST_LOG` | no | `info` | Log verbosity: `error`, `warn`, `info`, `debug`, `trace`. |

`.env`, `data/`, and `target/` are gitignored. `data/whatsapp.db` holds your
WhatsApp session keys and `data/bridge.db` holds your chat/message mappings —
treat both as private, and never commit `.env`.

---

## Build and run

From the project root (relative `data/...` paths in `.env` resolve from here):

```powershell
cargo run --release
```

The first build takes a while (the WhatsApp crypto/TLS stack is large). To build
without running:

```powershell
cargo build --release
.\target\release\wa-discord-bridge.exe
```

On startup the bridge:

1. Loads `.env` and validates required values (missing values give a clear
   error).
2. Validates `DISCORD_TOKEN` with Discord and connects the gateway. The log
   shows the bot name, the bridge channel, a permission check, and webhook
   readiness (`Webhook OK`).
3. Starts the WhatsApp bot. **First run only:** a QR code is printed in the
   terminal. On your phone open **WhatsApp → Settings → Linked Devices → Link a
   Device**, scan it, and wait for the `WhatsApp connected as …` log line.
4. Mirrors new messages in both directions. Session state is stored in
   `data/whatsapp.db`, so later runs reconnect without scanning a QR code.
5. Stops cleanly on `Ctrl+C` (flushes the WhatsApp session, shuts down Discord).

If the bot is not online or a webhook cannot be set up, the logs explain what is
wrong; see Troubleshooting.

### First run checklist

- Config loads and the Discord token validates.
- Log shows `Discord connected as …` and `Channel permissions OK`.
- Log shows `Webhook OK: 'WhatsApp Bridge' …`.
- QR scan (first run) → `WhatsApp connected as …`.
- Have someone send you a WhatsApp DM (or send one from your phone): a new thread
  appears in `#whatsapp`.
- In Discord, right-click a mirrored message in that thread → **Reply**, type a
  reply, send. The message arrives on WhatsApp as a quoted reply, WhatsApp shows
  it once, and the Discord message gets ✅.
- Archived thread: archive it, then send another WhatsApp message in that chat;
  it unarchives and the new message appears.
- Deleted thread: delete the thread, then send a new WhatsApp message; it is
  recreated and mapped automatically.
- Media: send an image/document both ways; send a file above the limits and
  confirm you get a placeholder or ❌ note.

---

## How it works

```
WhatsApp phone ⇄ whatsapp-rust linked device
                      │ on_message          ▲ send
                      ▼                     │
             WA → Discord worker     WA send worker (single consumer)
                      │                     ▲
                      ▼                     │
        Discord webhook → thread       Discord gateway (serenity)
        (one thread per chat)  ◄── reply / attachment / reactions
```

- **WA → Discord worker**: single consumer of the WhatsApp event channel, so
  posts stay in order. It ensures the chat has a thread, downloads media, renders
  text/quotes, and posts through one channel webhook per sender.
- **Discord gateway handler**: accepts a message only if it is from
  `OWNER_DISCORD_ID`, not from a bot/webhook, in a server thread mapped in
  `chats`, and either a reply to a bridged message or (with
  `ANY_MESSAGE_IN_THREAD=true`) any message in the thread.
- **WA send worker**: single consumer that uploads attachments, pre-generates
  WhatsApp message IDs, registers them for echo suppression, and sends through
  `whatsapp-rust`. Echoes of those IDs are ignored when WhatsApp reports them as
  `from_me`.
- **State** (`data/bridge.db`, SQLite WAL): `chats` maps WhatsApp JID ↔ Discord
  thread; `messages` maps Discord message ID ↔ WhatsApp message ID, direction
  (`in`/`out`/`self`), and a serialized WhatsApp `ContextInfo` used to quote the
  original message when you reply. Profile-picture URLs and quoted-sender names
  are cached in memory.

### Rendering details

- **Thread name**: group subject or contact push name; sanitized (control chars
  stripped, whitespace collapsed, max 100 chars); fallback `WhatsApp chat`.
  Threads are renamed when a better name is learned.
- **Webhook name**: sender name (group: participant push name; DM: contact name;
  self: `You (WhatsApp)`), max 80 chars, fallback `WhatsApp`.
  - **Deviation from the original design note:** Discord rejects webhook
    usernames containing `discord` or `clyde` (case-insensitive, anywhere in the
    string). Instead of appending `(WhatsApp)` to those, the bridge inserts a
    zero-width space inside the word; it looks identical in Discord. Plain
    `everyone`/`here` still get a ` (WhatsApp)` suffix to avoid mention-like
    names.
- **Quote line**: `> ↪ **Sender:** excerpt` (sender ≤ 48 chars, excerpt ≤ 120
  chars, single line). On WhatsApp this is a real quoted reply, not a text
  prefix — the original message ID and quote context are stored in `messages`.
- **Media limits (WhatsApp → Discord)**: `MAX_UPLOAD_MB` (default 8 MiB). Over
  the limit → text + `[media too large: <kind>, <size>]`; download failure →
  `[media unavailable]`. Discord's own server upload limit still applies.
- **Locations and contacts**: static and live locations render a Google Maps
  search link from latitude/longitude; live locations are snapshots only, with
  no later update tracking. Contact cards parse vCard `FN` and `TEL` fields
  (including folded lines), falling back to the message display name.
- **Media limits (Discord → WhatsApp)**: `MAX_UPLOAD_MB` (default 8 MiB) caps
  all downloads. Within it, images ≤ 5 MiB go as WhatsApp images, video/audio
  ≤ 16 MiB as video/audio, and everything else (including larger files) as a
  raw document. Files over `MAX_UPLOAD_MB` are rejected with a ❌ note.
- **HD replacement**: a WhatsApp HD image/video child message is detected by its
  `messageAssociation` (`HD_IMAGE_DUAL_UPLOAD`, `HD_VIDEO_DUAL_UPLOAD`,
  `HEVC_VIDEO_DUAL_UPLOAD`) and `parentMessageKey`. After the HD post succeeds,
  the earlier standard-quality Discord post is deleted (the standard post is
  kept if HD fails).
- **Discord emoji and CDN links**: custom emoji tags (including animated) are
  parsed before sending and fetched as `.png` from
  `cdn.discordapp.com/emojis/<id>` without a size query; animated emoji are sent
  as static PNG because WhatsApp does not display `image/gif` images. Eligible
  Discord CDN image links in content are fetched only from the two allowlisted
  HTTPS hosts under `/attachments/` with an image extension; redirects are
  disabled.
  Attachments are downloaded in order: normal Discord attachments, fetched CDN
  links, then custom emoji images. The caption goes on the first attachment.

### Using it from Discord (Sunbird, Equicord, vanilla)

Nothing to install on the client. Use normal Discord threads and Reply:

- Reply to a mirrored WhatsApp message (or any message in the thread, with
  `ANY_MESSAGE_IN_THREAD=true`) and type your WhatsApp reply; attach files if
  you want.
- A message you type in a thread **without** using Reply is ignored by default
  (`ANY_MESSAGE_IN_THREAD=false`). This prevents accidental sends.
- Reactions on the *original mirrored message* are just your own Discord
  reactions; the bridge never forwards reactions to WhatsApp.
- Reactions ⏳/✅/❌ from the bridge appear on your Discord reply message.

If a specific Discord client shows a thread or webhook rendering oddity, check
the same thread in vanilla Discord or Equicord first — the bridge is server-side
bot + webhook, so all clients see the same data. Phoenix/Sunbird-specific display
bugs are client bugs.

---

## Troubleshooting

**`missing required configuration: DISCORD_TOKEN, …`**
No `.env` or empty required values. Copy `.env.example` to `.env` and fill in
`DISCORD_TOKEN`, `DISCORD_CHANNEL_ID`, `OWNER_DISCORD_ID`. Run from the project
root so `.env` is found.

**Bot never comes online / `building Discord client` or token error**
Check `DISCORD_TOKEN` (reset it in the Developer Portal if unsure), and make sure
the bot was invited to your server. If startup stops before the QR code, the
Discord token was rejected first.

**Bot online, but log says it could not access the channel / missing permissions**
Check `DISCORD_CHANNEL_ID` is the numeric ID of the private `#whatsapp` **text**
channel. Give the bot (or its role) access to that channel and the permissions
listed in Discord setup. The log lists the missing permission names.
`MANAGE_WEBHOOKS` is required to create/reuse the `WhatsApp Bridge` webhook.

**`Webhook setup failed`**
The bot needs `MANAGE_WEBHOOKS` in the bridge channel (and channel visibility).
If the webhook is deleted later, the bridge recreates it automatically on the
next message (Discord error 10015).

**No QR code shown / QR looks broken or invisible**
The QR code is printed with Unicode half-block characters in an inverted palette
for dark terminals.
- Use Windows Terminal and a monospace font; maximize or zoom out (`Ctrl+-`) if
  the code wraps.
- Make the terminal background dark (the modules are light blocks on dark).
- If rendering still fails, the raw pairing code is printed after
  `Raw pairing code:`; the log also reports render errors.
- A QR code expires quickly (about 20–60 s); a new one is printed automatically.
  Keep your phone unlocked and online while scanning.
- Make sure the console is UTF-8 capable (Windows Terminal is). Avoid legacy
  `cmd.exe` with a non-UTF-8 code page.

**QR scanned, then `WhatsApp logged out`**
The linked-device session became invalid (unlinked from the phone, removed from
Linked Devices, or rejected by WhatsApp). Stop the bridge, delete
`data/whatsapp.db*` (and `-wal`/`-shm` files) to discard the old session, restart
and scan the new QR code. Logging out from the phone's Linked Devices list
always invalidates the bridge until re-paired.

**WhatsApp reconnects without a QR on restart**
Expected. The session is stored in `data/whatsapp.db`. Only delete it to re-pair
or start fresh.

**Messages not appearing in Discord**
- Set `RUST_LOG=debug` and check the log for the incoming message.
- WhatsApp statuses, newsletters, broadcast lists, group system messages,
  reactions, edits/deletes, and empty/unsupported messages are skipped by design.
- Check the thread name and the bridge channel; group subjects are looked up over
  the network and can fall back to `WhatsApp chat` until available.
- For oversized or unavailable media, the message still appears with a
  placeholder; check for download warnings.

**My Discord reply is ignored**
The bridge only forwards a message when all are true:
- author is `OWNER_DISCORD_ID` (not a bot/webhook);
- the message is in a thread stored in `chats` (i.e. created by the bridge);
- you used **Reply** on a bridged message, or `ANY_MESSAGE_IN_THREAD=true` and
  you posted a normal message in the thread;
- if you used Reply, the referenced Discord message is one the bridge posted
  (mapping exists in `data/bridge.db`). Replying to another bot message or a
  message from before the bridge was installed is ignored by default.

**Reaction is ❌ and a short note is posted**
That Discord reply could not be sent to WhatsApp. Common causes:
- attachment over `MAX_UPLOAD_MB` (default 8 MiB); images over 5 MiB and
  video/audio over 16 MiB are still sent as documents while within the cap;
- attachment download failed (expired/inaccessible CDN URL, network error);
- the message has only text-less content such as an unsupported (APNG/GIF/Lottie)
  Discord sticker;
- WhatsApp send/upload failed (network or session issue; see logs).
The ❌ note quotes the reason. Fix and reply again — nothing was sent to
WhatsApp for the failed attempt.

**Reaction stays ⏳ or ✅ but no WhatsApp message appears / duplicates**
Check `RUST_LOG=debug` and the phone for connectivity. Outbound message IDs are
registered for echo suppression before sending; echoes are ignored for up to
10 minutes and via the `messages` DB table across restarts. If `data/bridge.db`
was deleted while a send was in flight, an echo could appear as `You (WhatsApp)`;
this is not a duplicate send, just the mirror of the phone-side message.

**Thread renamed or duplicate threads**
Threads are stored per WhatsApp chat JID in `data/bridge.db`. Group subjects may
change or arrive later, which renames the thread. If you delete
`data/bridge.db`, existing threads are forgotten and new ones are created (the old
threads remain in Discord until you delete them). If a thread is deleted in
Discord, the next message recreates it automatically.

**Media too large placeholders**
`MAX_UPLOAD_MB` (default 8; `.env.example` sets 100) is the single cap both ways. WhatsApp → Discord
still needs your Discord server's upload limit to allow the file (boosted
servers allow more; unboosted servers are lower). Discord → WhatsApp routing
limits (5 MiB image, 16 MiB video/audio) only choose native media versus raw
document; the actual limit is `MAX_UPLOAD_MB`.

**Windows: `cargo` works but `cargo clippy` complains about rustc 1.86 / MSRV**
The project needs Rust 1.95+. Make sure the `cargo`/`rustc` on PATH is the new
toolchain (as used for `cargo run`), not an older rustup shim.

**Access denied / cannot create files under `data/`**
Run from a writable project directory. The bridge creates `data/` and the SQLite
files on first run; make sure no other process locks `data/whatsapp.db`.

---

## Risks and limitations

- **Account ban risk**: unofficial WhatsApp linked device (see top). Use a
  personal number only. No bulk or automated messaging; replies are only those
  you type in Discord.
- **Session privacy**: `data/whatsapp.db` contains device credentials; anyone
  with that file and `.env` may be able to act as the linked session or Discord
  bot. Protect your PC and backups; `.env`, `data/`, `target/` are gitignored.
- **Unofficial API drift**: `whatsapp-rust` is pinned to `=0.9.0` because its
  API changes before 1.0. That version is verified against the source during
  development; if WhatsApp protocol changes break it, upgrade deliberately.
- **No message history import/backfill**: the bridge mirrors messages it observes
  while running. Messages from before installation are not fetched retroactively;
  recently offloaded messages may arrive after linking per WhatsApp's sync.
- **No edits/deletes/reactions/polls sync**; media download/send failures become
  placeholders or ❌ notes as described. Discord embed-only media (such as GIF
  picker embeds) is not bridged yet.
- **Memory**: attachments are buffered in memory while bridging, so a file near
  `MAX_UPLOAD_MB` can use several times its size in RAM during download/upload.
- **Single owner, single bridge channel**: designed for one person and one
  Discord server channel. It is not multi-tenant and has no slash commands or
  auto-start service.
- **Discord client differences**: bot + webhook are server-side, so Sunbird,
  Equicord and vanilla see the same threads; only Discord's own display of
  webhooks/threads may differ by client/version.

---

## Development

```powershell
cargo build       # debug build
cargo test        # unit tests (formatting, rendering, state DB, attachment rules)
cargo run --release
```

Layout:

```
src/
  main.rs           init, task wiring, graceful shutdown
  config.rs         .env loading and validation
  state.rs          bridge.db schema, caches, echo dedupe
  format.rs         name sanitizing, chunking, quote lines, mention escaping, filenames, emoji/CDN parsing
  whatsapp.rs       WhatsApp bot, QR pairing, inbound normalize, send worker
  discord/
    mod.rs          serenity client, EventHandler, permission checks, webhook ensure
    bridge.rs       WA → Discord: threads, rendering, media, webhook posting
    replies.rs      Discord → WA: owner replies, attachments, ⏳/✅/❌
data/               runtime SQLite DBs (gitignored)
```

The full design document is in `whatsapp-discord-bridge-rust.md`.
