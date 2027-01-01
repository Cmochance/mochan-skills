use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};

use crate::paths::{check_db_and_sidecars, resolve_active_profile_db};
use crate::protocol::{ActiveTabSummaryV1, SessionTopologyV1};

const MAX_LEGACY_DOC_BYTES: usize = 8_388_608;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerTarget {
    pub profile_id: String,
    pub profile_db: PathBuf,
    pub revision: u64,
    pub worktree_id: String,
    pub group_id: String,
    pub tab_id: String,
    pub entity_id: String,
    pub is_single_native_chat_group: bool,
}

impl ComposerTarget {
    pub fn same_identity(&self, other: &Self) -> bool {
        self.profile_id == other.profile_id
            && self.profile_db == other.profile_db
            && self.worktree_id == other.worktree_id
            && self.group_id == other.group_id
            && self.tab_id == other.tab_id
            && self.entity_id == other.entity_id
            && self.is_single_native_chat_group == other.is_single_native_chat_group
    }
}

/// Exact lowercase RFC 4122 UUID v1-v5 matcher.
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

pub(crate) enum SessionSource<'a> {
    Parts(&'a Connection),
    Legacy(Value),
}

pub(crate) fn arbitrate_workspace_session_source(
    conn: &Connection,
) -> Result<(u64, &'static str, SessionSource<'_>), &'static str> {
    let doc_rev_opt: Option<u64> = if has_sqlite_table(conn, "profile_state_documents")? {
        conn.query_row(
            "SELECT revision FROM profile_state_documents WHERE domain = 'workspaceSession'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(|_| "session_state_unavailable")?
        .map(|v| u64::try_from(v).map_err(|_| "session_state_unavailable"))
        .transpose()?
    } else {
        None
    };

    let parts_meta: Option<(u64, Option<u64>)> =
        if has_sqlite_table(conn, "profile_state_document_parts_meta")?
            && has_sqlite_table(conn, "profile_state_document_parts")?
        {
            match conn
                .query_row(
                    "SELECT revision, legacy_revision FROM profile_state_document_parts_meta \
                     WHERE domain = 'workspaceSession'",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()
                .map_err(|_| "session_state_unavailable")?
            {
                Some((pr, lr)) => Some((
                    u64::try_from(pr).map_err(|_| "session_state_unavailable")?,
                    lr.map(|l| u64::try_from(l).map_err(|_| "session_state_unavailable"))
                        .transpose()?,
                )),
                None => None,
            }
        } else {
            None
        };

    let use_parts = match (parts_meta, doc_rev_opt) {
        (Some((pr, _)), None) => Some(pr),
        (Some((pr, Some(lr))), Some(dr)) if lr == dr => Some(pr),
        (Some((pr, None)), Some(dr)) if pr >= dr => Some(pr),
        _ => None,
    };

    if let Some(rev) = use_parts {
        return Ok((rev, "parts", SessionSource::Parts(conn)));
    }
    let doc_rev = doc_rev_opt.ok_or("session_state_unavailable")?;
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
    let parsed: Value = serde_json::from_str(&payload).map_err(|_| "session_state_unavailable")?;
    Ok((doc_rev, "legacy", SessionSource::Legacy(parsed)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutKind {
    Single,
    Split,
    Unknown,
}

impl LayoutKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Split => "split",
            Self::Unknown => "unknown",
        }
    }
}

impl SessionSource<'_> {
    pub(crate) fn get_path(&self, keys: &[&str]) -> Result<Option<Value>, &'static str> {
        match self {
            Self::Parts(conn) => {
                let key_json =
                    serde_json::to_string(&json!(keys)).map_err(|_| "session_state_unavailable")?;
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT payload FROM profile_state_document_parts \
                         WHERE domain = 'workspaceSession' AND part_key = ?1",
                        [key_json],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|_| "session_state_unavailable")?;
                raw.map(|s| serde_json::from_str(&s).map_err(|_| "session_state_unavailable"))
                    .transpose()
            }
            Self::Legacy(root) => {
                if !root.is_object() {
                    return Err("session_state_unavailable");
                }
                let mut cur = root;
                for (idx, k) in keys.iter().enumerate() {
                    let Some(next) = cur.get(*k) else {
                        return Ok(None);
                    };
                    if idx + 1 < keys.len() && !next.is_object() {
                        return Err("session_state_unavailable");
                    }
                    cur = next;
                }
                Ok(Some(cur.clone()))
            }
        }
    }
}

fn nonempty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn opt_str_field(v: Option<Value>) -> Result<Option<String>, &'static str> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err("session_state_unavailable"),
    }
}

fn normalize_host_id(v: Option<&Value>) -> Result<String, &'static str> {
    match v {
        None | Some(Value::Null) => Ok("local".to_string()),
        Some(Value::String(s)) if s.is_empty() || s == "local" => Ok("local".to_string()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err("session_state_unavailable"),
    }
}

fn has_sqlite_table(conn: &Connection, name: &str) -> Result<bool, &'static str> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
    .map_err(|_| "session_state_unavailable")
}

struct ParsedSessionSnapshot {
    topology: SessionTopologyV1,
    profile_db: PathBuf,
    terminal_chat_layout_error: bool,
}

fn parse_session_from_db(
    profile_id: String,
    profile_db: PathBuf,
) -> Result<ParsedSessionSnapshot, &'static str> {
    check_db_and_sidecars(&profile_db)?;
    let conn = Connection::open_with_flags(
        &profile_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| "session_state_unavailable")?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .map_err(|_| "session_state_unavailable")?;
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(|_| "session_state_unavailable")?;
    conn.execute_batch("BEGIN;")
        .map_err(|_| "session_state_unavailable")?;

    let (revision, source_kind_str, source) = arbitrate_workspace_session_source(&conn)?;
    let source_kind = source_kind_str.to_string();

    let ws_host_val = source.get_path(&["activeWorkspaceExecutionHostId"])?;
    let workspace_host = normalize_host_id(ws_host_val.as_ref())?;

    let active_wk = opt_str_field(source.get_path(&["activeWorktreeId"])?)?;
    let Some(wk) = active_wk else {
        return Ok(ParsedSessionSnapshot {
            topology: SessionTopologyV1 {
                profile_id,
                revision,
                source_kind,
                execution_host_id: workspace_host,
                active_worktree_id: None,
                active_group_id: None,
                layout_kind: LayoutKind::Single.as_str().to_string(),
                group_count: 0,
                is_single_native_chat_group: false,
                active_tab: None,
            },
            profile_db,
            terminal_chat_layout_error: false,
        });
    };

    let active_group_id = opt_str_field(source.get_path(&["activeGroupIdByWorktree", &wk])?)?;
    let groups_arr = match source.get_path(&["tabGroups", &wk])? {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr,
        Some(_) => return Err("session_state_unavailable"),
    };
    let layout_kind = match source.get_path(&["tabGroupLayouts", &wk])? {
        None => LayoutKind::Single,
        Some(Value::Object(map)) => match map.get("type").and_then(Value::as_str) {
            Some("leaf") => LayoutKind::Single,
            Some("split") => LayoutKind::Split,
            _ => LayoutKind::Unknown,
        },
        Some(_) => LayoutKind::Unknown,
    };
    let tabs_arr = match source.get_path(&["unifiedTabs", &wk])? {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr,
        Some(_) => return Err("session_state_unavailable"),
    };

    let find_tab = |tid: &str| -> Result<Option<&Value>, &'static str> {
        for t in &tabs_arr {
            let Some(obj) = t.as_object() else {
                return Err("session_state_unavailable");
            };
            if obj.get("id").and_then(Value::as_str) != Some(tid) {
                continue;
            }
            match obj.get("worktreeId") {
                None => return Ok(Some(t)),
                Some(Value::String(w)) if w.is_empty() || w == wk.as_str() => return Ok(Some(t)),
                Some(Value::String(_)) => continue,
                Some(_) => return Err("session_state_unavailable"),
            }
        }
        Ok(None)
    };
    let group_active_tab = |g: &Value| -> Result<Option<&Value>, &'static str> {
        let Some(obj) = g.as_object() else {
            return Err("session_state_unavailable");
        };
        if let Some(tid) = nonempty_str(obj.get("activeTabId")) {
            return find_tab(&tid);
        }
        let Some(arr) = obj.get("recentTabIds").and_then(Value::as_array) else {
            return Ok(None);
        };
        for tid in arr.iter().rev().filter_map(Value::as_str) {
            if let Some(t) = find_tab(tid)? {
                return Ok(Some(t));
            }
        }
        Ok(None)
    };
    let tab_is_confirmed_non_native_chat = |tab: &Value| -> Result<bool, &'static str> {
        match tab.get("contentType").and_then(Value::as_str) {
            Some("editor" | "diff" | "browser") => Ok(true),
            Some("terminal") => match tab.get("viewMode") {
                None | Some(Value::Null) => Ok(true),
                Some(Value::String(m)) if m != "chat" => Ok(true),
                Some(Value::String(_)) => {
                    let Some(eid) = nonempty_str(tab.get("entityId")) else {
                        return Ok(false);
                    };
                    let Some(layout) = source.get_path(&["terminalLayoutsByTabId", &eid])? else {
                        return Ok(false);
                    };
                    let a = layout.get("activeLeafId").and_then(Value::as_str);
                    let c = layout.get("chatLeafId").and_then(Value::as_str);
                    Ok(matches!(
                        (a, c),
                        (Some(al), Some(cl)) if is_valid_leaf_uuid(al) && is_valid_leaf_uuid(cl) && al != cl
                    ))
                }
                Some(_) => Ok(false),
            },
            _ => Ok(false),
        }
    };

    let mut possible_native_chat_groups = 0usize;
    for g in &groups_arr {
        let confirmed_non_chat = match group_active_tab(g)? {
            Some(t) => tab_is_confirmed_non_native_chat(t)?,
            None => false,
        };
        if !confirmed_non_chat {
            possible_native_chat_groups += 1;
        }
    }
    let is_single_native_chat_group = match layout_kind {
        LayoutKind::Unknown => false,
        LayoutKind::Single => groups_arr.len() <= 1 || possible_native_chat_groups <= 1,
        LayoutKind::Split => groups_arr.len() >= 2 && possible_native_chat_groups <= 1,
    };

    let resolved_group_and_tab: Option<(String, &Value)> = if groups_arr.is_empty() {
        if layout_kind == LayoutKind::Single && active_group_id.is_none() {
            if let Some(tid) = opt_str_field(source.get_path(&["activeTabIdByWorktree", &wk])?)? {
                find_tab(&tid)?.map(|t| {
                    let gid =
                        nonempty_str(t.get("groupId")).unwrap_or_else(|| "default".to_string());
                    (gid, t)
                })
            } else {
                None
            }
        } else {
            None
        }
    } else if layout_kind == LayoutKind::Split && groups_arr.len() < 2 {
        None
    } else {
        let group_opt = if let Some(ref gid) = active_group_id {
            groups_arr
                .iter()
                .find(|g| g.get("id").and_then(Value::as_str) == Some(gid.as_str()))
        } else if groups_arr.len() == 1 && layout_kind == LayoutKind::Single {
            Some(&groups_arr[0])
        } else {
            None
        };
        if let Some(g) = group_opt {
            if let Some(gid) = nonempty_str(g.get("id")) {
                group_active_tab(g)?.map(|t| (gid, t))
            } else {
                None
            }
        } else {
            None
        }
    };

    let mut terminal_chat_layout_error = false;
    let (resolved_group_id, active_tab) = if let Some((gid, tab)) = resolved_group_and_tab {
        let tab_host = normalize_host_id(tab.get("executionHostId"))?;
        let tab_id = nonempty_str(tab.get("id"));
        let entity_id = nonempty_str(tab.get("entityId"));
        if let (Some(tab_id), Some(entity_id)) = (tab_id, entity_id) {
            let content_type = tab
                .get("contentType")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let view_mode = opt_str_field(tab.get("viewMode").cloned())?;
            let (target_kind, active_leaf_id, pane_key) = match content_type.as_str() {
                "agent-session" | "room" => ("native_chat".to_string(), None, None),
                "terminal" => {
                    let term_layout = source.get_path(&["terminalLayoutsByTabId", &entity_id])?;
                    let active_leaf = term_layout
                        .as_ref()
                        .and_then(|l| l.get("activeLeafId"))
                        .and_then(Value::as_str)
                        .filter(|s| is_valid_leaf_uuid(s))
                        .map(ToString::to_string);
                    let chat_leaf = term_layout
                        .as_ref()
                        .and_then(|l| l.get("chatLeafId"))
                        .and_then(Value::as_str)
                        .filter(|s| is_valid_leaf_uuid(s))
                        .map(ToString::to_string);
                    let pkey = active_leaf
                        .as_deref()
                        .and_then(|l| make_pane_key(&entity_id, l));
                    if view_mode.as_deref() == Some("chat") {
                        match (active_leaf.as_deref(), chat_leaf.as_deref()) {
                            (Some(a), Some(c)) if a == c => {
                                ("native_chat".to_string(), active_leaf, pkey)
                            }
                            (Some(_), Some(_)) => ("chat_terminal".to_string(), active_leaf, pkey),
                            _ => {
                                terminal_chat_layout_error = true;
                                ("chat_terminal".to_string(), active_leaf, pkey)
                            }
                        }
                    } else {
                        ("plain_terminal".to_string(), active_leaf, pkey)
                    }
                }
                _ => ("other".to_string(), None, None),
            };
            (
                Some(gid),
                Some(ActiveTabSummaryV1 {
                    tab_id,
                    entity_id,
                    content_type,
                    execution_host_id: tab_host,
                    view_mode,
                    target_kind,
                    active_leaf_id,
                    pane_key,
                }),
            )
        } else {
            (Some(gid), None)
        }
    } else {
        (active_group_id, None)
    };

    Ok(ParsedSessionSnapshot {
        topology: SessionTopologyV1 {
            profile_id,
            revision,
            source_kind,
            execution_host_id: workspace_host,
            active_worktree_id: Some(wk),
            active_group_id: resolved_group_id,
            layout_kind: layout_kind.as_str().to_string(),
            group_count: groups_arr.len(),
            is_single_native_chat_group,
            active_tab,
        },
        profile_db,
        terminal_chat_layout_error,
    })
}

pub fn read_session_topology(user_data_dir: &Path) -> Result<SessionTopologyV1, &'static str> {
    let (profile_id, profile_db) = resolve_active_profile_db(user_data_dir)?;
    Ok(parse_session_from_db(profile_id, profile_db)?.topology)
}

pub fn resolve_composer_target(user_data_dir: &Path) -> Result<ComposerTarget, &'static str> {
    let (profile_id, profile_db) = resolve_active_profile_db(user_data_dir)?;
    let parsed = parse_session_from_db(profile_id, profile_db)?;
    let topo = parsed.topology;
    if topo.execution_host_id != "local" {
        return Err("remote_workspace_unsupported");
    }
    let Some(worktree_id) = topo.active_worktree_id else {
        return Err("no_focused_workspace");
    };
    let Some(group_id) = topo.active_group_id else {
        return Err("no_active_chat");
    };
    let Some(tab) = topo.active_tab else {
        return Err("no_active_chat");
    };
    if tab.execution_host_id != "local" {
        return Err("remote_workspace_unsupported");
    }
    if parsed.terminal_chat_layout_error {
        return Err("terminal_layout_unavailable");
    }
    if tab.target_kind != "native_chat" {
        return Err("no_active_chat");
    }
    Ok(ComposerTarget {
        profile_id: topo.profile_id,
        profile_db: parsed.profile_db,
        revision: topo.revision,
        worktree_id,
        group_id,
        tab_id: tab.tab_id,
        entity_id: tab.entity_id,
        is_single_native_chat_group: topo.is_single_native_chat_group,
    })
}

pub fn verify_composer_target_unchanged(
    user_data_dir: &Path,
    expected: &ComposerTarget,
) -> Result<(), &'static str> {
    let current = resolve_composer_target(user_data_dir).map_err(|_| "target_changed")?;
    if current.same_identity(expected) {
        Ok(())
    } else {
        Err("target_changed")
    }
}
