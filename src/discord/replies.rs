//! Discord -> WhatsApp: the owner's messages in mapped threads are downloaded,
//! forwarded through the WhatsApp send worker and acknowledged with reactions.

use std::sync::Arc;

use serenity::all::{Attachment, Http, Message, ReactionType, StickerFormatType, StickerItem};
use tokio::sync::{mpsc, oneshot};
use whatsapp_rust::prelude::{Jid, wa};
use whatsapp_rust::waproto::protobuf::Message as ProtoMessage;

use crate::format;
use crate::state::BridgeState;
use crate::whatsapp::{OutAttachment, OutAttachmentKind, WaOutbound};

const THINKING: &str = "⏳";
const DONE: &str = "✅";
const FAILED: &str = "❌";

/// Native-media routing thresholds for Discord files sent to WhatsApp.
/// Larger images/video/audio go out as documents; they are not rejected here.
const IMAGE_LIMIT: u64 = 5 * 1024 * 1024;
const AUDIO_VIDEO_LIMIT: u64 = 16 * 1024 * 1024;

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

fn png_sticker_url(sticker: &StickerItem) -> Option<String> {
    if matches!(sticker.format_type, StickerFormatType::Png) {
        sticker.image_url()
    } else {
        None
    }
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
/// type; anything else (or anything larger) goes out as a raw document. The
/// shared `MAX_UPLOAD_MB` cap is enforced while downloading.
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

fn too_large_message(name: &str, size: Option<u64>, limit: u64) -> String {
    let limit = format::human_size(limit);
    match size {
        Some(s) => format!(
            "attachment too large: {name} ({}); limit {limit}",
            format::human_size(s)
        ),
        None => format!("attachment too large: {name} (exceeds {limit})"),
    }
}

/// Download a URL into memory, enforcing `limit` while streaming even if the
/// declared size is missing or wrong. Shared by Discord attachments, CDN image
/// links and custom emoji.
async fn download_limited(
    http: &reqwest::Client,
    url: &str,
    name: &str,
    declared: Option<u64>,
    limit: u64,
) -> Result<Vec<u8>, String> {
    if let Some(size) = declared {
        if size > limit {
            return Err(too_large_message(name, Some(size), limit));
        }
    }

    let mut resp = http
        .get(url)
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
        if len > limit {
            return Err(too_large_message(name, Some(len), limit));
        }
    }

    let initial = declared.unwrap_or(0).min(8 * 1024 * 1024) as usize;
    let mut data: Vec<u8> = Vec::with_capacity(initial);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed to download {name}: {e}"))?
    {
        if data.len() as u64 + chunk.len() as u64 > limit {
            return Err(too_large_message(name, None, limit));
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

    let content = msg.content.as_str();
    let emoji_tokens = format::find_custom_emojis(content);
    let link_tokens = format::find_discord_image_links(content);

    if !msg.embeds.is_empty() {
        log::debug!(
            "Discord message {} carries {} embed(s): {:?}",
            msg.id,
            msg.embeds.len(),
            msg.embeds
        );
    }

    let has_png_sticker = msg
        .sticker_items
        .iter()
        .any(|sticker| png_sticker_url(sticker).is_some());
    if content.trim().is_empty() && msg.attachments.is_empty() && !has_png_sticker {
        let note = "message has no text, attachments, or PNG stickers";
        log::info!(
            "Discord -> WhatsApp [{}] rejected Discord message {}: {note}",
            target.chat_jid_str,
            msg.id
        );
        fail(http.as_ref(), &msg, note).await;
        return Ok(());
    }

    let limit = state.cfg.max_upload_bytes;

    // Download and validate every attachment before sending anything, so a
    // rejected attachment never leaves a half-sent WhatsApp message behind.
    let mut attachments = Vec::new();
    for att in &msg.attachments {
        let data = match download_limited(
            &state.http,
            &att.url,
            &att.filename,
            Some(att.size as u64),
            limit,
        )
        .await
        {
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

    // Discord PNG stickers: download and send as WhatsApp images.
    for sticker in &msg.sticker_items {
        let Some(url) = png_sticker_url(sticker) else {
            continue;
        };
        let safe_name = format::sanitize_filename(&sticker.name, "sticker");
        let filename = format::clamp_filename(&format!("sticker_{safe_name}.png"), 120);
        let data = match download_limited(&state.http, &url, &filename, None, limit).await {
            Ok(data) => data,
            Err(note) => {
                log::warn!(
                    "Discord -> WhatsApp [{}] rejected sticker of Discord message {}: {note}",
                    target.chat_jid_str,
                    msg.id
                );
                fail(http.as_ref(), &msg, &note).await;
                return Ok(());
            }
        };
        if data.is_empty() {
            let note = format!("sticker '{safe_name}' is empty");
            log::warn!(
                "Discord -> WhatsApp [{}] rejected Discord message {}: {note}",
                target.chat_jid_str,
                msg.id
            );
            fail(http.as_ref(), &msg, &note).await;
            return Ok(());
        }
        let size = data.len() as u64;
        let kind = choose_kind("image/png", size);
        log::debug!(
            "Discord sticker {} (image/png, {} bytes) -> {:?}",
            sticker.name,
            size,
            kind
        );
        attachments.push(OutAttachment {
            kind,
            filename,
            mimetype: Some("image/png".to_string()),
            data,
        });
    }

    // Discord CDN image/GIF links in content: first few eligible links are
    // fetched; failures stay in the caption as text.
    let mut link_forwarded = vec![false; link_tokens.len()];
    for (i, token) in link_tokens
        .iter()
        .take(format::MAX_DISCORD_MEDIA_LINKS)
        .enumerate()
    {
        let name = token.filename();
        match download_limited(&state.http, &token.url, &name, None, limit).await {
            Ok(data) if !data.is_empty() => {
                let size = data.len() as u64;
                let kind = choose_kind(token.mime, size);
                log::debug!(
                    "Discord CDN link {} ({}, {} bytes) -> {:?}",
                    token.url,
                    token.mime,
                    size,
                    kind
                );
                attachments.push(OutAttachment {
                    kind,
                    filename: name,
                    mimetype: Some(token.mime.to_string()),
                    data,
                });
                link_forwarded[i] = true;
            }
            Ok(_) => {
                log::debug!(
                    "Discord CDN link {} returned empty data; leaving as text",
                    token.url
                )
            }
            Err(note) => {
                log::debug!(
                    "Discord CDN link {} not forwarded ({note}); leaving as text",
                    token.url
                )
            }
        }
    }

    // Discord custom emoji: first few valid tags are fetched. Success becomes
    // an image attachment; failure or over-cap becomes `:name:` text.
    let mut emoji_forwarded = vec![false; emoji_tokens.len()];
    for (i, token) in emoji_tokens
        .iter()
        .take(format::MAX_CUSTOM_EMOJIS)
        .enumerate()
    {
        let emoji = &token.emoji;
        let name = emoji.filename();
        match download_limited(&state.http, &emoji.cdn_url(), &name, None, limit).await {
            Ok(data) if !data.is_empty() => {
                let size = data.len() as u64;
                let kind = choose_kind(emoji.mime(), size);
                log::debug!(
                    "Discord custom emoji :{}: ({}, {} bytes) -> {:?}",
                    emoji.name,
                    emoji.mime(),
                    size,
                    kind
                );
                attachments.push(OutAttachment {
                    kind,
                    filename: name,
                    mimetype: Some(emoji.mime().to_string()),
                    data,
                });
                emoji_forwarded[i] = true;
            }
            Ok(_) => {
                log::debug!(
                    "Discord custom emoji :{}: returned empty data; using text fallback",
                    emoji.name
                )
            }
            Err(note) => {
                log::debug!(
                    "Discord custom emoji :{}: not forwarded ({note}); using text fallback",
                    emoji.name
                )
            }
        }
    }

    let cleaned = format::render_discord_content(
        content,
        &emoji_tokens,
        &emoji_forwarded,
        &link_tokens,
        &link_forwarded,
    );
    let text = if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    };
    let attachment_count = attachments.len();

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
                attachment_count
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
    fn png_stickers_only() {
        let png: StickerItem = serde_json::from_value(serde_json::json!({
            "id": "42",
            "name": "wave",
            "format_type": 1
        }))
        .unwrap();
        assert_eq!(
            png_sticker_url(&png).as_deref(),
            Some("https://cdn.discordapp.com/stickers/42.png")
        );

        let gif: StickerItem = serde_json::from_value(serde_json::json!({
            "id": "43",
            "name": "spin",
            "format_type": 4
        }))
        .unwrap();
        assert_eq!(png_sticker_url(&gif), None);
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
        let note = too_large_message("big.mov", Some(150 * MIB), 100 * MIB);
        assert!(note.contains("150.0 MB"));
        assert!(note.contains("100.0 MB"));
        assert!(too_large_message("big.mov", None, 100 * MIB).contains("exceeds"));
        assert!(too_large_message("huge.bin", Some(200 * MIB), 50 * MIB).contains("50.0 MB"));
    }
}
