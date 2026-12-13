//! Borrowed Protobuf fields: Generation.chat.usage and chat.start.context.
//! Never deserialize prompts or replies. The response id is chat.19, not its alias.
use crate::{telemetry_model::*, telemetry_orca_session::readonly};
use serde_json::Value;
use std::{collections::BTreeMap, time::Instant};
fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && b > 1 {
            return None;
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Some(n);
        }
    }
    None
}

#[derive(Clone, Copy, Default)]
struct Wire<'a>(&'a [u8]);
impl<'a> Wire<'a> {
    fn fields(self, n: u64) -> impl Iterator<Item = (u64, Self)> {
        let mut bytes = self.0;
        std::iter::from_fn(move || {
            loop {
                let key = varint(&mut bytes)?;
                if !(8..=u32::MAX as u64).contains(&key) {
                    return None;
                }
                let mut value = 0;
                let len = match key & 7 {
                    0 => {
                        value = varint(&mut bytes)?;
                        0
                    }
                    1 => 8,
                    2 => usize::try_from(varint(&mut bytes)?).ok()?,
                    5 => 4,
                    _ => return None,
                };
                let (b, tail) = bytes.split_at_checked(len)?;
                bytes = tail;
                if key >> 3 == n {
                    return Some((value, Wire(b)));
                }
            }
        })
    }
    fn sub(self, n: u64) -> Self {
        self.fields(n).next().map(|p| p.1).unwrap_or_default()
    }
    fn int(self, n: u64) -> Option<u64> {
        self.fields(n).next().map(|p| p.0.min(1_000_000_000_000))
    }
    fn text(self, n: u64) -> Option<&'a str> {
        std::str::from_utf8(self.sub(n).0)
            .ok()
            .filter(|t| !t.is_empty())
    }
    fn millis(self, n: u64) -> Option<u64> {
        let d = self.sub(n);
        if d.0.is_empty() {
            return None;
        }
        Some(d.int(1).unwrap_or(0) * 1000 + d.int(2).unwrap_or(0) / 1_000_000)
    }
}
const GROUPS: [&str; 7] = [
    "System Prompt",
    "Subagents",
    "Skills",
    "Rules",
    "Unspecified",
    "Tools",
    "Chat Messages",
];
fn slices(group: Wire, used: u64) -> Vec<ContextCategorySlice> {
    let mut values = [0u64; 7];
    for (_, g) in group.fields(1) {
        let index = GROUPS
            .iter()
            .position(|&s| Some(s) == g.text(1))
            .unwrap_or(4);
        let mut count = g.int(4).unwrap_or(0);
        if index == 0 {
            let skills = g
                .fields(5)
                .map(|(_, c)| c)
                .filter(|c| c.text(1) == Some("Skills"))
                .map(|c| c.int(3).unwrap_or(0))
                .sum::<u64>()
                .min(count);
            values[2] += skills;
            count -= skills;
        }
        values[index] += count;
    }
    let sum = values.iter().sum::<u64>();
    if sum == 0 {
        return vec![];
    }
    let mut remainders = Vec::new();
    for (i, n) in values.iter_mut().enumerate() {
        let scaled = u128::from(*n) * u128::from(used);
        *n = (scaled / u128::from(sum)) as u64;
        remainders.push((scaled % u128::from(sum), i));
    }
    remainders.sort_by(|a, b| b.cmp(a));
    for (_, i) in remainders
        .into_iter()
        .take((used - values.iter().sum::<u64>()) as usize)
    {
        values[i] += 1
    }
    GROUPS
        .into_iter()
        .zip(values)
        .map(|(name, tokens)| ContextCategorySlice {
            name: name.into(),
            tokens,
        })
        .collect()
}
pub fn generation(
    src: &Source,
    index: u64,
    data: &[u8],
    fallback: i64,
) -> Option<CompactRequestEvent> {
    let genrow = Wire(data);
    let chat = genrow.sub(1);
    let usage = chat.sub(4);
    let start = chat.sub(9);
    let context = start.sub(10);
    let error = genrow.text(5).is_some();
    if usage.0.is_empty() && !error {
        return None;
    }
    let mut e = CompactRequestEvent::new(src, index, fallback, &index.to_string());
    e.model = chat.text(19).and_then(model_id).or(e.model);
    e.error = error;
    e.fresh = usage.int(2).unwrap_or(0);
    e.cached = usage.int(5).unwrap_or(0);
    e.generated = usage.int(3).unwrap_or(0);
    e.thinking = usage.int(9).unwrap_or(0);
    e.visible = usage
        .int(10)
        .unwrap_or_else(|| e.generated.saturating_sub(e.thinking));
    e.ttft = chat.millis(11);
    if let Some(ms) = chat.millis(12)
        && ms >= 500
        && e.generated >= 20
    {
        e.timed_ms = ms;
        e.timed_gen = e.generated
    }
    let used = if usage.int(2).or(usage.int(5)).is_some() {
        Some(e.fresh + e.cached)
    } else {
        context.int(1)
    };
    let role = genrow
        .sub(3)
        .sub(60)
        .int(1)
        .filter(|x| *x != 0)
        .map(|code| {
            if Some(code) == chat.int(3) {
                "execution"
            } else {
                "planner"
            }
            .to_owned()
        });
    e.context = Some(Context {
        used,
        window: context.int(4).filter(|n| *n > 0),
        categories: slices(context.sub(3), used.unwrap_or(0)),
        role,
        ..Default::default()
    });
    Some(e)
}
pub fn scan(src: &Source, s: &mut Segment, deadline: Instant, fallback: i64) -> Option<()> {
    let db = readonly(&src.path)?;
    db.execute_batch("BEGIN").ok()?;
    let mut times = BTreeMap::new();
    if let Ok(mut q) = db.prepare("SELECT idx,step_type,metadata FROM steps ORDER BY idx") {
        let mut rows = q.query([]).ok()?;
        while let Some(r) = rows.next().ok()? {
            if Instant::now() > deadline {
                return None;
            }
            let idx = r.get::<_, u64>(0).ok()?;
            if r.get::<_, u64>(1).ok() == Some(23) {
                s.state.compactions += 1
            }
            if let Ok(data) = r.get_ref(2).ok()?.as_blob()
                && let Some(t) = Wire(data).millis(1)
            {
                times.insert(idx, t as i64);
            }
        }
    }
    let mut q = db
        .prepare("SELECT idx,data FROM gen_metadata WHERE length(data)<=33554432 ORDER BY idx")
        .ok()?;
    let mut rows = q.query([]).ok()?;
    while let Some(r) = rows.next().ok()? {
        if Instant::now() > deadline {
            return None;
        }
        let Ok(bytes) = r.get_ref(1).ok()?.as_blob() else {
            continue;
        };
        let idx = r.get(0).ok()?;
        let mut step_time = None;
        for (step, packed) in Wire(bytes).fields(2) {
            let mut v = packed.0;
            if v.is_empty() {
                step_time = times.get(&step).copied()
            } else {
                while let Some(k) = varint(&mut v) {
                    if let Some(&at) = times.get(&k) {
                        step_time = Some(at);
                        break;
                    }
                }
            }
            if step_time.is_some() {
                break;
            }
        }
        if let Some(e) = generation(src, idx, bytes, step_time.unwrap_or(fallback)) {
            s.events.push(e)
        }
    }
    s.checkpoint(0);
    Some(())
}
pub fn transcript(src: &Source, s: &mut Segment, v: &Value, pos: u64, at: i64) {
    s.state.steps += 1;
    match v["type"].as_str().unwrap_or_default() {
        "USER_INPUT" => {
            if !v["content"]
                .as_str()
                .is_some_and(|s| s.starts_with("Error: The stream was interrupted"))
            {
                s.state.committed_turn_count += 1
            }
        }
        "ERROR_MESSAGE" => s.state.errors += 1,
        "PLANNER_RESPONSE" => {
            if let Some(calls) = v["tool_calls"].as_array() {
                for c in calls {
                    let id = c["id"].as_str().unwrap_or_default();
                    s.timers.start(id, at);
                    if c["name"] == "invoke_subagent"
                        && let Some(child) = c["args"]["conversation_id"].as_str()
                    {
                        s.state.children.push(session_id(src.provider, child))
                    }
                }
            }
            if v["input_tokens"].is_number() || v["output_tokens"].is_number() {
                let mut e = CompactRequestEvent::new(src, pos, at, &format!("log:{pos}"));
                e.fresh = num(&v["input_tokens"]);
                e.cached = num(&v["cache_read_tokens"]);
                e.generated = num(&v["output_tokens"]);
                e.visible = e.generated;
                e.model = v["model"].as_str().and_then(model_id).or(e.model);
                e.error = v["error"].is_string();
                s.events.push(e);
            }
            if s.timers.closed() {
                s.checkpoint(pos)
            }
        }
        "GENERIC" => {
            s.timers
                .stop(v["tool_call_id"].as_str().unwrap_or_default(), at, None);
            if s.timers.closed() {
                s.state.tool_ms += s.timers.elapsed();
                s.timers = Default::default();
                s.checkpoint(pos)
            }
        }
        "turn_end" | "TURN_END" => s.checkpoint(pos),
        _ => {}
    }
}
