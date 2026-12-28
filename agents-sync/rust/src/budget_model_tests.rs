//! Unit tests for `budget_model`: exact 3-tier boundaries, frontmatter trigger classification,
//! deterministic fingerprint encoding, markdown escaping, and bounded rendering.

use super::*;
use crate::hash::sha256_hex;

fn base_inputs() -> BudgetInputs {
    BudgetInputs {
        single_files: Vec::new(),
        codex_global_path: "/home/u/.codex/AGENTS.md".into(),
        codex_global_bytes: 0,
        codex_global_sha256: None,
        gemini_global_path: "/home/u/.gemini/config/AGENTS.md".into(),
        gemini_global_bytes: 0,
        gemini_global_sha256: None,
        agy_plugin_rules: Vec::new(),
        active_repos: Vec::new(),
        diagnostics: Vec::new(),
    }
}

fn rule_file(category: RuleFileCategory, path: &str, bytes: usize, sha: &str) -> SampledRuleFile {
    SampledRuleFile {
        category,
        id: path.into(),
        label: path.into(),
        path: path.into(),
        bytes,
        sha256: sha.into(),
    }
}

#[test]
fn single_file_exact_boundaries_19999_20000_23999_24000() {
    let mut inp = base_inputs();
    inp.single_files = vec![
        rule_file(
            RuleFileCategory::GlobalTarget,
            "/a/19999.md",
            19_999,
            "sha1",
        ),
        rule_file(
            RuleFileCategory::GlobalTarget,
            "/a/20000.md",
            20_000,
            "sha2",
        ),
        rule_file(RuleFileCategory::RepoAgents, "/a/23999.md", 23_999, "sha3"),
        rule_file(RuleFileCategory::OrcaBotRule, "/a/24000.md", 24_000, "sha4"),
    ];
    let rep = evaluate_budget(&inp);
    assert!(rep.complete);
    assert!(!rep.ok);
    assert_eq!(rep.warn_count, 2);
    assert_eq!(rep.over_limit_count, 1);
    assert_eq!(rep.single_files[0].level, BudgetLevel::Ok);
    assert_eq!(rep.single_files[0].headroom_bytes, 4_000);
    assert_eq!(rep.single_files[1].level, BudgetLevel::Warn);
    assert_eq!(rep.single_files[1].headroom_bytes, 3_999);
    assert_eq!(rep.single_files[2].level, BudgetLevel::Warn);
    assert_eq!(rep.single_files[2].headroom_bytes, 0);
    assert_eq!(rep.single_files[3].level, BudgetLevel::OverLimit);
    assert_eq!(rep.single_files[3].headroom_bytes, -1);
    assert_eq!(rep.breaches.len(), 1);
    assert_eq!(rep.breaches[0].breach_id, "single_file:/a/24000.md");
    assert_eq!(rep.breaches[0].rule, "single_file_lt_24000");
    assert_eq!(rep.breaches[0].max_allowed_bytes, 23_999);
    assert_eq!(rep.breaches[0].excess_bytes, 1);
    assert!(rep.breach_fingerprint.is_some());

    // Warn-only keeps ok == true and breach_fingerprint == None
    inp.single_files.pop();
    let warn_only = evaluate_budget(&inp);
    assert!(warn_only.ok);
    assert!(warn_only.complete);
    assert_eq!(warn_only.warn_count, 2);
    assert_eq!(warn_only.over_limit_count, 0);
    assert_eq!(warn_only.breach_fingerprint, None);
}

#[test]
fn codex_merged_exact_boundaries_32767_32768_and_absent_codex_encoding() {
    let mut inp = base_inputs();
    inp.codex_global_bytes = 12_767;
    inp.codex_global_sha256 = Some("codex_sha".into());
    inp.active_repos = vec![
        SampledRepoRule {
            repo_id: "r1".into(),
            repo_label: "r1".into(),
            path: "/repos/r1/AGENTS.md".into(),
            bytes: 20_000,
            sha256: "r1_sha".into(),
        },
        SampledRepoRule {
            repo_id: "r2".into(),
            repo_label: "r2".into(),
            path: "/repos/r2/AGENTS.md".into(),
            bytes: 20_001,
            sha256: "r2_sha".into(),
        },
    ];
    let rep = evaluate_budget(&inp);
    assert_eq!(rep.codex_merged[0].total_bytes, 32_767);
    assert_eq!(rep.codex_merged[0].level, BudgetLevel::Ok);
    assert_eq!(rep.codex_merged[0].headroom_bytes, 0);
    assert_eq!(rep.codex_merged[1].total_bytes, 32_768);
    assert_eq!(rep.codex_merged[1].level, BudgetLevel::OverLimit);
    assert_eq!(rep.codex_merged[1].headroom_bytes, -1);
    assert_eq!(rep.breaches.len(), 1);
    assert_eq!(rep.breaches[0].breach_id, "codex_merged:r2");
    assert_eq!(rep.breaches[0].max_allowed_bytes, 32_767);
    assert_eq!(rep.breaches[0].excess_bytes, 1);
    assert_eq!(
        rep.breaches[0].evidence_sha256,
        sha256_hex(b"codex=codex_sha|repo=r2_sha")
    );

    // Missing ~/.codex/AGENTS.md uses 0 bytes and "absent" evidence encoding
    let mut inp_absent = base_inputs();
    inp_absent.active_repos = vec![SampledRepoRule {
        repo_id: "big".into(),
        repo_label: "big".into(),
        path: "/repos/big/AGENTS.md".into(),
        bytes: 32_768,
        sha256: "big_sha".into(),
    }];
    let rep_absent = evaluate_budget(&inp_absent);
    assert_eq!(rep_absent.codex_merged[0].codex_global_bytes, 0);
    assert_eq!(rep_absent.codex_merged[0].level, BudgetLevel::OverLimit);
    assert_eq!(
        rep_absent.breaches[0].evidence_sha256,
        sha256_hex(b"codex=absent|repo=big_sha")
    );
}

#[test]
fn agy_resident_exact_boundaries_48000_48001_global_baseline_and_plugin_collision_proof() {
    let mut inp = base_inputs();
    inp.gemini_global_bytes = 18_000;
    inp.gemini_global_sha256 = Some("gem_sha".into());
    inp.agy_plugin_rules = vec![rule_file(
        RuleFileCategory::AgyPluginRule,
        "/p/a.md",
        10_000,
        "p_sha",
    )];
    inp.active_repos = vec![
        SampledRepoRule {
            repo_id: "ok_repo".into(),
            repo_label: "ok_repo".into(),
            path: "/repos/ok/AGENTS.md".into(),
            bytes: 20_000,
            sha256: "ok_sha".into(),
        },
        SampledRepoRule {
            repo_id: "over_repo".into(),
            repo_label: "over_repo".into(),
            path: "/repos/over/AGENTS.md".into(),
            bytes: 20_001,
            sha256: "over_sha".into(),
        },
    ];
    let rep = evaluate_budget(&inp);
    assert_eq!(rep.agy_resident[0].total_bytes, 48_000);
    assert_eq!(rep.agy_resident[0].level, BudgetLevel::Ok);
    assert_eq!(rep.agy_resident[0].headroom_bytes, 0);
    assert_eq!(rep.agy_resident[1].total_bytes, 48_001);
    assert_eq!(rep.agy_resident[1].level, BudgetLevel::OverLimit);
    assert_eq!(rep.agy_resident[1].headroom_bytes, -1);
    let agy_breach = rep
        .breaches
        .iter()
        .find(|b| b.breach_id == "agy_resident:repo:over_repo")
        .expect("agy breach");
    assert_eq!(agy_breach.max_allowed_bytes, 48_000);
    assert_eq!(agy_breach.excess_bytes, 1);

    // No active repos => global-baseline row
    let mut base_only = base_inputs();
    base_only.gemini_global_bytes = 25_000;
    base_only.gemini_global_sha256 = Some("g1".into());
    base_only.agy_plugin_rules = vec![rule_file(
        RuleFileCategory::AgyPluginRule,
        "/p/x,y=z.md",
        23_001,
        "s1",
    )];
    let rep_base = evaluate_budget(&base_only);
    assert_eq!(rep_base.agy_resident.len(), 1);
    assert_eq!(rep_base.agy_resident[0].scope_id, "global-baseline");
    assert_eq!(rep_base.agy_resident[0].repo_agents_path, None);
    assert_eq!(rep_base.agy_resident[0].level, BudgetLevel::OverLimit);

    // Length-prefixed plugin encoding prevents delimiter collision
    let mut c1 = base_inputs();
    c1.gemini_global_bytes = 40_000;
    c1.agy_plugin_rules = vec![
        rule_file(RuleFileCategory::AgyPluginRule, "a=1,b", 5_000, "2"),
        rule_file(RuleFileCategory::AgyPluginRule, "c", 5_000, "3"),
    ];
    let mut c2 = base_inputs();
    c2.gemini_global_bytes = 40_000;
    c2.agy_plugin_rules = vec![
        rule_file(RuleFileCategory::AgyPluginRule, "a", 5_000, "1,b=2"),
        rule_file(RuleFileCategory::AgyPluginRule, "c", 5_000, "3"),
    ];
    assert_ne!(
        evaluate_budget(&c1).breach_fingerprint,
        evaluate_budget(&c2).breach_fingerprint
    );
}

#[test]
fn classify_rule_frontmatter_covers_reserved_triggers_unclosed_and_utf8() {
    assert_eq!(
        classify_rule_frontmatter("AGENTS.md", b"---\ntrigger: manual\n---\n", false),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("GEMINI.md", &[0xff, 0xfe], false),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("plain.md", b"# Just markdown\n", false),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter(
            "always.md",
            b"---\ntrigger: \"always_on\"\n---\nbody",
            false
        ),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("empty_trig.md", b"---\ntrigger: ''\n---\nbody", false),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("no_trig.md", b"---\ndescription: hi\n---\nbody", false),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("manual.md", b"---\ntrigger: manual\n---\nbody", false),
        FrontmatterTriggerCheck::NotAlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter(
            "model.md",
            b"---\r\ntrigger: 'model_decision'\r\n---\r\n",
            false
        ),
        FrontmatterTriggerCheck::NotAlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("glob.md", b"---\ntrigger: glob\nglob: '*.rs'\n---\n", false),
        FrontmatterTriggerCheck::NotAlwaysOn
    );
    // Unclosed frontmatter: non-truncated is conservative AlwaysOn; truncated head is Indeterminate
    assert_eq!(
        classify_rule_frontmatter("unclosed.md", b"---\ndescription: no end", false),
        FrontmatterTriggerCheck::AlwaysOn
    );
    assert_eq!(
        classify_rule_frontmatter("big_unclosed.md", b"---\ndescription: no end\n", true),
        FrontmatterTriggerCheck::Indeterminate("oversize_frontmatter_unclosed")
    );
    // Invalid UTF-8 vs truncated multi-byte char at end of 8 KiB slice
    assert_eq!(
        classify_rule_frontmatter("bad.md", b"---\ntrigger: manual\n---\n\xff", false),
        FrontmatterTriggerCheck::Indeterminate("invalid_utf8")
    );
    assert_eq!(
        classify_rule_frontmatter("bad_trunc.md", b"\xff---\ntrigger: manual\n---\n", true),
        FrontmatterTriggerCheck::Indeterminate("invalid_utf8")
    );
    let mut trunc_multibyte = b"---\ntrigger: manual\n---\n".to_vec();
    trunc_multibyte.extend_from_slice(&[0xe4, 0xb8]); // partial 3-byte UTF-8 char at tail
    assert_eq!(
        classify_rule_frontmatter("ok_trunc.md", &trunc_multibyte, true),
        FrontmatterTriggerCheck::NotAlwaysOn
    );
}

#[test]
fn classify_rule_frontmatter_whitelist_and_strict_yaml_inline_scalar() {
    // 1. Valid on-demand triggers (including inline comments & tab separation) -> NotAlwaysOn
    for (name, content) in [
        ("manual_comment", "---\ntrigger: manual # on demand\n---\n"),
        ("tab_manual", "---\ntrigger:\tmanual\n---\n"),
        (
            "dquote_model_comment",
            "---\ntrigger: \"model_decision\" # comment\n---\n",
        ),
        ("squote_glob_tab", "---\ntrigger: 'glob'\t# pattern\n---\n"),
    ] {
        assert_eq!(
            classify_rule_frontmatter(name, content.as_bytes(), false),
            FrontmatterTriggerCheck::NotAlwaysOn,
            "expected NotAlwaysOn for {name}: {content:?}"
        );
    }

    // 2. Valid resident triggers (with inline comments or empty) -> AlwaysOn
    for (name, content) in [
        (
            "always_comment",
            "---\ntrigger: always_on # resident\n---\n",
        ),
        (
            "dquote_always_comment",
            "---\ntrigger: \"always_on\" # resident\n---\n",
        ),
        (
            "squote_always_tab",
            "---\ntrigger: 'always_on'\t# resident\n---\n",
        ),
        ("empty_comment", "---\ntrigger: # default always_on\n---\n"),
        ("empty_bare", "---\ntrigger:\n---\n"),
    ] {
        assert_eq!(
            classify_rule_frontmatter(name, content.as_bytes(), false),
            FrontmatterTriggerCheck::AlwaysOn,
            "expected AlwaysOn for {name}: {content:?}"
        );
    }

    // 3. Malformed unquoted values, non-ASCII whitespace, tight `#`, inner spaces/escapes,
    //    unknown words, and complex YAML indicators -> conservatively AlwaysOn
    for (name, content) in [
        ("unknown_word", "---\ntrigger: custom_mode\n---\n"),
        ("mapping_colon", "---\ntrigger: manual: bad\n---\n"),
        ("seq_item", "---\ntrigger: - manual\n---\n"),
        (
            "nbsp_before_hash",
            "---\ntrigger: \"manual\" \u{00a0}#junk\n---\n",
        ),
        ("dquote_tight_hash", "---\ntrigger: \"manual\"#junk\n---\n"),
        ("squote_tight_hash", "---\ntrigger: 'manual'#junk\n---\n"),
        ("no_space_after_colon", "---\ntrigger:manual\n---\n"),
        ("tight_comment_colon", "---\ntrigger:#comment\n---\n"),
        ("inner_spaces", "---\ntrigger: \" manual \"\n---\n"),
        ("unclosed_dquote", "---\ntrigger: \"always_on\n---\n"),
        ("unclosed_squote", "---\ntrigger: 'manual\n---\n"),
        (
            "trailing_junk",
            "---\ntrigger: \"manual\" trailing_junk\n---\n",
        ),
        (
            "dquote_escape_always",
            "---\ntrigger: \"\\x61lways_on\"\n---\n",
        ),
        (
            "dquote_escape_manual",
            "---\ntrigger: \"\\x6danual\"\n---\n",
        ),
        ("squote_escape_manual", "---\ntrigger: 'man''ual'\n---\n"),
        ("anchor", "---\ntrigger: &a manual\n---\n"),
        ("alias", "---\ntrigger: *a\n---\n"),
        ("flow_seq", "---\ntrigger: [manual]\n---\n"),
        ("flow_map", "---\ntrigger: {a: manual}\n---\n"),
        ("folded_block", "---\ntrigger: >-\n  always_on\n---\n"),
        ("literal_block", "---\ntrigger: |\n  always_on\n---\n"),
        ("yaml_tag", "---\ntrigger: !!str always_on\n---\n"),
    ] {
        assert_eq!(
            classify_rule_frontmatter(name, content.as_bytes(), false),
            FrontmatterTriggerCheck::AlwaysOn,
            "expected conservative AlwaysOn for {name}: {content:?}"
        );
    }
}

#[test]
fn bounded_renders_escape_untrusted_text_and_respect_byte_caps() {
    let mut inp = base_inputs();
    for i in 0..120 {
        inp.single_files.push(rule_file(
            RuleFileCategory::OrcaBotRule,
            &format!("/tmp/路径|反引号`换行\n[测试]_{i:03}.md"),
            25_000 + i,
            &format!("sha_{i:03}"),
        ));
    }
    let rep = evaluate_budget(&inp);
    let section = render_handoff_budget_section(
        &rep,
        "/tmp/state/budgets/budget-as-repo-s1.json",
        7,
        None,
        None,
    );
    assert!(
        section.len() <= MAX_HANDOFF_BUDGET_SECTION_BYTES,
        "section exceeded 8192 B: {}",
        section.len()
    );
    assert!(section.contains("- **budget_artifact**: `/tmp/state/budgets/budget-as-repo-s1.json`"));
    assert!(section.contains("omitted") || section.contains("budget_artifact"));

    let huge_project = "P".repeat(29_000);
    let alert_md = render_budget_alert_handoff_markdown(
        "as-budget-alert-s1-000000000000-abcdef123456",
        &huge_project,
        &rep,
        "/tmp/state/budgets/budget-as-budget-alert-s1.json",
        None,
    );
    assert!(
        alert_md.len() <= MAX_BUDGET_ALERT_BODY_BYTES,
        "alert exceeded 24000 B: {}",
        alert_md.len()
    );
    assert!(!alert_md.contains("diff_artifact"));
    assert!(alert_md.contains("- **budget_artifact**:"));
    assert!(alert_md.contains("...(truncated)"));
}
