use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::values::env_nonempty_path;

const MAX_PROFILE_INDEX_BYTES: u64 = 262_144;
const MAX_LEGACY_DOC_BYTES: usize = 8_388_608;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    NativeChat {
        revision: u64,
        worktree_id: String,
        group_id: String,
        tab_id: String,
        entity_id: String,
        is_single_group: bool,
    },
    PlainTerminal {
        revision: u64,
        worktree_id: String,
        group_id: String,
        tab_id: String,
        entity_id: String,
        active_leaf_id: String,
        pane_key: String,
    },
}

impl ResolvedTarget {
    pub fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::NativeChat {
                    worktree_id: w1,
                    group_id: g1,
                    tab_id: t1,
                    entity_id: e1,
                    is_single_group: s1,
                    ..
                },
                Self::NativeChat {
                    worktree_id: w2,
                    group_id: g2,
                    tab_id: t2,
                    entity_id: e2,
                    is_single_group: s2,
                    ..
                },
            ) => w1 == w2 && g1 == g2 && t1 == t2 && e1 == e2 && s1 == s2,
            (
                Self::PlainTerminal {
                    worktree_id: w1,
                    group_id: g1,
                    tab_id: t1,
                    entity_id: e1,
                    active_leaf_id: l1,
                    pane_key: p1,
                    ..
                },
                Self::PlainTerminal {
                    worktree_id: w2,
                    group_id: g2,
                    tab_id: t2,
                    entity_id: e2,
                    active_leaf_id: l2,
                    pane_key: p2,
                    ..
                },
            ) => w1 == w2 && g1 == g2 && t1 == t2 && e1 == e2 && l1 == l2 && p1 == p2,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftStructure {
    PlainTextVerified,
    RichWithPills,
    UnverifiedOrComplex,
}

/// Strictly validate a Linear issue identifier without trimming whitespace or control bytes.
pub fn validate_issue_identifier(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > 27 || raw.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return Err("invalid_identifier");
    }
    let Some((team, num)) = raw.split_once('-') else {
        return Err("invalid_identifier");
    };
    let team_bytes = team.as_bytes();
    let num_bytes = num.as_bytes();
    let team_ok = (1..=16).contains(&team_bytes.len())
        && team_bytes[0].is_ascii_uppercase()
        && team_bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    let num_ok = (1..=10).contains(&num_bytes.len()) && num_bytes.iter().all(u8::is_ascii_digit);
    if team_ok && num_ok {
        Ok(raw.to_string())
    } else {
        Err("invalid_identifier")
    }
}

/// Exact lowercase RFC 4122 UUID v1-v5 matcher (aligned with Orca `stable-pane-id.ts`).
pub fn is_valid_leaf_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        match idx {
            8 | 13 | 18 | 23 => {
                if ch != b'-' {
                    return false;
                }
            }
            14 => {
                if !matches!(ch, b'1'..=b'5') {
                    return false;
                }
            }
            19 => {
                if !matches!(ch, b'8' | b'9' | b'a' | b'b') {
                    return false;
                }
            }
            _ => {
                if !matches!(ch, b'0'..=b'9' | b'a'..=b'f') {
                    return false;
                }
            }
        }
    }
    true
}

pub fn make_pane_key(entity_id: &str, leaf_id: &str) -> Option<String> {
    if entity_id.is_empty()
        || entity_id.len() > 128
        || entity_id.contains(':')
        || entity_id.bytes().any(|b| b < 0x20 || b == 0x7f)
        || !is_valid_leaf_uuid(leaf_id)
    {
        return None;
    }
    Some(format!("{entity_id}:{leaf_id}"))
}

pub fn valid_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn resolve_orca_user_data_dir(
    explicit: Option<&str>,
    home: &Path,
) -> Result<PathBuf, &'static str> {
    let candidate = if let Some(raw) = explicit.filter(|s| !s.is_empty()) {
        PathBuf::from(raw)
    } else if let Some(env_dir) = env_nonempty_path("ORCA_USER_DATA_PATH") {
        env_dir
    } else if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("orca")
    } else if cfg!(target_os = "windows") {
        env_nonempty_path("APPDATA")
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
            .join("orca")
    } else {
        env_nonempty_path("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("orca")
    };

    if !candidate.is_absolute()
        || candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("session_state_unavailable");
    }
    Ok(candidate)
}

pub fn resolve_active_profile_db(user_data_dir: &Path) -> Result<PathBuf, &'static str> {
    let profiles_dir = user_data_dir.join("profiles");
    let profiles_meta =
        fs::symlink_metadata(&profiles_dir).map_err(|_| "session_state_unavailable")?;
    if profiles_meta.file_type().is_symlink() || !profiles_meta.is_dir() {
        return Err("session_state_unavailable");
    }
    let canon_profiles =
        fs::canonicalize(&profiles_dir).map_err(|_| "session_state_unavailable")?;

    let index_path = user_data_dir.join("orca-profile-index.json");
    let candidates: Vec<String> = match fs::symlink_metadata(&index_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() > MAX_PROFILE_INDEX_BYTES
            {
                return Err("invalid_profile");
            }
            let raw = fs::read_to_string(&index_path).map_err(|_| "invalid_profile")?;
            let parsed: Value = serde_json::from_str(&raw).map_err(|_| "invalid_profile")?;
            match parsed.get("activeProfileId") {
                Some(Value::Null) | None => {
                    vec!["local-default".to_string(), "default".to_string()]
                }
                Some(Value::String(id)) if valid_profile_id(id) => vec![id.clone()],
                Some(_) => return Err("invalid_profile"),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            vec!["local-default".to_string(), "default".to_string()]
        }
        Err(_) => return Err("session_state_unavailable"),
    };

    for id in candidates {
        if !valid_profile_id(&id) {
            return Err("invalid_profile");
        }
        let profile_dir = profiles_dir.join(&id);
        let dir_meta = match fs::symlink_metadata(&profile_dir) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("session_state_unavailable"),
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err("session_state_unavailable");
        }
        let db_path = profile_dir.join("profile-state.db");
        let db_meta = fs::symlink_metadata(&db_path).map_err(|_| "session_state_unavailable")?;
        if db_meta.file_type().is_symlink() || !db_meta.is_file() {
            return Err("session_state_unavailable");
        }
        let canon_dir = fs::canonicalize(&profile_dir).map_err(|_| "session_state_unavailable")?;
        let canon_db = fs::canonicalize(&db_path).map_err(|_| "session_state_unavailable")?;
        let expected_dir = canon_profiles.join(&id);
        if canon_dir != expected_dir
            || canon_dir.parent() != Some(canon_profiles.as_path())
            || canon_db.parent() != Some(canon_dir.as_path())
        {
            return Err("session_state_unavailable");
        }
        return Ok(canon_db);
    }

    Err("session_state_unavailable")
}

fn check_db_and_sidecars(profile_db: &Path) -> Result<(), &'static str> {
    for ext in ["", "-wal", "-shm", "-journal"] {
        let mut p = profile_db.as_os_str().to_owned();
        p.push(ext);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
                return Err("session_state_unavailable");
            }
            Err(e) if ext.is_empty() || e.kind() != std::io::ErrorKind::NotFound => {
                return Err("session_state_unavailable");
            }
            _ => {}
        }
    }
    Ok(())
}

enum SessionSource<'a> {
    Parts(&'a Connection),
    Legacy(Value),
}

impl SessionSource<'_> {
    fn get_path(&self, keys: &[&str]) -> Option<Value> {
        match self {
            Self::Parts(conn) => {
                let key_json = serde_json::to_string(&json!(keys)).ok()?;
                let raw: String = conn
                    .query_row(
                        "SELECT payload FROM profile_state_document_parts \
                         WHERE domain = 'workspaceSession' AND part_key = ?1",
                        [key_json],
                        |row| row.get(0),
                    )
                    .ok()?;
                serde_json::from_str(&raw).ok()
            }
            Self::Legacy(root) => {
                let mut cur = root;
                for k in keys {
                    cur = cur.get(*k)?;
                }
                Some(cur.clone())
            }
        }
    }
}

fn nonempty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn resolve_active_target_from_db(profile_db: &Path) -> Result<ResolvedTarget, &'static str> {
    check_db_and_sidecars(profile_db)?;
    let conn = Connection::open_with_flags(
        profile_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| "session_state_unavailable")?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .map_err(|_| "session_state_unavailable")?;
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(|_| "session_state_unavailable")?;
    conn.execute_batch("BEGIN;")
        .map_err(|_| "session_state_unavailable")?;

    let doc_revision_i64: i64 = conn
        .query_row(
            "SELECT revision FROM profile_state_documents WHERE domain = 'workspaceSession'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| "session_state_unavailable")?;
    let doc_revision = u64::try_from(doc_revision_i64).map_err(|_| "session_state_unavailable")?;

    let parts_meta: Option<(i64, i64)> = conn
        .query_row(
            "SELECT revision, legacy_revision FROM profile_state_document_parts_meta \
             WHERE domain = 'workspaceSession'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();

    let (revision, source) = match parts_meta {
        Some((parts_rev, legacy_rev)) if legacy_rev == doc_revision_i64 && parts_rev >= 0 => {
            (parts_rev as u64, SessionSource::Parts(&conn))
        }
        _ => {
            let payload: String = conn
                .query_row(
                    "SELECT payload FROM profile_state_documents WHERE domain = 'workspaceSession'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|_| "session_state_unavailable")?;
            if payload.len() > MAX_LEGACY_DOC_BYTES {
                return Err("session_state_unavailable");
            }
            let parsed: Value =
                serde_json::from_str(&payload).map_err(|_| "session_state_unavailable")?;
            (doc_revision, SessionSource::Legacy(parsed))
        }
    };

    if let Some(host_id) = nonempty_str(
        source
            .get_path(&["activeWorkspaceExecutionHostId"])
            .as_ref(),
    ) && host_id != "local"
    {
        return Err("remote_workspace_unsupported");
    }

    let Some(wk) = nonempty_str(source.get_path(&["activeWorktreeId"]).as_ref()) else {
        return Err("no_focused_workspace");
    };

    let active_group_id = nonempty_str(source.get_path(&["activeGroupIdByWorktree", &wk]).as_ref());
    let groups_val = source.get_path(&["tabGroups", &wk]).unwrap_or(Value::Null);
    let groups = groups_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let layout_val = source.get_path(&["tabGroupLayouts", &wk]);
    let layout_is_split = layout_val
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(Value::as_str)
        == Some("split");
    let is_single_group = !layout_is_split
        && groups.len() <= 1
        && layout_val
            .as_ref()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str)
            .is_none_or(|t| t == "leaf");

    let active_group = if let Some(ref gid) = active_group_id {
        groups
            .iter()
            .find(|g| g.get("id").and_then(Value::as_str) == Some(gid.as_str()))
            .ok_or("no_active_chat")?
    } else if groups.len() == 1 {
        &groups[0]
    } else {
        return Err("no_active_chat");
    };
    let group_id = nonempty_str(active_group.get("id")).ok_or("no_active_chat")?;

    let tabs_val = source
        .get_path(&["unifiedTabs", &wk])
        .unwrap_or(Value::Null);
    let tabs = tabs_val.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let find_tab = |tid: &str| {
        tabs.iter().find(|t| {
            t.get("id").and_then(Value::as_str) == Some(tid)
                && t.get("worktreeId").and_then(Value::as_str) == Some(wk.as_str())
        })
    };

    let active_tab = if let Some(tid) = nonempty_str(active_group.get("activeTabId")) {
        find_tab(&tid).ok_or("no_active_chat")?
    } else {
        active_group
            .get("recentTabIds")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .rev()
                    .filter_map(Value::as_str)
                    .find_map(find_tab)
            })
            .ok_or("no_active_chat")?
    };

    if let Some(tab_host) = nonempty_str(active_tab.get("executionHostId"))
        && tab_host != "local"
    {
        return Err("remote_workspace_unsupported");
    }

    let tab_id = nonempty_str(active_tab.get("id")).ok_or("no_active_chat")?;
    let entity_id = nonempty_str(active_tab.get("entityId")).ok_or("no_active_chat")?;
    let content_type = active_tab
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or("");

    match content_type {
        "agent-session" | "room" => Ok(ResolvedTarget::NativeChat {
            revision,
            worktree_id: wk,
            group_id,
            tab_id,
            entity_id,
            is_single_group,
        }),
        "terminal" => {
            let term_layout = source
                .get_path(&["terminalLayoutsByTabId", &entity_id])
                .ok_or("terminal_layout_unavailable")?;
            let active_leaf_id = term_layout
                .get("activeLeafId")
                .and_then(Value::as_str)
                .filter(|s| is_valid_leaf_uuid(s))
                .ok_or("terminal_layout_unavailable")?;
            if active_tab.get("viewMode").and_then(Value::as_str) == Some("chat") {
                let chat_leaf_id = term_layout
                    .get("chatLeafId")
                    .and_then(Value::as_str)
                    .filter(|s| is_valid_leaf_uuid(s))
                    .ok_or("terminal_layout_unavailable")?;
                if active_leaf_id == chat_leaf_id {
                    return Ok(ResolvedTarget::NativeChat {
                        revision,
                        worktree_id: wk,
                        group_id,
                        tab_id,
                        entity_id,
                        is_single_group,
                    });
                }
            }
            let pane_key =
                make_pane_key(&entity_id, active_leaf_id).ok_or("terminal_layout_unavailable")?;
            Ok(ResolvedTarget::PlainTerminal {
                revision,
                worktree_id: wk,
                group_id,
                tab_id,
                entity_id,
                active_leaf_id: active_leaf_id.to_string(),
                pane_key,
            })
        }
        _ => Err("no_active_chat"),
    }
}

pub fn verify_target_unchanged(
    profile_db: &Path,
    expected: &ResolvedTarget,
) -> Result<(), &'static str> {
    let current = resolve_active_target_from_db(profile_db).map_err(|_| "target_changed")?;
    if current.same_identity(expected) {
        Ok(())
    } else {
        Err("target_changed")
    }
}

pub fn normalize_ax_label(raw: &str) -> String {
    raw.trim().trim_end_matches(['.', '…']).trim().to_string()
}

pub fn extract_clean_plain_draft(
    raw_value: &str,
    num_chars: Option<isize>,
    placeholder: Option<&str>,
    static_texts: &[String],
) -> String {
    if raw_value.is_empty() || (raw_value == "\n" && static_texts.iter().all(|s| s.is_empty())) {
        return String::new();
    }
    if num_chars == Some(0) {
        if raw_value.trim().is_empty() {
            return String::new();
        }
        if let Some(ph) = placeholder
            && !ph.trim().is_empty()
            && normalize_ax_label(raw_value) == normalize_ax_label(ph)
        {
            return String::new();
        }
    }
    raw_value.to_string()
}

pub fn append_identifier_to_draft(existing: &str, identifier: &str) -> (String, String) {
    if existing.is_empty() {
        let s = format!("{identifier} ");
        (s.clone(), s)
    } else if existing.chars().last().is_some_and(char::is_whitespace) {
        (format!("{existing}{identifier} "), format!("{identifier} "))
    } else {
        (
            format!("{existing} {identifier} "),
            format!(" {identifier} "),
        )
    }
}

pub fn classify_editor_children(
    raw_value: &str,
    inline_child_roles: &[&str],
    truncated: bool,
    read_error: bool,
) -> DraftStructure {
    if truncated || read_error {
        return DraftStructure::UnverifiedOrComplex;
    }
    let has_non_static = inline_child_roles
        .iter()
        .any(|role| *role != "AXStaticText");
    if has_non_static || raw_value.contains('\u{fffc}') {
        DraftStructure::RichWithPills
    } else {
        DraftStructure::PlainTextVerified
    }
}

pub fn verify_plain_readback(actual: &str, expected_full: &str) -> bool {
    actual == expected_full
}

pub fn verify_rich_readback(raw_before: &str, actual_after: &str, suffix_to_type: &str) -> bool {
    actual_after.len() == raw_before.len() + suffix_to_type.len()
        && actual_after.starts_with(raw_before)
        && actual_after.ends_with(suffix_to_type)
}
