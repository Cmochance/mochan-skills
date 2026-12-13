use crate::{
    model::*,
    subprocess::{Request, Transport},
    tags::{binding, pending},
};
use serde_json::{Map, Value, json};
const URL: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";
fn ask(io: &dyn Transport, key: &str, input: String, questions: Value) -> Res<Value> {
    if !valid_key(key) {
        return Err("key_unavailable");
    }
    let req = Request::post(
        URL,
        json!({"model":"gemini-decision-1","input":input,"questions":questions}),
        format!("x-goog-api-key: {key}"),
        6,
    );
    let r = io.request(&req)?;
    if r.status != 200 {
        return Err("decision_failed");
    }
    let val: Value = serde_json::from_str(&r.body).map_err(|_| "decision_invalid")?;
    if !val["answers"].is_object() {
        return Err("decision_invalid");
    }
    Ok(val["answers"].clone())
}
fn parse(answer: &Value, options: &Value) -> Option<(String, f64)> {
    let choice = answer["choice"].as_str()?;
    let p = answer["probabilities"].as_object()?;
    if p.len() != options.as_object()?.len() {
        return None;
    }
    let mut sum = 0.;
    for (k, n) in p {
        let n = n.as_f64()?;
        if !options[k].is_string() || !(0.0..=1.0).contains(&n) {
            return None;
        }
        sum += n;
    }
    if (sum - 1.0_f64).abs() > 0.01 {
        return None;
    }
    let selected = p.get(choice)?.as_f64()?;
    if p.values().any(|n| n.as_f64().is_some_and(|v| v > selected)) {
        return None;
    }
    Some((choice.into(), selected))
}
pub fn test(io: &dyn Transport, key: &str) -> Res<()> {
    let opts = json!({"effective":"Related to Orca","none":"Not related"});
    let reply = ask(
        io,
        key,
        "Orca update".into(),
        json!({"tag_0":{"type":"choice","instructions":"Which topic matches?","criteria":opts}}),
    )?;
    parse(&reply["tag_0"], &opts).ok_or("decision_invalid")?;
    Ok(())
}
pub fn decide(
    io: &dyn Transport,
    o: &Options,
    s: &PersistedStateV1,
    push: &Push,
    generation: u64,
) -> Option<SemanticMatchBundle> {
    if !s.enabled() || !o.has_decision() {
        return None;
    }
    let p = &s.tag_preferences;
    let pending = pending(push, p);
    if pending.is_empty() {
        return None;
    }
    let mut criteria = json!({"none":"Unrelated to both preference lists."});
    if !p.effective_tags.is_empty() {
        criteria["effective"] =
            json!("Equivalent, sub-feature or same functional domain as an effective_list tag.")
    }
    if !p.skip_tags.is_empty() {
        criteria["skip"] = json!("Same domain as a skip_list tag and not effective.")
    }
    let mut input = String::from("Orca release candidate tags:\n");
    let mut questions = Map::new();
    for &i in &pending {
        let t = &push.suggested_tags[i];
        input += &format!(
            "- tag_{i}: slug={}, label={}, summary={}\n",
            t.slug, t.label, t.summary
        );
        questions.insert(format!("tag_{i}"),json!({"type":"choice","instructions":format!("Which user list semantically matches candidate tag_{i}, or neither?"),"criteria":criteria}));
    }
    input += &format!(
        "User saved preferences:\neffective_list: {}\nskip_list: {}",
        json!(p.effective_tags),
        json!(p.skip_tags)
    );
    let answers = ask(
        io,
        o.decision_key.as_deref()?,
        input,
        Value::Object(questions),
    )
    .ok()?;
    let mut b = SemanticMatchBundle {
        semantic_binding_key: binding(push, p, generation),
        pref_generation: s.pref_generation,
        ..Default::default()
    };
    for i in pending {
        if let Some((kind, prob)) = parse(&answers[format!("tag_{i}")], &criteria)
            && prob >= 0.65
            && matches!(kind.as_str(), "effective" | "skip")
        {
            b.matches.insert(
                push.suggested_tags[i].slug.clone(),
                (format!("similar_{kind}"), prob),
            );
        }
    }
    (!b.matches.is_empty()).then_some(b)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_choices_are_local_failures() {
        let opts = json!({"none":"","effective":""});
        for bad in [
            json!(null),
            json!({"choice":"effective","probabilities":{"none":-0.1,"effective":1.1}}),
            json!({"choice":"effective","probabilities":{"none":0.8,"effective":0.7}}),
            json!({"choice":"effective","probabilities":{"none":"NaN","effective":0.7}}),
        ] {
            assert_eq!(parse(&bad, &opts), None)
        }
        assert_eq!(
            parse(
                &json!({"choice":"effective","probabilities":{"none":0.35,"effective":0.65}}),
                &opts
            ),
            Some(("effective".into(), 0.65))
        );
        let req = Request::post(
            URL,
            json!({"model":"gemini-decision-1"}),
            "x-goog-api-key: mock".into(),
            6,
        );
        let cfg = String::from_utf8(req.config().unwrap()).unwrap();
        assert!(!cfg.contains("location") && cfg.contains("x-goog-api-key: mock"));
    }
}
