//! Orca focus detection, project/issue matching helpers, bot allowlist, and tab resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};

use crate::paths::{check_db_and_sidecars, resolve_active_profile_db};

const MAX_BOT_JSON_BYTES: usize = 65_536;
const MAX_DOC_BYTES: usize = 8_388_608;
const SQLITE_BUSY_MS: u64 = 1_500;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusContext {
    pub focused_session_id: Option<String>,
    pub active_worktree_id: Option<String>,
    pub project_slug: Option<String>,
    pub focused_worktree_issues: Vec<String>,
    pub is_focused_bot_home: bool,
    pub is_focused_bot_folder: bool,
    pub bot_id_to_name: BTreeMap<String, String>,
    pub allowed_bots: BTreeSet<String>,
    pub project_worktrees: BTreeMap<String, String>,
}

pub fn is_valid_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

pub fn normalize_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '-' | '_') && !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Extract Linear issue identifiers (`[A-Z][A-Z0-9]{1,9}-\d+`, ASCII case-insensitive)
/// with strict alphanumeric word boundaries.
pub fn extract_issue_identifiers(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut results = Vec::new();
    let mut seen = BTreeSet::new();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_word_start && b.is_ascii_alphabetic() {
            let start = i;
            let mut j = i + 1;
            while j < len && j - start < 10 && bytes[j].is_ascii_alphanumeric() {
                j += 1;
            }
            let prefix_len = j - start;
            if (2..=10).contains(&prefix_len) && j < len && bytes[j] == b'-' {
                let dash_pos = j;
                let mut k = dash_pos + 1;
                while k < len && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                let digits_len = k - (dash_pos + 1);
                let at_word_end = k == len || !bytes[k].is_ascii_alphanumeric();
                if (1..=9).contains(&digits_len) && at_word_end {
                    let id = text[start..k].to_ascii_uppercase();
                    if seen.insert(id.clone()) {
                        results.push(id);
                    }
                    i = k;
                    continue;
                }
            }
        }
        i += 1;
    }
    results
}

fn read_small_regular_nofollow(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(path).ok()?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

fn scan_bots_on_disk(orca_bots_dir: &Path) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let mut allowed = BTreeSet::new();
    let mut id_to_name = BTreeMap::new();
    let Ok(meta) = fs::symlink_metadata(orca_bots_dir) else {
        return (allowed, id_to_name);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return (allowed, id_to_name);
    }
    let Ok(entries) = fs::read_dir(orca_bots_dir) else {
        return (allowed, id_to_name);
    };
    for ent in entries.flatten() {
        let p = ent.path();
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        if m.file_type().is_symlink() || !m.is_dir() {
            continue;
        }
        if let Some(folder_name) = p.file_name().and_then(|n| n.to_str())
            && !folder_name.is_empty()
            && !folder_name.starts_with('.')
        {
            allowed.insert(folder_name.to_string());
        }
        if let Some(bytes) = read_small_regular_nofollow(&p.join("bot.json"), MAX_BOT_JSON_BYTES)
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && let Some(name) = v.get("name").and_then(Value::as_str).map(str::trim)
            && !name.is_empty()
        {
            allowed.insert(name.to_string());
            if let Some(id) = v.get("id").and_then(Value::as_str).map(str::trim)
                && !id.is_empty()
            {
                id_to_name.insert(id.to_string(), name.to_string());
            }
        }
    }
    (allowed, id_to_name)
}

pub fn scan_allowed_bots(orca_bots_dir: &Path) -> BTreeSet<String> {
    scan_bots_on_disk(orca_bots_dir).0
}

fn open_profile_db_ro(user_data_dir: &Path) -> Option<Connection> {
    let (_pid, db_path) = resolve_active_profile_db(user_data_dir).ok()?;
    check_db_and_sidecars(&db_path).ok()?;
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .ok()?;
    conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_MS))
        .ok()?;
    conn.execute_batch("BEGIN;").ok()?;
    Some(conn)
}

fn read_domain_items(conn: &Connection, domain: &str) -> Vec<Value> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT payload FROM profile_state_documents WHERE domain = ?1 AND length(payload) <= ?2",
            rusqlite::params![domain, MAX_DOC_BYTES as i64],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(s) = raw else {
        return Vec::new();
    };
    let mut v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
    if let Some(nested) = v.get_mut(domain) {
        v = nested.take();
    }
    match v {
        Value::Array(arr) => arr,
        Value::Object(map) => map.into_values().collect(),
        _ => Vec::new(),
    }
}

fn read_ws_part(conn: &Connection, legacy: Option<&Value>, keys: &[&str]) -> Option<Value> {
    let key_json = serde_json::to_string(&json!(keys)).ok()?;
    let part_raw: Option<String> = conn
        .query_row(
            "SELECT payload FROM profile_state_document_parts WHERE domain = 'workspaceSession' AND part_key = ?1",
            [key_json],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if let Some(s) = part_raw
        && let Ok(v) = serde_json::from_str::<Value>(&s)
    {
        return Some(v);
    }
    let mut cur = legacy?;
    for k in keys {
        cur = cur.get(*k)?;
    }
    Some(cur.clone())
}

fn read_legacy_ws(conn: &Connection) -> Option<Value> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT payload FROM profile_state_documents WHERE domain = 'workspaceSession' AND length(payload) <= ?1",
            [MAX_DOC_BYTES as i64],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    raw.and_then(|s| serde_json::from_str(&s).ok())
}

fn basename_of(path: &str) -> Option<String> {
    Path::new(path.trim().trim_end_matches(['/', '\\']))
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn read_focus_context(user_data_dir: &Path, orca_bots_dir: &Path) -> FocusContext {
    let (allowed_bots, bot_id_to_name) = scan_bots_on_disk(orca_bots_dir);
    let mut ctx = FocusContext {
        allowed_bots,
        bot_id_to_name,
        ..Default::default()
    };
    let Some(conn) = open_profile_db_ro(user_data_dir) else {
        return ctx;
    };
    let legacy = read_legacy_ws(&conn);

    // 1) Parse bots, repos, and folderWorkspaces
    let mut bot_folder_ids: BTreeSet<String> = BTreeSet::new();
    let mut bot_home_chats: BTreeSet<String> = BTreeSet::new();
    for b in read_domain_items(&conn, "bots") {
        let name = b.get("name").and_then(Value::as_str).map(str::trim);
        if let (Some(id), Some(n)) = (b.get("id").and_then(Value::as_str), name)
            && !n.is_empty()
        {
            ctx.bot_id_to_name.insert(id.to_string(), n.to_string());
            ctx.allowed_bots.insert(n.to_string());
        }
        if let Some(fw) = b.get("folderWorkspaceId").and_then(Value::as_str) {
            let clean = fw.strip_prefix("folder:").unwrap_or(fw);
            if !clean.is_empty() {
                bot_folder_ids.insert(clean.to_string());
            }
        }
        if let Some(hc) = b
            .get("chatSessionId")
            .or_else(|| b.get("homeChatId"))
            .and_then(Value::as_str)
            && is_valid_uuid(hc)
        {
            bot_home_chats.insert(hc.to_ascii_lowercase());
        }
    }

    let bots_canon =
        fs::canonicalize(orca_bots_dir).unwrap_or_else(|_| orca_bots_dir.to_path_buf());
    let mut folder_paths: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    for fw in read_domain_items(&conn, "folderWorkspaces") {
        let Some(raw_id) = fw.get("id").and_then(Value::as_str) else {
            continue;
        };
        let clean = raw_id.strip_prefix("folder:").unwrap_or(raw_id).to_string();
        let fp = fw
            .get("folderPath")
            .and_then(Value::as_str)
            .map(str::to_string);
        let nm = fw.get("name").and_then(Value::as_str).map(str::to_string);
        if let Some(ref p) = fp {
            let p_path = PathBuf::from(p);
            let p_canon = fs::canonicalize(&p_path).unwrap_or(p_path);
            if p_canon.starts_with(&bots_canon) {
                bot_folder_ids.insert(clean.clone());
            }
        }
        folder_paths.insert(clean, (nm, fp));
    }

    let mut repo_by_id: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for repo in read_domain_items(&conn, "repos") {
        let Some(id) = repo.get("id").and_then(Value::as_str) else {
            continue;
        };
        let path_str = ["path", "repoPath", "rootPath"]
            .into_iter()
            .find_map(|k| repo.get(k).and_then(Value::as_str))
            .map(str::to_string);
        let disp = repo
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| path_str.as_deref().and_then(basename_of));
        if let Some(name) = disp {
            let norm = normalize_name(&name);
            if let Some(ref p) = path_str {
                ctx.project_worktrees
                    .entry(norm)
                    .or_insert_with(|| format!("{id}::{p}"));
            }
            repo_by_id.insert(id.to_string(), (name, path_str));
        }
    }

    // 2) Active worktree & focused agent-session tab
    let wk = read_ws_part(&conn, legacy.as_ref(), &["activeWorktreeId"])
        .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string));
    ctx.active_worktree_id = wk.clone();

    if let Some(ref wk_id) = wk {
        if let Some(fid) = wk_id.strip_prefix("folder:") {
            if bot_folder_ids.contains(fid) {
                ctx.is_focused_bot_folder = true;
            } else if let Some((nm, fp)) = folder_paths.get(fid) {
                ctx.project_slug = nm.clone().or_else(|| fp.as_deref().and_then(basename_of));
                if let Some(p) = fp {
                    ctx.focused_worktree_issues = extract_issue_identifiers(p);
                }
            }
        } else if let Some((rid, path_part)) = wk_id.split_once("::") {
            ctx.focused_worktree_issues = extract_issue_identifiers(path_part);
            if let Some((disp, _)) = repo_by_id.get(rid) {
                ctx.project_slug = Some(disp.clone());
            } else {
                ctx.project_slug = basename_of(path_part);
            }
        } else {
            ctx.focused_worktree_issues = extract_issue_identifiers(wk_id);
        }

        let tabs = read_ws_part(&conn, legacy.as_ref(), &["unifiedTabs", wk_id])
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let agents: Vec<&Value> = tabs
            .iter()
            .filter(|t| t.get("contentType").and_then(Value::as_str) == Some("agent-session"))
            .collect();
        let find_by_id = |id: &str| {
            agents
                .iter()
                .copied()
                .find(|t| t.get("id").and_then(Value::as_str) == Some(id))
        };
        let groups = read_ws_part(&conn, legacy.as_ref(), &["tabGroups", wk_id])
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let active_gid = read_ws_part(&conn, legacy.as_ref(), &["activeGroupIdByWorktree", wk_id])
            .and_then(|v| v.as_str().map(str::to_string));
        let active_tid = read_ws_part(&conn, legacy.as_ref(), &["activeTabIdByWorktree", wk_id])
            .and_then(|v| v.as_str().map(str::to_string));

        let pick_group = |g: &Value| {
            g.get("activeTabId")
                .and_then(Value::as_str)
                .and_then(find_by_id)
                .or_else(|| {
                    g.get("recentTabIds")
                        .and_then(Value::as_array)?
                        .iter()
                        .rev()
                        .filter_map(Value::as_str)
                        .find_map(find_by_id)
                })
        };

        let selected = active_gid
            .as_deref()
            .and_then(|gid| {
                groups
                    .iter()
                    .find(|g| g.get("id").and_then(Value::as_str) == Some(gid))
            })
            .and_then(pick_group)
            .or_else(|| active_tid.as_deref().and_then(find_by_id))
            .or_else(|| {
                groups
                    .first()
                    .filter(|_| groups.len() == 1)
                    .and_then(pick_group)
            })
            .or_else(|| {
                agents
                    .iter()
                    .copied()
                    .max_by_key(|a| a.get("lastFocusedAt").and_then(Value::as_u64).unwrap_or(0))
            });

        if let Some(tab) = selected {
            if let Some(eid) = tab.get("entityId").and_then(Value::as_str)
                && is_valid_uuid(eid)
            {
                let norm_eid = eid.to_ascii_lowercase();
                let tab_is_home = tab.get("isHome").and_then(Value::as_bool) == Some(true)
                    || tab.get("home").and_then(Value::as_bool) == Some(true)
                    || bot_home_chats.contains(&norm_eid);
                ctx.focused_session_id = Some(norm_eid);
                if tab_is_home {
                    ctx.is_focused_bot_home = true;
                }
            }
        } else if ctx.is_focused_bot_folder {
            ctx.is_focused_bot_home = true;
        }
    }

    ctx
}

/// Locates `(worktree, tabId)` for a main session UUID in `profile-state.db` `unifiedTabs`.
pub fn find_unified_tab_for_session(
    user_data_dir: &Path,
    session_id: &str,
    preferred_worktree: Option<&str>,
) -> Option<(String, String)> {
    let conn = open_profile_db_ro(user_data_dir)?;
    let target = session_id.to_ascii_lowercase();
    let legacy = read_legacy_ws(&conn);

    // 1) Check preferred_worktree first if specified.
    if let Some(pref) = preferred_worktree.filter(|s| !s.is_empty())
        && let Some(tabs) = read_ws_part(&conn, legacy.as_ref(), &["unifiedTabs", pref])
            .and_then(|v| v.as_array().cloned())
        && let Some(tid) = match_tab_in_array(&tabs, &target)
    {
        return Some((pref.to_string(), tid));
    }

    // 2) Scan all `["unifiedTabs", "<wk>"]` part rows.
    if let Ok(mut stmt) = conn.prepare(
        "SELECT part_key, payload FROM profile_state_document_parts \
         WHERE domain = 'workspaceSession' AND part_key LIKE '[\"unifiedTabs\",%'",
    ) && let Ok(rows) =
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    {
        for (pk, payload) in rows.flatten() {
            let Ok(keys) = serde_json::from_str::<Vec<String>>(&pk) else {
                continue;
            };
            if keys.len() != 2 || keys[0] != "unifiedTabs" {
                continue;
            }
            let Ok(Value::Array(tabs)) = serde_json::from_str::<Value>(&payload) else {
                continue;
            };
            if let Some(tid) = match_tab_in_array(&tabs, &target) {
                return Some((keys[1].clone(), tid));
            }
        }
    }

    // 3) Legacy document fallback.
    if let Some(Value::Object(map)) = legacy.as_ref().and_then(|v| v.get("unifiedTabs")) {
        for (wk, tabs_val) in map {
            if let Some(tabs) = tabs_val.as_array()
                && let Some(tid) = match_tab_in_array(tabs, &target)
            {
                return Some((wk.clone(), tid));
            }
        }
    }
    None
}

fn match_tab_in_array(tabs: &[Value], target_lower: &str) -> Option<String> {
    for t in tabs {
        let Some(eid) = t.get("entityId").and_then(Value::as_str) else {
            continue;
        };
        if eid.eq_ignore_ascii_case(target_lower)
            && let Some(tid) = t.get("id").and_then(Value::as_str)
            && !tid.is_empty()
        {
            return Some(tid.to_string());
        }
    }
    None
}
