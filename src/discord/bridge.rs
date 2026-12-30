//! WhatsApp -> Discord: thread management, rendering and webhook posting.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serenity::all::{
    AutoArchiveDuration, Channel, ChannelId, ChannelType, CreateAllowedMentions, CreateAttachment,
    CreateThread, EditThread, ExecuteWebhook, Http, MessageId,
};
use tokio::sync::mpsc;
use whatsapp_rust::download::{
    ClientDownloadError, DownloadLimits, DownloadPolicyError, Downloadable,
};
use whatsapp_rust::prelude::{Client as WaClient, Jid, MessageExt, MessageInfo, wa};
use whatsapp_rust::wacore_binary::JidExt;
use whatsapp_rust::{
    ProfilePictureLookup, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType,
};

use crate::discord::{discord_error_code, ensure_webhook};
use crate::format;
use crate::state::{BridgeState, ChatRow, now_unix};
use crate::whatsapp::WaInbound;

const GROUP_SUBJECT_TIMEOUT: Duration = Duration::from_secs(8);
const AVATAR_TIMEOUT: Duration = Duration::from_secs(5);
const DOWNLOAD_WIRE_SLACK: u64 = 4 * 1024 * 1024;

/// Single consumer of incoming WhatsApp messages: posts them to Discord in order.
pub async fn run_wa_to_discord(
    state: Arc<BridgeState>,
    http: Arc<Http>,
    client: Arc<WaClient>,
    mut rx: mpsc::Receiver<WaInbound>,
) {
    log::info!("WA -> Discord worker ready");
    while let Some(inbound) = rx.recv().await {
        let wa_id = inbound.info.id.to_string();
        if let Err(e) = handle_inbound(&state, &http, &client, inbound).await {
            log::warn!("failed to bridge WhatsApp message {wa_id} to Discord: {e:#}");
        }
    }
    log::info!("WA -> Discord worker stopped");
}

// ---------------------------------------------------------------------------
// Message classification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

impl MediaKind {
    fn label(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Video => "video",
            MediaKind::Audio => "audio",
            MediaKind::Document => "document",
            MediaKind::Sticker => "sticker",
        }
    }
}

struct MediaRef<'a> {
    kind: MediaKind,
    downloadable: &'a dyn Downloadable,
    file_length: Option<u64>,
    mimetype: Option<&'a str>,
    caption: Option<&'a str>,
    file_name: Option<&'a str>,
    is_voice: bool,
}

struct LocationPayload<'a> {
    live: bool,
    latitude: Option<f64>,
    longitude: Option<f64>,
    name: Option<&'a str>,
    address: Option<&'a str>,
    comment: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct ContactCard<'a> {
    display_name: Option<&'a str>,
    vcard: Option<&'a str>,
}

enum Payload<'a> {
    Text(Option<&'a str>),
    Media(MediaRef<'a>),
    Location(LocationPayload<'a>),
    Contacts(Vec<ContactCard<'a>>),
    Placeholder(&'static str),
    Empty,
}

fn is_poll(base: &wa::Message) -> bool {
    base.poll_creation_message.is_set()
        || base.poll_creation_message_v2.is_set()
        || base.poll_creation_message_v3.is_set()
        || base.poll_creation_message_v5.is_set()
        || base.poll_creation_message_v6.is_set()
}

/// Classify the base (wrapper-stripped) WhatsApp message into what we can mirror.
fn classify_payload(base: &wa::Message) -> Payload<'_> {
    if let Some(m) = base.image_message.as_option() {
        return Payload::Media(MediaRef {
            kind: MediaKind::Image,
            downloadable: m,
            file_length: m.file_length,
            mimetype: m.mimetype.as_deref(),
            caption: m.caption.as_deref(),
            file_name: None,
            is_voice: false,
        });
    }
    if let Some(m) = base.video_message.as_option() {
        return Payload::Media(MediaRef {
            kind: MediaKind::Video,
            downloadable: m,
            file_length: m.file_length,
            mimetype: m.mimetype.as_deref(),
            caption: m.caption.as_deref(),
            file_name: None,
            is_voice: false,
        });
    }
    if let Some(m) = base.ptv_message.as_option() {
        return Payload::Media(MediaRef {
            kind: MediaKind::Video,
            downloadable: m,
            file_length: m.file_length,
            mimetype: m.mimetype.as_deref(),
            caption: m.caption.as_deref(),
            file_name: None,
            is_voice: false,
        });
    }
    if let Some(m) = base.audio_message.as_option() {
        return Payload::Media(MediaRef {
            kind: MediaKind::Audio,
            downloadable: m,
            file_length: m.file_length,
            mimetype: m.mimetype.as_deref(),
            caption: None,
            file_name: None,
            is_voice: m.ptt == Some(true),
        });
    }
    if let Some(m) = base.document_message.as_option() {
        return Payload::Media(MediaRef {
            kind: MediaKind::Document,
            downloadable: m,
            file_length: m.file_length,
            mimetype: m.mimetype.as_deref(),
            caption: m.caption.as_deref(),
            file_name: m.file_name.as_deref(),
            is_voice: false,
        });
    }
    if let Some(m) = base.sticker_message.as_option() {
        return Payload::Media(MediaRef {
            kind: MediaKind::Sticker,
            downloadable: m,
            file_length: m.file_length,
            mimetype: m.mimetype.as_deref(),
            caption: None,
            file_name: None,
            is_voice: false,
        });
    }
    if let Some(m) = base.location_message.as_option() {
        return Payload::Location(LocationPayload {
            live: m.is_live == Some(true),
            latitude: m.degrees_latitude,
            longitude: m.degrees_longitude,
            name: m.name.as_deref(),
            address: m.address.as_deref(),
            comment: m.comment.as_deref(),
        });
    }
    if let Some(m) = base.live_location_message.as_option() {
        return Payload::Location(LocationPayload {
            live: true,
            latitude: m.degrees_latitude,
            longitude: m.degrees_longitude,
            name: None,
            address: None,
            comment: m.caption.as_deref(),
        });
    }
    if let Some(m) = base.contact_message.as_option() {
        return Payload::Contacts(vec![ContactCard {
            display_name: m.display_name.as_deref(),
            vcard: m.vcard.as_deref(),
        }]);
    }
    if let Some(m) = base.contacts_array_message.as_option() {
        return Payload::Contacts(
            m.contacts
                .iter()
                .map(|c| ContactCard {
                    display_name: c.display_name.as_deref(),
                    vcard: c.vcard.as_deref(),
                })
                .collect(),
        );
    }
    if is_poll(base) {
        return Payload::Placeholder("[poll]");
    }
    if base.conversation.is_some() || base.extended_text_message.is_set() {
        return Payload::Text(base.text_content());
    }
    Payload::Empty
}

/// WhatsApp HD and Original quality media are dual uploads: the standard-quality
/// message arrives first, then an upgraded copy wrapped with
/// `messageAssociation` and a `parentMessageKey` pointing back to it. Return
/// that parent WhatsApp ID when this message is a quality-replacement child.
fn dual_upload_parent_wa_id(message: &wa::Message) -> Option<String> {
    use wa::message_association::AssociationType;

    let base = message.get_base_message();
    for candidate in [message, base] {
        let Some(ctx) = candidate.message_context_info.as_option() else {
            continue;
        };
        let Some(assoc) = ctx.message_association.as_option() else {
            continue;
        };
        let is_dual_upload = matches!(
            assoc.association_type,
            Some(
                AssociationType::HD_IMAGE_DUAL_UPLOAD
                    | AssociationType::HD_VIDEO_DUAL_UPLOAD
                    | AssociationType::HEVC_VIDEO_DUAL_UPLOAD
                    | AssociationType::ORIGINAL_IMAGE_DUAL_UPLOAD
                    | AssociationType::ORIGINAL_VIDEO_DUAL_UPLOAD
            )
        );
        if !is_dual_upload {
            continue;
        }
        if let Some(id) = assoc
            .parent_message_key
            .as_option()
            .and_then(|key| key.id.as_deref())
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn media_attachment_filename(m: &MediaRef<'_>) -> String {
    let raw = match m.kind {
        MediaKind::Image => format!("image.{}", format::ext_from_mime(m.mimetype, "jpg")),
        MediaKind::Video => format!("video.{}", format::ext_from_mime(m.mimetype, "mp4")),
        MediaKind::Audio => {
            let ext = format::ext_from_mime(m.mimetype, "ogg");
            if m.is_voice {
                format!("voice-note.{ext}")
            } else {
                format!("audio.{ext}")
            }
        }
        MediaKind::Document => {
            let fallback = format!("document.{}", format::ext_from_mime(m.mimetype, "bin"));
            match m.file_name.map(str::trim).filter(|s| !s.is_empty()) {
                Some(name) => format::sanitize_filename(name, &fallback),
                None => fallback,
            }
        }
        MediaKind::Sticker => format!("sticker.{}", format::ext_from_mime(m.mimetype, "webp")),
    };
    format::clamp_filename(&raw, 100)
}

// ---------------------------------------------------------------------------
// Thread management
// ---------------------------------------------------------------------------

struct ThreadTarget {
    thread_id: ChannelId,
    chat_name: String,
}

enum ThreadState {
    Alive { archived: bool },
    Missing,
    Error(serenity::Error),
}

async fn check_thread(http: &Http, thread_id: ChannelId) -> ThreadState {
    match http.get_channel(thread_id).await {
        Ok(Channel::Guild(gc)) => match gc.thread_metadata {
            Some(meta) => ThreadState::Alive {
                archived: meta.archived,
            },
            None => ThreadState::Missing,
        },
        Ok(_) => ThreadState::Missing,
        Err(e) => {
            if discord_error_code(&e) == Some(10003) {
                ThreadState::Missing
            } else {
                ThreadState::Error(e)
            }
        }
    }
}

fn is_weak_name(name: &str, chat: &Jid) -> bool {
    let t = name.trim();
    t.is_empty()
        || t == format::FALLBACK_THREAD_NAME
        || t.starts_with('+')
        || t == format::format_jid(chat)
}

async fn fetch_group_subject(client: &WaClient, jid: &Jid) -> Option<String> {
    match tokio::time::timeout(GROUP_SUBJECT_TIMEOUT, client.groups().fetch_metadata(jid)).await {
        Ok(Ok(meta)) => meta
            .subject
            .as_ref()
            .map(|s| s.as_str().trim().to_string())
            .filter(|s| !s.is_empty()),
        Ok(Err(e)) => {
            log::debug!("group subject lookup for {jid} failed: {e}");
            None
        }
        Err(_) => {
            log::debug!("group subject lookup for {jid} timed out");
            None
        }
    }
}

/// Pick the best available display name for a chat. Network lookups only happen
/// when creating a thread or when the stored name is a weak placeholder.
async fn desired_chat_name(
    client: &WaClient,
    chat: &Jid,
    is_group: bool,
    push_name: &str,
    old_name: Option<&str>,
    from_me: bool,
) -> String {
    let old = old_name.map(str::trim).filter(|s| !s.is_empty());

    if is_group {
        let old_is_weak = old.map(|o| is_weak_name(o, chat)).unwrap_or(true);
        if old.is_none() || old_is_weak {
            if let Some(subject) = fetch_group_subject(client, chat).await {
                return subject;
            }
        }
        return old.unwrap_or(format::FALLBACK_THREAD_NAME).to_string();
    }

    // Direct chat: contact push name > existing name > formatted phone number.
    let push = push_name.trim();
    let have_push = !from_me && !push.is_empty();
    match old {
        Some(o) => {
            if have_push && is_weak_name(o, chat) {
                push.to_string()
            } else {
                o.to_string()
            }
        }
        None => {
            if have_push {
                push.to_string()
            } else {
                format::format_jid(chat)
            }
        }
    }
}

async fn create_thread(
    state: &Arc<BridgeState>,
    http: &Http,
    jid_str: &str,
    name: &str,
    is_group: bool,
) -> Result<ThreadTarget> {
    let channel_id = state.cfg.discord_channel_id;
    let builder = CreateThread::new(name.to_string())
        .kind(ChannelType::PublicThread)
        .auto_archive_duration(AutoArchiveDuration::OneWeek);
    let created = channel_id
        .create_thread(http, builder)
        .await
        .with_context(|| format!("creating Discord thread '{name}' for chat {jid_str}"))?;
    let thread_id = created.id;

    let row = ChatRow {
        jid: jid_str.to_string(),
        thread_id: thread_id.get(),
        name: name.to_string(),
        is_group,
        avatar_url: None,
        updated_at: now_unix(),
    };
    state
        .upsert_chat(&row)
        .with_context(|| format!("persisting thread mapping for chat {jid_str}"))?;

    log::info!(
        "Created Discord thread '{}' ({}) for {} {}",
        name,
        thread_id,
        if is_group { "group" } else { "DM" },
        jid_str
    );
    Ok(ThreadTarget {
        thread_id,
        chat_name: name.to_string(),
    })
}

/// Ensure the WhatsApp chat has a live Discord thread. Recreates deleted
/// threads, unarchives archived ones and upgrades weak placeholder names.
async fn ensure_thread(
    state: &Arc<BridgeState>,
    http: &Http,
    client: &WaClient,
    chat: &Jid,
    is_group: bool,
    push_name: &str,
    from_me: bool,
) -> Result<ThreadTarget> {
    let jid_str = chat.to_string();
    let existing = state.get_chat_by_jid(&jid_str);
    let old_name = existing
        .as_ref()
        .map(|r| r.name.clone())
        .filter(|n| !n.trim().is_empty());

    let raw_name = desired_chat_name(
        client,
        chat,
        is_group,
        push_name,
        old_name.as_deref(),
        from_me,
    )
    .await;
    let fallback = old_name.as_deref().unwrap_or(format::FALLBACK_THREAD_NAME);
    let new_name = format::sanitize_thread_name(&raw_name, fallback);

    if let Some(row) = &existing {
        let thread_id = ChannelId::new(row.thread_id);
        match check_thread(http, thread_id).await {
            ThreadState::Alive { archived } => {
                if archived {
                    match thread_id
                        .edit_thread(http, EditThread::new().archived(false))
                        .await
                    {
                        Ok(_) => log::info!(
                            "Unarchived Discord thread {} for chat {}",
                            thread_id,
                            jid_str
                        ),
                        Err(e) => {
                            if discord_error_code(&e) == Some(10003) {
                                log::warn!(
                                    "Thread {} vanished while unarchiving; recreating",
                                    thread_id
                                );
                                let _ = state.delete_chat(&jid_str);
                                return create_thread(state, http, &jid_str, &new_name, is_group)
                                    .await;
                            }
                            log::warn!("Failed to unarchive thread {}: {e}", thread_id);
                        }
                    }
                }

                let mut chat_name = row.name.clone();
                if new_name != row.name {
                    match thread_id
                        .edit_thread(http, EditThread::new().name(new_name.clone()))
                        .await
                    {
                        Ok(_) => {
                            if let Err(e) = state.update_chat_name(&jid_str, &new_name) {
                                log::warn!("Failed to persist chat name update: {e:#}");
                            } else {
                                log::info!(
                                    "Renamed Discord thread {} for chat {}: '{}' -> '{}'",
                                    thread_id,
                                    jid_str,
                                    row.name,
                                    new_name
                                );
                            }
                            chat_name = new_name;
                        }
                        Err(e) => {
                            log::warn!(
                                "Failed to rename thread {} to '{}': {e}",
                                thread_id,
                                new_name
                            );
                        }
                    }
                }

                return Ok(ThreadTarget {
                    thread_id,
                    chat_name,
                });
            }
            ThreadState::Missing => {
                log::warn!(
                    "Discord thread {} for chat {} no longer exists; recreating",
                    row.thread_id,
                    jid_str
                );
                let _ = state.delete_chat(&jid_str);
                return create_thread(state, http, &jid_str, &new_name, is_group).await;
            }
            ThreadState::Error(e) => {
                log::warn!(
                    "Could not verify Discord thread {} for chat {}: {e}; trying to use it anyway",
                    row.thread_id,
                    jid_str
                );
                return Ok(ThreadTarget {
                    thread_id,
                    chat_name: row.name.clone(),
                });
            }
        }
    }

    create_thread(state, http, &jid_str, &new_name, is_group).await
}

// ---------------------------------------------------------------------------
// Quoted message attribution
// ---------------------------------------------------------------------------

fn is_self_jid(jid: &Jid, self_pn: Option<&Jid>, self_lid: Option<&Jid>) -> bool {
    match self_pn {
        Some(pn) => jid.matches_user_or_lid(pn, self_lid),
        None => self_lid.is_some_and(|l| jid.matches_user_or_lid(l, None)),
    }
}

fn quoted_excerpt(quoted: &wa::Message) -> String {
    let base = quoted.get_base_message();
    if let Some(t) = base.text_content() {
        let t = t.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Some(c) = base.get_caption() {
        let c = c.trim();
        if !c.is_empty() {
            return c.to_string();
        }
    }
    if base.image_message.is_set() {
        "[image]".to_string()
    } else if base.video_message.is_set() || base.ptv_message.is_set() {
        "[video]".to_string()
    } else if base.audio_message.is_set() {
        "[audio]".to_string()
    } else if let Some(doc) = base.document_message.as_option() {
        match doc
            .file_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(name) => format!("[document: {name}]"),
            None => "[document]".to_string(),
        }
    } else if base.sticker_message.is_set() {
        "[sticker]".to_string()
    } else if base.location_message.is_set() || base.live_location_message.is_set() {
        "[location]".to_string()
    } else if base.contact_message.is_set() || base.contacts_array_message.is_set() {
        "[contact card]".to_string()
    } else if is_poll(base) {
        "[poll]".to_string()
    } else {
        "[message]".to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_quote_sender(
    state: &BridgeState,
    cx: &wa::ContextInfo,
    info: &MessageInfo,
    self_pn: Option<&Jid>,
    self_lid: Option<&Jid>,
    chat_name: &str,
    is_group: bool,
    current_push_name: &str,
) -> String {
    if let Some(raw) = cx
        .participant
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(pjid) = raw.parse::<Jid>() {
            if is_self_jid(&pjid, self_pn, self_lid) {
                return "You".to_string();
            }
            // Quoting an earlier message written by the same person who is writing now.
            if pjid.matches_user_or_lid(&info.source.sender, info.source.sender_alt.as_ref())
                && !current_push_name.is_empty()
            {
                return current_push_name.to_string();
            }
            if let Some(name) = state
                .get_push_name(&pjid.to_string())
                .or_else(|| state.get_push_name(&pjid.to_non_ad().to_string()))
            {
                return name;
            }
            if !is_group {
                return chat_name.to_string();
            }
            return format::format_jid_str(raw);
        }
        if !is_group {
            return chat_name.to_string();
        }
        return format::format_jid_str(raw);
    }

    // No participant: try to recognise the quoted message among ones we bridged.
    if let Some(sid) = cx
        .stanza_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(row) = state.get_message_by_wa_id(sid) {
            if row.direction == "out" || row.direction == "self" {
                return "You".to_string();
            }
            if !is_group {
                return chat_name.to_string();
            }
            return "Unknown".to_string();
        }
    }

    if !is_group {
        chat_name.to_string()
    } else {
        "Unknown".to_string()
    }
}

// ---------------------------------------------------------------------------
// Avatars
// ---------------------------------------------------------------------------

async fn lookup_avatar(
    state: &Arc<BridgeState>,
    client: &Arc<WaClient>,
    jid: &Jid,
) -> Option<String> {
    let query_jid = jid.to_non_ad();
    let key = format!("contact:{query_jid}");
    if let Some(cached) = state.avatar_get(&key) {
        return cached;
    }

    let request = ProfilePictureRequest::new(
        ProfilePictureTarget::Contact(&query_jid),
        ProfilePictureType::Preview,
    );
    let url = match tokio::time::timeout(AVATAR_TIMEOUT, client.pictures().lookup(request)).await {
        Ok(Ok(ProfilePictureLookup::Found(pic))) => {
            let url = pic.url.trim().to_string();
            if url.is_empty() { None } else { Some(url) }
        }
        Ok(Ok(_)) => {
            log::debug!("no profile picture available for {jid}");
            None
        }
        Ok(Err(e)) => {
            log::debug!("profile picture lookup for {jid} failed: {e}");
            None
        }
        Err(_) => {
            log::debug!("profile picture lookup for {jid} timed out");
            None
        }
    };
    state.avatar_put(&key, url.clone());
    url
}

// ---------------------------------------------------------------------------
// Inbound rendering
// ---------------------------------------------------------------------------

async fn render_media(
    state: &BridgeState,
    client: &WaClient,
    m: MediaRef<'_>,
    chat_jid_str: &str,
    body_parts: &mut Vec<String>,
    attachment: &mut Option<(Vec<u8>, String)>,
) -> bool {
    let limit = state.cfg.max_upload_bytes;
    let kind = m.kind;

    if let Some(declared) = m.file_length {
        if declared > limit {
            log::info!(
                "{} media from {} is too large ({} > {} bytes); posting placeholder",
                kind.label(),
                chat_jid_str,
                declared,
                limit
            );
            body_parts.push(format!(
                "[media too large: {}, {}]",
                kind.label(),
                format::human_size(declared)
            ));
            return false;
        }
    }

    let limits = DownloadLimits::new(limit.saturating_add(DOWNLOAD_WIRE_SLACK), limit);
    match client.download(m.downloadable, limits).await {
        Ok(data) => {
            let size = data.len() as u64;
            if size > limit {
                body_parts.push(format!(
                    "[media too large: {}, {}]",
                    kind.label(),
                    format::human_size(size)
                ));
                false
            } else if data.is_empty() {
                log::warn!(
                    "downloaded empty {} media from {}",
                    kind.label(),
                    chat_jid_str
                );
                body_parts.push("[media unavailable]".to_string());
                false
            } else {
                let filename = media_attachment_filename(&m);
                log::debug!(
                    "downloaded {} bytes of {} media ({}) from {}",
                    size,
                    kind.label(),
                    filename,
                    chat_jid_str
                );
                *attachment = Some((data, filename));
                true
            }
        }
        Err(ClientDownloadError::ResourcePolicy(DownloadPolicyError::LimitExceeded { .. }))
        | Err(ClientDownloadError::ResourcePolicy(DownloadPolicyError::MemoryBudgetExceeded {
            ..
        })) => {
            log::info!(
                "{} media from {} exceeded the {} byte download limit; posting placeholder",
                kind.label(),
                chat_jid_str,
                limit
            );
            body_parts.push(format!(
                "[media too large: {}, over {}]",
                kind.label(),
                format::human_size(limit)
            ));
            false
        }
        Err(e) => {
            log::warn!(
                "failed to download {} media from {}: {e}",
                kind.label(),
                chat_jid_str
            );
            body_parts.push("[media unavailable]".to_string());
            false
        }
    }
}

/// Remove the earlier Discord post once a higher-quality copy (HD or Original)
/// has been uploaded. Remember the new post under the parent WA ID so a later
/// quality child (HD then Original) replaces it too.
async fn supersede_sd_parent(
    state: &Arc<BridgeState>,
    http: &Arc<Http>,
    thread_id: ChannelId,
    parent_wa_id: &str,
    chat_jid_str: &str,
    replacement_discord_id: &str,
) {
    let previous_discord_id = state
        .get_discord_message_id_by_wa_id(parent_wa_id)
        .or_else(|| state.get_media_replacement(parent_wa_id));

    if let Some(previous_discord_id) = previous_discord_id {
        let Some(previous_id) = previous_discord_id.parse::<u64>().ok() else {
            log::warn!(
                "Quality replacement in [{}]: invalid Discord message id {:?} for parent WA message {}",
                chat_jid_str,
                previous_discord_id,
                parent_wa_id
            );
            return;
        };
        let webhook = match ensure_webhook(state, http).await {
            Ok(w) => w,
            Err(e) => {
                log::warn!(
                    "Quality replacement in [{}]: could not load webhook to delete earlier Discord message {}: {e:#}",
                    chat_jid_str,
                    previous_id
                );
                return;
            }
        };
        match webhook
            .delete_message(http.as_ref(), Some(thread_id), MessageId::new(previous_id))
            .await
        {
            Ok(()) => log::info!(
                "Quality replacement in [{}]: deleted earlier Discord message {} (parent WA message {})",
                chat_jid_str,
                previous_id,
                parent_wa_id
            ),
            Err(e) if discord_error_code(&e) == Some(10008) => log::debug!(
                "Quality replacement in [{}]: earlier Discord message {} was already deleted",
                chat_jid_str,
                previous_id
            ),
            Err(e) => {
                log::warn!(
                    "Quality replacement in [{}]: failed to delete earlier Discord message {}: {e}",
                    chat_jid_str,
                    previous_id
                );
                return;
            }
        }
        if let Err(e) = state.delete_message(&previous_discord_id) {
            log::warn!(
                "Quality replacement in [{}]: failed to remove earlier mapping {}: {e:#}",
                chat_jid_str,
                previous_discord_id
            );
        }
    } else {
        log::debug!(
            "Quality replacement in [{}]: no earlier Discord post for parent WA message {}",
            chat_jid_str,
            parent_wa_id
        );
    }

    if let Err(e) = state.record_media_replacement(parent_wa_id, replacement_discord_id) {
        log::warn!(
            "Quality replacement in [{}]: failed to record latest post {} for parent WA message {}: {e:#}",
            chat_jid_str,
            replacement_discord_id,
            parent_wa_id
        );
    }
}

struct OutgoingMessage {
    content: String,
    file: Option<(Vec<u8>, String)>,
}

/// Turn the body text (and optional quote line / attachment) into one or more
/// Discord messages: mentions escaped, body chunked to fit, attachment on the
/// first chunk only.
fn render_location(loc: &LocationPayload<'_>) -> String {
    let (Some(lat), Some(lon)) = (loc.latitude, loc.longitude) else {
        return "[location]".to_string();
    };
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        return "[location]".to_string();
    }
    let mut lines = vec![if loc.live {
        "**Live location**".to_string()
    } else {
        "**Location**".to_string()
    }];
    for field in [loc.name, loc.address, loc.comment] {
        if let Some(value) = field.map(str::trim).filter(|v| !v.is_empty()) {
            lines.push(value.to_string());
        }
    }
    lines.push(format!(
        "https://www.google.com/maps/search/?api=1&query={lat},{lon}"
    ));
    lines.join("\n")
}

fn parse_vcard(vcard: &str) -> (Option<String>, Vec<String>) {
    let mut unfolded: Vec<String> = Vec::new();
    for raw in vcard.lines() {
        if let Some(cont) = raw.strip_prefix(' ').or_else(|| raw.strip_prefix('\t')) {
            if let Some(last) = unfolded.last_mut() {
                last.push_str(cont);
                continue;
            }
        }
        unfolded.push(raw.to_string());
    }

    let mut name = None;
    let mut phones: Vec<String> = Vec::new();
    for line in unfolded {
        let Some((property, value)) = line.split_once(':') else {
            continue;
        };
        let prop = property
            .split(';')
            .next()
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("")
            .trim();
        if prop.eq_ignore_ascii_case("FN") {
            let value = value.trim();
            if name.is_none() && !value.is_empty() {
                name = Some(value.to_string());
            }
        } else if prop.eq_ignore_ascii_case("TEL") {
            let value = value.trim();
            let value = if value
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case("tel:"))
            {
                value[4..].trim()
            } else {
                value
            };
            if !value.is_empty() && !phones.iter().any(|p| p.as_str() == value) {
                phones.push(value.to_string());
            }
        }
    }
    (name, phones)
}

fn render_contacts(cards: &[ContactCard<'_>]) -> String {
    let mut blocks = Vec::new();
    for card in cards {
        let (mut name, phones) = parse_vcard(card.vcard.unwrap_or(""));
        if name.is_none() {
            name = card
                .display_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if name.is_none() && phones.is_empty() {
            continue;
        }
        let mut lines = Vec::new();
        if let Some(name) = name {
            lines.push(name);
        }
        lines.extend(phones);
        blocks.push(lines.join("\n"));
    }
    if blocks.is_empty() {
        return "[contact card]".to_string();
    }
    let header = if blocks.len() == 1 {
        "**Contact**"
    } else {
        "**Contacts**"
    };
    format!("{header}\n{}", blocks.join("\n\n"))
}

fn build_outgoing(
    prefix: Option<String>,
    body: String,
    file: Option<(Vec<u8>, String)>,
) -> Vec<OutgoingMessage> {
    let prefix = prefix.filter(|p| !p.trim().is_empty());
    let body_trimmed = body.trim();
    let escaped = if body_trimmed.is_empty() {
        String::new()
    } else {
        format::escape_mentions(body_trimmed)
    };
    let escaped = escaped.trim();

    let chunks = if escaped.is_empty() {
        Vec::new()
    } else {
        let budget = match &prefix {
            Some(p) => format::CHUNK_MAX
                .saturating_sub(p.chars().count() + 2)
                .max(200),
            None => format::CHUNK_MAX,
        };
        format::chunk_text(escaped, budget)
    };

    let mut file = file;
    let mut out = Vec::new();
    if chunks.is_empty() {
        if prefix.is_some() || file.is_some() {
            out.push(OutgoingMessage {
                content: prefix.unwrap_or_default(),
                file,
            });
        }
        return out;
    }

    for (i, chunk) in chunks.into_iter().enumerate() {
        let content = if i == 0 {
            match &prefix {
                Some(p) => format!("{p}\n\n{chunk}"),
                None => chunk,
            }
        } else {
            chunk
        };
        out.push(OutgoingMessage {
            content,
            file: if i == 0 { file.take() } else { None },
        });
    }
    if out.is_empty() && (prefix.is_some() || file.is_some()) {
        out.push(OutgoingMessage {
            content: prefix.unwrap_or_default(),
            file,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Main inbound handler
// ---------------------------------------------------------------------------

async fn handle_inbound(
    state: &Arc<BridgeState>,
    http: &Arc<Http>,
    client: &Arc<WaClient>,
    inbound: WaInbound,
) -> Result<()> {
    let WaInbound {
        info,
        message,
        quote_blob,
        self_pn,
        self_lid,
    } = inbound;

    let chat = &info.source.chat;
    let chat_jid_str = chat.to_string();
    let from_me = info.source.is_from_me;
    let is_group = info.source.is_group || chat.is_group();
    let push_name = info.push_name.trim().to_string();
    let sender = &info.source.sender;

    let dual_upload_parent = dual_upload_parent_wa_id(&message);
    let base = message.get_base_message();
    let payload = classify_payload(base);
    if matches!(payload, Payload::Empty) {
        log::debug!(
            "skipping empty/unsupported WhatsApp message {} from {}",
            info.id,
            chat_jid_str
        );
        return Ok(());
    }

    // Thread first: if Discord is misconfigured this fails before any media download.
    let target = ensure_thread(state, http, client, chat, is_group, &push_name, from_me).await?;

    // Quote line, when this WhatsApp message is itself a reply.
    let mut prefix = None;
    if let Some(cx) = base.context_info() {
        if let Some(quoted) = cx.quoted_message.as_option() {
            let excerpt = quoted_excerpt(quoted);
            let quoted_sender = resolve_quote_sender(
                state,
                cx,
                &info,
                self_pn.as_ref(),
                self_lid.as_ref(),
                &target.chat_name,
                is_group,
                &push_name,
            );
            prefix = Some(format::quote_line(&quoted_sender, &excerpt));
        }
    }

    let mut body_parts: Vec<String> = Vec::new();
    let mut attachment: Option<(Vec<u8>, String)> = None;
    let mut media_delivered = false;
    match payload {
        Payload::Text(text) => {
            if let Some(t) = text {
                let t = t.trim();
                if !t.is_empty() {
                    body_parts.push(t.to_string());
                }
            }
        }
        Payload::Location(loc) => body_parts.push(render_location(&loc)),
        Payload::Contacts(cards) => body_parts.push(render_contacts(&cards)),
        Payload::Placeholder(p) => body_parts.push(p.to_string()),
        Payload::Media(m) => {
            if let Some(cap) = m.caption {
                let cap = cap.trim();
                if !cap.is_empty() {
                    body_parts.push(cap.to_string());
                }
            }
            media_delivered = render_media(
                state,
                client,
                m,
                &chat_jid_str,
                &mut body_parts,
                &mut attachment,
            )
            .await;
        }
        Payload::Empty => {}
    }

    let body = body_parts.join("\n\n");
    let outgoing = build_outgoing(prefix, body, attachment);
    if outgoing.is_empty() {
        log::debug!(
            "nothing to mirror for WhatsApp message {} from {}",
            info.id,
            chat_jid_str
        );
        return Ok(());
    }

    // Webhook identity for this sender.
    let raw_username = if from_me {
        format::SELF_USERNAME.to_string()
    } else if !push_name.is_empty() {
        push_name.clone()
    } else if is_group {
        format::format_jid(sender)
    } else if !target.chat_name.is_empty() {
        target.chat_name.clone()
    } else {
        format::format_jid(sender)
    };
    let username = format::sanitize_username(&raw_username);

    let avatar_jid = if from_me {
        self_pn.clone().or_else(|| self_lid.clone())
    } else if sender.is_lid() {
        info.source
            .sender_alt
            .clone()
            .or_else(|| Some(sender.clone()))
    } else {
        Some(sender.clone())
    };
    let avatar_url = match avatar_jid {
        Some(j) => lookup_avatar(state, client, &j).await,
        None => None,
    };

    let direction = if from_me { "self" } else { "in" };
    let mut thread_id = target.thread_id;
    let mut recreated_thread = false;
    let mut retried_unarchive = false;
    let mut retried_webhook = false;
    let mut media_discord_id: Option<String> = None;

    for out_msg in &outgoing {
        loop {
            let webhook = ensure_webhook(state, http).await?;
            let mut builder = ExecuteWebhook::new()
                .username(username.clone())
                .in_thread(thread_id.get())
                .allowed_mentions(
                    CreateAllowedMentions::new()
                        .all_users(false)
                        .all_roles(false)
                        .everyone(false),
                );
            if !out_msg.content.is_empty() {
                builder = builder.content(out_msg.content.clone());
            }
            if let Some(url) = avatar_url.as_deref() {
                builder = builder.avatar_url(url);
            }
            if let Some((data, filename)) = out_msg.file.as_ref() {
                builder = builder.add_file(CreateAttachment::bytes(data.clone(), filename.clone()));
            }

            match webhook.execute(http.as_ref(), true, builder).await {
                Ok(Some(posted)) => {
                    if out_msg.file.is_some() {
                        media_discord_id = Some(posted.id.to_string());
                    }
                    if let Err(e) = state.record_message(
                        &posted.id.to_string(),
                        info.id.as_str(),
                        &chat_jid_str,
                        direction,
                        quote_blob.as_deref(),
                    ) {
                        log::warn!(
                            "failed to record mapping for Discord message {}: {e:#}",
                            posted.id
                        );
                    }
                    break;
                }
                Ok(None) => {
                    bail!("Discord webhook returned no message even though wait=true");
                }
                Err(e) => {
                    let code = discord_error_code(&e);
                    match code {
                        Some(10003) if !recreated_thread => {
                            log::warn!(
                                "Thread {} for chat {} was deleted (code 10003); recreating and retrying",
                                thread_id,
                                chat_jid_str
                            );
                            let _ = state.delete_chat(&chat_jid_str);
                            let rebuilt = ensure_thread(
                                state, http, client, chat, is_group, &push_name, from_me,
                            )
                            .await
                            .context("recreating deleted Discord thread")?;
                            thread_id = rebuilt.thread_id;
                            recreated_thread = true;
                            continue;
                        }
                        Some(50083) if !retried_unarchive => {
                            log::warn!(
                                "Thread {} is archived (code 50083); unarchiving and retrying",
                                thread_id
                            );
                            if let Err(ue) = thread_id
                                .edit_thread(http.as_ref(), EditThread::new().archived(false))
                                .await
                            {
                                log::warn!("failed to unarchive thread {}: {ue}", thread_id);
                            }
                            retried_unarchive = true;
                            continue;
                        }
                        Some(10015) if !retried_webhook => {
                            log::warn!("Webhook was deleted (code 10015); recreating and retrying");
                            *state.webhook.lock().await = None;
                            retried_webhook = true;
                            continue;
                        }
                        _ => {
                            return Err(anyhow::Error::new(e).context(format!(
                                "posting WhatsApp message {} to Discord thread {}",
                                info.id, thread_id
                            )));
                        }
                    }
                }
            }
        }
    }

    if media_delivered {
        if let (Some(parent_wa_id), Some(replacement_discord_id)) =
            (dual_upload_parent.as_deref(), media_discord_id.as_deref())
        {
            supersede_sd_parent(
                state,
                http,
                thread_id,
                parent_wa_id,
                &chat_jid_str,
                replacement_discord_id,
            )
            .await;
        }
    }

    log::info!(
        "WhatsApp -> Discord [{}] WA message {} posted ({} Discord message(s), sender '{}')",
        chat_jid_str,
        info.id,
        outgoing.len(),
        username
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use whatsapp_rust::waproto::protobuf::MessageField;

    use crate::config::Config;

    #[test]
    fn outgoing_splits_chunks_and_keeps_attachment_on_first() {
        let file = Some((vec![7u8, 8, 9], "photo.jpg".to_string()));
        let body = "word ".repeat(600);
        let prefix = format::quote_line("Bob", "hi @everyone");
        assert!(prefix.contains("@\u{200B}everyone"));
        let out = build_outgoing(Some(prefix.clone()), body, file);
        assert!(out.len() > 1);
        for m in &out {
            assert!(m.content.chars().count() <= format::CHUNK_MAX);
        }
        assert!(out[0].content.starts_with(&format!("{prefix}\n\n")));
        assert!(out[0].file.is_some());
        assert!(out[1..].iter().all(|m| m.file.is_none()));

        let one = build_outgoing(None, "  ".to_string(), Some((vec![1], "a.bin".to_string())));
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].content, "");
        assert!(one[0].file.is_some());

        assert!(build_outgoing(None, "   ".to_string(), None).is_empty());
    }

    #[test]
    fn payload_classification_and_placeholders() {
        let mut msg = wa::Message::default();
        msg.conversation = Some("hello".to_string());
        assert!(matches!(
            classify_payload(&msg),
            Payload::Text(Some("hello"))
        ));

        let mut msg = wa::Message::default();
        msg.location_message = MessageField::some(wa::message::LocationMessage::default());
        match classify_payload(&msg) {
            Payload::Location(loc) => assert_eq!(render_location(&loc), "[location]"),
            _ => panic!("expected location payload"),
        }

        let mut msg = wa::Message::default();
        msg.contact_message = MessageField::some(wa::message::ContactMessage::default());
        match classify_payload(&msg) {
            Payload::Contacts(cards) => assert_eq!(render_contacts(&cards), "[contact card]"),
            _ => panic!("expected contacts payload"),
        }

        let mut msg = wa::Message::default();
        msg.image_message = MessageField::some(wa::message::ImageMessage::default());
        msg.image_message.as_option_mut().unwrap().caption = Some("cap".to_string());
        match classify_payload(&msg) {
            Payload::Media(m) => {
                assert_eq!(m.kind, MediaKind::Image);
                assert_eq!(m.caption, Some("cap"));
                assert_eq!(media_attachment_filename(&m), "image.jpg");
                assert!(m.file_length.is_none());
            }
            _ => panic!("expected image media payload"),
        }

        let mut msg = wa::Message::default();
        msg.reaction_message = MessageField::some(wa::message::ReactionMessage::default());
        assert!(matches!(classify_payload(&msg), Payload::Empty));
    }

    #[test]
    fn locations_render_with_map_link_and_escape_mentions() {
        let loc = LocationPayload {
            live: false,
            latitude: Some(52.52),
            longitude: Some(13.405),
            name: Some("  Cafe  "),
            address: Some("Street 1"),
            comment: Some("Meet @everyone"),
        };
        let rendered = render_location(&loc);
        assert_eq!(
            rendered,
            "**Location**\nCafe\nStreet 1\nMeet @everyone\nhttps://www.google.com/maps/search/?api=1&query=52.52,13.405"
        );
        let out = build_outgoing(None, rendered, None);
        assert!(out[0].content.contains("@\u{200B}everyone"));

        let live = LocationPayload {
            live: true,
            latitude: Some(-33.86),
            longitude: Some(151.2),
            name: None,
            address: None,
            comment: Some("On my way"),
        };
        assert_eq!(
            render_location(&live),
            "**Live location**\nOn my way\nhttps://www.google.com/maps/search/?api=1&query=-33.86,151.2"
        );

        for (lat, lon) in [
            (None, Some(1.0)),
            (Some(1.0), None),
            (Some(f64::NAN), Some(1.0)),
            (Some(91.0), Some(0.0)),
            (Some(0.0), Some(-181.0)),
            (Some(f64::INFINITY), Some(0.0)),
        ] {
            let bad = LocationPayload {
                live: false,
                latitude: lat,
                longitude: lon,
                name: loc.name,
                address: loc.address,
                comment: loc.comment,
            };
            assert_eq!(render_location(&bad), "[location]");
        }
    }

    #[test]
    fn contacts_parse_vcard_folding_and_fallback_to_display_name() {
        let vcard = "BEGIN:VCARD\nVERSION:3.0\nFN:Bob \n Smith\nTEL;TYPE=WORK:tel:+15550101\nTEL;TYPE=CELL:+15550102\nTEL;TYPE=CELL:+15550102\nEND:VCARD";
        let card = ContactCard {
            display_name: Some("Ignored"),
            vcard: Some(vcard),
        };
        assert_eq!(
            render_contacts(&[card]),
            "**Contact**\nBob Smith\n+15550101\n+15550102"
        );

        let fallback = ContactCard {
            display_name: Some("  Carol  "),
            vcard: Some("BEGIN:VCARD\nTEL:+15550103\nEND:VCARD"),
        };
        assert_eq!(
            render_contacts(&[fallback]),
            "**Contact**\nCarol\n+15550103"
        );

        let only_name = ContactCard {
            display_name: Some("Dave"),
            vcard: None,
        };
        assert_eq!(render_contacts(&[only_name]), "**Contact**\nDave");

        let empty = ContactCard {
            display_name: Some("  "),
            vcard: Some("BEGIN:VCARD\nEND:VCARD"),
        };
        assert_eq!(render_contacts(&[empty]), "[contact card]");

        let alice = ContactCard {
            display_name: None,
            vcard: Some("BEGIN:VCARD\nFN:Alice\nTEL;TYPE=CELL:+15550100\nEND:VCARD"),
        };
        let bob = ContactCard {
            display_name: Some("Bob"),
            vcard: None,
        };
        assert_eq!(
            render_contacts(&[alice, bob]),
            "**Contacts**\nAlice\n+15550100\n\nBob"
        );
    }

    #[test]
    fn contacts_array_message_classifies_all_contacts() {
        let mut alice = wa::message::ContactMessage::default();
        alice.display_name = Some("Alice".to_string());
        alice.vcard = Some("BEGIN:VCARD\nFN:Alice\nEND:VCARD".to_string());
        let mut array = wa::message::ContactsArrayMessage::default();
        array.contacts.push(alice);
        let mut msg = wa::Message::default();
        msg.contacts_array_message = MessageField::some(array);
        match classify_payload(&msg) {
            Payload::Contacts(cards) => {
                assert_eq!(cards.len(), 1);
                assert_eq!(render_contacts(&cards), "**Contact**\nAlice");
            }
            _ => panic!("expected contacts payload"),
        }
    }

    #[test]
    fn weak_thread_names_detected() {
        let chat: Jid = "15551234567@s.whatsapp.net".parse().unwrap();
        assert!(is_weak_name("", &chat));
        assert!(is_weak_name(format::FALLBACK_THREAD_NAME, &chat));
        assert!(is_weak_name(&format::format_jid(&chat), &chat));
        assert_eq!(format::format_jid(&chat), "+15551234567");
        assert!(!is_weak_name("Alice", &chat));
    }

    fn temp_state(tag: &str) -> (BridgeState, std::path::PathBuf) {
        use std::time::{SystemTime, UNIX_EPOCH};

        use serenity::all::{ChannelId, UserId};

        let dir = std::env::temp_dir().join(format!(
            "wa-bridge-quote-{}-{}-{}",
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
    fn quoted_message_sender_attribution() {
        let (state, dir) = temp_state("sender");
        let self_pn: Jid = "15550000001@s.whatsapp.net".parse().unwrap();
        let self_lid: Jid = "999900000001@lid".parse().unwrap();
        let alice: Jid = "15550000002@s.whatsapp.net".parse().unwrap();
        let alice_lid: Jid = "999900000002@lid".parse().unwrap();
        let bob: Jid = "15550000003@s.whatsapp.net".parse().unwrap();
        let carol: Jid = "15550000004@s.whatsapp.net".parse().unwrap();

        let mut info = MessageInfo::default();
        info.source.sender = alice.clone();
        info.source.sender_alt = Some(alice_lid.clone());

        let mut cx = wa::ContextInfo::default();

        // Quoted author is us, addressed by PN or LID.
        cx.participant = Some(self_pn.to_string());
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Alice",
                false,
                "Alice"
            ),
            "You"
        );
        cx.participant = Some(self_lid.to_string());
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Alice",
                false,
                "Alice"
            ),
            "You"
        );

        // Quoting the current sender's own message uses their current push name.
        cx.participant = Some(alice_lid.to_string());
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Group",
                true,
                "Alice"
            ),
            "Alice"
        );

        // Another participant resolves through the push-name cache.
        state.remember_push_name(&bob.to_string(), "Bob");
        cx.participant = Some(bob.to_string());
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Group",
                true,
                "Alice"
            ),
            "Bob"
        );

        // Unknown participant in a group falls back to the formatted number.
        cx.participant = Some(carol.to_string());
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Group",
                true,
                "Alice"
            ),
            "+15550000004"
        );

        // No participant in a DM: the chat name is the only possible author.
        cx.participant = None;
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Alice",
                false,
                "Alice"
            ),
            "Alice"
        );

        // No participant: fall back to the stored direction of the quoted message.
        cx.stanza_id = Some("wa-self".to_string());
        state
            .record_message("d-self", "wa-self", &alice.to_string(), "self", None)
            .unwrap();
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Group",
                true,
                "Alice"
            ),
            "You"
        );

        cx.stanza_id = Some("wa-in".to_string());
        state
            .record_message("d-in", "wa-in", &alice.to_string(), "in", None)
            .unwrap();
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Group",
                true,
                "Alice"
            ),
            "Unknown"
        );

        cx.stanza_id = Some("wa-missing".to_string());
        assert_eq!(
            resolve_quote_sender(
                &state,
                &cx,
                &info,
                Some(&self_pn),
                Some(&self_lid),
                "Group",
                true,
                "Alice"
            ),
            "Unknown"
        );

        drop(state);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn dual_upload_context(
        kind: wa::message_association::AssociationType,
        parent_id: Option<&str>,
    ) -> wa::MessageContextInfo {
        let mut key = wa::MessageKey::default();
        key.id = parent_id.map(str::to_string);
        let mut assoc = wa::MessageAssociation::default();
        assoc.association_type = Some(kind);
        assoc.parent_message_key = MessageField::some(key);
        let mut ctx = wa::MessageContextInfo::default();
        ctx.message_association = MessageField::some(assoc);
        ctx
    }

    #[test]
    fn dual_upload_association_detection() {
        use wa::message_association::AssociationType;

        // Wrapped child: association lives on the outer message.
        let mut inner = wa::Message::default();
        inner.image_message = MessageField::some(wa::message::ImageMessage::default());
        let mut outer = wa::Message::default();
        outer.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::HD_IMAGE_DUAL_UPLOAD,
            Some("PARENT-IMG"),
        ));
        let mut wrapper = wa::message::FutureProofMessage::default();
        wrapper.message = MessageField::some(inner);
        outer.associated_child_message = MessageField::some(wrapper);
        assert_eq!(
            dual_upload_parent_wa_id(&outer).as_deref(),
            Some("PARENT-IMG")
        );
        assert!(outer.get_base_message().image_message.is_set());

        // Association carried on the base message itself.
        let mut video = wa::Message::default();
        video.video_message = MessageField::some(wa::message::VideoMessage::default());
        video.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::HD_VIDEO_DUAL_UPLOAD,
            Some(" PARENT-VID "),
        ));
        assert_eq!(
            dual_upload_parent_wa_id(&video).as_deref(),
            Some("PARENT-VID")
        );

        let mut hevc = wa::Message::default();
        hevc.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::HEVC_VIDEO_DUAL_UPLOAD,
            Some("PARENT-HEVC"),
        ));
        assert_eq!(
            dual_upload_parent_wa_id(&hevc).as_deref(),
            Some("PARENT-HEVC")
        );

        let mut original_image = wa::Message::default();
        original_image.image_message = MessageField::some(wa::message::ImageMessage::default());
        original_image.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::ORIGINAL_IMAGE_DUAL_UPLOAD,
            Some("PARENT-ORIG-IMG"),
        ));
        assert_eq!(
            dual_upload_parent_wa_id(&original_image).as_deref(),
            Some("PARENT-ORIG-IMG")
        );

        let mut original_video = wa::Message::default();
        original_video.video_message = MessageField::some(wa::message::VideoMessage::default());
        original_video.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::ORIGINAL_VIDEO_DUAL_UPLOAD,
            Some("PARENT-ORIG-VID"),
        ));
        assert_eq!(
            dual_upload_parent_wa_id(&original_video).as_deref(),
            Some("PARENT-ORIG-VID")
        );

        // Other associations and missing parent ids are not quality replacements.
        let mut album = wa::Message::default();
        album.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::MEDIA_ALBUM,
            Some("PARENT-ALBUM"),
        ));
        assert!(dual_upload_parent_wa_id(&album).is_none());

        let mut missing = wa::Message::default();
        missing.message_context_info = MessageField::some(dual_upload_context(
            AssociationType::HD_IMAGE_DUAL_UPLOAD,
            None,
        ));
        assert!(dual_upload_parent_wa_id(&missing).is_none());

        assert!(dual_upload_parent_wa_id(&wa::Message::default()).is_none());
    }
}
