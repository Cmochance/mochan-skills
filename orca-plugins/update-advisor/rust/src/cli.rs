use crate::{
    analyzer, decision_api, github_releases,
    local_signals::LocalSignalReader,
    model::*,
    state::{self, Candidate, locked},
    subprocess::Transport,
    tags,
};
use serde_json::{Value, json};
fn view(s: &PersistedStateV1, error: Option<Error>, changed: bool) -> Value {
    let p = s
        .active_push
        .as_ref()
        .filter(|p| newer(&p.remote_version, &s.local_version));
    let text = p
        .map(|p| format!("{} · {}", p.remote_version, p.verdict))
        .unwrap_or_default();
    let pending = changed
        && s.enabled()
        && p.is_some_and(|p| !tags::pending(p, &s.tag_preferences).is_empty());
    let mut active = json!(p);
    if let Some(obj) = active.as_object_mut() {
        obj.remove("semanticMatches");
    }
    json!({"ok":error.is_none(),"error":error,"activePush":active,"localVersion":s.local_version,"pushGeneration":s.push_generation,
 "prefGeneration":s.pref_generation,"pushCount":s.push_count,"retryPending":s.retry_pending,"needsSemantic":pending,"tagPreferences":s.tag_preferences,
 "badge":{"visible":p.is_some(),"text":text,"icon":"rocket"}})
}
fn failed(o: &Options, start: &PersistedStateV1, sample: &SignalTuple, err: Error) -> Res<Value> {
    locked(&o.state_dir, |s| {
        if s.processed_cursor == start.processed_cursor
            && s.push_generation == start.push_generation
            && s.last_attempted_sample
                .as_ref()
                .is_none_or(|last| !last.advanced(sample) || sample.advanced(last))
        {
            s.last_attempted_sample = Some(sample.clone());
            s.retry_pending = true;
        }
        Ok(view(s, Some(err), false))
    })
}
pub fn execute(
    cmd: &str,
    o: &Options,
    reader: &dyn LocalSignalReader,
    io: &dyn Transport,
) -> Res<Value> {
    if !matches!(
        o.backend(),
        "offline_only" | "auto" | "opencode" | "custom_api"
    ) {
        return Err("invalid_backend");
    }
    match cmd {
        "test-api-key" | "test-decision-key" => {
            if o.offline() {
                return Err("offline_only");
            }
            if cmd == "test-api-key" {
                analyzer::custom(io, o, "Reply OK.")?;
            } else {
                decision_api::test(io, o.decision_key.as_deref().ok_or("key_unavailable")?)?
            }
            return Ok(json!({"ok":true}));
        }
        "doctor" => {
            return Ok(
                json!({"ok":true,"localVersion":reader.version()?,"backend":o.backend(),"hasDecisionApiKey":o.has_decision()}),
            );
        }
        "startup-sync" | "check-push" | "set-tag-pref" | "refresh-semantic" | "reanalyze"
        | "get-state" => {}
        _ => return Err("bad_command"),
    }
    let check = matches!(cmd, "startup-sync" | "check-push" | "reanalyze");
    let local = reader.version()?;
    let Signals {
        mut sample,
        profile,
    } = if check {
        reader.read()
    } else {
        Signals::default()
    };
    sample.normalize(&local);
    let manual = o.manual_retry || cmd == "reanalyze";
    let (start, changed, proceed) = locked(&o.state_dir, |s| {
        let fresh = s.schema_version == 0;
        s.schema_version = 1;
        s.resolve(&local);
        if o.sync_policy || cmd == "startup-sync" || fresh {
            state::sync_policy(s, o)
        }
        let changed = cmd == "set-tag-pref" && tags::set_preference(s, o)?;
        if !check {
            return Ok((s.clone(), changed, false));
        }
        if fresh && sample.hint().is_none() && !manual {
            s.processed_cursor = sample.clone();
            return Ok((s.clone(), false, false));
        }
        let baseline = s
            .last_attempted_sample
            .as_ref()
            .filter(|_| s.retry_pending)
            .unwrap_or(&s.processed_cursor);
        let advanced = sample.advanced(baseline);
        let stale_pending = sample.hint().is_some_and(|v| {
            s.active_push
                .as_ref()
                .is_some_and(|a| newer(&a.remote_version, v))
        }) && sample.ui_update_check_at_ms <= baseline.ui_update_check_at_ms;
        if !manual && (!advanced || stale_pending) {
            return Ok((s.clone(), false, false));
        }
        Ok((s.clone(), false, true))
    })?;
    if cmd == "refresh-semantic" {
        return Ok(view(&state::refresh(&start, o, io)?, None, false));
    }
    if !proceed {
        return Ok(view(&start, None, changed));
    }
    if o.backend() != start.backend {
        return Err("policy_changed");
    }
    let mut cache = start.github_cache.clone();
    let hint = sample
        .hint()
        .into_iter()
        .chain(
            start
                .active_push
                .as_ref()
                .map(|p| p.remote_version.as_str()),
        )
        .max_by_key(|v| ver(v));
    let range = match github_releases::fetch(io, &local, hint, &mut cache, o.offline()) {
        Ok(x) => x,
        Err(e) => return failed(o, &start, &sample, e),
    };
    if !newer(&range.remote, &local) {
        return locked(&o.state_dir, |s| {
            if s.push_generation == start.push_generation
                && s.processed_cursor == start.processed_cursor
            {
                s.github_cache = cache;
                s.processed_cursor = sample;
                s.retry_pending = false;
                s.last_attempted_sample = None;
            }
            Ok(view(s, None, false))
        });
    }
    let mut push = match analyzer::analyze(io, o, &range, &start.tag_preferences, &profile) {
        Ok(p) => p,
        Err(e) => return failed(o, &start, &sample, e),
    };
    push.local_version = local;
    push.signal = if sample.pending_version.is_some() {
        "pending_update"
    } else if sample.ui_dismissed_version.is_some() {
        "ui_dismissed_version"
    } else if manual {
        "manual"
    } else {
        "ui_update_check_inferred"
    }
    .into();
    let count = sample.advanced(&start.processed_cursor) || start.active_push.is_none();
    let latest = state::commit(
        &start,
        o,
        reader,
        io,
        Candidate {
            push,
            sample,
            cache,
            count,
        },
    )?;
    Ok(view(&latest, None, false))
}
