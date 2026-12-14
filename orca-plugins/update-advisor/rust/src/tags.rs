use crate::model::*;
use std::collections::BTreeSet;
const CORE_DOMAIN_STEMS: [&str; 9] = [
    "orchestrat",
    "browser",
    "linux",
    "windows",
    "mobile",
    "usage",
    "bot",
    "worktree",
    "mcp",
];
fn tokens(s: &str) -> BTreeSet<&str> {
    let mut set = BTreeSet::new();
    for w in s.split('-') {
        let token = match w {
            "orchestrator" | "orchestration" | "subagent" | "subagents" | "worker" | "workers" => {
                "orchestrat"
            }
            "webview" | "cookie" | "cookies" => "browser",
            "wayland" | "appimage" | "x11" => "linux",
            "win32" | "wsl" => "windows",
            "phone" | "ios" | "android" => "mobile",
            "quota" | "spend" | "billing" => "usage",
            "bots" => "bot",
            "worktrees" => "worktree",
            "fix" | "fixes" | "update" | "updates" | "the" | "and" | "for" | "of" | "" => continue,
            x => x,
        };
        set.insert(token);
    }
    if set.is_empty() {
        set.insert(s);
    }
    set
}
pub fn similar(a: &str, b: &str) -> bool {
    let a = tokens(a);
    let b = tokens(b);
    a.intersection(&b).any(|t| CORE_DOMAIN_STEMS.contains(t))
        || 2 * a.intersection(&b).count() >= a.union(&b).count()
}
pub fn norm_label(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
fn exact(t: &Tag, p: &Preferences) -> Option<&'static str> {
    let norm = norm_label(&t.label);
    for (rules, kind) in [(&p.effective_tags, "effective"), (&p.skip_tags, "skip")] {
        if rules
            .iter()
            .any(|r| r.slug == t.slug || !norm.is_empty() && norm_label(&r.label) == norm)
        {
            return Some(kind);
        }
    }
    None
}
pub fn pending(push: &Push, prefs: &Preferences) -> Vec<usize> {
    if prefs.effective_tags.is_empty() && prefs.skip_tags.is_empty() {
        return vec![];
    }
    push.suggested_tags
        .iter()
        .enumerate()
        .filter_map(|(i, t)| exact(t, prefs).is_none().then_some(i))
        .collect()
}
pub fn binding(push: &Push, p: &Preferences, generation: u64) -> u64 {
    let mut a = p.effective_tags.clone();
    a.sort();
    let mut b = p.skip_tags.clone();
    b.sort();
    let mut c: Vec<_> = push
        .suggested_tags
        .iter()
        .map(|t| {
            (
                &t.slug,
                &t.label,
                &t.summary,
                &t.version,
                &t.versions,
                &t.prs,
            )
        })
        .collect();
    c.sort();
    hash(&serde_json::json!([generation, push.remote_version, a, b, c]).to_string())
}
pub fn score(base: u8, bonus: u16, penalty: u16, critical: bool) -> u8 {
    (u16::from(base) + bonus.min(60))
        .saturating_sub(penalty.min(50))
        .clamp(if critical { 65 } else { 0 }, 100) as u8
}
pub fn compute_weighted_verdict(push: &mut Push, s: &PersistedStateV1) {
    let p = &s.tag_preferences;
    if !s.enabled()
        || push.semantic_matches.as_ref().is_some_and(|b| {
            b.pref_generation != s.pref_generation
                || b.semantic_binding_key != binding(push, p, s.push_generation)
        })
    {
        push.semantic_matches = None
    }
    let (mut plus, mut minus) = (0u16, 0u16);
    push.tag_match_engine = "lexical_1a".into();
    for t in &mut push.suggested_tags {
        t.probability = None;
        let kind = if let Some(x) = exact(t, p) {
            t.match_source = "exact".into();
            x
        } else if let Some((x, prob)) = push
            .semantic_matches
            .as_ref()
            .and_then(|b| b.matches.get(&t.slug))
        {
            t.match_source = "gemini_decision_1".into();
            push.tag_match_engine = t.match_source.clone();
            t.probability = Some(*prob);
            x.as_str()
        } else {
            t.match_source = "lexical_1a".into();
            if p.effective_tags.iter().any(|r| similar(&t.slug, &r.slug)) {
                "similar_effective"
            } else if p.skip_tags.iter().any(|r| similar(&t.slug, &r.slug)) {
                "similar_skip"
            } else {
                "none"
            }
        };
        match kind {
            "effective" => plus += 35,
            "similar_effective" => plus += 20,
            "skip" => minus += 25,
            "similar_skip" => minus += 15,
            _ => {}
        }
        t.matched = kind.into();
    }
    push.effective_tag_bonus = plus.min(60);
    push.skip_tag_penalty = minus.min(50);
    push.final_score = score(push.model_score, plus, minus, push.has_critical_fix);
    push.verdict = if push.final_score >= 50 {
        "有效更新"
    } else {
        "建议跳过"
    }
    .into()
}
pub fn reweight(s: &mut PersistedStateV1, clear: bool) {
    if let Some(mut push) = s.active_push.take() {
        if clear {
            push.semantic_matches = None
        }
        compute_weighted_verdict(&mut push, s);
        s.active_push = Some(push)
    }
}
pub fn set_preference(s: &mut PersistedStateV1, opts: &Options) -> Res<bool> {
    let slug = opts.slug.trim().to_ascii_lowercase();
    let label = clean(&opts.label, 48);
    if !slug_ok(&slug) || !matches!(opts.side.as_str(), "effective" | "skip" | "remove") {
        return Err("invalid_rule");
    }
    let p = &mut s.tag_preferences;
    let prev = (p.effective_tags.clone(), p.skip_tags.clone());
    let norm = norm_label(&label);
    for rules in [&mut p.effective_tags, &mut p.skip_tags] {
        rules.retain(|r| !(r.slug == slug || !norm.is_empty() && norm_label(&r.label) == norm))
    }
    if opts.side != "remove" {
        let list = if opts.side == "effective" {
            &mut p.effective_tags
        } else {
            &mut p.skip_tags
        };
        if label.is_empty() || list.len() >= 64 {
            return Err("invalid_rule");
        }
        list.push(Rule { slug, label });
        list.sort();
    }
    if prev.0 == p.effective_tags && prev.1 == p.skip_tags {
        return Ok(false);
    }
    s.pref_generation = s.pref_generation.checked_add(1).ok_or("generation_limit")?;
    reweight(s, true);
    Ok(true)
}
