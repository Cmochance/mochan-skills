use crate::{
    decision_api, local_signals::LocalSignalReader, model::*, subprocess::Transport, tags,
};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
static SEQ: AtomicU64 = AtomicU64::new(0);
const LIMIT: u64 = 4 * 1024 * 1024;
fn safe(m: &fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions.
    m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
}
pub fn locked<T>(dir: &Path, f: impl FnOnce(&mut PersistedStateV1) -> Res<T>) -> Res<T> {
    let bad = "state_unavailable";
    if !dir.is_absolute() {
        return Err(bad);
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)
        .map_err(|_| bad)?;
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && safe(&m)) {
        return Err(bad);
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(false)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(dir.join("state-v1.lock"))
        .map_err(|_| bad)?;
    if !lock
        .metadata()
        .is_ok_and(|m| safe(&m) && m.is_file() && m.nlink() == 1)
    {
        return Err(bad);
    }
    let start = Instant::now();
    // SAFETY: lock lives through the entire transaction, including rename.
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if start.elapsed() > Duration::from_secs(2) {
            return Err("state_busy");
        }
        std::thread::sleep(Duration::from_millis(10))
    }
    let path = dir.join("state-v1.json");
    let mut s = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => {
            if !file
                .metadata()
                .is_ok_and(|m| safe(&m) && m.is_file() && m.nlink() == 1 && m.len() <= LIMIT)
            {
                return Err(bad);
            }
            let mut buf = Vec::new();
            file.take(LIMIT).read_to_end(&mut buf).map_err(|_| bad)?;
            let s: PersistedStateV1 = serde_json::from_slice(&buf).map_err(|_| "state_invalid")?;
            if s.schema_version != 1 {
                return Err("state_schema");
            }
            s
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PersistedStateV1::default(),
        Err(_) => return Err(bad),
    };
    let before = serde_json::to_vec(&s).map_err(|_| bad)?;
    if crate::subprocess::cancelled() {
        return Err("cancelled");
    }
    let result = f(&mut s)?;
    if crate::subprocess::cancelled() {
        return Err("cancelled");
    }
    let bytes = serde_json::to_vec(&s).map_err(|_| bad)?;
    if before != bytes {
        if bytes.len() as u64 > LIMIT {
            return Err("state_limit");
        }
        let tmp = dir.join(format!(
            ".state-{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| bad)?;
        if file
            .write_all(&bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&tmp, &path))
            .is_err()
        {
            let _ = fs::remove_file(&tmp);
            return Err(bad);
        }
    }
    Ok(result)
}
pub fn sync_policy(s: &mut PersistedStateV1, o: &Options) {
    if s.backend != o.backend() || s.has_decision_api_key != o.has_decision() {
        s.backend = o.backend().into();
        s.has_decision_api_key = o.has_decision();
        s.policy_generation = s.policy_generation.saturating_add(1);
        tags::reweight(s, true)
    }
}
pub fn refresh(s: &PersistedStateV1, o: &Options, io: &dyn Transport) -> Res<PersistedStateV1> {
    let Some(p) = &s.active_push else {
        return Ok(s.clone());
    };
    if !s.enabled() || !o.has_decision() || tags::pending(p, &s.tag_preferences).is_empty() {
        return Ok(s.clone());
    }
    let key = tags::binding(p, &s.tag_preferences, s.push_generation);
    let reply = decision_api::decide(io, o, s, p, s.push_generation);
    locked(&o.state_dir, |latest| {
        if latest.push_generation == s.push_generation
            && latest.pref_generation == s.pref_generation
            && latest.policy_generation == s.policy_generation
            && latest.enabled()
            && let Some(active) = latest.active_push.as_mut()
            && tags::binding(active, &latest.tag_preferences, latest.push_generation) == key
        {
            active.semantic_matches = reply;
            tags::reweight(latest, false)
        }
        Ok(latest.clone())
    })
}
pub struct Candidate {
    pub push: Push,
    pub sample: SignalTuple,
    pub cache: GithubCache,
    pub count: bool,
}
pub fn commit(
    start: &PersistedStateV1,
    o: &Options,
    reader: &dyn LocalSignalReader,
    io: &dyn Transport,
    mut candidate: Candidate,
) -> Res<PersistedStateV1> {
    let target = start
        .push_generation
        .checked_add(1)
        .ok_or("generation_limit")?;
    let mut based_on = start.clone();
    // One initial decision and at most one realignment. Both responses return
    // through exactly the same push/cursor/version fences, never a weaker path.
    for round in 0..=1 {
        // A policy/key change during the long model call must not cause a fresh
        // semantic request with a now-revoked key.
        let still_authorized = locked(&o.state_dir, |s| {
            Ok(s.policy_generation == based_on.policy_generation
                && s.enabled()
                && s.pref_generation == based_on.pref_generation)
        })?;
        let mut response = if still_authorized {
            decision_api::decide(io, o, &based_on, &candidate.push, target)
        } else {
            None
        };
        let (latest, done) = locked(&o.state_dir, |s| {
            if s.push_generation != start.push_generation
                || s.processed_cursor != start.processed_cursor
            {
                return Ok((s.clone(), true));
            }
            let local = reader.version()?;
            s.resolve(&local);
            if !newer(&candidate.push.remote_version, &local)
                || s.active_push
                    .as_ref()
                    .is_some_and(|a| newer(&a.remote_version, &candidate.push.remote_version))
            {
                return Ok((s.clone(), true));
            }
            if s.policy_generation != based_on.policy_generation
                || s.pref_generation != based_on.pref_generation
            {
                response = None;
                if round == 0
                    && s.enabled()
                    && o.has_decision()
                    && s.policy_generation == based_on.policy_generation
                    && !tags::pending(&candidate.push, &s.tag_preferences).is_empty()
                {
                    return Ok((s.clone(), false));
                }
            }
            if local != start.local_version {
                return Ok((s.clone(), true));
            }
            if s.retry_pending
                && s.last_attempted_sample
                    .as_ref()
                    .is_some_and(|t| t.advanced(&candidate.sample) && !candidate.sample.advanced(t))
            {
                return Ok((s.clone(), true));
            }
            s.push_generation = target;
            if candidate.count {
                s.push_count = s.push_count.saturating_add(1)
            }
            candidate.push.semantic_matches = response;
            tags::compute_weighted_verdict(&mut candidate.push, s);
            s.active_push = Some(candidate.push.clone());
            s.github_cache = std::mem::take(&mut candidate.cache);
            s.processed_cursor = candidate.sample.clone();
            s.last_attempted_sample = None;
            s.retry_pending = false;
            Ok((s.clone(), true))
        })?;
        if done {
            return Ok(latest);
        }
        based_on = latest
    }
    Err("commit_conflict")
}
