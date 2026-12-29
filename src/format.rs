use std::ops::Range;

use whatsapp_rust::prelude::Jid;
use whatsapp_rust::wacore_binary::JidExt;

pub const THREAD_NAME_MAX: usize = 100;
pub const USERNAME_MAX: usize = 80;
pub const QUOTE_EXCERPT_MAX: usize = 120;
pub const CHUNK_MAX: usize = 1900;
pub const FALLBACK_THREAD_NAME: &str = "WhatsApp chat";
pub const FALLBACK_USERNAME: &str = "WhatsApp";
pub const SELF_USERNAME: &str = "You (WhatsApp)";
pub const MAX_CUSTOM_EMOJIS: usize = 20;
pub const MAX_DISCORD_MEDIA_LINKS: usize = 4;

/// Collapse all whitespace (including newlines/tabs) into single spaces.
pub fn single_line(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip control characters and collapse whitespace.
fn clean(input: &str) -> String {
    let filtered: String = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    single_line(&filtered)
}

/// Take at most `max` Unicode scalar values.
pub fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

fn truncate_ellipsis(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Discord thread name: 2-100 chars, no control chars.
pub fn sanitize_thread_name(raw: &str, fallback: &str) -> String {
    let mut name = clean(raw);
    name = truncate_chars(&name, THREAD_NAME_MAX).trim().to_string();
    if name.is_empty() {
        name = truncate_chars(&clean(fallback), THREAD_NAME_MAX)
            .trim()
            .to_string();
    }
    if name.is_empty() {
        name = FALLBACK_THREAD_NAME.to_string();
    }
    if name.chars().count() < 2 {
        name.push('_');
    }
    name
}

/// Webhook username: max 80 chars, must not contain "discord"/"clyde".
///
/// Discord rejects webhook usernames containing "discord" or "clyde" as a
/// case-insensitive substring, so a zero-width space is inserted inside those
/// words (they render identically). Plain "everyone"/"here" get a suffix.
pub fn sanitize_username(raw: &str) -> String {
    let mut name = clean(raw);
    name = truncate_chars(&name, USERNAME_MAX).trim().to_string();
    if name.is_empty() {
        return FALLBACK_USERNAME.to_string();
    }
    for banned in ["discord", "clyde"] {
        name = break_word_ci(&name, banned);
    }
    let lower = name.to_ascii_lowercase();
    if lower == "everyone" || lower == "here" {
        const SUFFIX: &str = " (WhatsApp)";
        let keep = USERNAME_MAX - SUFFIX.len();
        name = format!("{}{}", truncate_chars(&name, keep).trim_end(), SUFFIX);
    }
    truncate_chars(&name, USERNAME_MAX).to_string()
}

/// Insert a zero-width space after the first character of every occurrence of
/// ASCII `needle` (case-insensitive) in `haystack`, so the word is broken up
/// without changing how it looks.
fn break_word_ci(haystack: &str, needle: &str) -> String {
    let hay = haystack.as_bytes();
    let ndl = needle.as_bytes();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0usize;
    let mut last = 0usize;
    while i + ndl.len() <= hay.len() {
        if hay[i..i + ndl.len()].eq_ignore_ascii_case(ndl) {
            let first = haystack[i..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            out.push_str(&haystack[last..i + first]);
            out.push('\u{200B}');
            out.push_str(&haystack[i + first..i + ndl.len()]);
            i += ndl.len();
            last = i;
        } else {
            let step = haystack[i..]
                .chars()
                .next()
                .map(|c| c.len_utf8())
                .unwrap_or(1);
            i += step;
        }
    }
    out.push_str(&haystack[last..]);
    out
}

/// Neutralize Discord mentions so mirrored WhatsApp text can never ping anyone.
pub fn escape_mentions(input: &str) -> String {
    let s = break_word_ci(input, "@everyone");
    let s = break_word_ci(&s, "@here");
    s.replace("<@", "<@\u{200B}")
}

/// Split text into Discord-sized chunks (<= `max_chars`), preferring newline
/// and space boundaries; drops the boundary whitespace between chunks.
pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut rest = normalized.trim();
    let mut out = Vec::new();

    while !rest.is_empty() {
        if rest.chars().count() <= max_chars {
            out.push(rest.to_string());
            break;
        }
        let byte_limit = rest
            .char_indices()
            .nth(max_chars)
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let window = &rest[..byte_limit];
        let (split, skip_ws) = match window.rfind('\n') {
            Some(i) if i > 0 => (i, true),
            _ => match window.rfind(' ') {
                Some(i) if i > 0 => (i, true),
                _ => (byte_limit, false),
            },
        };
        let head = rest[..split].trim_end();
        if !head.is_empty() {
            out.push(head.to_string());
        }
        let tail = &rest[split..];
        rest = if skip_ws {
            tail.trim_start_matches([' ', '\n', '\t'])
        } else {
            tail
        };
    }

    out
}

/// `> ↪ **{sender}:** {excerpt}` markdown quote line.
pub fn quote_line(sender: &str, excerpt: &str) -> String {
    let sender_clean = clean(sender);
    let sender_short = if sender_clean.is_empty() {
        "Unknown".to_string()
    } else {
        truncate_ellipsis(&sender_clean, 48)
    };
    let excerpt_clean = clean(excerpt);
    let excerpt_short = if excerpt_clean.is_empty() {
        "[message]".to_string()
    } else {
        truncate_ellipsis(&excerpt_clean, QUOTE_EXCERPT_MAX)
    };
    format!(
        "> ↪ **{}:** {}",
        escape_mentions(&sender_short),
        escape_mentions(&excerpt_short)
    )
}

/// Display form of a JID: `+<digits>` for phone/LID chats, raw otherwise.
pub fn format_jid(jid: &Jid) -> String {
    if jid.is_pn() || jid.is_lid() {
        format!("+{}", jid.user_base())
    } else if jid.is_group() {
        "group".to_string()
    } else {
        jid.to_string()
    }
}

/// Display form of a JID string coming from protobuf fields.
pub fn format_jid_str(raw: &str) -> String {
    match raw.parse::<Jid>() {
        Ok(jid) => format_jid(&jid),
        Err(_) => raw.to_string(),
    }
}

/// Make a string safe to use as a Discord attachment filename.
pub fn sanitize_filename(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            c if c.is_control() => '_',
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').trim();
    let result = if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned.to_string()
    };
    truncate_chars(&result, 90).to_string()
}

/// Truncate a filename to `max` chars while keeping its extension when possible.
pub fn clamp_filename(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !ext.is_empty() && ext.chars().count() <= 12 => {
            let keep = max.saturating_sub(ext.chars().count() + 1);
            format!("{}.{}", truncate_chars(stem, keep.max(1)), ext)
        }
        _ => truncate_chars(name, max).to_string(),
    }
}

/// Guess a file extension from a MIME type, falling back to `fallback`.
pub fn ext_from_mime(mime: Option<&str>, fallback: &'static str) -> &'static str {
    let Some(mime) = mime else {
        return fallback;
    };
    let essence = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/heic" => "heic",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" | "video/mov" => "mov",
        "video/3gpp" | "video/3gp" => "3gp",
        "video/x-matroska" => "mkv",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/aac" => "aac",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/amr" => "amr",
        "audio/webm" => "webm",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "application/zip" => "zip",
        _ => fallback,
    }
}

pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// A Discord custom emoji (`<:name:id>` or `<a:name:id>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomEmoji {
    pub name: String,
    pub id: u64,
    pub animated: bool,
}

impl CustomEmoji {
    pub fn cdn_url(&self) -> String {
        format!(
            "https://cdn.discordapp.com/emojis/{}.{}?size=128",
            self.id,
            self.extension()
        )
    }

    pub fn mime(&self) -> &'static str {
        if self.animated {
            "image/gif"
        } else {
            "image/png"
        }
    }

    pub fn extension(&self) -> &'static str {
        if self.animated { "gif" } else { "png" }
    }

    pub fn filename(&self) -> String {
        let safe = sanitize_filename(&self.name, "emoji");
        clamp_filename(&format!("emoji_{safe}.{}", self.extension()), 100)
    }

    pub fn fallback_text(&self) -> String {
        format!(":{}:", self.name)
    }
}

/// A valid custom emoji found in Discord message content, with its byte span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmojiToken {
    pub span: Range<usize>,
    pub emoji: CustomEmoji,
}

/// An eligible Discord CDN image link found in message content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdnLinkToken {
    pub span: Range<usize>,
    pub url: String,
    pub mime: &'static str,
}

impl CdnLinkToken {
    pub fn filename(&self) -> String {
        let path = self
            .url
            .split(['?', '#'])
            .next()
            .unwrap_or(self.url.as_str());
        let raw = path.rsplit('/').next().unwrap_or("image");
        let fallback = format!("discord_image.{}", ext_from_mime(Some(self.mime), "img"));
        clamp_filename(&sanitize_filename(raw, &fallback), 120)
    }
}

/// Parse a custom emoji tag starting at byte 0 of `input`.
#[allow(clippy::type_complexity)]
pub fn parse_custom_emoji_at(input: &str) -> Option<(CustomEmoji, usize)> {
    let rest = input.strip_prefix('<')?;
    let (animated, rest) = if let Some(r) = rest.strip_prefix("a:") {
        (true, r)
    } else {
        (false, rest.strip_prefix(':')?)
    };
    let colon = rest.find(':')?;
    let name = &rest[..colon];
    if name.is_empty()
        || name.len() > 64
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    let after_name = &rest[colon + 1..];
    let gt = after_name.find('>')?;
    let id_str = &after_name[..gt];
    if id_str.is_empty() || id_str.len() > 20 || !id_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let id: u64 = id_str.parse().ok()?;
    if id == 0 {
        return None;
    }
    let consumed = input.len() - after_name[gt + 1..].len();
    Some((
        CustomEmoji {
            name: name.to_string(),
            id,
            animated,
        },
        consumed,
    ))
}

/// Find every valid custom emoji tag in order. Malformed tags are ignored so
/// they stay untouched in the rendered text.
pub fn find_custom_emojis(content: &str) -> Vec<EmojiToken> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = content[pos..].find('<') {
        let start = pos + rel;
        if let Some((emoji, len)) = parse_custom_emoji_at(&content[start..]) {
            out.push(EmojiToken {
                span: start..start + len,
                emoji,
            });
            pos = start + len;
        } else {
            pos = start + 1;
        }
    }
    out
}

const CDN_ATTACHMENT_PREFIXES: [&str; 2] = [
    "https://cdn.discordapp.com/attachments/",
    "https://media.discordapp.net/attachments/",
];

fn cdn_image_mime(url: &str) -> Option<&'static str> {
    let rest = CDN_ATTACHMENT_PREFIXES
        .iter()
        .find_map(|prefix| url.strip_prefix(prefix))?;
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    let mut parts = path.split('/');
    let channel_id = parts.next()?;
    let attachment_id = parts.next()?;
    let filename = parts.next()?;
    if parts.next().is_some()
        || channel_id.is_empty()
        || attachment_id.is_empty()
        || !channel_id.bytes().all(|b| b.is_ascii_digit())
        || !attachment_id.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let (stem, ext) = filename.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    }
}

fn trim_url_tail(content: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let last = content[start..end]
            .chars()
            .next_back()
            .expect("non-empty url slice");
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Find Discord CDN image/GIF attachment URLs in content. Only HTTPS links on
/// `cdn.discordapp.com` / `media.discordapp.net` under `/attachments/` with an
/// image extension are eligible. `<url>` wrappers are included in the span.
pub fn find_discord_image_links(content: &str) -> Vec<CdnLinkToken> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = content[pos..].find("https://") {
        let start = pos + rel;
        let raw_end = content[start..]
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || matches!(*ch, '<' | '>' | '"' | '\'' | '`'))
            .map(|(off, _)| start + off)
            .unwrap_or(content.len());
        let url_end = trim_url_tail(content, start, raw_end);
        if url_end > start {
            let url = &content[start..url_end];
            if let Some(mime) = cdn_image_mime(url) {
                let mut span_start = start;
                let mut span_end = url_end;
                if content[..start].ends_with('<') && content[url_end..].starts_with('>') {
                    span_start -= 1;
                    span_end += 1;
                }
                out.push(CdnLinkToken {
                    span: span_start..span_end,
                    url: url.to_string(),
                    mime,
                });
            }
        }
        pos = raw_end.max(start + "https://".len());
    }
    out
}

/// Clean one line after token removals. Returns `None` when removals emptied
/// the line. Whitespace is collapsed only next to a removal; untouched text
/// keeps its indentation and spacing.
fn cleanup_removed_line(line: &str, removed: char) -> Option<String> {
    if !line.contains(removed) {
        return Some(line.to_string());
    }
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != removed {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let mut had_space = false;
        let mut j = i;
        while j < chars.len() && (chars[j] == removed || chars[j] == ' ' || chars[j] == '\t') {
            if chars[j] != removed {
                had_space = true;
            }
            j += 1;
        }
        let trimmed = out.trim_end_matches([' ', '\t']).len();
        if trimmed != out.len() {
            had_space = true;
        }
        out.truncate(trimmed);
        let left_exists = !out.is_empty();
        let right_exists = j < chars.len();
        if left_exists && right_exists && had_space {
            out.push(' ');
        }
        i = j;
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Tidy text after removing Discord tokens: drop lines emptied by removals,
/// collapse whitespace only around removed tokens, and trim leading/trailing
/// blank lines. Untouched formatting stays verbatim.
fn tidy_content(raw: &str, removed: char) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized
        .split('\n')
        .filter_map(|line| cleanup_removed_line(line, removed))
        .collect();
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Rebuild Discord message content after fetching tokens.
///
/// Forwarded emoji tags and forwarded CDN links are removed. Emoji tags that
/// were not forwarded (over the cap or failed) become `:name:` text. Unforwarded
/// links stay verbatim. Returns an empty string when nothing visible remains.
pub fn render_discord_content(
    content: &str,
    emojis: &[EmojiToken],
    forwarded_emojis: &[bool],
    links: &[CdnLinkToken],
    forwarded_links: &[bool],
) -> String {
    let removed = (0xE000u32..=0xF8FF)
        .filter_map(char::from_u32)
        .find(|c| !content.contains(*c))
        .unwrap_or('\u{FFFC}');

    let mut edits: Vec<(Range<usize>, Option<String>)> = Vec::new();
    for (token, forwarded) in emojis.iter().zip(forwarded_emojis) {
        if *forwarded {
            edits.push((token.span.clone(), None));
        } else {
            edits.push((token.span.clone(), Some(token.emoji.fallback_text())));
        }
    }
    for (token, forwarded) in links.iter().zip(forwarded_links) {
        if *forwarded {
            edits.push((token.span.clone(), None));
        }
    }
    edits.sort_by_key(|(span, _)| span.start);

    let mut out = String::with_capacity(content.len());
    let mut cursor = 0usize;
    for (span, replacement) in edits {
        if span.start < cursor || span.end > content.len() {
            continue;
        }
        out.push_str(&content[cursor..span.start]);
        match replacement {
            Some(text) => out.push_str(&text),
            None => out.push(removed),
        }
        cursor = span.end;
    }
    out.push_str(&content[cursor..]);
    tidy_content(&out, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_name_rules() {
        assert_eq!(sanitize_thread_name("  Alice\n Smith ", "x"), "Alice Smith");
        assert_eq!(sanitize_thread_name("", "Bob"), "Bob");
        assert_eq!(sanitize_thread_name("", ""), FALLBACK_THREAD_NAME);
        assert_eq!(sanitize_thread_name("A", "x"), "A_");
        let long = "x".repeat(200);
        assert_eq!(sanitize_thread_name(&long, "x").chars().count(), 100);
    }

    #[test]
    fn username_rules() {
        assert_eq!(sanitize_username("Alice"), "Alice");
        assert_eq!(sanitize_username("  "), FALLBACK_USERNAME);
        let d = sanitize_username("Discord User");
        assert!(!d.to_ascii_lowercase().contains("discord"));
        assert!(!d.to_ascii_lowercase().contains("clyde"));
        assert!(d.chars().count() <= 80);
        assert_eq!(d.replace('\u{200B}', ""), "Discord User");
        let c = sanitize_username("Clyde");
        assert_eq!(c.replace('\u{200B}', ""), "Clyde");
        assert!(!c.to_ascii_lowercase().contains("clyde"));
        assert_eq!(sanitize_username("everyone"), "everyone (WhatsApp)");
        assert_eq!(sanitize_username("You (WhatsApp)"), SELF_USERNAME);
        let long = "y".repeat(200);
        assert!(sanitize_username(&long).chars().count() <= 80);
        // Banned word at the truncation edge stays neutralized.
        let edge = format!("{}Discord", "z".repeat(73));
        let e = sanitize_username(&edge);
        assert!(!e.to_ascii_lowercase().contains("discord"));
        assert!(e.chars().count() <= 80);
    }

    #[test]
    fn mention_escaping() {
        let e = escape_mentions("hi @everyone and @HeRe <@123> <@&456>");
        assert!(e.contains("@\u{200B}everyone"));
        assert!(e.contains("@\u{200B}HeRe"));
        assert!(e.contains("<@\u{200B}123>"));
        assert!(e.contains("<@\u{200B}&456>"));
    }

    #[test]
    fn chunking_respects_limit_and_content() {
        let text = "word ".repeat(1000);
        let chunks = chunk_text(&text, 100);
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(c.chars().count() <= 100);
        }
        assert_eq!(
            chunks
                .iter()
                .map(|c| c.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            text.trim()
        );

        let long_word = "a".repeat(250);
        let chunks = chunk_text(&long_word, 100);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks.concat(), long_word);

        let lines = (0..200)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = chunk_text(&lines, 50);
        for c in &chunks {
            assert!(c.chars().count() <= 50);
        }
        assert_eq!(chunks.join("\n"), lines);

        assert!(chunk_text("   ", 100).is_empty());
        assert_eq!(chunk_text("hello", 100), vec!["hello".to_string()]);
    }

    #[test]
    fn quote_line_format() {
        let q = quote_line("Alice", "hello\nworld");
        assert_eq!(q, "> ↪ **Alice:** hello world");
        let long = "z".repeat(300);
        let q = quote_line("Bob", &long);
        assert!(q.chars().count() < 160);
        assert!(q.ends_with('…'));
    }

    #[test]
    fn filename_sanitizing() {
        assert_eq!(sanitize_filename("../../etc/passwd", "file.bin"), "passwd");
        assert_eq!(sanitize_filename("a:b*c?.png", "file.bin"), "a_b_c_.png");
        assert_eq!(sanitize_filename("", "file.bin"), "file.bin");
        assert_eq!(clamp_filename("abcdefghij.txt", 10), "abcdef.txt");
        assert_eq!(clamp_filename("short.txt", 30), "short.txt");
        assert_eq!(
            clamp_filename("averyveryverylongname", 8).chars().count(),
            8
        );
    }

    #[test]
    fn custom_emoji_parsing_and_cdn_urls() {
        let e = CustomEmoji {
            name: "party_blob".to_string(),
            id: 123456789012345678,
            animated: false,
        };
        assert_eq!(
            e.cdn_url(),
            "https://cdn.discordapp.com/emojis/123456789012345678.png?size=128"
        );
        assert_eq!(e.mime(), "image/png");
        assert_eq!(e.filename(), "emoji_party_blob.png");
        assert_eq!(e.fallback_text(), ":party_blob:");

        let a = CustomEmoji {
            name: "spin".to_string(),
            id: 42,
            animated: true,
        };
        assert_eq!(
            a.cdn_url(),
            "https://cdn.discordapp.com/emojis/42.gif?size=128"
        );
        assert_eq!(a.mime(), "image/gif");
        assert_eq!(a.filename(), "emoji_spin.gif");

        let content =
            "hi <:party_blob:123456789012345678> <a:spin:42> 🎉 <:bad> <:x:abc> <a:y:0> <:z:7";
        let found = find_custom_emojis(content);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].emoji, e);
        assert_eq!(
            &content[found[0].span.clone()],
            "<:party_blob:123456789012345678>"
        );
        assert_eq!(found[1].emoji, a);
        assert_eq!(&content[found[1].span.clone()], "<a:spin:42>");

        let dup = find_custom_emojis("<:a:1><:a:1>");
        assert_eq!(dup.len(), 2);
        assert_eq!(dup[0].emoji, dup[1].emoji);
    }

    #[test]
    fn content_rendering_for_emoji_and_links() {
        let content =
            "Hi <:a:1> and <:b:2> https://cdn.discordapp.com/attachments/11/22/cat.png?ex=1";
        let emojis = find_custom_emojis(content);
        let links = find_discord_image_links(content);
        assert_eq!(emojis.len(), 2);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].mime, "image/png");
        assert_eq!(links[0].filename(), "cat.png");

        let cleaned = render_discord_content(content, &emojis, &[true, true], &links, &[true]);
        assert_eq!(cleaned, "Hi and");

        let fallback = render_discord_content(content, &emojis, &[true, false], &links, &[false]);
        assert_eq!(
            fallback,
            "Hi and :b: https://cdn.discordapp.com/attachments/11/22/cat.png?ex=1"
        );

        let only_content = "<:a:1> <:b:2>";
        let only_tokens = find_custom_emojis(only_content);
        let emoji_only =
            render_discord_content(only_content, &only_tokens, &[true, true], &[], &[]);
        assert_eq!(emoji_only, "");

        let one = "<:a:1>";
        let one_token = find_custom_emojis(one);
        let failed_only = render_discord_content(one, &one_token, &[false], &[], &[]);
        assert_eq!(failed_only, ":a:");

        let malformed = "<:bad> <:x:abc>";
        assert_eq!(
            render_discord_content(malformed, &find_custom_emojis(malformed), &[], &[], &[]),
            malformed
        );
        let unicode = "hello 🎉 <:a:1>";
        let e = find_custom_emojis(unicode);
        assert_eq!(
            render_discord_content(unicode, &e, &[true], &[], &[]),
            "hello 🎉"
        );
    }

    #[test]
    fn cdn_link_filtering_and_spans() {
        let ok1 = "https://cdn.discordapp.com/attachments/111/222/photo.JPG?ex=1&is=2&hm=3";
        let ok2 = "https://media.discordapp.net/attachments/333/444/anim.gif";
        let bad_host = "https://evil.example/attachments/111/222/x.png";
        let bad_path = "https://cdn.discordapp.com/emojis/123.png";
        let bad_ext = "https://cdn.discordapp.com/attachments/111/222/file.txt";
        let bad_scheme = "http://cdn.discordapp.com/attachments/111/222/x.png";
        let content = format!("a {ok1}, {bad_host} <{ok2}> {bad_path} {bad_ext} {bad_scheme} end");
        let links = find_discord_image_links(&content);
        assert_eq!(links.len(), 2);
        assert_eq!(&content[links[0].span.clone()], ok1);
        assert_eq!(links[0].mime, "image/jpeg");
        assert_eq!(links[0].filename(), "photo.JPG");
        assert_eq!(&content[links[1].span.clone()], format!("<{ok2}>"));
        assert_eq!(links[1].mime, "image/gif");
        assert_eq!(links[1].url, ok2);

        let cleaned = render_discord_content(&content, &[], &[], &links, &[true, true]);
        assert_eq!(
            cleaned,
            format!("a , {bad_host} {bad_path} {bad_ext} {bad_scheme} end")
        );
    }

    #[test]
    fn content_cleanup_preserves_untouched_formatting() {
        let content =
            "```\n  fn main() {\n    let x = 1;    // keep\n  }\n```\n<:a:1>\n<:b:2> tail";
        let emojis = find_custom_emojis(content);
        let cleaned = render_discord_content(content, &emojis, &[true, true], &[], &[]);
        assert_eq!(
            cleaned,
            "```\n  fn main() {\n    let x = 1;    // keep\n  }\n```\ntail"
        );

        let spaces = "hello      world <:a:1>";
        let tokens = find_custom_emojis(spaces);
        assert_eq!(
            render_discord_content(spaces, &tokens, &[true], &[], &[]),
            "hello      world"
        );

        let link_only = "line\nhttps://cdn.discordapp.com/attachments/1/2/x.png\nnext";
        let links = find_discord_image_links(link_only);
        assert_eq!(
            render_discord_content(link_only, &[], &[], &links, &[true]),
            "line\nnext"
        );
    }

    #[test]
    fn emoji_and_link_caps_keep_extras_visible() {
        let emoji_content: String = (0..25)
            .map(|i| format!("<:e{i}:{}>", i + 1))
            .collect::<Vec<_>>()
            .join(" ");
        let emojis = find_custom_emojis(&emoji_content);
        assert_eq!(emojis.len(), 25);
        let mut forwarded = vec![false; emojis.len()];
        forwarded[..MAX_CUSTOM_EMOJIS].fill(true);
        let cleaned = render_discord_content(&emoji_content, &emojis, &forwarded, &[], &[]);
        assert_eq!(
            cleaned,
            (MAX_CUSTOM_EMOJIS..25)
                .map(|i| format!(":e{i}:"))
                .collect::<Vec<_>>()
                .join(" ")
        );

        let link_content: String = (0..5)
            .map(|i| format!("https://cdn.discordapp.com/attachments/1/2/p{i}.png"))
            .collect::<Vec<_>>()
            .join(" ");
        let links = find_discord_image_links(&link_content);
        assert_eq!(links.len(), 5);
        let mut forwarded = vec![false; links.len()];
        forwarded[..MAX_DISCORD_MEDIA_LINKS].fill(true);
        let cleaned = render_discord_content(&link_content, &[], &[], &links, &forwarded);
        assert_eq!(cleaned, "https://cdn.discordapp.com/attachments/1/2/p4.png");
    }
}
