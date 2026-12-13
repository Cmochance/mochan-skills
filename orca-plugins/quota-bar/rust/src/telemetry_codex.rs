//! Only count native usage evidence. A fork's inherited transcript is not a new cost.
use crate::telemetry_model::*;
use serde_json::Value;
use std::collections::HashMap;

pub fn usage(v: &Value, includes_reasoning: bool) -> CompactRequestEvent {
    let output = num(&v["output_tokens"]);
    let thinking = num(&v["reasoning_output_tokens"]);
    let generated = if includes_reasoning {
        output
    } else {
        output + thinking
    };
    let input = num(&v["input_tokens"]);
    let cached = num(&v["cached_input_tokens"]);
    let fresh = if num(&v["total_tokens"]) == input + cached + generated {
        input
    } else {
        input.saturating_sub(cached)
    };
    CompactRequestEvent {
        fresh,
        cached,
        thinking,
        visible: generated.saturating_sub(thinking),
        generated,
        ..Default::default()
    }
}
fn tuple(v: &Value) -> [u64; 4] {
    [
        "input_tokens",
        "cached_input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
    ]
    .map(|k| num(&v[k]))
}
#[derive(Default)]
pub struct Reader {
    seen: HashMap<(String, u64), usize>,
    replay: bool,
    ignore_count: bool,
}
impl Reader {
    pub fn row(&mut self, src: &Source, s: &mut Segment, v: &Value, pos: u64, at: i64) {
        let p = &v["payload"];
        let ty = match v["type"].as_str().unwrap_or_default() {
            "response_item" | "event_msg" => p["type"].as_str().unwrap_or_default(),
            kind => kind,
        };
        if ty == "session_meta" {
            self.replay = p["forked_from_id"].is_string() || p["forked_from"].is_string();
            return;
        }
        if ty == "compacted" || ty == "context_compacted" {
            self.ignore_count = true;
            s.state.compactions += 1;
            return;
        }
        if ty == "task_started" {
            let owner = p["turn_attribution"]["thread_id"]
                .as_str()
                .or_else(|| p["thread_id"].as_str());
            self.replay = owner.is_some_and(|o| session_id(src.provider, o) != src.session);
            self.ignore_count = false;
            s.turn_id = p["turn_id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| s.state.committed_turn_count.to_string());
        }
        if self.replay
            || p["is_replay"] == true
            || p["thread_id"]
                .as_str()
                .is_some_and(|o| session_id(src.provider, o) != src.session)
        {
            return;
        }
        if let Some(model) = p["model"].as_str().and_then(model_id) {
            s.state.model_id = Some(model)
        }
        if let Some(w) = p["model_context_window"].as_u64().filter(|n| *n > 0) {
            s.state.window_tokens = Some(w)
        }
        let id = p["call_id"].as_str().unwrap_or_default();
        match ty {
            "turn_context" => {
                if let Some(t) = p["turn_id"].as_str() {
                    s.turn_id = t.into()
                }
                self.ignore_count = false;
            }
            "function_call" | "custom_tool_call" => s.timers.start(id, at),
            "function_call_output" | "custom_tool_call_output" => s.timers.stop(id, at, None),
            "item_completed"
                if p["item"]["type"]
                    .as_str()
                    .is_some_and(|t| t.to_ascii_lowercase().contains("tool")) =>
            {
                if let (Some(a), Some(b)) =
                    (p["started_at_ms"].as_i64(), p["completed_at_ms"].as_i64())
                {
                    s.timers.add(a, b)
                }
            }
            "token_count" | "token_usage_record" => {
                let native = ty == "token_count";
                if self.ignore_count && native {
                    self.ignore_count = false;
                    return;
                }
                let info = &p["info"];
                let Some(v) = if native {
                    info.get("last_token_usage")
                } else {
                    p.get("usage").or_else(|| p.get("turn_token_usage"))
                }
                .filter(|v| v.is_object()) else {
                    return;
                };
                let includes = info["last_usage_includes_reasoning"]
                    .as_bool()
                    .or_else(|| p["last_usage_includes_reasoning"].as_bool())
                    .unwrap_or(true);
                let u = usage(v, includes);
                let total = v["total_tokens"].as_u64().unwrap_or_else(|| u.tokens());
                let turn = p["turn_id"].as_str().unwrap_or(&s.turn_id);
                let key = (turn.to_owned(), total);
                if let Some(index) = self.seen.get(&key) {
                    let existing = &mut s.events[*index];
                    if !native {
                        if let Some(m) = s.state.model_id.clone() {
                            existing.model = Some(m)
                        }
                        return;
                    }
                    // token_count is authoritative about whether reasoning is included.
                    if existing.context.is_some() {
                        return;
                    }
                }
                if native && info["total_token_usage"].is_object() {
                    let totals = tuple(&info["total_token_usage"]);
                    if s.state.prev_cumulative_usage_tuple == Some(totals) {
                        return;
                    }
                    s.state.prev_cumulative_usage_tuple = Some(totals);
                }
                let mut e = CompactRequestEvent::new(src, pos, at, &format!("{turn}:{total}"));
                e.visible = u.visible;
                e.generated = u.generated;
                e.thinking = u.thinking;
                e.fresh = u.fresh;
                e.cached = u.cached;
                if let Some(w) = info["model_context_window"].as_u64().filter(|n| *n > 0) {
                    s.state.window_tokens = Some(w)
                }
                if native {
                    e.context = Some(Context {
                        used: Some(e.tokens()),
                        window: s.state.window_tokens,
                        ..Default::default()
                    })
                }
                e.model = s.state.model_id.clone().or(e.model);
                if let Some(idx) = self.seen.get(&key) {
                    s.events[*idx] = e
                } else {
                    s.state.steps += 1;
                    self.seen.insert(key, s.events.len());
                    s.events.push(e)
                }
            }
            "task_complete" => {
                let ttft = p["time_to_first_token_ms"].as_u64();
                s.finish(
                    pos,
                    p["duration_ms"].as_u64(),
                    ttft,
                    p["error"].is_string() || p["status"] == "failed",
                );
                self.seen.clear();
            }
            _ => {}
        }
    }
}
