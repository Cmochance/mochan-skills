use crate::model::DEFAULT_STATE_COLOR;
use std::path::PathBuf;
pub fn home_dir() -> PathBuf {
    env_nonempty_path("HOME")
        .or_else(|| env_nonempty_path("USERPROFILE"))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn env_nonempty_path(name: &str) -> Option<PathBuf> {
    let val = std::env::var_os(name)?;
    if val.is_empty() {
        None
    } else {
        Some(PathBuf::from(val))
    }
}

pub fn sanitize_hex_color(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim) else {
        return DEFAULT_STATE_COLOR.to_string();
    };
    let bytes = s.as_bytes();
    if bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit) {
        s.to_ascii_lowercase()
    } else {
        DEFAULT_STATE_COLOR.to_string()
    }
}

pub fn sanitize_linear_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.len() > 2048 {
        return None;
    }
    if s.bytes().any(|b| {
        b <= 0x1F
            || b == 0x7F
            || b.is_ascii_whitespace()
            || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'\\')
    }) {
        return None;
    }
    let rest = s.strip_prefix("https://linear.app")?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    if rest.contains('@') {
        return None;
    }
    Some(s.to_string())
}

pub fn truncate_utf8(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.is_ascii() {
        if s.len() <= max_chars {
            return s.to_string();
        }
        return format!("{}...", &s[..max_chars.saturating_sub(3)]);
    }
    let mut indices = s.char_indices();
    if let Some((byte_idx, _)) = indices.nth(max_chars) {
        let cut_chars = max_chars.saturating_sub(1);
        let cut_byte = s
            .char_indices()
            .nth(cut_chars)
            .map_or(byte_idx, |(idx, _)| idx);
        format!("{}…", &s[..cut_byte])
    } else {
        s.to_string()
    }
}

pub fn suggest_branch_name(identifier: &str, title: &str, branch_name: Option<&str>) -> String {
    if let Some(existing) = branch_name.map(str::trim)
        && !existing.is_empty()
        && existing.len() <= 128
        && !existing
            .bytes()
            .any(|b| b <= 0x1F || b == 0x7F || b.is_ascii_whitespace())
    {
        return existing.to_string();
    }
    let id_slug: String = identifier
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_ascii_lowercase();
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 36 {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        format!(
            "feat/{}",
            if id_slug.is_empty() {
                "issue"
            } else {
                &id_slug
            }
        )
    } else {
        format!(
            "feat/{}-{}",
            if id_slug.is_empty() {
                "issue"
            } else {
                &id_slug
            },
            trimmed
        )
    }
}
