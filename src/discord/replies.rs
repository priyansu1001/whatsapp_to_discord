//! Discord -> WhatsApp: the owner's messages in mapped threads are downloaded,
//! forwarded through the WhatsApp send worker and acknowledged with reactions.

use std::sync::Arc;
use std::time::Duration;

use serenity::all::{Attachment, Http, Message, ReactionType};
use tokio::sync::{mpsc, oneshot};
use whatsapp_rust::prelude::{Jid, wa};
use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;

use crate::format;
use crate::state::BridgeState;
use crate::whatsapp::{OutAttachment, OutAttachmentKind, WaOutbound};

const THINKING: &str = "⏳";
const DONE: &str = "✅";
const FAILED: &str = "❌";

/// WhatsApp media size limits when uploading media that came from Discord.
const IMAGE_LIMIT: u64 = 5 * 1024 * 1024;
const AUDIO_VIDEO_LIMIT: u64 = 16 * 1024 * 1024;
const DOCUMENT_LIMIT: u64 = 100 * 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

struct ReplyTarget {
    chat_jid: Jid,
    chat_jid_str: String,
    quote: Option<wa::ContextInfo>,
}

fn decode_quote(blob: Option<&[u8]>) -> Option<wa::ContextInfo> {
    let blob = blob?;
    match wa::ContextInfo::decode_from_slice(blob) {
        Ok(ctx) => Some(ctx),
        Err(e) => {
            log::warn!(
                "failed to decode stored quote context ({} bytes): {e}; sending without quote",
                blob.len()
            );
            None
        }
    }
}

/// Work out which WhatsApp chat a Discord message should go to and which
/// WhatsApp message (if any) it quotes.
fn resolve_target(state: &BridgeState, msg: &Message) -> Option<ReplyTarget> {
    let referenced = msg.message_reference.as_ref().and_then(|r| r.message_id);

    if let Some(ref_id) = referenced {
        if let Some(row) = state.get_message(&ref_id.to_string()) {
            match row.chat_jid.parse::<Jid>() {
                Ok(chat_jid) => {
                    let quote = decode_quote(row.quote_blob.as_deref());
                    return Some(ReplyTarget {
                        chat_jid,
                        chat_jid_str: row.chat_jid,
                        quote,
                    });
                }
                Err(e) => {
                    log::warn!(
                        "stored chat_jid {:?} is not a valid WhatsApp JID: {e}",
                        row.chat_jid
                    );
                    return None;
                }
            }
        }
        log::debug!(
            "Discord reply references message {ref_id}, which is not a bridged WhatsApp message"
        );
        if !state.cfg.any_message_in_thread {
            return None;
        }
    }

    // Plain thread message (or reply to an unbridged message when
    // ANY_MESSAGE_IN_THREAD=true): send unquoted to the thread's chat.
    let row = state.get_chat_by_thread(msg.channel_id.get())?;
    let chat_jid = row.jid.parse::<Jid>().ok()?;
    Some(ReplyTarget {
        chat_jid,
        chat_jid_str: row.jid,
        quote: None,
    })
}

fn guess_mime_from_filename(filename: &str) -> Option<&'static str> {
    let ext = filename.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "heic" => "image/heic",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "3gp" => "video/3gpp",
        "ogg" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "amr" => "audio/amr",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        _ => return None,
    })
}

/// MIME type of a Discord attachment: declared type, else guessed from the
/// filename, else `application/octet-stream`.
fn attachment_mime(att: &Attachment) -> String {
    let declared = att
        .content_type
        .as_deref()
        .map(|s| s.split(';').next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty());
    match declared {
        Some(m) => m.to_string(),
        None => guess_mime_from_filename(&att.filename)
            .unwrap_or("application/octet-stream")
            .to_string(),
    }
}

/// Choose the WhatsApp message type for an attachment.
///
/// Images up to 5 MiB, video/audio up to 16 MiB go out as their native media
/// type; anything else (or anything larger) goes out as a document up to
/// 100 MiB. Documents above 100 MiB are rejected before sending.
fn choose_kind(mime: &str, size: u64) -> OutAttachmentKind {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") && size <= IMAGE_LIMIT {
        OutAttachmentKind::Image
    } else if lower.starts_with("video/") && size <= AUDIO_VIDEO_LIMIT {
        OutAttachmentKind::Video
    } else if lower.starts_with("audio/") && size <= AUDIO_VIDEO_LIMIT {
        OutAttachmentKind::Audio
    } else {
        OutAttachmentKind::Document
    }
}

fn too_large_message(name: &str, size: Option<u64>) -> String {
    let limit = format::human_size(DOCUMENT_LIMIT);
    match size {
        Some(s) => format!(
            "attachment too large: {name} ({}); limit {limit}",
            format::human_size(s)
        ),
        None => format!("attachment too large: {name} (exceeds {limit})"),
    }
}

/// Stream a Discord attachment into memory, enforcing the 100 MiB hard cap
/// even if the declared size is missing or wrong.
async fn download_attachment(http: &reqwest::Client, att: &Attachment) -> Result<Vec<u8>, String> {
    let name = att.filename.as_str();
    let declared = att.size as u64;
    if declared > DOCUMENT_LIMIT {
        return Err(too_large_message(name, Some(declared)));
    }

    let mut resp = http
        .get(&att.url)
        .send()
        .await
        .map_err(|e| format!("failed to download {name}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "failed to download {name}: HTTP {}",
            resp.status().as_u16()
        ));
    }
    if let Some(len) = resp.content_length() {
        if len > DOCUMENT_LIMIT {
            return Err(too_large_message(name, Some(len)));
        }
    }

    let mut data: Vec<u8> = Vec::with_capacity(declared.min(8 * 1024 * 1024) as usize);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed to download {name}: {e}"))?
    {
        if data.len() as u64 + chunk.len() as u64 > DOCUMENT_LIMIT {
            return Err(too_large_message(name, None));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

async fn react(http: &Http, msg: &Message, emoji: &str) {
    if let Err(e) = msg
        .react(http, ReactionType::Unicode(emoji.to_string()))
        .await
    {
        log::debug!(
            "could not add {emoji} reaction to Discord message {}: {e}",
            msg.id
        );
    }
}

async fn unreact(http: &Http, msg: &Message, emoji: &str) {
    if let Err(e) = msg
        .delete_reaction(http, None, ReactionType::Unicode(emoji.to_string()))
        .await
    {
        log::debug!(
            "could not remove {emoji} reaction from Discord message {}: {e}",
            msg.id
        );
    }
}

/// Failure path: swap ⏳ for ❌ and post a short, mention-safe note.
async fn fail(http: &Http, msg: &Message, note: &str) {
    unreact(http, msg, THINKING).await;
    react(http, msg, FAILED).await;

    let cleaned = format::single_line(note);
    let short = format::escape_mentions(format::truncate_chars(&cleaned, 300));
    let content = format!("{FAILED} WhatsApp send failed: {short}");
    if let Err(e) = msg.reply(http, content).await {
        log::warn!(
            "could not post failure note for Discord message {}: {e}",
            msg.id
        );
    }
}

/// Handle one owner message that passed the gateway filter.
pub async fn handle_owner_message(
    state: Arc<BridgeState>,
    http: Arc<Http>,
    wa_out_tx: mpsc::Sender<WaOutbound>,
    msg: Message,
) -> anyhow::Result<()> {
    // Defence in depth: DiscordHandler::message applies the same gate.
    if msg.author.id != state.cfg.owner_discord_id || msg.author.bot || msg.webhook_id.is_some() {
        return Ok(());
    }

    let Some(target) = resolve_target(&state, &msg) else {
        log::debug!(
            "ignoring Discord message {} in channel {}: no bridged WhatsApp target",
            msg.id,
            msg.channel_id
        );
        return Ok(());
    };

    // Mark the message as in progress; reaction failures are never fatal.
    react(http.as_ref(), &msg, THINKING).await;

    let text = {
        let t = msg.content.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };

    if text.is_none() && msg.attachments.is_empty() {
        let note = "message has no text or attachments (stickers are not bridged)";
        log::info!(
            "Discord -> WhatsApp [{}] rejected Discord message {}: {note}",
            target.chat_jid_str,
            msg.id
        );
        fail(http.as_ref(), &msg, note).await;
        return Ok(());
    }

    // Download and validate every attachment before sending anything, so a
    // rejected attachment never leaves a half-sent WhatsApp message behind.
    let mut attachments = Vec::with_capacity(msg.attachments.len());
    if !msg.attachments.is_empty() {
        let client = match reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(DOWNLOAD_TIMEOUT)
            .user_agent(concat!(
                "whatsapp-discord-bridge/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                let note = format!("could not create HTTP client: {e}");
                log::warn!("Discord -> WhatsApp [{}]: {note}", target.chat_jid_str);
                fail(http.as_ref(), &msg, &note).await;
                return Ok(());
            }
        };

        for att in &msg.attachments {
            let data = match download_attachment(&client, att).await {
                Ok(d) => d,
                Err(note) => {
                    log::warn!(
                        "Discord -> WhatsApp [{}] rejected attachment of Discord message {}: {note}",
                        target.chat_jid_str,
                        msg.id
                    );
                    fail(http.as_ref(), &msg, &note).await;
                    return Ok(());
                }
            };
            if data.is_empty() {
                let note = format!(
                    "attachment '{}' is empty",
                    format::sanitize_filename(&att.filename, "attachment")
                );
                log::warn!(
                    "Discord -> WhatsApp [{}] rejected Discord message {}: {note}",
                    target.chat_jid_str,
                    msg.id
                );
                fail(http.as_ref(), &msg, &note).await;
                return Ok(());
            }

            let mime = attachment_mime(att);
            let size = data.len() as u64;
            let kind = choose_kind(&mime, size);
            let fallback = format!("attachment.{}", format::ext_from_mime(Some(&mime), "bin"));
            let filename =
                format::clamp_filename(&format::sanitize_filename(&att.filename, &fallback), 120);
            log::debug!(
                "Discord attachment {} ({}, {} bytes) -> {:?}",
                att.filename,
                mime,
                size,
                kind
            );
            attachments.push(OutAttachment {
                kind,
                filename,
                mimetype: Some(mime),
                data,
            });
        }
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    let outbound = WaOutbound {
        chat_jid: target.chat_jid.clone(),
        text,
        attachments,
        quote: target.quote,
        reply_tx,
    };
    if wa_out_tx.send(outbound).await.is_err() {
        let note = "WhatsApp send worker is not running";
        log::warn!("Discord -> WhatsApp [{}]: {note}", target.chat_jid_str);
        fail(http.as_ref(), &msg, note).await;
        return Ok(());
    }

    let result = match reply_rx.await {
        Ok(res) => res,
        Err(_) => Err("WhatsApp send worker dropped the request".to_string()),
    };

    match result {
        Ok(sent) => {
            // Record the outbound mapping before showing ✅ so that a reply to
            // this Discord message always finds its WhatsApp quote context.
            if let Err(e) = state.record_message(
                &msg.id.to_string(),
                &sent.wa_message_id,
                &target.chat_jid_str,
                "out",
                sent.quote_blob.as_deref(),
            ) {
                log::warn!(
                    "failed to record outbound mapping Discord {} -> WhatsApp {}: {e:#}",
                    msg.id,
                    sent.wa_message_id
                );
            }
            unreact(http.as_ref(), &msg, THINKING).await;
            react(http.as_ref(), &msg, DONE).await;
            log::info!(
                "Discord -> WhatsApp [{}] sent {} (Discord message {}, {} attachment(s))",
                target.chat_jid_str,
                sent.wa_message_id,
                msg.id,
                msg.attachments.len()
            );
            Ok(())
        }
        Err(note) => {
            log::warn!(
                "Discord -> WhatsApp [{}] failed for Discord message {}: {note}",
                target.chat_jid_str,
                msg.id
            );
            fail(http.as_ref(), &msg, &note).await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn attachment_kind_boundaries() {
        assert_eq!(choose_kind("image/jpeg", 5 * MIB), OutAttachmentKind::Image);
        assert_eq!(
            choose_kind("image/jpeg", 5 * MIB + 1),
            OutAttachmentKind::Document
        );
        assert_eq!(choose_kind("video/mp4", 16 * MIB), OutAttachmentKind::Video);
        assert_eq!(
            choose_kind("video/mp4", 16 * MIB + 1),
            OutAttachmentKind::Document
        );
        assert_eq!(
            choose_kind("audio/ogg; codecs=opus", 1 * MIB),
            OutAttachmentKind::Audio
        );
        assert_eq!(
            choose_kind("audio/mpeg", 16 * MIB + 1),
            OutAttachmentKind::Document
        );
        assert_eq!(
            choose_kind("application/pdf", 1 * MIB),
            OutAttachmentKind::Document
        );
        assert_eq!(guess_mime_from_filename("voice.OGG"), Some("audio/ogg"));
        assert_eq!(guess_mime_from_filename("archive.unknown"), None);
    }

    #[test]
    fn quote_context_roundtrip() {
        assert!(decode_quote(None).is_none());
        assert!(decode_quote(Some(&[0x0A, 0x05, 0x01])).is_none());
        let mut ctx = wa::ContextInfo::default();
        ctx.stanza_id = Some("wa-123".to_string());
        let decoded = decode_quote(Some(&ctx.encode_to_vec())).unwrap();
        assert_eq!(decoded.stanza_id.as_deref(), Some("wa-123"));
    }

    #[test]
    fn oversize_note_stays_short() {
        let note = too_large_message("big.mov", Some(150 * MIB));
        assert!(note.contains("150.0 MB"));
        assert!(note.contains("100.0 MB"));
        assert!(too_large_message("big.mov", None).contains("exceeds"));
    }
}
