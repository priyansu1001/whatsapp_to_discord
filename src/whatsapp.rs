use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use qrcode::render::unicode;
use tokio::sync::{mpsc, oneshot};
use whatsapp_rust::UploadOptions;
use whatsapp_rust::download::MediaType;
use whatsapp_rust::media::{
    AudioOptions, DocumentOptions, ImageOptions, VideoOptions, audio_message, document_message,
    image_message, video_message,
};
use whatsapp_rust::prelude::*;
use whatsapp_rust::proto_helpers::build_quote_context_with_info;
use whatsapp_rust::wacore_binary::JidExt;

use crate::state::BridgeState;

/// Incoming WhatsApp message forwarded to the WA -> Discord worker.
pub struct WaInbound {
    pub info: MessageInfo,
    pub message: Arc<wa::Message>,
    /// Serialized `wa::ContextInfo` pointing at this message, reused when the
    /// owner replies to its Discord copy.
    pub quote_blob: Option<Vec<u8>>,
    /// The bridge account's own phone-number / LID JIDs, used to recognise
    /// self-authored quoted messages.
    pub self_pn: Option<Jid>,
    pub self_lid: Option<Jid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutAttachmentKind {
    Image,
    Video,
    Audio,
    Document,
}

/// Attachment already downloaded from Discord, waiting to be uploaded to WhatsApp.
pub struct OutAttachment {
    pub kind: OutAttachmentKind,
    pub filename: String,
    pub mimetype: Option<String>,
    pub data: Vec<u8>,
}

/// Discord -> WhatsApp send request handled by the single WA send worker.
pub struct WaOutbound {
    pub chat_jid: Jid,
    pub text: Option<String>,
    pub attachments: Vec<OutAttachment>,
    pub quote: Option<wa::ContextInfo>,
    pub reply_tx: oneshot::Sender<Result<WaSent, String>>,
}

/// Result of a successful WhatsApp send.
pub struct WaSent {
    pub wa_message_id: String,
    /// Encoded `wa::ContextInfo` that quotes the first sent message (for later replies).
    pub quote_blob: Option<Vec<u8>>,
}

/// Build and start the WhatsApp bot. Returns the running handle.
pub async fn spawn_bot(
    state: Arc<BridgeState>,
    wa_tx: mpsc::Sender<WaInbound>,
) -> Result<BotHandle> {
    let db_path = state.cfg.whatsapp_db_path.to_string_lossy().to_string();
    if let Some(parent) = state.cfg.whatsapp_db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "creating directory for WhatsApp session store {}",
                    parent.display()
                )
            })?;
        }
    }
    let store = SqliteStore::open(&db_path)
        .await
        .with_context(|| format!("opening WhatsApp session store {db_path}"))?;

    let handler_state = state.clone();
    let bot = Bot::builder()
        .with_backend(store)
        .on_qr_code(|code, timeout| async move {
            print_qr(&code, timeout);
        })
        .on_connected(|client| async move {
            match client.pn() {
                Some(pn) => log::info!("WhatsApp connected as {}", crate::format::format_jid(&pn)),
                None => log::info!("WhatsApp connected"),
            }
            log::info!("WhatsApp session is online; listening for messages.");
        })
        .on_logged_out(|info| async move {
            log::error!("WhatsApp logged out: {info:?}");
            log::error!(
                "The linked-device session is no longer valid. Restart the bridge to pair again with a new QR code."
            );
        })
        .on_message(move |ctx| {
            let state = handler_state.clone();
            let tx = wa_tx.clone();
            async move {
                if let Err(e) = handle_incoming(state, tx, ctx).await {
                    log::warn!("failed to handle incoming WhatsApp event: {e:#}");
                }
            }
        })
        .build()
        .await
        .context("building WhatsApp bot")?;

    let handle = bot.spawn();
    log::info!(
        "WhatsApp bot starting (session DB: {}). If not paired yet, scan the QR code with WhatsApp -> Linked Devices.",
        state.cfg.whatsapp_db_path.display()
    );
    Ok(handle)
}

fn print_qr(code: &str, timeout: Duration) {
    let rendered = qrcode::QrCode::new(code.as_bytes()).map(|qr| {
        qr.render::<unicode::Dense1x2>()
            // Inverted palette: works on the usual dark terminal background
            // (dark QR modules = terminal background, light modules = blocks).
            .dark_color(unicode::Dense1x2::Light)
            .light_color(unicode::Dense1x2::Dark)
            .quiet_zone(true)
            .build()
    });

    println!();
    println!("=== WhatsApp pairing QR code ===");
    println!("WhatsApp on your phone -> Settings -> Linked Devices -> Link a Device");
    match rendered {
        Ok(art) => println!("{art}"),
        Err(e) => {
            log::error!("failed to render QR code: {e}");
            println!("(QR rendering failed; raw pairing code below)");
        }
    }
    println!(
        "QR expires in {}s (a new one is printed automatically if needed).",
        timeout.as_secs()
    );
    println!("Raw pairing code: {code}");
    println!();
    let _ = std::io::stdout().flush();
}

async fn handle_incoming(
    state: Arc<BridgeState>,
    tx: mpsc::Sender<WaInbound>,
    ctx: MessageContext,
) -> Result<()> {
    let info = ctx.info.clone();
    let chat = &info.source.chat;

    // Never mirror statuses, newsletters, or broadcast lists.
    if info.is_status_stanza
        || chat.is_status_broadcast()
        || chat.is_newsletter()
        || chat.is_broadcast_list()
    {
        log::debug!("ignoring non-chat WhatsApp stanza from {chat}");
        return Ok(());
    }

    // Edits/revocations are out of scope and must not be re-posted as new messages.
    if ctx.message.edited_message.is_set() {
        log::debug!("ignoring edited-message event {}", info.id);
        return Ok(());
    }
    if !matches!(
        info.edit,
        whatsapp_rust::wacore::types::message::EditAttribute::Empty
    ) {
        log::debug!(
            "ignoring WhatsApp edit/revoke event {} ({:?})",
            info.id,
            info.edit
        );
        return Ok(());
    }

    if info.source.is_from_me {
        let id = info.id.as_str();
        // Echo of a message the bridge itself just sent: swallow it.
        if state.take_expected_echo(id) {
            log::debug!("ignoring echo of bridge-sent WhatsApp message {id}");
            return Ok(());
        }
        if state.is_outbound_wa_message(id) {
            log::debug!("ignoring echo of known bridge-sent WhatsApp message {id}");
            return Ok(());
        }
    }

    log::debug!(
        "WhatsApp message: id={} chat={} sender={} from_me={} group={} push_name={:?}",
        info.id,
        info.source.chat,
        info.source.sender,
        info.source.is_from_me,
        info.source.is_group,
        info.push_name
    );

    // Remember who said what so quoted messages can be attributed later.
    if !info.source.is_from_me && !info.push_name.trim().is_empty() {
        let name = info.push_name.trim();
        state.remember_push_name(&info.source.sender.to_string(), name);
        state.remember_push_name(&info.source.sender.to_non_ad().to_string(), name);
        if let Some(alt) = &info.source.sender_alt {
            state.remember_push_name(&alt.to_string(), name);
            state.remember_push_name(&alt.to_non_ad().to_string(), name);
        }
    }

    let self_pn = ctx.client.pn();
    let self_lid = ctx.client.lid();
    let quote_blob = Some(ctx.build_quote_context().encode_to_vec());

    tx.send(WaInbound {
        info,
        message: ctx.message.clone(),
        quote_blob,
        self_pn,
        self_lid,
    })
    .await
    .map_err(|_| anyhow::anyhow!("WA -> Discord worker is not running"))?;
    Ok(())
}

/// Single WhatsApp send worker: consumes outbound requests one at a time.
pub async fn run_send_worker(
    client: Arc<Client>,
    state: Arc<BridgeState>,
    mut rx: mpsc::Receiver<WaOutbound>,
) {
    log::info!("WhatsApp send worker ready");
    while let Some(out) = rx.recv().await {
        let WaOutbound {
            chat_jid,
            text,
            attachments,
            quote,
            reply_tx,
        } = out;
        let chat_label = chat_jid.to_string();
        match send_outbound(&client, &state, chat_jid, text, attachments, quote).await {
            Ok(sent) => {
                log::info!(
                    "-> WhatsApp [{chat_label}] sent message {}",
                    sent.wa_message_id
                );
                let _ = reply_tx.send(Ok(sent));
            }
            Err(e) => {
                log::warn!("-> WhatsApp [{chat_label}] send failed: {e}");
                let _ = reply_tx.send(Err(e));
            }
        }
    }
    log::info!("WhatsApp send worker stopped");
}

fn build_media_message(
    kind: OutAttachmentKind,
    upload: whatsapp_rust::upload::UploadResponse,
    filename: &str,
    mimetype: String,
    caption: Option<String>,
    context: Option<Box<wa::ContextInfo>>,
) -> wa::Message {
    match kind {
        OutAttachmentKind::Image => {
            let mut opts = ImageOptions::default().with_mimetype(mimetype);
            if let Some(c) = caption {
                opts = opts.with_caption(c);
            }
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            image_message(upload, opts)
        }
        OutAttachmentKind::Video => {
            let mut opts = VideoOptions::default().with_mimetype(mimetype);
            if let Some(c) = caption {
                opts = opts.with_caption(c);
            }
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            video_message(upload, opts)
        }
        OutAttachmentKind::Audio => {
            let mut opts = AudioOptions::default()
                .with_mimetype(mimetype)
                .with_ptt(false);
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            audio_message(upload, opts)
        }
        OutAttachmentKind::Document => {
            let mut opts = DocumentOptions::default()
                .with_mimetype(mimetype)
                .with_file_name(filename);
            if let Some(c) = caption {
                opts = opts.with_caption(c);
            }
            if let Some(ctx) = context {
                opts = opts.with_context_info(ctx);
            }
            document_message(upload, opts)
        }
    }
}

async fn send_outbound(
    client: &Client,
    state: &BridgeState,
    chat_jid: Jid,
    text: Option<String>,
    attachments: Vec<OutAttachment>,
    mut quote: Option<wa::ContextInfo>,
) -> Result<WaSent, String> {
    let text = text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());

    let mut messages: Vec<wa::Message> = Vec::new();

    if attachments.is_empty() {
        let Some(text) = text else {
            return Err("nothing to send (empty message)".to_string());
        };
        let msg = match quote.take() {
            Some(ctx) => wa::Message::text_with_context(text, ctx),
            None => wa::Message::text(text),
        };
        messages.push(msg);
    } else {
        let first = attachments[0].kind;
        let first_supports_caption = matches!(
            first,
            OutAttachmentKind::Image | OutAttachmentKind::Video | OutAttachmentKind::Document
        );

        // Audio messages cannot carry a caption: send the text as its own message first.
        if !first_supports_caption {
            if let Some(text) = text.clone() {
                let msg = match quote.take() {
                    Some(ctx) => wa::Message::text_with_context(text, ctx),
                    None => wa::Message::text(text),
                };
                messages.push(msg);
            }
        }

        let mut caption = if first_supports_caption { text } else { None };

        for att in attachments {
            let OutAttachment {
                kind,
                filename,
                mimetype,
                data,
            } = att;
            let media_type = match kind {
                OutAttachmentKind::Image => MediaType::Image,
                OutAttachmentKind::Video => MediaType::Video,
                OutAttachmentKind::Audio => MediaType::Audio,
                OutAttachmentKind::Document => MediaType::Document,
            };
            let upload = client
                .upload(data, media_type, UploadOptions::default())
                .await
                .map_err(|e| format!("uploading {filename} failed: {e}"))?;

            let default_mime = match kind {
                OutAttachmentKind::Image => "image/jpeg",
                OutAttachmentKind::Video => "video/mp4",
                OutAttachmentKind::Audio => "audio/ogg; codecs=opus",
                OutAttachmentKind::Document => "application/octet-stream",
            };
            let mime = mimetype
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| default_mime.to_string());
            let msg = build_media_message(
                kind,
                upload,
                &filename,
                mime,
                caption.take(),
                quote.take().map(Box::new),
            );
            messages.push(msg);
        }
    }

    if messages.is_empty() {
        return Err("nothing to send".to_string());
    }

    // Pre-generate message IDs and register them for echo suppression *before*
    // sending, so an echo arriving at any point is recognized deterministically.
    let mut pending: Vec<(MessageId, wa::Message)> = Vec::with_capacity(messages.len());
    for msg in messages {
        let id = client.generate_message_id();
        state.expect_echo(id.as_str());
        pending.push((id, msg));
    }

    let mut first_sent: Option<(String, Arc<wa::Message>)> = None;
    let mut iter = pending.into_iter();
    while let Some((id, msg)) = iter.next() {
        let request = SendRequest::new(&chat_jid, msg)
            .with_options(SendOptions::default().with_message_id(id.clone()));
        match client.send(request).await {
            Ok(result) => {
                let sent_id = result.message_id.to_string();
                if sent_id != id.as_str() {
                    // The pipeline used a different wire ID than requested; track the real one.
                    state.take_expected_echo(id.as_str());
                    state.expect_echo(&sent_id);
                }
                log::debug!("WhatsApp ack for {}: message id {}", chat_jid, sent_id);
                if first_sent.is_none() {
                    first_sent = Some((sent_id, result.message));
                }
            }
            Err(e) => {
                // Drop echo registrations for everything that was not sent.
                state.take_expected_echo(id.as_str());
                for (remaining_id, _) in iter {
                    state.take_expected_echo(remaining_id.as_str());
                }
                return Err(format!("WhatsApp send failed: {e}"));
            }
        }
    }

    let (wa_message_id, first_msg) = first_sent.ok_or_else(|| "nothing was sent".to_string())?;

    // Persist a reusable quote context for replies to this bridge-sent message.
    let quote_blob = client.pn().or_else(|| client.lid()).map(|self_jid| {
        let ci = build_quote_context_with_info(
            wa_message_id.as_str(),
            &self_jid,
            &chat_jid,
            &chat_jid,
            &first_msg,
        );
        ci.encode_to_vec()
    });

    Ok(WaSent {
        wa_message_id,
        quote_blob,
    })
}
