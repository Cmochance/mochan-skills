//! Unicode display width, ANSI/OSC escape sanitization, truncation, and path shortening.

use unicode_width::UnicodeWidthChar;

pub const RESET: &str = "\x1b[0m";

fn is_csi_param_byte(b: u8) -> bool {
    (0x30..=0x3f).contains(&b)
}

fn is_csi_intermediate_byte(b: u8) -> bool {
    (0x20..=0x2f).contains(&b)
}

fn is_csi_final_byte(b: u8) -> bool {
    (0x40..=0x7e).contains(&b)
}

/// If `bytes[i..]` starts with an ANSI CSI sequence `\x1b\[[0-9;?]*[ -/]*[@-~]`, return end index.
fn match_csi(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&0x1b) || bytes.get(i + 1) != Some(&b'[') {
        return None;
    }
    let mut pos = i + 2;
    while pos < bytes.len() && is_csi_param_byte(bytes[pos]) {
        pos += 1;
    }
    while pos < bytes.len() && is_csi_intermediate_byte(bytes[pos]) {
        pos += 1;
    }
    if pos < bytes.len() && is_csi_final_byte(bytes[pos]) {
        Some(pos + 1)
    } else {
        None
    }
}

/// Strip ANSI CSI sequences (`\x1b\[[0-9;?]*[ -/]*[@-~]`).
pub fn strip_ansi_csi(text: &str) -> String {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if bytes[i] == 0x1b
            && let Some(end) = match_csi(bytes, i)
        {
            i = end;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Validate that `val` consists solely of zero or more SGR sequences `(?:\x1b\[[0-9;]*m)*`.
pub fn is_valid_sgr(val: &str) -> bool {
    let bytes = val.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        if bytes[i] != 0x1b || bytes.get(i + 1) != Some(&b'[') {
            return false;
        }
        i += 2;
        while i < n && (bytes[i].is_ascii_digit() || bytes[i] == b';') {
            i += 1;
        }
        if bytes.get(i) != Some(&b'm') {
            return false;
        }
        i += 1;
    }
    true
}

/// Match any dangerous terminal escape sequence (OSC, DCS/SOS/PM/APC, CSI, 2-byte ESC, C1 OSC/CSI).
fn match_escape_sequence(text: &str, i: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    if bytes[i] == 0x1b {
        let next = *bytes.get(i + 1)?;
        // OSC: \x1b][^\x07\x1b]*(?:\x07|\x1b\\)
        if next == b']' {
            let mut pos = i + 2;
            while pos < n {
                if bytes[pos] == 0x07 {
                    return Some(pos + 1);
                }
                if bytes[pos] == 0x1b {
                    if bytes.get(pos + 1) == Some(&b'\\') {
                        return Some(pos + 2);
                    }
                    break;
                }
                pos += 1;
            }
            return None;
        }
        // DCS / SOS / PM / APC: \x1b[PX^_][^\x1b]*\x1b\\
        if matches!(next, b'P' | b'X' | b'^' | b'_') {
            let mut pos = i + 2;
            while pos < n {
                if bytes[pos] == 0x1b {
                    if bytes.get(pos + 1) == Some(&b'\\') {
                        return Some(pos + 2);
                    }
                    break;
                }
                pos += 1;
            }
            return None;
        }
        // CSI
        if next == b'[' {
            return match_csi(bytes, i);
        }
        // 2-byte ESC: \x1b[@-Z\\-_]
        if (b'@'..=b'Z').contains(&next) || matches!(next, b'\\' | b']' | b'^' | b'_') {
            return Some(i + 2);
        }
        return None;
    }

    // C1 OSC (\u{009d} = 0xC2 0x9D) and C1 CSI (\u{009b} = 0xC2 0x9B)
    let ch = text[i..].chars().next()?;
    if ch == '\u{009d}' {
        let mut pos = i + ch.len_utf8();
        while pos < n {
            let c = text[pos..].chars().next()?;
            let next_pos = pos + c.len_utf8();
            if c == '\x07' || c == '\u{009c}' {
                return Some(next_pos);
            }
            pos = next_pos;
        }
        return None;
    }
    if ch == '\u{009b}' {
        let mut pos = i + ch.len_utf8();
        while pos < n && is_csi_param_byte(bytes[pos]) {
            pos += 1;
        }
        while pos < n && is_csi_intermediate_byte(bytes[pos]) {
            pos += 1;
        }
        if pos < n && is_csi_final_byte(bytes[pos]) {
            return Some(pos + 1);
        }
    }
    None
}

/// Strip ANSI/OSC/DCS/C1 escape sequences, replace line/tab breaks with single spaces,
/// and remove all remaining Unicode control characters (Cc).
pub fn sanitize_single_line(text: &str, strip: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let n = text.len();
    let mut stripped = String::with_capacity(n);
    let mut i = 0;
    while i < n {
        if let Some(end) = match_escape_sequence(text, i) {
            i = end;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            stripped.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    let mut cleaned = String::with_capacity(stripped.len());
    let mut in_ws_break = false;
    for ch in stripped.chars() {
        if matches!(ch, '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}') {
            if !in_ws_break {
                cleaned.push(' ');
                in_ws_break = true;
            }
            continue;
        }
        in_ws_break = false;
        if ch.is_control() {
            continue;
        }
        cleaned.push(ch);
    }

    if strip {
        cleaned.trim().to_string()
    } else {
        cleaned
    }
}

/// Return terminal cell width of a single Unicode scalar value (statusline bar rules).
pub fn char_width(ch: char) -> usize {
    if ch.is_control() || matches!(ch, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}') {
        return 0;
    }
    ch.width().unwrap_or(0)
}

/// Return terminal cell width for pet/bubble text (treats emoji blocks as width 2).
pub fn pet_char_width(ch: char) -> usize {
    if ch.is_control() || matches!(ch, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}') {
        return 0;
    }
    let w = ch.width().unwrap_or(0);
    if w == 0 {
        return 0;
    }
    if w >= 2 {
        return 2;
    }
    let cp = ch as u32;
    if (0x1F300..=0x1FAFF).contains(&cp) || (0x2600..=0x27BF).contains(&cp) {
        return 2;
    }
    1
}

/// Calculate terminal display width after stripping ANSI CSI sequences.
pub fn display_width(text: &str) -> usize {
    let plain = strip_ansi_csi(text);
    let mut width = 0usize;
    let mut after_zwj = false;
    for ch in plain.chars() {
        if ch == '\u{200d}' {
            after_zwj = true;
            continue;
        }
        let cw = char_width(ch);
        if cw == 0 {
            continue;
        }
        if after_zwj {
            after_zwj = false;
            continue;
        }
        width += cw;
    }
    width
}

/// Calculate terminal display width using pet/bubble width rules.
pub fn pet_display_width(text: &str) -> usize {
    let plain = strip_ansi_csi(text);
    let mut total = 0usize;
    let mut in_zwj = false;
    for ch in plain.chars() {
        if ch == '\u{200d}' {
            in_zwj = true;
            continue;
        }
        if matches!(ch, '\u{fe0e}' | '\u{fe0f}') {
            continue;
        }
        let w = pet_char_width(ch);
        if in_zwj {
            if w > 0 {
                in_zwj = false;
            }
            continue;
        }
        total += w;
    }
    total
}

/// Truncate text from the left with a leading `…` so its display width fits `max_w`.
pub fn truncate_left_ellipsis(text: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if display_width(text) <= max_w {
        return text.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }

    let chars: Vec<char> = text.chars().collect();
    let mut kept: Vec<String> = Vec::new();
    let mut acc = 1usize; // reserve 1 col for "…"
    let mut idx = chars.len() as isize - 1;

    while idx >= 0 {
        let cluster_end = (idx + 1) as usize;
        while idx > 0 && char_width(chars[idx as usize]) == 0 {
            idx -= 1;
        }
        let mut cluster_start = idx as usize;
        while cluster_start >= 2 && chars[cluster_start - 1] == '\u{200d}' {
            cluster_start -= 2;
            while cluster_start > 0 && char_width(chars[cluster_start]) == 0 {
                cluster_start -= 1;
            }
        }
        let cluster: String = chars[cluster_start..cluster_end].iter().collect();
        let cw = display_width(&cluster);
        if acc + cw > max_w {
            break;
        }
        kept.push(cluster);
        acc += cw;
        idx = cluster_start as isize - 1;
    }

    let mut tail = String::new();
    for seg in kept.into_iter().rev() {
        tail.push_str(&seg);
    }
    let trimmed_tail = tail.trim_start_matches(|c| char_width(c) == 0);
    format!("…{trimmed_tail}")
}

/// Truncate text on the right with a trailing `…` to fit within `max_w` (pet bubble rules).
pub fn truncate_right_ellipsis(text: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if pet_display_width(text) <= max_w {
        return text.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut acc = 0usize;
    let limit = max_w - 1;
    let mut in_zwj = false;

    for ch in text.chars() {
        if ch == '\u{200d}' {
            in_zwj = true;
            if !out.is_empty() {
                out.push(ch);
            }
            continue;
        }
        if matches!(ch, '\u{fe0e}' | '\u{fe0f}') {
            if !out.is_empty() {
                out.push(ch);
            }
            continue;
        }
        let w = pet_char_width(ch);
        if in_zwj {
            if !out.is_empty() {
                out.push(ch);
            }
            if w > 0 {
                in_zwj = false;
            }
            continue;
        }
        if w == 0 {
            if !out.is_empty() {
                out.push(ch);
            }
            continue;
        }
        if acc + w > limit {
            break;
        }
        out.push(ch);
        acc += w;
    }
    format!("{}…", out.trim_end())
}

/// Progressively shorten a display path while keeping the final segment recognizable.
pub fn shorten_path(path_text: &str, max_w: usize, abbreviate_parents: bool) -> String {
    if max_w == 0 {
        return String::new();
    }
    if display_width(path_text) <= max_w {
        return path_text.to_string();
    }

    let is_tilde = path_text.starts_with("~/") || path_text == "~";
    let is_abs = path_text.starts_with('/');
    let stripped = if let Some(rest) = path_text.strip_prefix("~/") {
        rest
    } else {
        path_text.trim_start_matches('/')
    };
    let parts: Vec<&str> = stripped.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return truncate_left_ellipsis(path_text, max_w);
    }

    let prefix = if is_tilde {
        "~/"
    } else if is_abs {
        "/"
    } else {
        ""
    };

    if parts.len() > 1 {
        if abbreviate_parents {
            let mut abbrev: Vec<String> = parts[..parts.len() - 1]
                .iter()
                .filter_map(|p| p.chars().next().map(|c| c.to_string()))
                .collect();
            if let Some(last) = parts.last() {
                abbrev.push((*last).to_string());
            }
            let candidate = format!("{prefix}{}", abbrev.join("/"));
            if display_width(&candidate) <= max_w {
                return candidate;
            }
        }

        for idx in 1..parts.len() {
            let tail = parts[idx..].join("/");
            let cand = format!("…/{tail}");
            if display_width(&cand) <= max_w {
                return cand;
            }
        }
    }

    let base = parts[parts.len() - 1];
    if display_width(base) <= max_w {
        return base.to_string();
    }
    truncate_left_ellipsis(base, max_w)
}

/// Percent-decode a URI path string (UTF-8 lossy on non-UTF-8 byte escapes).
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
