//! Animated Gemini pixel mascot renderer (`gemini` lavender-purple & `prism` rainbow aurora).

use std::collections::HashMap;
use std::env;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::config::{as_finite_f64, truthy_json};
use crate::text::{RESET, pet_display_width, sanitize_single_line, truncate_right_ellipsis};

pub const SPECIES_LIST: &[&str] = &["gemini", "prism"];
pub const STYLES_LIST: &[&str] = &["pixel", "inline", "ascii"];
pub const POSITIONS_LIST: &[&str] = &["above", "below"];
pub const ALIGNS_LIST: &[&str] = &["right", "left"];

const GEMINI_ACCENT_ANSI: &str = "\x1b[38;2;148;127;214m";

const PRISM_STOPS: &[(u8, u8, u8)] = &[
    (139, 92, 246), // violet
    (244, 63, 94),  // rose-red
    (251, 146, 60), // orange
    (250, 204, 21), // yellow
    (56, 189, 248), // sky-cyan
    (59, 130, 246), // cobalt-blue
    (168, 85, 247), // iris-purple
];

fn pixel_color(ch: char) -> Option<(u8, u8, u8)> {
    match ch {
        'V' => Some((148, 127, 214)),
        'S' => Some((115, 94, 181)),
        'L' => Some((182, 167, 230)),
        'K' => Some((20, 20, 19)),
        'E' => Some((125, 207, 255)),
        'Y' => Some((250, 204, 85)),
        'R' => Some((247, 118, 142)),
        'Z' => Some((148, 163, 184)),
        'X' => Some((65, 72, 104)),
        _ => None,
    }
}

fn mono_char(ch: char) -> Option<char> {
    match ch {
        'K' => Some('@'),
        'E' | 'Y' => Some('*'),
        'R' => Some('!'),
        'X' => Some('_'),
        'Z' => Some('z'),
        _ => None,
    }
}

const PIXEL_IDLE: &[&[&str]] = &[
    &[
        "................",
        "..V..........V..",
        "..VV........VV..",
        "..VVVVVVVVVVVV..",
        "..VVKVVVVVVKVV.S",
        "..VVKVVVVVVKVV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "...V.V....V.V...",
    ],
    &[
        "................",
        "..V..........V..",
        "..VV........VV..",
        "..VVVVVVVVVVVV..",
        "..VVVVVVVVVVVV..",
        "..VVKVVVVVVKVV.S",
        "..VVVVVVVVVVVVSV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "...V.V....V.V...",
    ],
];

const PIXEL_WORKING: &[&[&str]] = &[
    &[
        "..V....Y.....V..",
        "..VV........VV..",
        "..VVVVVVVVVVVV..",
        "..VVKVVVVVVKVV.V",
        "..VKVKVVVVKVKV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "................",
        "...XXXXXXXXXX...",
    ],
    &[
        "................",
        "................",
        "..V..........V..",
        "..VV........VV..",
        ".SVVVVVVVVVVVVS.",
        ".VVVKVVVVVVKVVVV",
        ".VVVKVVVVVVKVVV.",
        ".VVVVVVVVVVVVV..",
        ".VVVVVVVVVVVVV..",
        "...V.V....V.V...",
    ],
];

const PIXEL_TOOL_USE: &[&[&str]] = &[
    &[
        "..V..........V.E",
        "..VV........VV..",
        "..VVVVVVVVVVVV..",
        "..VVEVVVVVVEVV.V",
        "..VVKVVVVVVKVV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "................",
        "...XXXXXXXXXX...",
    ],
    &[
        "E...............",
        "..V..........V..",
        "..VV........VV..",
        "..VVVVVVVVVVVV..",
        "..VVKVVVVVVKVV.S",
        "..VVKVVVVVVKVV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "...V.V....V.V...",
    ],
];

const PIXEL_CONFIRM: &[&[&str]] = &[
    &[
        "..V....R.....V..",
        "..VV...R....VV..",
        "..VVVVVVVVVVVV..",
        "..VKKVVVVVVKKV.V",
        "..VKKVVVVVVKKV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "................",
        "...XXXXXXXXXX...",
    ],
    &[
        ".......R........",
        "..V..........V..",
        "..VV........VV..",
        "..VVVVVVVVVVVV..",
        "..VKKVVVVVVKKV.S",
        "..VKKVVVVVVKKV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "...V.V....V.V...",
    ],
];

const PIXEL_ERROR: &[&[&str]] = &[
    &[
        ".......R........",
        ".......R........",
        "VV............VV",
        "VVVVVVVVVVVVVVVV",
        "..VVRVVVVVVRVV..",
        "..VVRVVVVVVRVV.S",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "...V.V....V.V...",
        "...V.V....V.V...",
    ],
    &[
        "................",
        ".......R........",
        "VV............VV",
        "VVVVVVVVVVVVVVVV",
        "..VVRVVVVVVRVV.S",
        "..VVKVVVVVVKVV.V",
        "..VVVVVVVVVVVVVV",
        "..VVVVVVVVVVVV..",
        "..V..V....V..V..",
        "..V..V....V..V..",
    ],
];

const PIXEL_SLEEP: &[&[&str]] = &[
    &[
        "...........ZZ...",
        "............Z...",
        ".........Z......",
        "..V..........V..",
        "..VV........VV..",
        ".SVVVVVVVVVVVVS.",
        ".VVVVVVVVVVVVVV.",
        ".VVKKVVVVVVKKVV.",
        ".VVVVVVVVVVVVVV.",
        ".VVVVVVVVVVVVVV.",
    ],
    &[
        "............ZZ..",
        ".............Z..",
        "..........Z.....",
        "................",
        "..V..........V..",
        "..VV........VV..",
        ".SVVVVVVVVVVVVS.",
        ".VVKKVVVVVVKKVV.",
        ".VVVVVVVVVVVVVV.",
        ".VVVVVVVVVVVVVV.",
    ],
];

const ASCII_IDLE: &[&[&str]] = &[
    &[
        "  /\\        /\\  ",
        " |  o      o  | ",
        " |            |~",
        " |____________| ",
        "   | |    | |   ",
    ],
    &[
        "  /\\        /\\  ",
        " |  -      -  | ",
        " |            | ",
        " |____________|~",
        "   | |    | |   ",
    ],
];

const ASCII_WORKING: &[&[&str]] = &[
    &[
        "  /\\   *    /\\  ",
        " |  ^      ^  |~",
        " |____________| ",
        "   | |    | |   ",
        "   ..........   ",
    ],
    &[
        "                ",
        "  /\\        /\\  ",
        "|   o      o   |",
        "|______________|",
        "   | |    | |   ",
    ],
];

const ASCII_TOOL_USE: &[&[&str]] = &[
    &[
        "  /\\        /\\* ",
        " |  o      o  |~",
        " |____________| ",
        "   | |    | |   ",
        "   ..........   ",
    ],
    &[
        "* /\\        /\\  ",
        " |  ^      ^  | ",
        " |            |~",
        " |____________| ",
        "   | |    | |   ",
    ],
];

const ASCII_CONFIRM: &[&[&str]] = &[
    &[
        "  /\\   !    /\\  ",
        " |  O      O  |~",
        " |____________| ",
        "   | |    | |   ",
        "   ..........   ",
    ],
    &[
        "  /\\   ?    /\\  ",
        " |  O      O  | ",
        " |            |~",
        " |____________| ",
        "   | |    | |   ",
    ],
];

const ASCII_ERROR: &[&[&str]] = &[
    &[
        "       !        ",
        "__            __",
        " |  x      x  | ",
        " |____________| ",
        "   | |    | |   ",
    ],
    &[
        "       !        ",
        "__            __",
        " |  >      <  | ",
        " |____________| ",
        "  |  |    |  |  ",
    ],
];

const ASCII_SLEEP: &[&[&str]] = &[
    &[
        "          zz    ",
        "        z       ",
        "  /\\        /\\  ",
        " |  -      -  | ",
        " (____________) ",
    ],
    &[
        "           zz   ",
        "         z      ",
        "                ",
        "  /\\  -  -  /\\  ",
        " (____________) ",
    ],
];

fn pixel_frames(state: &str) -> &'static [&'static [&'static str]] {
    match state {
        "working" => PIXEL_WORKING,
        "tool_use" => PIXEL_TOOL_USE,
        "confirm" => PIXEL_CONFIRM,
        "error" => PIXEL_ERROR,
        "sleep" => PIXEL_SLEEP,
        _ => PIXEL_IDLE,
    }
}

fn ascii_frames(state: &str) -> &'static [&'static [&'static str]] {
    match state {
        "working" => ASCII_WORKING,
        "tool_use" => ASCII_TOOL_USE,
        "confirm" => ASCII_CONFIRM,
        "error" => ASCII_ERROR,
        "sleep" => ASCII_SLEEP,
        _ => ASCII_IDLE,
    }
}

fn inline_frames(state: &str) -> &'static [&'static str] {
    match state {
        "working" => &["/\\^.^/\\*", "*/\\o.o/\\"],
        "tool_use" => &["/\\o.o/\\*", "*/\\^.^/\\"],
        "confirm" => &["/\\O.O/\\!", "/\\O.O/\\?"],
        "error" => &["/\\x.x/\\!", "/\\>.>/\\!"],
        "sleep" => &["/\\-.-/\\z", "/\\-.-/\\Z"],
        _ => &["/\\o.o/\\", "/\\-.-/\\"],
    }
}

fn mood_meta(mood: &str) -> (&'static str, &'static str, &'static str) {
    match mood {
        "error" => ("red", "oops!", "hit a snag — let's debug"),
        "confirm" => ("yellow", "waiting", "need your ok to proceed!"),
        "tool_use" => ("sky", "coding", "running tools..."),
        "working" => ("green", "thinking", "working on it..."),
        "reviewing" => ("sky", "reviewing", "inspecting changes..."),
        "hungry" => ("amber", "low fuel", "quota running low..."),
        "tired" => ("amber", "crowded", "context almost full!"),
        "sleep" => ("muted", "zzz", "chilling, ready when you are"),
        _ => ("wt_linked", "ready", "ready to ship!"),
    }
}

fn mood_to_sprite_state(mood: &str) -> &'static str {
    match mood {
        "error" | "tired" => "error",
        "confirm" | "hungry" => "confirm",
        "tool_use" => "tool_use",
        "working" | "reviewing" => "working",
        "sleep" => "sleep",
        _ => "idle",
    }
}

/// Resolve pet enabled state: `AGY_STATUSLINE_PET` overrides `config.pet.enabled`.
pub fn is_pet_enabled(cfg: &Value) -> bool {
    if let Ok(env_flag) = env::var("AGY_STATUSLINE_PET") {
        match env_flag.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => return false,
            "1" | "true" | "yes" | "on" => return true,
            _ => {}
        }
    }
    if let Some(enabled) = cfg
        .get("pet")
        .and_then(Value::as_object)
        .and_then(|m| m.get("enabled"))
        .and_then(Value::as_bool)
    {
        return enabled;
    }
    true
}

fn prism_rgb(x: usize, y: usize, phase: usize, shade: bool) -> (u8, u8, u8) {
    let n = PRISM_STOPS.len();
    let t = ((x as f64) * 0.42 + (y as f64) * 0.65 + (phase as f64) * 1.3).rem_euclid(n as f64);
    let idx = (t as usize) % n;
    let nxt = (idx + 1) % n;
    let frac = t - t.floor();
    let c0 = PRISM_STOPS[idx];
    let c1 = PRISM_STOPS[nxt];
    let r = (c0.0 as f64 + (c1.0 as f64 - c0.0 as f64) * frac) as i32;
    let g = (c0.1 as f64 + (c1.1 as f64 - c0.1 as f64) * frac) as i32;
    let b = (c0.2 as f64 + (c1.2 as f64 - c0.2 as f64) * frac) as i32;
    if shade {
        (
            ((r as f64) * 0.78) as u8,
            ((g as f64) * 0.78) as u8,
            ((b as f64) * 0.78) as u8,
        )
    } else {
        (r as u8, g as u8, b as u8)
    }
}

fn resolve_pixel_rgb(
    ch: char,
    x: usize,
    y: usize,
    species: &str,
    phase: usize,
) -> Option<(u8, u8, u8)> {
    if matches!(ch, '.' | ' ') {
        return None;
    }
    if species == "prism" && matches!(ch, 'V' | 'S' | 'L') {
        return Some(prism_rgb(x, y, phase, ch == 'S'));
    }
    pixel_color(ch)
}

fn extract_context_pct(data: &Map<String, Value>) -> Option<f64> {
    let cw = data.get("context_window").and_then(Value::as_object)?;
    if let Some(up) = as_finite_f64(cw.get("used_percentage")) {
        return Some(up);
    }
    let total = as_finite_f64(cw.get("context_window_size"))
        .filter(|&v| v > 0.0)
        .or_else(|| as_finite_f64(cw.get("max_tokens")).filter(|&v| v > 0.0))?;
    let cu = cw.get("current_usage").and_then(Value::as_object)?;
    let keys = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_creation_tokens",
        "cache_read_input_tokens",
        "cache_read_tokens",
    ];
    let mut sum = 0.0;
    let mut count = 0usize;
    for k in keys {
        if let Some(v) = as_finite_f64(cu.get(k))
            && v >= 0.0
        {
            sum += v;
            count += 1;
        }
    }
    if count > 0 {
        Some((sum / total) * 100.0)
    } else {
        None
    }
}

fn extract_min_quota_pct(data: &Map<String, Value>) -> Option<f64> {
    let quota = data.get("quota")?;
    let mut items: Vec<&Value> = Vec::new();
    match quota {
        Value::Object(map) => {
            if map.contains_key("remaining_fraction") || map.contains_key("remaining_percentage") {
                items.push(quota);
            } else {
                items.extend(map.values());
            }
        }
        Value::Array(arr) => items.extend(arr.iter()),
        _ => return None,
    }

    let mut min_pct: Option<f64> = None;
    for item in items {
        let Some(b) = item.as_object() else { continue };
        if b.get("disabled") == Some(&Value::Bool(true)) {
            continue;
        }
        let val = if let Some(rf) = as_finite_f64(b.get("remaining_fraction")) {
            Some(rf * 100.0)
        } else {
            as_finite_f64(b.get("remaining_percentage"))
        };
        if let Some(v) = val {
            min_pct = Some(match min_pct {
                Some(prev) => prev.min(v),
                None => v,
            });
        }
    }
    min_pct
}

/// Determine `(mood_key, extra_badge)` from live statusLine JSON state.
pub fn resolve_pet_mood(data: &Map<String, Value>, cfg: &Value) -> (&'static str, String) {
    let agent_state = data
        .get("agent_state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let confirm_pending = truthy_json(data.get("tool_confirmation_pending"));

    let running_subs = data
        .get("subagents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    s.as_object()
                        .and_then(|m| m.get("status"))
                        .and_then(Value::as_str)
                        .is_some_and(|st| st.eq_ignore_ascii_case("running"))
                })
                .count()
        })
        .unwrap_or(0);
    let sub_badge = if running_subs > 0 {
        format!("+{running_subs} sub")
    } else {
        String::new()
    };

    if agent_state == "error" {
        return ("error", sub_badge);
    }
    if confirm_pending {
        return ("confirm", sub_badge);
    }
    if agent_state == "tool_use" {
        return ("tool_use", sub_badge);
    }
    if matches!(
        agent_state.as_str(),
        "working" | "initializing" | "authenticating"
    ) {
        return ("working", sub_badge);
    }
    if agent_state == "reviewing" {
        return ("reviewing", sub_badge);
    }

    let thresholds = cfg.get("thresholds").and_then(Value::as_object);
    let ctx_crit = thresholds
        .and_then(|t| as_finite_f64(t.get("context_critical_pct")))
        .unwrap_or(85.0);
    let quota_warn = thresholds
        .and_then(|t| as_finite_f64(t.get("quota_warn_pct")))
        .unwrap_or(20.0);

    if let Some(ctx_pct) = extract_context_pct(data)
        && ctx_pct >= ctx_crit
    {
        return ("tired", sub_badge);
    }
    if let Some(min_q) = extract_min_quota_pct(data)
        && min_q <= quota_warn
    {
        return ("hungry", sub_badge);
    }

    let has_usage = data
        .get("context_window")
        .and_then(Value::as_object)
        .and_then(|cw| cw.get("current_usage"))
        .is_some_and(|v| !v.is_null());
    if agent_state == "idle" && !has_usage {
        return ("sleep", sub_badge);
    }
    ("idle", sub_badge)
}

pub fn frame_index(mood: &str, num_frames: usize, animate: bool, now: Option<f64>) -> usize {
    if num_frames <= 1 || !animate {
        return 0;
    }
    if let Ok(env_ovr) = env::var("AGY_STATUSLINE_PET_FRAME") {
        let t = env_ovr.trim();
        if !t.is_empty()
            && t.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = t.parse::<usize>()
        {
            return n % num_frames;
        }
    }
    let t = now.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64())
    });
    let hz = if matches!(
        mood,
        "working" | "tool_use" | "confirm" | "error" | "reviewing"
    ) {
        2.5
    } else {
        0.5
    };
    ((t * hz).floor() as usize) % num_frames
}

pub fn render_halfblock_frame(
    grid: &[&str],
    species: &str,
    phase: usize,
    use_color: bool,
) -> Vec<String> {
    if grid.is_empty() {
        return Vec::new();
    }
    let width = grid.iter().map(|r| r.chars().count()).max().unwrap_or(0);
    let mut padded: Vec<Vec<char>> = grid
        .iter()
        .map(|r| {
            let mut row: Vec<char> = r.chars().collect();
            while row.len() < width {
                row.push('.');
            }
            row
        })
        .collect();
    if padded.len() % 2 == 1 {
        padded.push(vec!['.'; width]);
    }

    let mut out_lines = Vec::with_capacity(padded.len() / 2);
    for [top_row, bot_row] in padded.as_chunks::<2>().0 {
        let y = out_lines.len() * 2;
        let mut line = String::with_capacity(width * 24);
        for x in 0..width {
            let tc = top_row[x];
            let bc = bot_row[x];
            let t_rgb = resolve_pixel_rgb(tc, x, y, species, phase);
            let b_rgb = resolve_pixel_rgb(bc, x, y + 1, species, phase);
            if !use_color {
                match (t_rgb, b_rgb) {
                    (Some(_), Some(_)) => {
                        line.push(mono_char(tc).or_else(|| mono_char(bc)).unwrap_or('#'));
                    }
                    (Some(_), None) => line.push(mono_char(tc).unwrap_or('^')),
                    (None, Some(_)) => line.push(mono_char(bc).unwrap_or('_')),
                    (None, None) => line.push(' '),
                }
                continue;
            }
            match (t_rgb, b_rgb) {
                (None, None) => line.push(' '),
                (Some((r, g, b)), None) => {
                    line.push_str(&format!("\x1b[38;2;{r};{g};{b}m▀{RESET}"));
                }
                (None, Some((r, g, b))) => {
                    line.push_str(&format!("\x1b[38;2;{r};{g};{b}m▄{RESET}"));
                }
                (Some((tr, tg, tb)), Some((br, bg, bb))) => {
                    line.push_str(&format!(
                        "\x1b[38;2;{tr};{tg};{tb}m\x1b[48;2;{br};{bg};{bb}m▀{RESET}"
                    ));
                }
            }
        }
        out_lines.push(line);
    }
    out_lines
}

fn colorize_prism_text(text: &str, phase: usize) -> String {
    let mut out = String::with_capacity(text.len() * 20);
    for (idx, ch) in text.chars().enumerate() {
        if ch == ' ' {
            out.push(' ');
        } else {
            let (r, g, b) = prism_rgb(idx * 2, 1, phase, false);
            out.push_str(&format!("\x1b[38;2;{r};{g};{b}m{ch}"));
        }
    }
    out.push_str(RESET);
    out
}

pub fn render_inline_pet(
    data: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
    now: Option<f64>,
) -> String {
    let pet_cfg = cfg.get("pet").and_then(Value::as_object);
    let raw_species = pet_cfg
        .and_then(|m| m.get("species"))
        .and_then(Value::as_str)
        .unwrap_or("gemini")
        .trim()
        .to_ascii_lowercase();
    let species = if SPECIES_LIST.contains(&raw_species.as_str()) {
        raw_species.as_str()
    } else {
        "gemini"
    };
    let animate = pet_cfg
        .and_then(|m| m.get("animate"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);
    let (mood, _) = resolve_pet_mood(data, cfg);
    let sprite_state = mood_to_sprite_state(mood);
    let frames = inline_frames(sprite_state);
    let f_idx = frame_index(mood, frames.len(), animate, now);
    let face = frames[f_idx];
    let reset = pal.get("reset").map(String::as_str).unwrap_or("");
    if reset.is_empty() {
        return face.to_string();
    }
    if species == "prism" {
        return colorize_prism_text(face, f_idx);
    }
    if matches!(mood, "error" | "confirm") {
        let (slot, _, _) = mood_meta(mood);
        let col = pal
            .get(slot)
            .map(String::as_str)
            .unwrap_or(GEMINI_ACCENT_ANSI);
        return format!("{col}{face}{reset}");
    }
    format!("{GEMINI_ACCENT_ANSI}{face}{reset}")
}

pub fn render_pet_lines(
    data: &Map<String, Value>,
    cfg: &Value,
    pal: &HashMap<&'static str, String>,
    term_width: usize,
    target_width: Option<usize>,
    now: Option<f64>,
) -> Vec<String> {
    if term_width < 20 {
        return Vec::new();
    }

    let pet_cfg = cfg.get("pet").and_then(Value::as_object);
    let raw_species = pet_cfg
        .and_then(|m| m.get("species"))
        .and_then(Value::as_str)
        .unwrap_or("gemini")
        .trim()
        .to_ascii_lowercase();
    let species = if SPECIES_LIST.contains(&raw_species.as_str()) {
        raw_species.as_str()
    } else {
        "gemini"
    };
    let style = pet_cfg
        .and_then(|m| m.get("style"))
        .and_then(Value::as_str)
        .unwrap_or("pixel")
        .trim()
        .to_ascii_lowercase();
    if style == "inline" {
        return Vec::new();
    }
    let raw_align = pet_cfg
        .and_then(|m| m.get("align"))
        .and_then(Value::as_str)
        .unwrap_or("right")
        .trim()
        .to_ascii_lowercase();
    let align = if ALIGNS_LIST.contains(&raw_align.as_str()) {
        raw_align.as_str()
    } else {
        "right"
    };
    let animate = pet_cfg
        .and_then(|m| m.get("animate"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);
    let show_bubble = pet_cfg
        .and_then(|m| m.get("show_bubble"))
        .map(|v| truthy_json(Some(v)))
        .unwrap_or(true);
    let pet_name = pet_cfg
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line(s, true))
        .unwrap_or_default();

    let eff_target = match target_width {
        Some(tw) if tw > 0 => term_width.min(tw),
        _ => term_width,
    };

    let (mood, sub_badge) = resolve_pet_mood(data, cfg);
    let sprite_state = mood_to_sprite_state(mood);
    let (slot, tag, bubble) = mood_meta(mood);
    let reset = pal.get("reset").map(String::as_str).unwrap_or("");
    let use_color = !reset.is_empty();
    let accent = if !use_color {
        ""
    } else if mood == "idle" {
        GEMINI_ACCENT_ANSI
    } else {
        pal.get(slot)
            .map(String::as_str)
            .unwrap_or(GEMINI_ACCENT_ANSI)
    };
    let muted = if use_color {
        pal.get("muted").map(String::as_str).unwrap_or("")
    } else {
        ""
    };
    let sep_col = if use_color {
        pal.get("sep").map(String::as_str).unwrap_or("")
    } else {
        ""
    };

    let (sprite_lines, sprite_w) = if style == "ascii" {
        let frames = ascii_frames(sprite_state);
        let f_idx = frame_index(mood, frames.len(), animate, now);
        let frame = frames[f_idx];
        let lines: Vec<String> = if !use_color {
            frame.iter().map(|s| (*s).to_string()).collect()
        } else if species == "prism" {
            frame
                .iter()
                .enumerate()
                .map(|(idx, ln)| colorize_prism_text(ln, f_idx + idx))
                .collect()
        } else {
            let sprite_col = if matches!(mood, "error" | "confirm") {
                pal.get(slot)
                    .map(String::as_str)
                    .unwrap_or(GEMINI_ACCENT_ANSI)
            } else {
                GEMINI_ACCENT_ANSI
            };
            frame
                .iter()
                .map(|ln| format!("{sprite_col}{ln}{reset}"))
                .collect()
        };
        let w = frame
            .iter()
            .map(|ln| pet_display_width(ln))
            .max()
            .unwrap_or(16);
        (lines, w)
    } else {
        let frames = pixel_frames(sprite_state);
        let f_idx = frame_index(mood, frames.len(), animate, now);
        let frame = frames[f_idx];
        let lines = render_halfblock_frame(frame, species, f_idx, use_color);
        let w = frame.iter().map(|r| r.chars().count()).max().unwrap_or(16);
        (lines, w)
    };

    if sprite_w > eff_target {
        return Vec::new();
    }

    let mut header_parts: Vec<&str> = Vec::with_capacity(3);
    header_parts.push(if !pet_name.is_empty() {
        pet_name.as_str()
    } else {
        species
    });
    header_parts.push(tag);
    if !sub_badge.is_empty() {
        header_parts.push(sub_badge.as_str());
    }
    let raw_header = header_parts.join(" · ");

    if align == "right" {
        let sprite_pad = eff_target.saturating_sub(sprite_w);
        let connector_w = 5usize;
        let max_text_w = sprite_pad.saturating_sub(connector_w + 1);
        if !show_bubble || sprite_pad < connector_w + 1 + 10 {
            let pad_str = " ".repeat(sprite_pad);
            return sprite_lines
                .into_iter()
                .map(|sl| format!("{pad_str}{sl}"))
                .collect();
        }

        let header_plain = truncate_right_ellipsis(&raw_header, max_text_w);
        let msg_plain = truncate_right_ellipsis(bubble, max_text_w);
        let header_w = pet_display_width(&header_plain);
        let msg_w = pet_display_width(&msg_plain);

        let pad_sprite = " ".repeat(sprite_pad);
        let pad_r1 = " ".repeat(sprite_pad.saturating_sub(connector_w + header_w));
        let pad_r2 = " ".repeat(sprite_pad.saturating_sub(connector_w + msg_w));

        return sprite_lines
            .into_iter()
            .enumerate()
            .map(|(idx, sl)| match idx {
                1 => format!("{pad_r1}{accent}{header_plain}{reset} {sep_col}─╮{reset}  {sl}"),
                2 => format!("{pad_r2}{muted}{msg_plain}{reset}  {sep_col}╰─{reset} {sl}"),
                _ => format!("{pad_sprite}{sl}"),
            })
            .collect();
    }

    let left_pad = if eff_target > sprite_w { " " } else { "" };
    let connector_w = 5usize;
    let used_prefix = left_pad.len() + sprite_w + connector_w;
    if !show_bubble || eff_target < used_prefix + 10 {
        return sprite_lines
            .into_iter()
            .map(|sl| format!("{left_pad}{sl}"))
            .collect();
    }
    let max_text_w = eff_target - used_prefix;
    let header_plain = truncate_right_ellipsis(&raw_header, max_text_w);
    let msg_plain = truncate_right_ellipsis(bubble, max_text_w);

    sprite_lines
        .into_iter()
        .enumerate()
        .map(|(idx, sl)| match idx {
            1 => format!("{left_pad}{sl}  {sep_col}╭─{reset} {accent}{header_plain}{reset}"),
            2 => format!("{left_pad}{sl} {sep_col}─╯{reset}  {muted}{msg_plain}{reset}"),
            _ => format!("{left_pad}{sl}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::display_width;

    #[test]
    fn sprite_geometry_colors_and_ascii_widths() {
        let states = ["idle", "working", "tool_use", "confirm", "error", "sleep"];
        assert_eq!(SPECIES_LIST, &["gemini", "prism"]);
        for st in states {
            let px_frames = pixel_frames(st);
            assert!(px_frames.len() >= 2, "{st} needs >= 2 pixel frames");
            for (f_idx, grid) in px_frames.iter().enumerate() {
                assert_eq!(grid.len(), 10, "{st}[{f_idx}] must have 10 pixel rows");
                for (r_idx, row) in grid.iter().enumerate() {
                    assert_eq!(
                        row.chars().count(),
                        16,
                        "{st}[{f_idx}] row {r_idx} must have 16 cols"
                    );
                    for ch in row.chars() {
                        assert!(
                            matches!(ch, '.' | ' ') || pixel_color(ch).is_some(),
                            "invalid pixel {ch:?} in {st}[{f_idx}]"
                        );
                    }
                }
            }

            let asc_frames = ascii_frames(st);
            assert!(asc_frames.len() >= 2, "{st} needs >= 2 ascii frames");
            for (f_idx, rows) in asc_frames.iter().enumerate() {
                assert_eq!(rows.len(), 5, "ascii {st}[{f_idx}] must have 5 rows");
                for (r_idx, row) in rows.iter().enumerate() {
                    assert_eq!(
                        display_width(row),
                        16,
                        "ascii {st}[{f_idx}] row {r_idx} width != 16: {row:?}"
                    );
                }
            }

            let inl_frames = inline_frames(st);
            assert!(inl_frames.len() >= 2, "{st} needs >= 2 inline frames");
            for face in inl_frames {
                let w = display_width(face);
                assert!((6..=9).contains(&w), "inline {st} face {face:?} width={w}");
            }
        }
    }
}
