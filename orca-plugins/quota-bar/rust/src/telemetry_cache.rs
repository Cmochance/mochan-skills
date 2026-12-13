//! Only a completed turn advances the durable cursor. A provisional tail is
//! visible immediately but is replaced on replay, including after a crash.
use crate::{
    cache::{atomic_save, cache_file_identity, lock_cache_with_timeout},
    model::ProbePaths,
    orca_accounts::Accounts,
    telemetry_agy, telemetry_analytics as analytics, telemetry_codex, telemetry_kiro,
    telemetry_model::*,
    telemetry_orca_session::{self as orca, Focus, Member},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_RECORDS: usize = 20_000;
#[derive(Default, Serialize, Deserialize)]
struct Cursors {
    files: BTreeMap<Id, JsonlCursorV1>,
}
#[derive(Default, Serialize, Deserialize)]
struct Archive {
    events: Vec<CompactRequestEvent>,
}
fn reader(path: &Path) -> Option<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = f.metadata().ok()?;
    (meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && meta.len() <= 96 * 1024 * 1024)
        .then_some(f)
}
fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    reader(path)
        .and_then(|mut f| {
            let mut data = Vec::new();
            f.read_to_end(&mut data).ok()?;
            serde_json::from_slice(&data).ok()
        })
        .unwrap_or_default()
}
pub fn snapshot(p: &ProbePaths) -> TelemetrySnapshotV1 {
    load(&p.telemetry_snapshot_file)
}
/// First line is a self-contained JSON property, independent of the 20k-point body.
pub fn badge(p: &ProbePaths) -> Option<SessionBadgeSummary> {
    let mut line = String::new();
    BufReader::new(reader(&p.telemetry_snapshot_file)?.take(8192))
        .read_line(&mut line)
        .ok()?;
    let data = line
        .trim_end()
        .strip_prefix("{\"session_badge\":")?
        .strip_suffix(',')?;
    serde_json::from_str(data).ok()
}
fn save<T: Serialize>(path: &Path, value: &T) -> Option<()> {
    atomic_save(path, &serde_json::to_vec(value).ok()?, |_| Ok(())).ok()
}
pub struct Scan {
    focus: Option<Focus>,
    members: Vec<Member>,
    updates: Vec<Update>,
}
struct ScanBasis {
    basis_dev: u64,
    basis_ino: u64,
    start_offset: u64,
    basis_epoch: u64,
}
struct Update {
    src: Source,
    basis: ScanBasis,
    next: JsonlCursorV1,
    events: Vec<CompactRequestEvent>,
    live: SessionCarryState,
}
fn stamp(src: &Source, m: &Metadata) -> Option<String> {
    if src.kind == Kind::Generation {
        return orca::database_stamp(&src.path);
    }
    Some(format!("{}:{}:{}", m.len(), m.mtime(), m.mtime_nsec()))
}
/// Discard large inline media before allocating a JSON tree. Count only the
/// media boundary, not the encoding as text.
fn strip_media(line: &mut Vec<u8>) -> u64 {
    if line.len() <= 65536 {
        return 0;
    }
    let image = line.windows(5).any(|w| w == b"image");
    let mut media = 0;
    let mut i = 0;
    let mut out = 0;
    while i < line.len() {
        if line[i..].starts_with(b"\"data\"") {
            let mut j = i + 6;
            while line
                .get(j)
                .is_some_and(|b| b.is_ascii_whitespace() || *b == b':')
            {
                j += 1
            }
            if line.get(j) == Some(&b'"')
                && let Some(end) = line[j + 1..].iter().position(|&b| b == b'"')
                && end > 1024
            {
                line.copy_within(i..=j, out);
                out += j + 1 - i;
                i = j + 1 + end;
                media += if image { 1200 } else { 800 };
                continue;
            }
        }
        line[out] = line[i];
        out += 1;
        i += 1;
    }
    line.truncate(out);
    media
}
fn parse_log(
    src: &Source,
    f: &File,
    s: &mut Segment,
    deadline: Instant,
    fallback: i64,
) -> Option<()> {
    let mut r = BufReader::new(f);
    r.seek(SeekFrom::Start(s.offset)).ok()?;
    let mut pos = s.offset;
    let mut k = telemetry_kiro::Reader::default();
    let mut c = telemetry_codex::Reader::default();
    let mut line = Vec::new();
    while Instant::now() < deadline {
        line.clear();
        let n = r
            .by_ref()
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut line)
            .ok()?;
        pos += n as u64;
        if n > MAX_LINE {
            if !line.ends_with(b"\n") {
                pos += r.skip_until(b'\n').ok()? as u64
            }
            continue;
        }
        if n == 0 || !line.ends_with(b"\n") {
            return Some(());
        }
        let media = strip_media(&mut line);
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else {
            continue;
        };
        let at = crate::telemetry_model::stamp(&v).unwrap_or(fallback);
        match src.kind {
            Kind::Codex => c.row(src, s, &v, pos, at),
            Kind::Kiro => k.row(src, s, &v, pos, at, media),
            Kind::Transcript => telemetry_agy::transcript(src, s, &v, pos, at),
            Kind::Generation => unreachable!(),
        }
    }
    None
}
fn prepare(src: Source, disk: Option<&JsonlCursorV1>, deadline: Instant) -> Option<Update> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&src.path)
        .ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file() {
        return None;
    }
    let fingerprint = stamp(&src, &m)?;
    let prior = disk.filter(|d| {
        d.dev == m.dev()
            && d.ino == m.ino()
            && m.len() >= d.safe_byte_offset
            && d.sid == src.session
    });
    if prior.is_some_and(|d| {
        d.stamp == fingerprint && d.safe_byte_offset == m.len() && d.account_tag == src.account
    }) {
        return None;
    }
    if src.kind == Kind::Generation
        && prior.is_some_and(|d| d.stamp == fingerprint && d.account_tag == src.account)
    {
        return None;
    }
    let mut seg = match prior {
        Some(d) if src.kind != Kind::Generation => {
            Segment::begin(d.carry_state.clone(), d.safe_byte_offset)
        }
        _ => Segment::default(),
    };
    let basis = ScanBasis {
        basis_dev: m.dev(),
        basis_ino: m.ino(),
        start_offset: seg.offset,
        basis_epoch: disk.map_or(0, |d| d.cursor_epoch),
    };
    let fallback = m.mtime().saturating_mul(1000);
    if src.kind == Kind::Generation {
        telemetry_agy::scan(&src, &mut seg, deadline, fallback)?
    } else {
        parse_log(&src, &file, &mut seg, deadline, fallback)?
    }
    for e in &mut seg.events {
        e.provisional = src.kind != Kind::Generation && e.pos > seg.offset
    }
    let next = JsonlCursorV1 {
        dev: m.dev(),
        ino: m.ino(),
        safe_byte_offset: seg.offset,
        cursor_epoch: basis.basis_epoch,
        stamp: fingerprint,
        carry_state: seg.committed,
        sid: src.session,
        parent: src.parent,
        account_tag: src.account,
    };
    Some(Update {
        src,
        basis,
        next,
        events: seg.events,
        live: seg.state,
    })
}
pub fn scan(
    p: &ProbePaths,
    list: Option<&Accounts>,
    focused: bool,
    _now: i64,
    deadline: Instant,
) -> Option<Scan> {
    let focus = orca::read_orca_focus(p);
    let members = focus
        .as_ref()
        .map(|f| orca::family(p, f))
        .unwrap_or_default();
    let files = load::<Cursors>(&p.telemetry_cursors_file).files;
    let mut updates = Vec::new();
    for src in orca::discover(p, list, &members, focused, deadline) {
        if Instant::now() >= deadline {
            break;
        }
        let prior = files.get(&src.id);
        if let Some(update) = prepare(src, prior, deadline) {
            updates.push(update)
        }
    }
    Some(Scan {
        focus,
        members,
        updates,
    })
}
/// Compare both the scan's basis and the descriptor currently at the path
/// under the lock. Equal offsets alone are not enough for provisional tails.
fn generation(u: &Update, disk: Option<&JsonlCursorV1>) -> Option<(u64, bool)> {
    let meta = fs::symlink_metadata(&u.src.path).ok()?;
    let b = &u.basis;
    if !meta.is_file()
        || (meta.dev(), meta.ino()) != (b.basis_dev, b.basis_ino)
        || u.next.safe_byte_offset > meta.len()
        || stamp(&u.src, &meta)? != u.next.stamp
    {
        return None;
    }
    match disk {
        None if b.start_offset == 0 && b.basis_epoch == 0 => Some((1, true)),
        Some(d) if b.basis_epoch == d.cursor_epoch => {
            let rotated = (d.dev, d.ino) != (meta.dev(), meta.ino())
                || meta.len() < d.safe_byte_offset
                || d.sid != u.src.session;
            if rotated {
                (b.start_offset == 0).then(|| (d.cursor_epoch.wrapping_add(1), true))
            } else {
                (u.next.safe_byte_offset >= d.safe_byte_offset).then_some((d.cursor_epoch, false))
            }
        }
        _ => None,
    }
}
pub fn commit(p: &ProbePaths, scan: Scan, now: i64) -> Option<String> {
    let _lock = lock_cache_with_timeout(&p.runtime_dir.join("telemetry-v1"), 1500).ok()?;
    let mut cursors = load::<Cursors>(&p.telemetry_cursors_file);
    let mut archive = load::<Archive>(&p.telemetry_archive_file);
    let mut live = BTreeMap::new();
    let mut accepted = BTreeMap::new();
    for mut u in scan.updates {
        let id = u.src.id;
        if let Some((epoch, reset)) = generation(&u, cursors.files.get(&id)) {
            u.next.cursor_epoch = epoch;
            live.insert(id, u.live);
            let replace = reset || u.src.kind == Kind::Generation;
            let owner = u.next.account_tag.or_else(|| {
                if !reset {
                    cursors.files.get(&id)?.account_tag
                } else {
                    None
                }
            });
            u.next.account_tag = owner;
            accepted.insert(id, (replace, u.basis.start_offset, owner, u.events));
            cursors.files.insert(id, u.next);
        }
    }
    let mut index = BTreeMap::new();
    for mut e in archive.events {
        if let Some((reset, start, tag, _)) = accepted.get(&e.source) {
            if *reset || e.pos > *start {
                continue;
            }
            e.account_tag = *tag;
        }
        if !analytics::outside_retention(e.at, now) {
            index.insert((e.provider, e.event_hash_u64), e);
        }
    }
    for (_, (_, _, tag, events)) in accepted {
        for mut e in events {
            e.account_tag = tag;
            if !analytics::outside_retention(e.at, now) {
                index.insert((e.provider, e.event_hash_u64), e);
            }
        }
    }
    // A planner log and a native generation describe the same request. Only
    // use the JSONL counters for sessions with no retained native evidence.
    let native: std::collections::BTreeSet<_> = index
        .values()
        .filter(|e| e.provider == crate::model::ProviderTab::Antigravity && !e.transcript)
        .map(|e| e.session)
        .collect();
    archive.events = index
        .into_values()
        .filter(|e| !e.transcript || !native.contains(&e.session))
        .collect();
    archive.events.sort_by_key(|e| (e.at, e.pos));
    let excess = archive.events.len().saturating_sub(MAX_RECORDS);
    archive.events.drain(0..excess);
    // Never advance the cursor before the deduplicated event data is durable.
    save(&p.telemetry_archive_file, &archive)?;
    save(&p.telemetry_cursors_file, &cursors)?;
    for (id, state) in live {
        if let Some(c) = cursors.files.get_mut(&id) {
            c.carry_state = state
        }
    }
    let mut next = analytics::snapshot(&mut archive.events, &scan.members, &cursors.files, now);
    let fresh = orca::read_orca_focus(p);
    let mut previous = read_header(p);
    let rev = scan.focus.as_ref().map_or(0, |f| f.revision);
    if scan.focus.is_some() && scan.focus == fresh && rev >= previous.committed_focus_rev {
        next.committed_focus_rev = rev;
    } else {
        // A stale scan can still contribute to history. Keep the newer badge
        // only when the current profile revision corroborates it. Missing or
        // unreadable focus is never evidence that the last session is active.
        next.committed_focus_rev = previous.committed_focus_rev;
        let verified = fresh
            .is_some_and(|f| f.orca_id.is_some() && f.revision == previous.committed_focus_rev);
        next.active_session = previous.active_session.take().filter(|_| verified);
        next.session_badge = previous.session_badge.take().filter(|_| verified);
    }
    let mut data = b"{\"session_badge\":".to_vec();
    serde_json::to_writer(&mut data, &next.session_badge).ok()?;
    data.extend_from_slice(b",\n");
    let header = serde_json::to_vec(&Header {
        committed_focus_rev: next.committed_focus_rev,
        active_session: next.active_session,
        updated_at_ms: next.updated_at_ms,
        session_badge: None,
    })
    .ok()?;
    data.extend_from_slice(&header[1..header.len() - 1]);
    data.extend_from_slice(b",\n\"providers\":");
    serde_json::to_writer(&mut data, &next.providers).ok()?;
    data.push(b'}');
    atomic_save(&p.telemetry_snapshot_file, &data, |_| Ok(())).ok()?;
    cache_file_identity(&p.telemetry_snapshot_file)
}
pub fn refresh(
    p: &ProbePaths,
    list: Option<&Accounts>,
    focused: bool,
    now: i64,
    deadline: Instant,
) -> Option<String> {
    let batch = scan(p, list, focused, now, deadline)?;
    commit(p, batch, now)
}
#[derive(Debug, Default, Deserialize, Serialize)]
struct Header {
    committed_focus_rev: u64,
    active_session: Option<ActiveSessionPayload>,
    updated_at_ms: i64,
    #[serde(default, skip_serializing)]
    session_badge: Option<SessionBadgeSummary>,
}
fn header_json(p: &ProbePaths) -> Option<String> {
    let mut f = BufReader::new(reader(&p.telemetry_snapshot_file)?.take(1024 * 1024));
    let mut lines = String::new();
    f.read_line(&mut lines).ok()?;
    f.read_line(&mut lines).ok()?;
    lines.truncate(lines.strip_suffix(",\n")?.len());
    lines.push('}');
    Some(lines)
}
fn read_header(p: &ProbePaths) -> Header {
    header_json(p)
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}
pub fn view(p: &ProbePaths, analytics: bool) -> serde_json::Value {
    if analytics {
        // Keep the compact provider tuples encoded until WebKit actually displays them.
        let mut json = String::new();
        if let Some(mut f) = reader(&p.telemetry_snapshot_file)
            && f.read_to_string(&mut json).is_ok()
        {
            return serde_json::Value::String(json);
        }
    }
    header_json(p)
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}
