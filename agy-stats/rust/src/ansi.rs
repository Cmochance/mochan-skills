//! ANSI styling constants, Unicode display width calculation, narrow-width wrapping,
//! run-length ANSI cell deduplication, and terminal width detection.

use std::env;
use unicode_width::UnicodeWidthChar;

pub const RESET: &str = "\x1b[0m";
pub const BOLD: &str = "\x1b[1m";
pub const C_TITLE: &str = "\x1b[38;5;111m";
pub const C_MUTED: &str = "\x1b[38;5;244m";
pub const C_SEP: &str = "\x1b[38;5;240m";
pub const C_TEXT: &str = "\x1b[38;5;252m";
pub const C_GREEN: &str = "\x1b[38;5;114m";
pub const C_AMBER: &str = "\x1b[38;5;215m";
pub const C_RED: &str = "\x1b[38;5;203m";
pub const C_SKY: &str = "\x1b[38;5;117m";
pub const C_TEAL: &str = "\x1b[38;5;79m";
pub const C_PURPLE: &str = "\x1b[38;5;141m";

pub const HEAT_LEVELS: [&str; 5] = [
    "\x1b[38;5;238m", // 0: empty
    "\x1b[38;5;22m",  // 1: low
    "\x1b[38;5;28m",  // 2: medium-low
    "\x1b[38;5;34m",  // 3: medium-high
    "\x1b[38;5;114m", // 4: high
];

pub const MODEL_COLORS: [&str; 8] = [
    "\x1b[38;5;114m", // green
    "\x1b[38;5;117m", // sky
    "\x1b[38;5;141m", // purple
    "\x1b[38;5;215m", // amber
    "\x1b[38;5;79m",  // teal
    "\x1b[38;5;204m", // pink
    "\x1b[38;5;221m", // yellow
    "\x1b[38;5;111m", // blue
];

/// Match an ECMA-48 CSI escape sequence (`\x1b\[[0-9;]*[A-Za-z]`) starting at byte index `pos`.
fn match_ansi_csi(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos + 2 >= bytes.len() || bytes[pos] != 0x1b || bytes[pos + 1] != b'[' {
        return None;
    }
    let mut j = pos + 2;
    while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
        j += 1;
    }
    if j < bytes.len() && bytes[j].is_ascii_alphabetic() {
        Some(j + 1)
    } else {
        None
    }
}

/// Remove ANSI CSI escape sequences from a string.
pub fn strip_ansi(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = match_ansi_csi(bytes, i) {
            i = end;
            continue;
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Return terminal cell width of a single Unicode character (matching Python `char_display_width`).
pub fn char_display_width(ch: char) -> usize {
    ch.width().unwrap_or(1)
}

/// Return visible terminal column width of a string, ignoring ANSI sequences.
pub fn visible_len(s: &str) -> usize {
    strip_ansi(s).chars().map(char_display_width).sum()
}

/// Truncate plain text to at most `max_w` display columns, adding ellipsis if needed.
pub fn truncate_text(text: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if visible_len(text) <= max_w {
        return text.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    let limit = max_w - 1;
    for ch in text.chars() {
        let cw = char_display_width(ch);
        if used + cw > limit {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

/// Truncate or right-pad plain text to exact display column width.
pub fn pad_text(text: &str, width: usize) -> String {
    let t = truncate_text(text, width);
    let rem = width.saturating_sub(visible_len(&t));
    if rem == 0 {
        t
    } else {
        format!("{t}{}", " ".repeat(rem))
    }
}

/// Safely truncate an ANSI-styled line to at most `max_w` visible columns without breaking escapes.
pub fn truncate_ansi_line(line: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if visible_len(line) <= max_w {
        return line.to_string();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut used = 0usize;
    let mut has_ansi = false;
    let mut pos = 0usize;
    let limit = if max_w > 1 { max_w - 1 } else { max_w };

    while pos < bytes.len() {
        if let Some(end) = match_ansi_csi(bytes, pos) {
            out.push_str(&line[pos..end]);
            has_ansi = true;
            pos = end;
            continue;
        }
        let Some(ch) = line[pos..].chars().next() else {
            break;
        };
        let cw = char_display_width(ch);
        if used + cw > limit {
            if max_w > 1 {
                out.push('…');
            }
            break;
        }
        out.push(ch);
        used += cw;
        pos += ch.len_utf8();
    }
    if has_ansi {
        out.push_str(RESET);
    }
    out
}

/// Pack ANSI-styled segments into lines whose visible width stays within `effective_w`.
pub fn wrap_segments(
    segments: &[String],
    effective_w: usize,
    indent: &str,
    sep: &str,
) -> Vec<String> {
    let indent_w = visible_len(indent);
    let sep_w = visible_len(sep);
    let mut result = Vec::new();
    let mut cur_parts: Vec<&str> = Vec::new();
    let mut cur_w = indent_w;

    for seg in segments {
        let seg_w = visible_len(seg);
        if cur_parts.is_empty() {
            cur_parts.push(seg.as_str());
            cur_w = indent_w + seg_w;
        } else if cur_w + sep_w + seg_w <= effective_w {
            cur_parts.push(sep);
            cur_parts.push(seg.as_str());
            cur_w += sep_w + seg_w;
        } else {
            let mut line = String::from(indent);
            for p in &cur_parts {
                line.push_str(p);
            }
            result.push(truncate_ansi_line(&line, effective_w));
            cur_parts.clear();
            cur_parts.push(seg.as_str());
            cur_w = indent_w + seg_w;
        }
    }
    if !cur_parts.is_empty() {
        let mut line = String::from(indent);
        for p in &cur_parts {
            line.push_str(p);
        }
        result.push(truncate_ansi_line(&line, effective_w));
    }
    result
}

/// Wrap plain text by words onto lines <= `effective_w`, applying optional ANSI style per line.
pub fn wrap_plain_line(text: &str, effective_w: usize, indent: &str, style: &str) -> Vec<String> {
    let max_body = effective_w.saturating_sub(visible_len(indent)).max(1);
    let fmt_line = |body: &str| {
        if style.is_empty() {
            format!("{indent}{body}")
        } else {
            format!("{indent}{style}{body}{RESET}")
        }
    };
    if visible_len(text) <= max_body {
        return vec![fmt_line(text)];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        if cur.is_empty() {
            cur = if visible_len(word) <= max_body {
                word.to_string()
            } else {
                truncate_text(word, max_body)
            };
        } else if visible_len(&cur) + 1 + visible_len(word) <= max_body {
            cur.push(' ');
            cur.push_str(word);
        } else {
            out.push(fmt_line(&cur));
            cur = if visible_len(word) <= max_body {
                word.to_string()
            } else {
                truncate_text(word, max_body)
            };
        }
    }
    if !cur.is_empty() {
        out.push(fmt_line(&cur));
    }
    out
}

/// Render `(ansi_color, glyph)` cells separated by single spaces with run-length ANSI dedup.
pub fn render_colored_cells(cells: &[(Option<&str>, &str)]) -> String {
    let mut end = cells.len();
    while end > 0 && cells[end - 1].0.is_none() {
        end -= 1;
    }
    if end == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut cur_color: Option<&str> = None;
    for (idx, &(color, glyph)) in cells[..end].iter().enumerate() {
        let sep = if idx + 1 < end { " " } else { "" };
        let Some(c) = color else {
            out.push_str(glyph);
            out.push_str(sep);
            continue;
        };
        if cur_color != Some(c) {
            out.push_str(c);
            cur_color = Some(c);
        }
        out.push_str(glyph);
        out.push_str(sep);
    }
    if cur_color.is_some() {
        out.push_str(RESET);
    }
    out
}

/// Render a progress bar with minimal ANSI transitions.
pub fn render_bar(filled: usize, total: usize, fill_color: &str) -> String {
    let filled = filled.min(total);
    let empty = total - filled;
    let mut out = String::new();
    if filled > 0 {
        out.push_str(fill_color);
        for _ in 0..filled {
            out.push('█');
        }
    }
    if empty > 0 {
        out.push_str(C_SEP);
        for _ in 0..empty {
            out.push('░');
        }
    }
    if !out.is_empty() {
        out.push_str(RESET);
    }
    out
}

pub const MAX_RENDER_WIDTH: usize = 4096;

fn detect_terminal_columns() -> usize {
    if let Ok(cols_str) = env::var("COLUMNS")
        && let Ok(c) = cols_str.trim().parse::<usize>()
        && c > 0
    {
        return c.min(MAX_RENDER_WIDTH);
    }
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `TIOCGWINSZ` writes terminal dimensions into `ws` on stdout fd.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_col > 0 {
        return (ws.ws_col as usize).min(MAX_RENDER_WIDTH);
    }
    80
}

/// Resolve effective render width from explicit width, `COLUMNS`, or terminal size
/// (matches Python `resolve_effective_width` while clamping extreme inputs to `MAX_RENDER_WIDTH`).
pub fn resolve_effective_width(width: Option<usize>) -> usize {
    if let Some(w) = width {
        return w.clamp(14, MAX_RENDER_WIDTH);
    }
    let mut raw_w = detect_terminal_columns();
    if raw_w == 0 {
        raw_w = 80;
    }
    if raw_w >= 36 {
        return (raw_w - 4).min(MAX_RENDER_WIDTH);
    }
    let floor = raw_w.saturating_sub(4).max(32);
    raw_w.min(floor).clamp(14, MAX_RENDER_WIDTH)
}
