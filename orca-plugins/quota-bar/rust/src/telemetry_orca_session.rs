//! Resolve the active tab first. Account selection and modification times never imply focus.
use crate::{
    model::{ProbePaths, ProviderTab as P, hash_account_tag, sha256_hex_prefix32},
    orca_accounts::{Accounts, valid_id},
    telemetry_model::*,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
pub fn database_stamp(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let mut token = String::new();
    for ext in ["", "-shm", "-journal", "-wal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(ext);
        match fs::symlink_metadata(p) {
            Ok(m) if !m.is_file() => return None,
            Ok(m) if ext.is_empty() || (ext == "-wal" && m.len() > 0) => token.push_str(&format!(
                "{}:{}:{}:{};",
                m.ino(),
                m.mtime(),
                m.mtime_nsec(),
                m.len()
            )),
            Err(e) if ext.is_empty() || e.kind() != std::io::ErrorKind::NotFound => return None,
            _ => {}
        }
    }
    Some(token)
}
pub fn readonly(path: &Path) -> Option<Connection> {
    database_stamp(path)?;
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    c.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
        .ok()?;
    c.busy_timeout(Duration::from_millis(250)).ok()?;
    Some(c)
}
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Focus {
    pub revision: u64,
    pub orca_id: Option<String>,
}
pub fn read_orca_focus(p: &ProbePaths) -> Option<Focus> {
    let c = readonly(&p.orca_profile_db)?;
    c.execute_batch("BEGIN").ok()?;
    let revision=c.query_row("SELECT revision FROM profile_state_document_parts_meta WHERE domain='workspaceSession'",[],|r|r.get(0)).ok()?;
    let part = |key: Value| -> Option<Value> {
        let s:String=c.query_row("SELECT payload FROM profile_state_document_parts WHERE domain='workspaceSession' AND part_key=?1",[key.to_string()],|r|r.get(0)).ok()?;
        serde_json::from_str(&s).ok()
    };
    let wk = part(json!(["activeWorktreeId"]))?;
    if wk.is_null() {
        return Some(Focus {
            revision,
            orca_id: None,
        });
    }
    let active = part(json!(["activeTabIdByWorktree", wk]))?;
    let tabs = part(json!(["unifiedTabs", wk]))?;
    let agent = tabs.as_array()?.iter().filter(|t| {
        t["contentType"] == "agent-session" && t.get("worktreeId").is_none_or(|w| w == &wk)
    });
    let selected = agent.clone().find(|t| t["id"] == active).or_else(|| {
        agent
            .filter(|t| t.get("lastFocusedAt").is_some())
            .max_by_key(|t| num(&t["lastFocusedAt"]))
    });
    let orca_id = selected
        .and_then(|t| t["entityId"].as_str())
        .filter(|id| valid_id(id))
        .map(str::to_owned);
    Some(Focus { revision, orca_id })
}
#[derive(Debug, Clone)]
pub struct Member {
    pub sid: Id,
    pub provider: P,
    pub title: String,
    pub native: String,
    pub account: Option<Id>,
    pub model: Option<String>,
    pub home: Option<PathBuf>,
    pub slot: String,
}
fn account(p: P, v: &Value) -> Option<Id> {
    let id = v["launchedAccount"]["accountId"].as_str()?;
    valid_id(id).then(|| hash_account_tag(p.key(), id))
}
/// UI-only entry points are never valid agent providers.
pub fn parse_agent_provider(raw: &str) -> Option<P> {
    match raw {
        "antigravity" => Some(P::Antigravity),
        "codex" => Some(P::Codex),
        "kiro" => Some(P::Kiro),
        "opencode" => Some(P::OpenCode),
        _ => None,
    }
}
fn member(db: &Connection, id: &str) -> Option<Member> {
    let (body, adopted): (String, Option<String>) = db
        .query_row(
            "SELECT record_json,adopted_native_id FROM agent_session_records WHERE session_id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .or_else(|_| {
            db.query_row(
                "SELECT record_json FROM agent_session_records WHERE session_id=?",
                [id],
                |r| Ok((r.get(0)?, None)),
            )
        })
        .ok()?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let provider = parse_agent_provider(v["provider"].as_str()?)?;
    let native = adopted
        .or_else(|| {
            let h = &v["providerHandleChain"].as_array()?.last()?["handle"];
            h["threadId"]
                .as_str()
                .or_else(|| h["nativeId"].as_str())
                .map(str::to_owned)
        })
        .filter(|s| valid_id(s))?;
    let home = v["launchedAccount"]["accountHome"]["path"]
        .as_str()
        .or_else(|| v["accountHome"]["path"].as_str())
        .map(PathBuf::from)
        .filter(|h| {
            h.is_absolute() && !h.components().any(|x| x == std::path::Component::ParentDir)
        });
    Some(Member {
        sid: session_id(provider, &native),
        provider,
        title: public_title(provider, id),
        native,
        account: account(provider, &v),
        // The requested Antigravity routing alias is not a response model.
        model: (provider != P::Antigravity)
            .then(|| v["options"]["model"].as_str().and_then(model_id))
            .flatten(),
        home,
        slot: sha256_hex_prefix32(id),
    })
}
pub fn family(p: &ProbePaths, focus: &Focus) -> Vec<Member> {
    let Some(root) = &focus.orca_id else {
        return vec![];
    };
    let Some(db) = readonly(&p.orca_session_db) else {
        return vec![];
    };
    let graph = readonly(&p.orca_orchestration_db);
    let mut members = vec![];
    let mut queue = vec![(root.clone(), 0)];
    let mut i = 0;
    while i < queue.len() && members.len() < 17 {
        let (id, level) = queue[i].clone();
        i += 1;
        let Some(item) = member(&db, &id) else {
            continue;
        };
        if !members.iter().any(|m: &Member| m.sid == item.sid) {
            members.push(item)
        }
        if level >= 2 {
            continue;
        }
        if let Some(g) = &graph {
            for sql in [
                "SELECT target FROM worker_dock_delegations WHERE source=? LIMIT 16",
                "SELECT assignee_orca_session_id FROM dispatch_contexts WHERE creator_orca_session_id=? LIMIT 16",
            ] {
                if let Ok(mut q) = g.prepare(sql)
                    && let Ok(items) = q.query_map([&id], |r| r.get::<_, String>(0))
                {
                    for child in items.flatten() {
                        if queue.len() < 17 && !queue.iter().any(|(s, _)| s == &child) {
                            queue.push((child, level + 1))
                        }
                    }
                }
            }
        }
    }
    members
}
fn bound_by_native(db: &Connection, p: P, native: &str) -> Option<u64> {
    let mut q = db
        .prepare_cached(
            "SELECT record_json FROM agent_session_records WHERE adopted_native_id=? LIMIT 2",
        )
        .ok()?;
    let mut rows = q.query([native]).ok()?;
    let record: String = rows.next().ok()??.get(0).ok()?;
    if rows.next().ok()?.is_some() {
        return None;
    }
    let v: Value = serde_json::from_str(&record).ok()?;
    (v["provider"] == p.key()).then(|| account(p, &v)).flatten()
}
fn walk(dir: &Path, depth: u8, deadline: Instant, cb: &mut impl FnMut(&Path)) {
    if depth == 0 || !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(items) = fs::read_dir(dir) else { return };
    for ent in items.flatten() {
        if Instant::now() >= deadline {
            break;
        }
        if (ent.file_name().to_string_lossy().starts_with('.')
            && ent.file_name() != ".system_generated")
            || ent.file_name() == "cli"
        {
            continue;
        }
        let Ok(t) = ent.file_type() else { continue };
        if t.is_dir() {
            walk(&ent.path(), depth - 1, deadline, cb)
        } else if t.is_file() {
            cb(&ent.path())
        }
    }
}
fn first_json(path: &Path) -> Option<Value> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut line = String::new();
    let mut input = BufReader::new(f.take(262144));
    if path.ends_with("session.json") {
        input.read_to_string(&mut line).ok()?;
    } else {
        input.read_line(&mut line).ok()?;
    }
    serde_json::from_str(&line).ok()
}
fn kiro_id(id: &str) -> bool {
    id.strip_prefix("sess_")
        .is_some_and(|s| s.len() == 36 && s.bytes().all(|x| x.is_ascii_hexdigit() || x == b'-'))
}
fn identify(path: &Path, provider: P) -> Option<(String, Kind, Option<Id>, Option<String>)> {
    let name = path.file_name()?.to_str()?;
    let parent = path.parent()?;
    match provider {
        P::Codex if name.starts_with("rollout-") && name.ends_with(".jsonl") => {
            let header = first_json(path).unwrap_or_default();
            let meta = &header["payload"];
            let fallback = name.strip_suffix(".jsonl")?.strip_prefix("rollout-")?;
            let fallback =
                if fallback.len() > 36 && fallback.as_bytes()[fallback.len() - 37] == b'-' {
                    fallback.get(fallback.len() - 36..)?
                } else {
                    fallback
                };
            let id = meta["id"].as_str().unwrap_or(fallback);
            let parent = meta
                .pointer("/source/subagent/thread_spawn/parent_thread_id")
                .or_else(|| meta.get("parent_thread_id"))
                .and_then(Value::as_str);
            Some((
                id.into(),
                Kind::Codex,
                parent.map(|p| session_id(provider, p)),
                None,
            ))
        }
        P::Kiro if name == "messages.jsonl" && kiro_id(parent.file_name()?.to_str()?) => {
            let model = first_json(&parent.join("session.json"))
                .and_then(|v| model_id(v["modelId"].as_str()?));
            Some((
                parent.file_name()?.to_str()?.into(),
                Kind::Kiro,
                None,
                model,
            ))
        }
        P::Kiro if parent.ends_with("sub-executions") && name.ends_with(".jsonl") => {
            let root = parent.parent()?.file_name()?.to_str()?;
            if !kiro_id(root) {
                return None;
            }
            Some((
                name.trim_end_matches(".jsonl").into(),
                Kind::Kiro,
                Some(session_id(provider, root)),
                None,
            ))
        }
        P::Antigravity if parent.ends_with("conversations") && name.ends_with(".db") => Some((
            name.strip_suffix(".db")?.into(),
            Kind::Generation,
            None,
            None,
        )),
        P::Antigravity
            if name == "transcript.jsonl" && parent.ends_with(".system_generated/logs") =>
        {
            Some((
                parent.parent()?.parent()?.file_name()?.to_str()?.into(),
                Kind::Transcript,
                None,
                None,
            ))
        }
        _ => None,
    }
}
fn ag_parents(root: &Path) -> BTreeMap<Id, Id> {
    let mut pairs = BTreeMap::new();
    let Some(c) = readonly(&root.join("conversation_summaries.db")) else {
        return pairs;
    };
    for sql in [
        "SELECT conversation_id,parent_id FROM conversation_parents",
        "SELECT conversation_id,parent_conversation_id FROM conversation_summaries WHERE parent_conversation_id IS NOT NULL",
    ] {
        if let Ok(mut q) = c.prepare(sql)
            && let Ok(rows) =
                q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for (a, b) in rows.flatten() {
                pairs.insert(
                    session_id(P::Antigravity, &a),
                    session_id(P::Antigravity, &b),
                );
            }
        }
    }
    pairs
}
pub fn discover(
    p: &ProbePaths,
    list: Option<&Accounts>,
    family: &[Member],
    focused: bool,
    deadline: Instant,
) -> Vec<Source> {
    let mut dirs = BTreeSet::new();
    for d in &p.codex_session_dirs {
        dirs.insert((P::Codex, d.clone()));
    }
    for m in family {
        if m.provider == P::Codex
            && let Some(h) = &m.home
        {
            dirs.insert((P::Codex, h.join("sessions")));
        }
        if m.provider == P::Antigravity {
            dirs.insert((P::Antigravity, p.orca_agy_sessions_dir.join(&m.slot)));
        }
    }
    let mut homes = BTreeMap::new();
    for row in list.into_iter().flat_map(|l| &l.rows) {
        if let Some(h) = &row.home {
            let dir = if row.provider == P::Codex {
                h.join("sessions")
            } else {
                h.clone()
            };
            let key = (row.provider, dir);
            dirs.insert(key.clone());
            homes.insert(key, hash_account_tag(row.provider.key(), &row.id));
        }
    }
    dirs.insert((P::Kiro, p.kiro_sessions_dir.clone()));
    dirs.insert((P::Antigravity, p.agy_cli_dir.clone()));
    if !focused && let Ok(roots) = fs::read_dir(&p.orca_agy_sessions_dir) {
        for ent in roots.flatten() {
            let name = ent.file_name();
            if name.len() == 32
                && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
                && ent.file_type().is_ok_and(|t| t.is_dir())
            {
                dirs.insert((P::Antigravity, ent.path()));
            }
        }
    }
    let mut found = BTreeMap::new();
    for (provider, dir) in &dirs {
        if Instant::now() >= deadline {
            break;
        }
        if focused && !family.iter().any(|m| m.provider == *provider) {
            continue;
        }
        let parents = if *provider == P::Antigravity {
            ag_parents(dir)
        } else {
            BTreeMap::new()
        };
        let mut add = |file: &Path| {
            let Some((native, kind, parent, model)) = identify(file, *provider) else {
                return;
            };
            if !valid_id(&native) {
                return;
            }
            let mut src = Source::new(file.to_owned(), kind, &native);
            src.model = model;
            src.parent = parent.or_else(|| parents.get(&src.session).copied());
            src.account = homes.get(&(*provider, dir.clone())).copied();
            if let Some(m) = family
                .iter()
                .find(|m| m.provider == *provider && m.native == native)
            {
                src.title = m.title.clone();
                src.model = src.model.or(m.model.clone());
                src.account = m.account.or(src.account)
            }
            found.insert(src.id, (native, src));
        };
        if *provider == P::Antigravity {
            walk(&dir.join("conversations"), 1, deadline, &mut add);
            walk(&dir.join("brain"), 4, deadline, &mut add);
        } else {
            walk(dir, 6, deadline, &mut add)
        }
    }
    let mut selected: BTreeSet<Id> = family.iter().map(|m| m.sid).collect();
    for _ in 0..2 {
        let prior = selected.clone();
        for (_, src) in found.values() {
            if selected.len() < 17 && src.parent.is_some_and(|id| prior.contains(&id)) {
                selected.insert(src.session);
            }
        }
    }
    let db = readonly(&p.orca_session_db);
    found
        .into_values()
        .take_while(|_| Instant::now() < deadline)
        .filter(|(_, s)| !focused || selected.contains(&s.session))
        .map(|(id, mut s)| {
            if let Some(c) = &db {
                s.account = bound_by_native(c, s.provider, &id).or(s.account)
            }
            s
        })
        .collect()
}
