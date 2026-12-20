//! Static reference rates in USD per million, not an invoice or live price feed.
use crate::{
    model::ProviderTab,
    telemetry_model::{CompactRequestEvent, ModelRateDisplay},
};

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPricing {
    pub cost_usd: f64,
    pub rate_key: &'static str,
    pub display: ModelRateDisplay,
}

struct RateSpec {
    rate_key: &'static str,
    aliases: &'static [&'static str],
    input: f64,
    cache: f64,
    output: f64,
    long_ctx: Option<(u64, f64, f64, f64)>,
    short: &'static str,
    detail: &'static str,
}

const RATES: &[RateSpec] = &[
    RateSpec {
        rate_key: "gpt-6.3-astra-fast",
        aliases: &["gpt-6.3-astra-fast"],
        input: 16.0,
        cache: 0.8,
        output: 80.0,
        long_ctx: None,
        short: "$16/$0.8/$80",
        detail: "gpt-6.3-astra-fast: 入$16 / 缓$0.8 / 出$80 /M",
    },
    RateSpec {
        rate_key: "gpt-6.3-astra",
        aliases: &["gpt-6.3-astra"],
        input: 8.0,
        cache: 0.4,
        output: 40.0,
        long_ctx: Some((272_000, 16.0, 0.8, 60.0)),
        short: "$8/$0.4/$40",
        detail: "gpt-6.3-astra: 入$8 / 缓$0.4 / 出$40 (>272K: $16/$0.8/$60) /M",
    },
    RateSpec {
        rate_key: "gpt-6.2-sol-fast",
        aliases: &["gpt-6.2-sol-fast"],
        input: 4.0,
        cache: 0.2,
        output: 20.0,
        long_ctx: None,
        short: "$4/$0.2/$20",
        detail: "gpt-6.2-sol-fast: 入$4 / 缓$0.2 / 出$20 /M",
    },
    RateSpec {
        rate_key: "gpt-6.2-sol",
        aliases: &["gpt-6.2-sol"],
        input: 2.0,
        cache: 0.1,
        output: 10.0,
        long_ctx: Some((272_000, 4.0, 0.2, 15.0)),
        short: "$2/$0.1/$10",
        detail: "gpt-6.2-sol: 入$2 / 缓$0.1 / 出$10 (>272K: $4/$0.2/$15) /M",
    },
    RateSpec {
        rate_key: "claude-opus-5-5-fast",
        aliases: &["claude-opus-5-5-fast", "claude-opus-5.5-fast"],
        input: 8.0,
        cache: 0.4,
        output: 40.0,
        long_ctx: None,
        short: "$8/$0.4/$40",
        detail: "claude-opus-5-5-fast: 入$8 / 缓$0.4 / 出$40 /M",
    },
    RateSpec {
        rate_key: "claude-opus-5-5",
        aliases: &["claude-opus-5-5", "claude-opus-5.5"],
        input: 4.0,
        cache: 0.2,
        output: 20.0,
        long_ctx: None,
        short: "$4/$0.2/$20",
        detail: "claude-opus-5-5: 入$4 / 缓$0.2 / 出$20 /M",
    },
    RateSpec {
        rate_key: "claude-sonnet-5-5",
        aliases: &["claude-sonnet-5-5", "claude-sonnet-5.5"],
        input: 2.0,
        cache: 0.1,
        output: 10.0,
        long_ctx: None,
        short: "$2/$0.1/$10",
        detail: "claude-sonnet-5-5: 入$2 / 缓$0.1 / 出$10 /M",
    },
    RateSpec {
        rate_key: "gemini-4-carbon",
        aliases: &["gemini-4-carbon"],
        input: 4.0,
        cache: 0.2,
        output: 20.0,
        long_ctx: None,
        short: "$4/$0.2/$20",
        detail: "gemini-4-carbon: 入$4 / 缓$0.2 / 出$20 /M",
    },
    RateSpec {
        rate_key: "gemini-4-argon",
        aliases: &["gemini-4-argon"],
        input: 4.0,
        cache: 0.2,
        output: 20.0,
        long_ctx: None,
        short: "$4/$0.2/$20",
        detail: "gemini-4-argon: 入$4 / 缓$0.2 / 出$20 /M",
    },
    RateSpec {
        rate_key: "gemini-4-neon",
        aliases: &["gemini-4-neon"],
        input: 3.0,
        cache: 0.15,
        output: 15.0,
        long_ctx: None,
        short: "$3/$0.15/$15",
        detail: "gemini-4-neon: 入$3 / 缓$0.15 / 出$15 /M",
    },
    RateSpec {
        rate_key: "gemini-4-hydrogen",
        aliases: &["gemini-4-hydrogen"],
        input: 1.5,
        cache: 0.075,
        output: 7.5,
        long_ctx: None,
        short: "$1.5/$0.075/$7.5",
        detail: "gemini-4-hydrogen: 入$1.5 / 缓$0.075 / 出$7.5 /M",
    },
    RateSpec {
        rate_key: "gemini-helium",
        aliases: &["gemini-helium"],
        input: 1.5,
        cache: 0.075,
        output: 7.5,
        long_ctx: None,
        short: "$1.5/$0.075/$7.5",
        detail: "gemini-helium: 入$1.5 / 缓$0.075 / 出$7.5 /M",
    },
    RateSpec {
        rate_key: "gemini-3.8-flash",
        aliases: &["gemini-3.8-flash", "gemini-3-8-flash"],
        input: 0.75,
        cache: 0.075,
        output: 3.75,
        long_ctx: None,
        short: "$0.75/$0.075/$3.75",
        detail: "gemini-3.8-flash: 入$0.75 / 缓$0.075 / 出$3.75 /M",
    },
    RateSpec {
        rate_key: "gemini-3.5-flash-lite",
        aliases: &["gemini-3.5-flash-lite", "gemini-3-5-flash-lite"],
        input: 0.30,
        cache: 0.03,
        output: 2.50,
        long_ctx: None,
        short: "$0.30/$0.03/$2.50",
        detail: "gemini-3.5-flash-lite: 入$0.30 / 缓$0.03 / 出$2.50 /M",
    },
    RateSpec {
        rate_key: "subq-savant-1.4",
        aliases: &["subq-savant-1.4"],
        input: 0.10,
        cache: 0.01,
        output: 0.50,
        long_ctx: None,
        short: "$0.10/$0.01/$0.50",
        detail: "subq-savant-1.4: 入$0.10 / 缓$0.01 / 出$0.50 /M",
    },
    RateSpec {
        rate_key: "gpt-5-mini",
        aliases: &["gpt-5-mini"],
        input: 0.25,
        cache: 0.025,
        output: 2.0,
        long_ctx: None,
        short: "$0.25/$0.025/$2",
        detail: "gpt-5-mini: 入$0.25 / 缓$0.025 / 出$2 /M",
    },
    RateSpec {
        rate_key: "gpt-5-codex",
        aliases: &["gpt-5-codex"],
        input: 1.25,
        cache: 0.125,
        output: 10.0,
        long_ctx: None,
        short: "$1.25/$0.125/$10",
        detail: "gpt-5-codex: 入$1.25 / 缓$0.125 / 出$10 /M",
    },
    RateSpec {
        rate_key: "gpt-5",
        aliases: &["gpt-5"],
        input: 1.25,
        cache: 0.125,
        output: 10.0,
        long_ctx: None,
        short: "$1.25/$0.125/$10",
        detail: "gpt-5: 入$1.25 / 缓$0.125 / 出$10 /M",
    },
    RateSpec {
        rate_key: "gpt-4o",
        aliases: &["gpt-4o"],
        input: 2.5,
        cache: 1.25,
        output: 10.0,
        long_ctx: None,
        short: "$2.5/$1.25/$10",
        detail: "gpt-4o: 入$2.5 / 缓$1.25 / 出$10 /M",
    },
    RateSpec {
        rate_key: "o3",
        aliases: &["o3"],
        input: 2.0,
        cache: 0.5,
        output: 8.0,
        long_ctx: None,
        short: "$2/$0.5/$8",
        detail: "o3: 入$2 / 缓$0.5 / 出$8 /M",
    },
];

fn normalize_model(raw: &str, role: Option<&str>) -> String {
    let stripped = raw.trim().strip_prefix("qdev::").unwrap_or(raw.trim());
    let base = stripped
        .rsplit_once('/')
        .map_or(stripped, |(_, tail)| tail)
        .to_ascii_lowercase();
    if base.contains("orchestrator") {
        if role == Some("execution") {
            "gemini-4-hydrogen".to_owned()
        } else if base.contains("neon") {
            "gemini-4-neon".to_owned()
        } else {
            "gemini-4-carbon".to_owned()
        }
    } else {
        base
    }
}

fn matches_alias(model: &str, alias: &str) -> bool {
    model == alias
        || model
            .strip_prefix(alias)
            .is_some_and(|rest| rest.starts_with('-') || rest.starts_with(':'))
}

fn find_static_rate(model: &str) -> Option<&'static RateSpec> {
    let is_fast = model.ends_with("-fast") || model.contains("-fast-");
    if is_fast {
        for (base_aliases, fast_key) in [
            (&["gpt-6.3-astra"][..], "gpt-6.3-astra-fast"),
            (&["gpt-6.2-sol"][..], "gpt-6.2-sol-fast"),
            (
                &["claude-opus-5-5", "claude-opus-5.5"][..],
                "claude-opus-5-5-fast",
            ),
        ] {
            if base_aliases.iter().any(|a| matches_alias(model, a)) {
                return RATES.iter().find(|r| r.rate_key == fast_key);
            }
        }
    }
    RATES
        .iter()
        .find(|r| r.aliases.iter().any(|a| matches_alias(model, a)))
}

pub fn resolve_event_pricing(e: &CompactRequestEvent) -> Option<ResolvedPricing> {
    if e.provider == ProviderTab::Kiro {
        return e.credits.map(|c| ResolvedPricing {
            cost_usd: (c + e.delegated) * 0.04,
            rate_key: "kiro-credit",
            display: ModelRateDisplay {
                family: "kiro-credit".into(),
                short: "$0.04/credit".into(),
                detail: "Kiro 积分费用 ($0.04 / credit)".into(),
            },
        });
    }

    let direct = e.direct_cost.filter(|c| c.is_finite() && *c > 0.0);
    let role = e.context.as_ref().and_then(|c| c.role.as_deref());
    let norm = e.model.as_deref().map(|m| normalize_model(m, role));

    if let Some(m) = norm.as_deref() {
        if direct.is_none() && (m.ends_with("-free") || m.ends_with(":free")) {
            return Some(ResolvedPricing {
                cost_usd: 0.0,
                rate_key: "free",
                display: ModelRateDisplay {
                    family: "*-free".into(),
                    short: "$0".into(),
                    detail: "免费路由档位 ($0 /M)".into(),
                },
            });
        }
        if let Some(spec) = find_static_rate(m) {
            let cost_usd = direct.unwrap_or_else(|| {
                let (input, cache, output) = match spec.long_ctx {
                    Some((threshold, li, lc, lo))
                        if e.fresh.saturating_add(e.cached) > threshold =>
                    {
                        (li, lc, lo)
                    }
                    _ => (spec.input, spec.cache, spec.output),
                };
                (input * e.fresh as f64 + cache * e.cached as f64 + output * e.generated as f64)
                    / 1_000_000.0
            });
            return Some(ResolvedPricing {
                cost_usd,
                rate_key: spec.rate_key,
                display: ModelRateDisplay {
                    family: spec.rate_key.into(),
                    short: spec.short.into(),
                    detail: spec.detail.into(),
                },
            });
        }
    }

    direct.map(|cost_usd| ResolvedPricing {
        cost_usd,
        rate_key: "provider-direct",
        display: ModelRateDisplay {
            family: "上游实报".into(),
            short: "直报实价".into(),
            detail: "采用 OpenCode 上游接口直接返回的实报费用".into(),
        },
    })
}

pub fn cost(e: &CompactRequestEvent) -> Option<f64> {
    resolve_event_pricing(e).map(|r| r.cost_usd)
}
