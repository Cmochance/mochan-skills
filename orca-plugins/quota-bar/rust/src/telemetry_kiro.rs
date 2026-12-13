//! Kiro has percentages and credit splits, not token counters. Only credits are direct.
use crate::telemetry_model::*;
use serde_json::Value;
use std::collections::HashSet;
pub fn est_tok_code_cjk(s: &str) -> u64 {
    let mut units = 0u64;
    for c in s.chars() {
        units += match c as u32 {
            0x2e80..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef => 140,
            _ if c.is_ascii_alphanumeric() || c == ' ' => 26,
            _ => 55,
        }
    }
    (units + 50) / 100
}
pub fn thinking(text: &str, bytes: u64) -> u64 {
    let clear = if text.trim() == "..." {
        0
    } else {
        est_tok_code_cjk(text)
    };
    clear.max((0.102 * bytes.saturating_sub(86) as f64).round() as u64)
}
pub fn cache_prefix(total: u64, prev: Option<u64>, last: Option<i64>, now: i64) -> u64 {
    if last.is_some_and(|v| (0..=300000).contains(&now.saturating_sub(v))) {
        prev.unwrap_or(0).min(total)
    } else {
        0
    }
}
pub fn dedupe_delegated_credits(parent: f64, child_local: f64) -> f64 {
    (parent - child_local).max(0.)
}
fn sig_len(v: &Value) -> u64 {
    let s = v.as_str().unwrap_or_default().trim_end_matches('=');
    if s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"+/_-".contains(&b))
    {
        s.len() as u64 * 3 / 4
    } else {
        0
    }
}
#[derive(Default)]
pub struct Reader {
    visible: u64,
    clear: String,
    sig: u64,
    seen: HashSet<String>,
    elapsed: Option<u64>,
    credit: Option<f64>,
    delegated: f64,
    failed: bool,
    percentages: Vec<f64>,
    start: (Option<u64>, Option<i64>),
    breaks: HashSet<usize>,
}
impl Reader {
    fn reset_cache(&mut self, s: &mut Segment) {
        s.state.compactions += 1;
        s.state.prev_total_in = None;
        s.state.prev_req_ts_ms = None;
        self.breaks.insert(self.percentages.len());
    }
    fn credits(&mut self, s: &mut Segment, v: &Value) {
        let a = &mut s.state;
        for (k, prev) in [
            ("main", &mut a.last_main_cr),
            ("auxiliary", &mut a.last_aux_cr),
            ("delegated", &mut a.last_del_cr),
        ] {
            let Some(n) = v[k].as_f64().filter(|n| (0.0..1e9).contains(n)) else {
                continue;
            };
            let delta = if n >= *prev { n - *prev } else { n };
            *prev = n;
            let credit = self.credit.get_or_insert(0.);
            if k == "delegated" {
                self.delegated += delta
            } else {
                *credit += delta
            }
        }
    }
    fn input(s: &mut Segment, e: &mut CompactRequestEvent, pct: f64) {
        let w = s.state.window_tokens.unwrap_or(1_000_000);
        let total = (pct * w as f64 / 100.).round() as u64;
        e.cached = cache_prefix(total, s.state.prev_total_in, s.state.prev_req_ts_ms, e.at);
        e.fresh = total - e.cached;
        e.context = Some(Context {
            used: Some(total),
            window: Some(w),
            estimated: true,
            ..Default::default()
        });
        s.state.prev_total_in = Some(total);
        s.state.prev_req_ts_ms = Some(e.at);
    }
    fn window(&mut self, s: &mut Segment, w: u64) {
        if w == 0 || w > 1_000_000_000 || s.state.window_tokens == Some(w) {
            return;
        }
        s.state.window_tokens = Some(w);
        if self.percentages.is_empty() {
            return;
        }
        // The native window is normally supplied AFTER the per-request percentages.
        (s.state.prev_total_in, s.state.prev_req_ts_ms) = self.start;
        let mut rows = s.events.split_off(s.turn_start);
        for (i, (e, &pct)) in rows.iter_mut().zip(&self.percentages).enumerate() {
            if self.breaks.contains(&i) {
                s.state.prev_total_in = None;
                s.state.prev_req_ts_ms = None
            }
            Self::input(s, e, pct);
        }
        s.events.extend(rows);
    }
    pub fn row(&mut self, src: &Source, s: &mut Segment, v: &Value, pos: u64, at: i64, media: u64) {
        let p = v.get("payload").unwrap_or(v);
        let ty = p["type"].as_str().unwrap_or_default();
        let id = p["toolCallId"].as_str().unwrap_or_default();
        let text = p["content"].as_str().unwrap_or_default();
        if let Some(m) = p["reasoningModelId"]
            .as_str()
            .or_else(|| p["modelId"].as_str())
            .and_then(model_id)
        {
            s.state.model_id = Some(m)
        }
        s.state.steps += 1;
        match ty {
            "turn_start" => {
                s.turn_id = p["turnId"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| pos.to_string())
            }
            "assistant" => {
                if p["operationType"] == "Reasoning" {
                    if text.trim() != "..." {
                        self.clear.push_str(text)
                    }
                    self.sig += sig_len(&p["reasoningSignature"]);
                } else if p["operationType"] == "Say" {
                    self.visible += est_tok_code_cjk(text) + media
                }
            }
            "tool_call" if id.is_empty() || self.seen.insert(id.into()) => {
                let name = p["toolName"].as_str().unwrap_or_default();
                self.visible += est_tok_code_cjk(&format!("{name}{}", p["args"])) + media;
                s.timers.start(id, at)
            }
            "tool_result" => s.timers.stop(id, at, p["durationMs"].as_u64()),
            "tombstone" if p["kind"] == "summarization" => self.reset_cache(s),
            "session_metadata" if p["key"] == "creditSplit" => self.credits(s, &p["value"]),
            "session_metadata" if p["key"] == "contextUsage" => {
                let Some(pct) = p["value"]["usagePercentage"]
                    .as_f64()
                    .filter(|x| (0.0..=1000.).contains(x))
                else {
                    return;
                };
                if p["value"]["estimated"] == true {
                    if s.state.prev_total_in.is_some_and(|last| {
                        pct * s.state.window_tokens.unwrap_or(1_000_000) as f64 / 100.
                            < 0.75 * last as f64
                    }) {
                        self.reset_cache(s)
                    }
                    return;
                }
                if self.percentages.is_empty() {
                    self.start = (s.state.prev_total_in, s.state.prev_req_ts_ms)
                }
                let mut e = CompactRequestEvent::new(
                    src,
                    pos,
                    at,
                    &format!(
                        "{}:{}:{}",
                        s.state.committed_turn_count,
                        s.turn_id,
                        self.percentages.len()
                    ),
                );
                self.percentages.push(pct);
                Self::input(s, &mut e, pct);
                e.model = s.state.model_id.clone().or(e.model);
                e.thinking = thinking(&self.clear, self.sig);
                e.visible = self.visible;
                e.generated = e.thinking + e.visible;
                e.credits = self.credit.take();
                e.delegated = self.delegated;
                self.clear.clear();
                self.sig = 0;
                self.visible = 0;
                self.delegated = 0.;
                s.events.push(e);
            }
            "usage_summary" => {
                self.window(s, num(&p["contextBreakdown"]["window"]["sizeTokens"]));
                self.elapsed = p["elapsedTime"].as_u64();
                self.failed = matches!(p["status"].as_str(), Some("error" | "failed" | "failure"));
            }
            "turn_end" => {
                if let Some(e) = s.events[s.turn_start..].last_mut()
                    && let Some(extra) = self.credit
                {
                    *e.credits.get_or_insert(0.) += extra;
                    e.delegated += self.delegated;
                }
                s.finish(pos, self.elapsed, None, self.failed);
                *self = Self::default();
            }
            _ => {}
        }
    }
}
