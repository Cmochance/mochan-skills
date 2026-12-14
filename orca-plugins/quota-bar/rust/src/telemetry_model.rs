//! Persist only typed dimensions. Never serialize raw provider records or filesystem paths.
use crate::model::{ProviderTab as P, fnv1a64, parse_iso8601_epoch_ms, sha256_hex_prefix32};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
pub type Id = u64;
pub fn hash(s: &str) -> Id {
    fnv1a64(s.as_bytes())
}
pub fn session_id(p: P, s: &str) -> Id {
    hash(&format!("{}:{}", p.key(), s))
}
pub fn model_id(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()
        && s.len() <= 120
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:+".contains(&b)))
    .then(|| s.to_owned())
}
pub fn public_title(p: P, id: &str) -> String {
    let short = if id.len() >= 8 && id.as_bytes()[..8].iter().all(u8::is_ascii_hexdigit) {
        &id[..8]
    } else {
        &sha256_hex_prefix32(id)[..8]
    };
    format!("{} #{short}", p.key())
}
pub fn num(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default().min(1_000_000_000_000)
}
pub fn timestamp(v: &Value) -> Option<i64> {
    let t = v
        .as_str()
        .and_then(parse_iso8601_epoch_ms)
        .or_else(|| v.as_i64())?;
    (t > 0).then(|| if t < 10_000_000_000 { t * 1000 } else { t })
}
pub fn stamp(v: &Value) -> Option<i64> {
    [
        "timestamp",
        "timestampMs",
        "created_at",
        "createdAt",
        "ts",
        "time",
    ]
    .iter()
    .find_map(|k| timestamp(&v[k]))
    .or_else(|| timestamp(&v["payload"]["timestamp"]))
}
pub fn round1(n: f64) -> f64 {
    (n * 10.).round() / 10.
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ContextCategorySlice {
    pub name: String,
    pub tokens: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Context {
    pub used: Option<u64>,
    pub window: Option<u64>,
    pub categories: Vec<ContextCategorySlice>,
    pub estimated: bool,
    pub role: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CompactRequestEvent {
    pub provider: P,
    pub event_hash_u64: Id,
    pub source: Id,
    pub session: Id,
    pub parent: Option<Id>,
    pub account_tag: Option<u64>,
    pub at: i64,
    pub pos: u64,
    pub model: Option<String>,
    pub fresh: u64,
    pub cached: u64,
    pub visible: u64,
    pub thinking: u64,
    pub generated: u64,
    pub timed_gen: u64,
    pub timed_ms: u64,
    pub tool_ms: u64,
    pub ttft: Option<u64>,
    pub error: bool,
    pub credits: Option<f64>,
    pub delegated: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_cost: Option<f64>,
    pub context: Option<Context>,
    pub tools: u32,
    pub turn: bool,
    pub provisional: bool,
    #[serde(default)]
    pub transcript: bool,
}
impl CompactRequestEvent {
    pub fn new(src: &Source, pos: u64, at: i64, key: &str) -> Self {
        Self {
            provider: src.provider,
            transcript: src.kind == Kind::Transcript,
            source: src.id,
            session: src.session,
            parent: src.parent,
            account_tag: src.account,
            event_hash_u64: hash(&format!("{}:{key}", src.session)),
            pos,
            at,
            model: src.model.clone(),
            ..Default::default()
        }
    }
    pub fn tokens(&self) -> u64 {
        self.fresh + self.cached + self.generated
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Codex,
    Kiro,
    Generation,
    Transcript,
}
#[derive(Clone)]
pub struct Source {
    pub path: std::path::PathBuf,
    pub id: u64,
    pub provider: P,
    pub kind: Kind,
    pub session: Id,
    pub parent: Option<Id>,
    pub account: Option<u64>,
    pub model: Option<String>,
    pub title: String,
}
impl Source {
    pub fn new(path: std::path::PathBuf, kind: Kind, native: &str) -> Self {
        let provider = match kind {
            Kind::Codex => P::Codex,
            Kind::Kiro => P::Kiro,
            _ => P::Antigravity,
        };
        Self {
            id: fnv1a64(path.as_os_str().as_encoded_bytes()),
            path,
            provider,
            kind,
            session: session_id(provider, native),
            parent: None,
            account: None,
            model: None,
            title: public_title(provider, native),
        }
    }
}
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct SessionCarryState {
    pub last_main_cr: f64,
    pub last_aux_cr: f64,
    pub last_del_cr: f64,
    pub prev_total_in: Option<u64>,
    pub prev_req_ts_ms: Option<i64>,
    pub compactions: u32,
    pub window_tokens: Option<u64>,
    pub model_id: Option<String>,
    pub prev_cumulative_usage_tuple: Option<[u64; 4]>,
    pub service_tier: Option<String>,
    pub committed_turn_count: u32,
    pub steps: u32,
    pub errors: u32,
    pub tool_ms: u64,
    pub children: Vec<Id>,
}
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct JsonlCursorV1 {
    pub dev: u64,
    pub ino: u64,
    pub cursor_epoch: u64,
    pub safe_byte_offset: u64,
    pub carry_state: SessionCarryState,
    pub stamp: String,
    pub sid: Id,
    pub parent: Option<Id>,
    pub account_tag: Option<Id>,
}
/// Volatile state deliberately starts empty at each durable turn boundary.
#[derive(Default)]
pub struct Segment {
    pub state: SessionCarryState,
    pub events: Vec<CompactRequestEvent>,
    pub offset: u64,
    pub committed: SessionCarryState,
    pub timers: ToolIntervals,
    pub turn_start: usize,
    pub turn_id: String,
}
impl Segment {
    pub fn begin(state: SessionCarryState, offset: u64) -> Self {
        Self {
            state: state.clone(),
            committed: state,
            offset,
            ..Default::default()
        }
    }
    pub fn finish(&mut self, pos: u64, elapsed: Option<u64>, ttft: Option<u64>, error: bool) {
        let ms = self.timers.elapsed();
        let n = self.timers.count;
        let events = &mut self.events[self.turn_start..];
        let generated = events.iter().map(|e| e.generated).sum();
        if let Some(last) = events.last_mut() {
            last.turn = true;
            last.error |= error;
            last.ttft = ttft;
            last.tool_ms = ms;
            last.tools = n;
            let eff = elapsed
                .unwrap_or_default()
                .saturating_sub(ttft.unwrap_or(0))
                .saturating_sub(ms);
            if eff >= 500 && generated >= 20 {
                last.timed_ms = eff;
                last.timed_gen = generated
            }
        }
        self.turn_start = self.events.len();
        self.timers = Default::default();
        self.state.committed_turn_count += 1;
        self.turn_id.clear();
        self.checkpoint(pos)
    }
    pub fn checkpoint(&mut self, pos: u64) {
        self.offset = pos;
        self.committed = self.state.clone()
    }
}
#[derive(Default)]
pub struct ToolIntervals {
    open: HashMap<String, i64>,
    spans: Vec<(i64, i64)>,
    count: u32,
}
impl ToolIntervals {
    pub fn start(&mut self, id: &str, t: i64) {
        self.count += 1;
        self.open.entry(id.to_owned()).or_insert(t);
    }
    pub fn stop(&mut self, id: &str, t: i64, ms: Option<u64>) {
        if let Some(a) = self
            .open
            .remove(id)
            .or_else(|| ms.map(|n| t.saturating_sub(n as i64)))
        {
            self.add(a, t)
        }
    }
    pub fn add(&mut self, a: i64, b: i64) {
        if b > a && a > 0 {
            self.spans.push((a, b))
        }
    }
    pub fn elapsed(&mut self) -> u64 {
        self.spans.sort_unstable();
        let mut prev = 0;
        let mut sum = 0;
        for &(a, b) in &self.spans {
            sum += b.saturating_sub(a.max(prev)).max(0) as u64;
            prev = prev.max(b)
        }
        sum
    }
    pub fn closed(&self) -> bool {
        self.open.is_empty()
    }
}
pub const MAX_RAW_FAMILY_SESSIONS: usize = 128;
pub const MAX_MERGED_GROUPS: usize = 17;
fn default_one() -> usize {
    1
}
#[derive(Default, Clone, Serialize, Deserialize, Debug)]
pub struct SessionBadgeSummary {
    pub title: String,
    pub model: Option<String>,
    pub cache_hit_pct: Option<f64>,
    pub average_tps: Option<f64>,
    pub estimated_cache: bool,
    pub estimated_tps: bool,
    pub used: Option<u64>,
    pub window: Option<u64>,
}
#[derive(Default, Serialize, Deserialize, Debug)]
pub struct SessionStatsPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost: Option<bool>,
    pub title: String,
    pub requests: usize,
    pub turns: u32,
    pub steps: u32,
    pub tools: u32,
    pub errors: u32,
    pub compactions: u32,
    pub fresh: u64,
    pub cached: u64,
    pub visible: u64,
    pub thinking: u64,
    pub generated: u64,
    pub timed_gen: u64,
    pub timed_ms: u64,
    pub tool_ms: u64,
    pub average_ttft: Option<f64>,
    pub peak_tps: Option<f64>,
    pub latest_tps: Option<f64>,
    pub average_tps: Option<f64>,
    pub cache_hit_pct: Option<f64>,
    pub direct_cost_usd: Option<f64>,
    pub estimated_cache: bool,
    pub estimated_tps: bool,
    pub latest_at: Option<i64>,
    pub has_cache_window: bool,
}
#[derive(Serialize, Deserialize, Debug)]
pub struct SubagentCardPayload {
    #[serde(default = "default_one")]
    pub session_count: usize,
    pub title: String,
    pub provider: P,
    pub model: Option<String>,
    pub context: Option<Context>,
    pub orchestrator: Option<Context>,
    pub fresh: Option<u64>,
    pub cached: Option<u64>,
}
#[derive(Serialize, Deserialize, Default, Debug)]
pub struct ActiveSessionPayload {
    #[serde(default)]
    pub retained: bool,
    pub title: String,
    pub cards: Vec<SubagentCardPayload>,
    pub pages: Vec<SessionStatsPage>,
}
#[derive(Default, Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct OpenCodeBadgeSummary {
    pub tokens_30d: u64,
    pub requests_30d: usize,
    pub cost_30d_usd: Option<f64>,
}
#[derive(Default, Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct ModelRateDisplay {
    pub family: String,
    pub short: String,
    pub detail: String,
}
/// Compact tuples: ts, account, model, tokens, fresh, cache, cost, rate_key, error.
pub type Point = (
    i64,
    Option<String>,
    String,
    u64,
    u64,
    u64,
    Option<f64>,
    Option<String>,
    bool,
);
pub type ProviderAnalyticsPayload = std::collections::BTreeMap<String, Vec<Point>>;

struct CompatRateKey(Option<String>);
impl<'de> Deserialize<'de> for CompatRateKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = CompatRateKey;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("string, legacy number, or null")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(CompatRateKey(Some(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(CompatRateKey(Some(v)))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(CompatRateKey(None))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(CompatRateKey(None))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CompatRateKey(None))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CompatRateKey(None))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CompatRateKey(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn deserialize_providers_compat<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ProviderAnalyticsPayload, D::Error> {
    type RawPoint = (
        i64,
        Option<String>,
        String,
        u64,
        u64,
        u64,
        Option<f64>,
        CompatRateKey,
        bool,
    );
    let raw = std::collections::BTreeMap::<String, Vec<RawPoint>>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|(k, pts)| {
            let mapped = pts
                .into_iter()
                .map(|(t, acc, m, tok, fr, ca, cost, rk, err)| {
                    (t, acc, m, tok, fr, ca, cost, rk.0, err)
                })
                .collect();
            (k, mapped)
        })
        .collect())
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct TelemetrySnapshotV1 {
    pub committed_focus_rev: u64,
    pub session_badge: Option<SessionBadgeSummary>,
    #[serde(default)]
    pub opencode_badge: Option<OpenCodeBadgeSummary>,
    pub active_session: Option<ActiveSessionPayload>,
    #[serde(default)]
    pub opencode_providers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub model_rates: std::collections::BTreeMap<String, ModelRateDisplay>,
    #[serde(default, deserialize_with = "deserialize_providers_compat")]
    pub providers: ProviderAnalyticsPayload,
    pub updated_at_ms: i64,
}
