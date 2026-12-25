use whatsapp_rust::prelude::Jid;
use whatsapp_rust::wacore_binary::JidExt;

pub const THREAD_NAME_MAX: usize = 100;
pub const USERNAME_MAX: usize = 80;
pub const QUOTE_EXCERPT_MAX: usize = 120;
pub const CHUNK_MAX: usize = 1900;
pub const FALLBACK_THREAD_NAME: &str = "WhatsApp chat";
pub const FALLBACK_USERNAME: &str = "WhatsApp";
pub const SELF_USERNAME: &str = "You (WhatsApp)";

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
}
