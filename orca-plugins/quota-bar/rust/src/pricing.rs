//! Static reference rates in USD per million, not an invoice or live price feed.
use crate::{model::ProviderTab, telemetry_model::CompactRequestEvent};
pub fn cost(e: &CompactRequestEvent, promo: bool) -> Option<f64> {
    if e.provider == ProviderTab::Kiro {
        return e.credits.map(|c| (c + e.delegated) * 0.04);
    }
    let mut m = e.model.as_deref()?;
    if m.contains("orchestrator") {
        m = if e.context.as_ref().and_then(|c| c.role.as_deref()) == Some("execution") {
            "gemini-4-hydrogen"
        } else if m.contains("neon") {
            "gemini-4-neon"
        } else {
            "gemini-4-carbon"
        };
    }
    let rates = [
        ("gemini-4-carbon", 4., 0.2, 20.),
        ("gemini-4-argon", 4., 0.2, 20.),
        ("gemini-4-neon", 3., 0.15, 15.),
        ("gemini-4-hydrogen", 1.5, 0.075, 7.5),
        ("claude-opus-5-5", 4., 0.2, 20.),
        ("claude-sonnet-5-5", 2., 0.1, 10.),
        ("gpt-5-mini", 0.25, 0.025, 2.),
        ("gpt-5-codex", 1.25, 0.125, 10.),
        ("gpt-5", 1.25, 0.125, 10.),
        ("gpt-4o", 2.5, 1.25, 10.),
        ("o3", 2., 0.5, 8.),
    ];
    let (key, input, cache, output) = rates.into_iter().find(|(k, _, _, _)| {
        m == *k || k.starts_with("gemini-") && m.strip_prefix(k).is_some_and(|s| s.starts_with('-'))
    })?;
    let factor =
        if promo && matches!(key, "gemini-4-carbon" | "gemini-4-argon") && e.at < 1796083200000 {
            0.5
        } else {
            1.
        };
    Some(
        factor * (input * e.fresh as f64 + cache * e.cached as f64 + output * e.generated as f64)
            / 1_000_000.,
    )
}
