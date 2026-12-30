# whatsapp-rust Guide

`whatsapp-rust` is an unofficial Rust client for WhatsApp Web's linked-device protocol. It is not the official WhatsApp API. It does not wrap Chrome. Our bridge uses it to act like another WhatsApp Web session linked to your phone.

## What the Library Does

The library handles the protocol work:

- Pairing by QR and storing the linked-device session.
- Opening the encrypted WebSocket connection to WhatsApp.
- Encoding and decoding WhatsApp binary nodes and protobuf messages.
- Signal end-to-end encryption and decryption.
- Group sender keys, receipts, retries, media upload/download, and app-state sync.
- Exposing decrypted messages and call events as typed Rust events.

The crate bundles several layers:

- `whatsapp-rust`: high-level SDK, `Bot`, runtime, transport, storage, media and client API.
- `wacore`: protocol state, crypto, session handling, event bus and storage traits.
- `wacore-binary`: WhatsApp binary node format.
- `waproto`: generated WhatsApp protobuf types such as `wa::Message`.
- Storage, transport and HTTP adapters: the default build uses SQLite, Tokio WebSocket, ureq HTTP and ring crypto.

The exact pin `whatsapp-rust = "=0.9.0"` in `Cargo.toml` prevents an accidental version change during builds.

## How the Connection Works

On first run, `spawn_bot()` in `src/whatsapp.rs` opens `data/whatsapp.db` with `SqliteStore`. The library sees no saved session, requests a pairing QR, and prints it to the terminal. Scanning it makes the bridge another linked device.

Later runs reuse the saved session without a QR. The library connects over WebSocket and performs the WhatsApp Noise handshake. After that, frames are encrypted at the transport layer. Inside those frames are binary nodes like messages, receipts, presence and call signaling.

Message contents use WhatsApp protobuf payloads protected by Signal encryption. The library decrypts them and emits events. Our `.on_message(...)` callback receives a `MessageContext` containing message metadata, the decrypted `wa::Message`, and the client.

Our `handle_incoming()` then filters statuses, newsletters, edits and own echoes. It forwards useful messages as `WaInbound` over an `mpsc` channel to the Discord worker. `run_wa_to_discord()` creates or finds the thread and posts through the Discord webhook.

## How Sending Works

Discord replies become `WaOutbound` values. `run_send_worker()` passes them to `send_outbound()`.

Text messages use `wa::Message::text(...)` or `wa::Message::text_with_context(...)`. Media goes through `client.upload(...)`: the library encrypts and uploads the bytes to WhatsApp's media service, then returns the CDN metadata. Helpers such as `image_message(...)` and `document_message(...)` build the WhatsApp protobuf with that metadata and the caption.

The bridge pre-generates each WhatsApp message ID before sending. It stores that ID for echo suppression. When WhatsApp later sends the message back to this linked device, `handle_incoming()` recognises and drops the echo.

Incoming media works in reverse. The bridge calls `client.download(...)`, which downloads and decrypts the media, then posts the bytes to Discord.

## Two Databases

- `data/whatsapp.db` belongs to the library. It holds the linked-device session, keys and crypto state. Deleting it forces a new QR pairing.
- `data/bridge.db` belongs to the bridge. It stores chat/thread mappings, message mappings and dedupe data.

## Calls and Limits

Call signaling is part of the protocol. The default build receives incoming, missed and ended-elsewhere call events without the optional `voip` feature. Without `voip`, the bridge cannot carry call audio or video. It can only observe and notify.

The library is unofficial. Usage carries Meta ToS and account-ban risk. Its own support matrix also marks Windows and macOS as unqualified, even though this Windows build runs.
