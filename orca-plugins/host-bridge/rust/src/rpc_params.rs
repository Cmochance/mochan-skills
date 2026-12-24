use serde_json::Value;

fn valid_nullable_string(v: &Value, max_bytes: usize) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.len() <= max_bytes && !s.bytes().any(|b| b < 0x20 || b == 0x7f),
        _ => false,
    }
}

/// Validates parameters for `ui.set` against the 9-field allowlist.
///
/// # Errors
/// Returns `Err("forbidden_params")` when the payload is missing, empty, or contains
/// any unallowlisted key or out-of-range value.
pub fn validate_ui_set_params(params: Option<&Value>) -> Result<(), &'static str> {
    let Some(Value::Object(map)) = params else {
        return Err("forbidden_params");
    };
    if map.is_empty() {
        return Err("forbidden_params");
    }
    for (key, val) in map {
        let valid = match key.as_str() {
            "uiZoomLevel" | "editorFontZoomLevel" => val
                .as_f64()
                .is_some_and(|n| n.is_finite() && (-3.0..=5.0).contains(&n)),
            "nativeChatFontSize" => val
                .as_f64()
                .is_some_and(|n| n.is_finite() && (10.0..=32.0).contains(&n)),
            "dismissedUpdateVersion" => valid_nullable_string(val, 64),
            "dismissedUpdateNudgeId" => valid_nullable_string(val, 128),
            "lastUpdateCheckAt" => {
                val.is_null() || val.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0)
            }
            "updateReassuranceSeen" | "petVisible" | "sidekickVisible" => val.is_boolean(),
            _ => false,
        };
        if !valid {
            return Err("forbidden_params");
        }
    }
    Ok(())
}

/// Returns `true` when `v` is a raw Orca agent session ID matching `^[A-Za-z0-9_-]{8,128}$`
/// without the `term_` terminal handle prefix.
pub fn is_valid_orca_session_id(v: &Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    (8..=128).contains(&s.len())
        && !s.starts_with("term_")
        && s.bytes()
            .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn contains_unsafe_title_char(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200B}'
                    | '\u{200E}'..='\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
                    | '\u{FFF9}'..='\u{FFFB}'
            )
    })
}

/// Validates parameters for `agentSession.rename` (`{ sessionId, name }` only).
///
/// # Errors
/// Returns `Err("forbidden_params")` on missing/extra keys, invalid `sessionId`,
/// blank/oversized `name` (`> 512` UTF-8 bytes), or unsafe control/bidi characters.
pub fn validate_agent_session_rename_params(params: Option<&Value>) -> Result<(), &'static str> {
    let Some(Value::Object(map)) = params else {
        return Err("forbidden_params");
    };
    if map.len() != 2 {
        return Err("forbidden_params");
    }
    let Some(sid) = map.get("sessionId") else {
        return Err("forbidden_params");
    };
    if !is_valid_orca_session_id(sid) {
        return Err("forbidden_params");
    }
    let Some(name) = map.get("name").and_then(Value::as_str) else {
        return Err("forbidden_params");
    };
    let has_visible = name
        .chars()
        .any(|c| !c.is_whitespace() && !matches!(c, '\u{00AD}' | '\u{200C}' | '\u{200D}'));
    if !has_visible || name.len() > 512 || contains_unsafe_title_char(name) {
        return Err("forbidden_params");
    }
    Ok(())
}

/// Validates parameters for `agentSession.close` (`{ sessionId }` only).
///
/// # Errors
/// Returns `Err("forbidden_params")` on missing/extra keys or invalid `sessionId`.
pub fn validate_agent_session_close_params(params: Option<&Value>) -> Result<(), &'static str> {
    let Some(Value::Object(map)) = params else {
        return Err("forbidden_params");
    };
    if map.len() != 1 {
        return Err("forbidden_params");
    }
    let Some(sid) = map.get("sessionId") else {
        return Err("forbidden_params");
    };
    if !is_valid_orca_session_id(sid) {
        return Err("forbidden_params");
    }
    Ok(())
}
