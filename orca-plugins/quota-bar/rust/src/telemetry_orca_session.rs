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
    path::{Component, Path, PathBuf},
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
    let none = Some(Focus {
        revision,
        orca_id: None,
    });
    if !wk.is_string() {
        return none;
    }
    let tabs = part(json!(["unifiedTabs", wk])).unwrap_or_default();
    let agents: Vec<_> = tabs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| {
            t["contentType"] == "agent-session" && t.get("worktreeId").is_none_or(|w| w == &wk)
        })
        .collect();
    if agents.is_empty() {
        return none;
    }
    let match_id = |id: &Value| {
        let id = id.as_str()?;
        agents.iter().copied().find(|t| t["id"] == id)
    };
    let in_group = |g: &Value| {
        let recent = || {
            g["recentTabIds"]
                .as_array()?
                .iter()
                .rev()
                .find_map(match_id)
        };
        match_id(&g["activeTabId"]).or_else(recent)
    };
    let active = part(json!(["activeGroupIdByWorktree", wk])).unwrap_or_default();
    let groups = part(json!(["tabGroups", wk])).unwrap_or_default();
    let groups = groups.as_array().map_or(&[][..], Vec::as_slice);
    let selected = active
        .as_str()
        .filter(|a| !a.is_empty())
        .and_then(|a| groups.iter().find(|g| g["id"] == a))
        .and_then(in_group)
        .or_else(|| match_id(&part(json!(["activeTabIdByWorktree", wk]))?))
        .or_else(|| {
            groups
                .first()
                .filter(|_| groups.len() == 1)
                .and_then(in_group)
        })
        .or_else(|| {
            agents
                .iter()
                .copied()
                .filter(|a| a["lastFocusedAt"].is_number())
                .max_by_key(|a| a["lastFocusedAt"].as_u64().unwrap_or_default())
        })
        .or_else(|| agents.last().copied());
    let orca_id = selected
        .and_then(|t| t["entityId"].as_str())
        .filter(|id| valid_id(id))
        .map(str::to_owned);
    Some(Focus { revision, orca_id })
}
#[derive(Debug, Clone)]
pub struct Member {
    pub group_key: String,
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

// Never use a conversation title as identity. Entity keys live only for this scan.
type Entity = (String, String);
fn sanitize_entity_name(raw: &str, allow_tilde: bool) -> Option<String> {
    let name = raw.trim();
    if matches!(name, "" | "." | "..")
        || (!allow_tilde && name == "~")
        || name.contains(['@', '/', '\\', ':'])
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(name.chars().take(48).collect())
}
fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)
}
fn canonical_dir(p: &Path) -> Option<PathBuf> {
    if !absolute(p) || !fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    fs::canonicalize(p).ok()
}
fn trusted_bot_roots(p: &ProbePaths) -> Vec<PathBuf> {
    let home = crate::model::home_dir();
    let local = p.orca_session_db.parent().map(|d| d.join("bots"));
    let global = p
        .orca_session_db
        .starts_with(&home)
        .then(|| home.join(".orca/bots"));
    local
        .iter()
        .chain(&global)
        .filter_map(|p| canonical_dir(p))
        .collect()
}
fn verified_bot_dir(raw: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let canon = canonical_dir(Path::new(raw))?;
    roots
        .iter()
        .any(|r| canon.parent() == Some(r.as_path()))
        .then_some(canon)
}
fn read_verified_bot_json(dir: &Path) -> Option<(Option<String>, Option<String>)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = dir.join("bot.json");
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 65536 {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let actual = file.metadata().ok()?;
    if meta.ino() != actual.ino()
        || meta.dev() != actual.dev()
        || canonical_dir(dir)?.as_path() != dir
    {
        return None;
    }
    let mut data = Vec::new();
    file.take(65537).read_to_end(&mut data).ok()?;
    if data.len() > 65536 {
        return None;
    }
    let v: Value = serde_json::from_slice(&data).ok()?;
    let display = v["name"]
        .as_str()
        .and_then(|n| sanitize_entity_name(n, false));
    Some((key(&v).map(str::to_owned), display))
}
fn documents(c: Option<&Connection>, domain: &str) -> Vec<Value> {
    let sql =
        "SELECT payload FROM profile_state_documents WHERE domain=?1 AND length(payload)<=8388608";
    let raw = c.and_then(|db| db.query_row(sql, [domain], |r| r.get::<_, String>(0)).ok());
    let mut v: Value = raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Some(nested) = v.get_mut(domain) {
        v = nested.take();
    }
    match v {
        Value::Array(items) => items,
        Value::Object(map) => map.into_iter().map(|(_, v)| v).collect(),
        _ => vec![],
    }
}
fn key(v: &Value) -> Option<&str> {
    v["id"].as_str().filter(|s| valid_id(s))
}
fn folder(id: &str) -> &str {
    id.strip_prefix("folder:").unwrap_or(id)
}
fn basename(p: &Path) -> Option<String> {
    if p == crate::model::home_dir() {
        return Some("~".into());
    }
    sanitize_entity_name(p.file_name()?.to_str()?, false)
}
fn project_path(raw: &str) -> Option<PathBuf> {
    let p = Path::new(raw);
    absolute(p).then(|| p.components().collect())
}
#[derive(Default)]
struct NameDirectory {
    roots: Vec<PathBuf>,
    bots: BTreeMap<String, Entity>,
    bot_folders: BTreeMap<String, Entity>,
    bot_dirs: BTreeMap<PathBuf, Entity>,
    folders: BTreeMap<String, Entity>,
    repos: BTreeMap<String, Entity>,
    paths: BTreeMap<PathBuf, Entity>,
}
impl NameDirectory {
    fn load(p: &ProbePaths) -> Self {
        let db = readonly(&p.orca_profile_db);
        let mut names = Self {
            roots: trusted_bot_roots(p),
            ..Default::default()
        };
        let name = |v: &Value, tilde| sanitize_entity_name(v.as_str()?, tilde);
        let verified = |v: &Value| verified_bot_dir(v.as_str()?, &names.roots);
        let mut aliases = BTreeMap::new();
        let mut profile = BTreeMap::new();
        let mut by_path = BTreeMap::new();
        let bots = documents(db.as_ref(), "bots");
        for b in &bots {
            let Some(id) = key(b) else {
                continue;
            };
            if let Some(f) = b["folderWorkspaceId"].as_str().filter(|s| valid_id(s)) {
                aliases.insert(folder(f), id);
            }
            if let Some(d) = verified(&b["folderPath"]) {
                by_path.insert(d, id);
            }
            if let Some(n) = name(&b["name"], false) {
                profile.insert(id, n.clone());
                names.bots.insert(id.into(), (format!("bot-id:{id}"), n));
            }
        }
        let mut registered = BTreeMap::new();
        let folders = documents(db.as_ref(), "folderWorkspaces");
        for f in &folders {
            let Some(id) = key(f).map(folder) else {
                continue;
            };
            let path = f["folderPath"].as_str();
            let name = name(&f["name"], true);
            if let Some(d) = verified(&f["folderPath"]) {
                registered.insert(d.clone(), (id, name));
                if let Some(bot) = aliases.get(id) {
                    by_path.insert(d, *bot);
                }
            } else if let Some(n) = name.or_else(|| basename(&project_path(path?)?)) {
                if let Some(bot) = aliases.get(id) {
                    names
                        .bots
                        .entry((*bot).into())
                        .or_insert_with(|| (format!("bot-id:{bot}"), n));
                } else {
                    names
                        .folders
                        .insert(id.into(), (format!("folder-id:{id}"), n));
                }
            }
        }
        for root in &names.roots {
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let Some(d) =
                    canonical_dir(&entry.path()).filter(|d| d.parent() == Some(root.as_path()))
                else {
                    continue;
                };
                let (file_id, file_name) = read_verified_bot_json(&d).unwrap_or_default();
                let link = by_path.get(&d).copied();
                let id = file_id.as_deref().or(link);
                let info = registered.get(&d);
                let Some(title) = file_name
                    .or_else(|| profile.get(id?).cloned())
                    .or_else(|| profile.get(link?).cloned())
                    .or_else(|| info?.1.clone())
                    .or_else(|| basename(&d))
                else {
                    continue;
                };
                let entity = (
                    id.map_or_else(
                        || format!("bot-dir:{}", sha256_hex_prefix32(&d.to_string_lossy())),
                        |i| format!("bot-id:{i}"),
                    ),
                    title,
                );
                for i in [id, link].into_iter().flatten() {
                    names.bots.insert(i.into(), entity.clone());
                }
                if let Some((f, _)) = info {
                    names.bot_folders.insert((*f).into(), entity.clone());
                }
                names.bot_dirs.insert(d, entity);
            }
        }
        for (f, id) in aliases {
            if let Some(entity) = names.bots.get(id) {
                names.bot_folders.insert(f.into(), entity.clone());
            }
        }
        for repo in documents(db.as_ref(), "repos") {
            let Some(id) = key(&repo) else {
                continue;
            };
            let p = ["path", "repoPath", "rootPath"]
                .into_iter()
                .find_map(|k| project_path(repo[k].as_str()?));
            let Some(n) = name(&repo["displayName"], true).or_else(|| basename(p.as_ref()?)) else {
                continue;
            };
            let entity = (format!("repo-id:{id}"), n);
            names.repos.insert(id.into(), entity.clone());
            if let Some(p) = p {
                names.paths.insert(p, entity);
            }
        }
        names
    }
    fn resolve(&self, g: Option<&Connection>, id: &str, v: &Value) -> Option<Entity> {
        let lookup = |sql: &str| {
            g?.prepare_cached(sql)
                .ok()?
                .query_row([id], |r| r.get::<_, String>(0))
                .ok()
        };
        let bot = lookup(
            "SELECT b.to_bot_id FROM worker_dock_delegations d JOIN bot_requests b ON b.message_id=d.message_id WHERE d.target=?1 ORDER BY d.rowid DESC LIMIT 1",
        );
        if let Some(e) = bot.and_then(|i| self.bots.get(&i)) {
            return Some(e.clone());
        }
        let dispatched = lookup(
            "SELECT w.worktree_id FROM dispatch_contexts d JOIN worker_dispatches w ON w.dispatch_id=d.id WHERE d.assignee_orca_session_id=?1 ORDER BY d.rowid DESC LIMIT 1",
        );
        let workspaces = [v["location"]["workspaceId"].as_str(), dispatched.as_deref()];
        for wk in workspaces.into_iter().flatten() {
            if let Some(e) = self.bot_folders.get(folder(wk)) {
                return Some(e.clone());
            }
        }
        let raw = v["launchDirectory"].as_str();
        if let Some(d) = raw.and_then(|s| verified_bot_dir(s, &self.roots))
            && let Some(e) = self.bot_dirs.get(&d)
        {
            return Some(e.clone());
        }
        for wk in workspaces.into_iter().flatten() {
            if let Some((id, dir)) = wk.split_once("::")
                && valid_id(id)
            {
                if let Some(e) = self.repos.get(id) {
                    return Some(e.clone());
                }
                if let Some(n) = project_path(dir).and_then(|p| basename(&p)) {
                    return Some((format!("repo-id:{id}"), n));
                }
            }
            if let Some(e) = self.folders.get(folder(wk)) {
                return Some(e.clone());
            }
        }
        let path = project_path(raw?)?;
        if let Some(e) = self.paths.get(&path) {
            return Some(e.clone());
        }
        Some((
            format!("dir:{}", sha256_hex_prefix32(&path.to_string_lossy())),
            basename(&path)?,
        ))
    }
}

// Whitelist session metadata inside SQLite; other record fields never cross FFI.
const RECORD:&str="json_object(
'provider',json_extract(record_json,'$.provider'),
'thread',coalesce(json_extract(record_json,'$.providerHandleChain[#-1].handle.threadId'),json_extract(record_json,'$.providerHandleChain[#-1].handle.nativeId')),
'options',json_object('model',json_extract(record_json,'$.options.model')),
'location',json_object('workspaceId',json_extract(record_json,'$.location.workspaceId')),
'launchDirectory',json_extract(record_json,'$.launchDirectory'),
'launchedAccount',json_object('accountId',json_extract(record_json,'$.launchedAccount.accountId')),
'accountHome',json_object('path',coalesce(json_extract(record_json,'$.launchedAccount.accountHome.path'),json_extract(record_json,'$.accountHome.path'))))";
fn member(
    db: &Connection,
    graph: Option<&Connection>,
    names: &NameDirectory,
    id: &str,
) -> Option<Member> {
    let load = |native: &str| {
        let sql = format!("SELECT {RECORD},{native} FROM agent_session_records WHERE session_id=?");
        db.prepare_cached(&sql)?.query_row([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
    };
    let (body, adopted) = load("adopted_native_id").or_else(|_| load("NULL")).ok()?;
    let v: Value = serde_json::from_str(&body).ok()?;
    let provider = parse_agent_provider(v["provider"].as_str()?)?;
    let native = adopted
        .or_else(|| v["thread"].as_str().map(str::to_owned))
        .filter(|s| valid_id(s))?;
    let home = v["accountHome"]["path"].as_str().and_then(project_path);
    let sid = session_id(provider, &native);
    let (group_key, title) = names
        .resolve(graph, id, &v)
        .unwrap_or_else(|| (format!("sid:{sid}"), public_title(provider, id)));
    Some(Member {
        sid,
        group_key,
        provider,
        title,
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
    let (Some(root), Some(db)) = (&focus.orca_id, readonly(&p.orca_session_db)) else {
        return vec![];
    };
    let graph = readonly(&p.orca_orchestration_db);
    let names = NameDirectory::load(p);
    let mut members = vec![];
    let mut queue = vec![(root.clone(), 0)];
    let mut i = 0;
    while i < queue.len() && members.len() < MAX_RAW_FAMILY_SESSIONS {
        let (id, level) = queue[i].clone();
        i += 1;
        let Some(item) = member(&db, graph.as_ref(), &names, &id) else {
            continue;
        };
        if !members.iter().any(|m: &Member| m.sid == item.sid) {
            members.push(item)
        }
        if level >= 2 {
            continue;
        }
        if let Some(g) = &graph {
            for (sql, old) in [
                (
                    "SELECT target FROM worker_dock_delegations WHERE source=?1 GROUP BY target ORDER BY MAX(last_at) DESC, target ASC LIMIT 128",
                    "SELECT DISTINCT target FROM worker_dock_delegations WHERE source=?1 ORDER BY rowid ASC LIMIT 128",
                ),
                (
                    "SELECT assignee_orca_session_id FROM dispatch_contexts WHERE creator_orca_session_id=?1 AND assignee_orca_session_id IS NOT NULL GROUP BY assignee_orca_session_id ORDER BY MAX(rowid) DESC, assignee_orca_session_id ASC LIMIT 128",
                    "SELECT DISTINCT assignee_orca_session_id FROM dispatch_contexts WHERE creator_orca_session_id=?1 AND assignee_orca_session_id IS NOT NULL ORDER BY rowid ASC LIMIT 128",
                ),
            ] {
                if let Ok(mut q) = g.prepare_cached(sql).or_else(|_| g.prepare_cached(old))
                    && let Ok(items) = q.query_map([&id], |r| r.get::<_, String>(0))
                {
                    for child in items.flatten() {
                        if valid_id(&child)
                            && queue.len() < MAX_RAW_FAMILY_SESSIONS
                            && !queue.iter().any(|(s, _)| s == &child)
                        {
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
            "SELECT json_object('provider',json_extract(record_json,'$.provider'),'launchedAccount',json_object('accountId',json_extract(record_json,'$.launchedAccount.accountId'))) FROM agent_session_records WHERE adopted_native_id=? LIMIT 2",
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
    discover_with_kiro(p, list, family, focused, true, deadline)
}

pub fn discover_with_kiro(
    p: &ProbePaths,
    list: Option<&Accounts>,
    family: &[Member],
    focused: bool,
    include_kiro: bool,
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
        if !include_kiro && row.provider == P::Kiro {
            continue;
        }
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
    if include_kiro {
        dirs.insert((P::Kiro, p.kiro_sessions_dir.clone()));
    }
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
            if selected.len() < MAX_RAW_FAMILY_SESSIONS
                && src.parent.is_some_and(|id| prior.contains(&id))
            {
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
