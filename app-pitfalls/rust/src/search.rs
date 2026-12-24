//! Deterministic weighted multi-field search and L2 entry lookup.

use std::cmp::Ordering;

use serde::Serialize;

use crate::model::PitfallEntry;
use crate::store::{Layer, LayerFilter, ResolvedEntry, StoreSnapshot};

pub const DEFAULT_LIMIT: usize = 5;
pub const MAX_LIMIT: usize = 50;

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub query: Option<String>,
    pub app: Option<String>,
    pub tool: Option<String>,
    pub layer: LayerFilter,
    pub limit: usize,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            query: None,
            app: None,
            tool: None,
            layer: LayerFilter::All,
            limit: DEFAULT_LIMIT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchMatch {
    pub entry: PitfallEntry,
    pub layer: Layer,
    pub overrides_builtin: bool,
    pub score: u32,
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    haystack.to_ascii_lowercase().contains(needle_lower)
}

fn any_contains_ci(list: &[String], needle_lower: &str) -> bool {
    list.iter().any(|s| contains_ci(s, needle_lower))
}

fn matches_app_filter(entry: &PitfallEntry, raw_app: &str) -> bool {
    let lower = raw_app.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    let mapped = match lower.as_str() {
        "gemini" | "gemini.app" => Some("com.google.geminimacos"),
        "safari" | "safari.app" => Some("com.apple.safari"),
        "chatgpt" | "chatgpt.app" | "dot" => Some("com.openai.chat"),
        "orca" | "orca.app" => Some("com.stablyai.orca"),
        _ => None,
    };
    any_contains_ci(&entry.apps, &lower)
        || mapped.is_some_and(|bundle| any_contains_ci(&entry.apps, bundle))
}

fn matches_tool_filter(entry: &PitfallEntry, raw_tool: &str) -> bool {
    let lower = raw_tool.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    any_contains_ci(&entry.tools, &lower)
}

fn score_token(entry: &PitfallEntry, token: &str) -> u32 {
    let mut score = 0u32;
    let id_lower = entry.id.to_ascii_lowercase();
    if id_lower == token {
        score += 120;
    } else if id_lower.contains(token) {
        score += 70;
    }

    if any_contains_ci(&entry.error_signatures, token) {
        score += 100;
    }
    if any_contains_ci(&entry.apps, token) {
        score += 65;
    }
    if any_contains_ci(&entry.tools, token) {
        score += 55;
    }
    if contains_ci(&entry.title, token) || any_contains_ci(&entry.keywords, token) {
        score += 40;
    }
    if contains_ci(&entry.summary, token) || any_contains_ci(&entry.symptoms, token) {
        score += 25;
    }
    if contains_ci(&entry.root_cause, token) || any_contains_ci(&entry.fix_sop, token) {
        score += 10;
    }
    score
}

fn score_entry(entry: &PitfallEntry, query: &str) -> u32 {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return 1;
    }
    let lower_full = trimmed.to_ascii_lowercase();
    let tokens: Vec<&str> = lower_full.split_whitespace().collect();

    let mut total = 0u32;
    let mut matched_tokens = 0usize;

    if tokens.len() > 1 {
        let phrase = score_token(entry, &lower_full);
        total += phrase;
    }

    for token in &tokens {
        let ts = score_token(entry, token);
        if ts > 0 {
            matched_tokens += 1;
            total += ts;
        }
    }

    if tokens.len() >= 2 && matched_tokens == tokens.len() {
        total += 35;
    }

    total
}

fn layer_rank(layer: Layer) -> u8 {
    match layer {
        Layer::Local => 1,
        Layer::Builtin => 0,
    }
}

/// Runs deterministic weighted search across the requested layer(s).
pub fn find_entries(snapshot: &StoreSnapshot, opts: &FindOptions) -> Vec<SearchMatch> {
    let limit = opts.limit.clamp(1, MAX_LIMIT);
    let query_opt = opts
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut matches: Vec<SearchMatch> = snapshot
        .entries_for_layer(opts.layer)
        .into_iter()
        .filter(|item| {
            opts.app
                .as_deref()
                .is_none_or(|a| matches_app_filter(&item.entry, a))
        })
        .filter(|item| {
            opts.tool
                .as_deref()
                .is_none_or(|t| matches_tool_filter(&item.entry, t))
        })
        .filter_map(|item| {
            let score = match query_opt {
                Some(q) => score_entry(&item.entry, q),
                None => 1,
            };
            if score == 0 {
                return None;
            }
            Some(SearchMatch {
                entry: item.entry,
                layer: item.layer,
                overrides_builtin: item.overrides_builtin,
                score,
            })
        })
        .collect();

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| layer_rank(b.layer).cmp(&layer_rank(a.layer)))
            .then_with(|| a.entry.id.cmp(&b.entry.id))
            .then(Ordering::Equal)
    });
    matches.truncate(limit);
    matches
}

/// Looks up a single entry by exact `id` in the requested layer(s).
pub fn show_entry(snapshot: &StoreSnapshot, id: &str, layer: LayerFilter) -> Option<ResolvedEntry> {
    let needle = id.trim();
    if needle.is_empty() {
        return None;
    }
    snapshot
        .entries_for_layer(layer)
        .into_iter()
        .find(|item| item.entry.id == needle)
}
