use ar_route::diff::parse_unified_diff;
use ar_route::router::{ReviewTier, route_diff};
use ar_route::scanner::scan_static_flags;

#[test]
fn detects_hardcoded_secret_and_promotes_to_thorough() {
    let fake_key = format!("sk-ant-api03-{}", "abcdefghijklmnopqrstuvwx");
    let diff = format!(
        "diff --git a/src/client.rs b/src/client.rs\n\
         --- a/src/client.rs\n\
         +++ b/src/client.rs\n\
         @@ -1,0 +1,2 @@\n\
         +const API: &str = \"{fake_key}\";\n\
         +const SAFE: &str = \"REPLACE_ME\";\n"
    );
    let summary = parse_unified_diff(&diff, false);
    let scan = scan_static_flags(&summary);
    assert_eq!(scan.prod_secret_count, 1);
    assert!(scan.flags.iter().any(|f| f.category == "hardcoded-secret"));

    let route = route_diff(&summary, &scan, None);
    assert_eq!(route.tier, ReviewTier::Thorough);
}

#[test]
fn ignores_placeholder_api_key_values() {
    let diff = "\
diff --git a/src/config.ts b/src/config.ts
--- a/src/config.ts
+++ b/src/config.ts
@@ -1,0 +1,3 @@
+const api_key = \"process.env.MY_API_KEY\";
+const secret_key = \"<YOUR_SECRET_HERE>\";
+const other = \"YOUR_API_KEY\";
";
    let summary = parse_unified_diff(diff, false);
    let scan = scan_static_flags(&summary);
    assert_eq!(scan.prod_secret_count, 0);
}

#[test]
fn flags_existing_linter_config_modification_but_allows_new_file() {
    let mod_diff = "\
diff --git a/eslint.config.mjs b/eslint.config.mjs
--- a/eslint.config.mjs
+++ b/eslint.config.mjs
@@ -1,1 +1,2 @@
 export default [];
+// relaxed
";
    let summary = parse_unified_diff(mod_diff, false);
    let scan = scan_static_flags(&summary);
    assert_eq!(scan.linter_config_tamper_count, 1);
    let route = route_diff(&summary, &scan, None);
    assert_eq!(route.tier, ReviewTier::Thorough);

    let new_diff = "\
diff --git a/eslint.config.mjs b/eslint.config.mjs
new file mode 100644
--- /dev/null
+++ b/eslint.config.mjs
@@ -0,0 +1,1 @@
+export default [];
";
    let new_summary = parse_unified_diff(new_diff, false);
    let new_scan = scan_static_flags(&new_summary);
    assert_eq!(new_scan.linter_config_tamper_count, 0);
}

#[test]
fn detects_js_debugger_and_800_line_ceiling() {
    let diff = "\
diff --git a/src/big.ts b/src/big.ts
--- a/src/big.ts
+++ b/src/big.ts
@@ -805,0 +806,2 @@
+debugger;
+console.log('hi');
";
    let summary = parse_unified_diff(diff, false);
    let scan = scan_static_flags(&summary);
    assert!(scan.flags.iter().any(|f| f.category == "js-debugger"));
    assert!(scan.flags.iter().any(|f| f.category == "debug-leftover"));

    let route = route_diff(&summary, &scan, None);
    assert!(
        route
            .selected_lenses
            .iter()
            .chain(route.dropped_lenses.iter())
            .any(|l| l.name == "simplification" && l.reason.contains("800-line"))
    );
}

#[test]
fn scanner_catches_linter_deletion_stripe_live_and_quoted_json_keys() {
    use ar_route::diff::parse_unified_diff;
    use ar_route::scanner::{detect_hardcoded_secret, scan_static_flags};

    // 1. Deletion-only modification of existing linter config must still trigger linter-config-tamper
    let del_diff = "\
diff --git a/.eslintrc.json b/.eslintrc.json
--- a/.eslintrc.json
+++ b/.eslintrc.json
@@ -1,3 +1,2 @@
 {
-  \"no-eval\": \"error\"
 }
";
    let sum = parse_unified_diff(del_diff, false);
    let scan = scan_static_flags(&sum);
    assert_eq!(scan.linter_config_tamper_count, 1);

    // 2. Real Stripe sk_live_ underscore prefix & quoted JSON/dict keys must be detected
    let stripe = format!("{}{}", "sk_live_", "51AbCdEfGhIjKlMnOpQr");
    assert!(detect_hardcoded_secret(&stripe).is_some());
    assert!(detect_hardcoded_secret(r#"{"api_key": "prod_token_9876543210"}"#).is_some());
    assert!(detect_hardcoded_secret(r#"{'secret-key': 'live_secret_12345678'}"#).is_some());
}

#[test]
fn detects_oxlint_and_oxfmt_config_tampering() {
    for cfg in [
        ".oxlintrc",
        ".oxlintrc.json",
        ".oxlintrc.jsonc",
        "oxlintrc.json",
        "oxlintrc.jsonc",
        ".oxlintignore",
        ".oxlintrc.prod.json",
        ".oxfmtrc",
        ".oxfmtrc.json",
        ".oxfmtrc.jsonc",
        "oxfmtrc.json",
        "oxfmtrc.jsonc",
        ".oxfmtignore",
        ".oxfmtrc.base.json",
        "oxfmt.config.mjs",
    ] {
        let diff = format!(
            "diff --git a/{cfg} b/{cfg}\n\
             --- a/{cfg}\n\
             +++ b/{cfg}\n\
             @@ -1,1 +1,2 @@\n\
              {{}}\n\
             +// relaxed\n"
        );
        let summary = parse_unified_diff(&diff, false);
        let scan = scan_static_flags(&summary);
        assert_eq!(
            scan.linter_config_tamper_count, 1,
            "expected tamper flag for {cfg}"
        );
    }
}

#[test]
fn native_html_select_ratchet_handles_context_comments_scripts_attr_edits_and_net_additions() {
    use ar_route::scanner::FlagSeverity;

    // 1. Cross-hunk inside existing <script>: mid-block prose `'零 <select>'` must NOT false-positive.
    let script_mid_hunk = "\
diff --git a/web/panel.html b/web/panel.html
--- a/web/panel.html
+++ b/web/panel.html
@@ -10,3 +10,4 @@
   function render() {
     const a = 1;
+    const tip = '零 <select>';
   }
";
    let sum1 = parse_unified_diff(script_mid_hunk, false);
    let scan1 = scan_static_flags(&sum1);
    assert!(
        !scan1
            .flags
            .iter()
            .any(|f| f.category == "native-html-select"),
        "mid-script prose mention must not trigger native-html-select: {:?}",
        scan1.flags
    );

    // 2. Unchanged `-->` closing comment line followed by newly added `<select>` MUST trigger High.
    let after_comment = "\
diff --git a/web/form.html b/web/form.html
--- a/web/form.html
+++ b/web/form.html
@@ -1,4 +1,5 @@
 <!-- old comment
   <select id=\"ignored\"></select>
  -->
+<select id=\"real\"><option>A</option></select>
 <div>end</div>
";
    let sum2 = parse_unified_diff(after_comment, false);
    let scan2 = scan_static_flags(&sum2);
    assert!(
        scan2.flags.iter().any(|f| {
            f.category == "native-html-select" && f.severity == FlagSeverity::High && !f.in_test
        }),
        "real <select> added after unchanged `-->` must trigger High: {:?}",
        scan2.flags
    );
    assert!(scan2.prod_pitfall_files.contains("web/form.html"));

    // 3. Modifying attributes on an existing <select> (`+1/-1` -> `1 <= 1`) must NOT trigger.
    let attr_edit = "\
diff --git a/web/legacy.html b/web/legacy.html
--- a/web/legacy.html
+++ b/web/legacy.html
@@ -3,3 +3,3 @@
 <div class=\"wrap\">
-  <select class=\"old\"><option>1</option></select>
+  <select class=\"new\" aria-label=\"x\"><option>1</option></select>
 </div>
";
    let sum3 = parse_unified_diff(attr_edit, false);
    let scan3 = scan_static_flags(&sum3);
    assert!(
        !scan3
            .flags
            .iter()
            .any(|f| f.category == "native-html-select"),
        "in-place attribute edit on legacy <select> must pass ratchet: {:?}",
        scan3.flags
    );

    // 4. Net new `<select>` in TSX (`+1/-0`) triggers High; custom `<Select>` does NOT; test file gets Info.
    let tsx_diff = "\
diff --git a/src/Form.tsx b/src/Form.tsx
--- a/src/Form.tsx
+++ b/src/Form.tsx
@@ -1,2 +1,4 @@
 export function Form() {
+  const ok = <Select value=\"a\" />;
+  const bad = <select><option>a</option></select>;
   return ok;
 }
diff --git a/tests/Form.test.tsx b/tests/Form.test.tsx
--- /dev/null
+++ b/tests/Form.test.tsx
@@ -0,0 +1,1 @@
+const fixture = <select><option>a</option></select>;
";
    let sum4 = parse_unified_diff(tsx_diff, false);
    let scan4 = scan_static_flags(&sum4);
    assert!(scan4.flags.iter().any(|f| {
        f.file == "src/Form.tsx"
            && f.category == "native-html-select"
            && f.severity == FlagSeverity::High
            && !f.in_test
    }));
    assert!(scan4.prod_pitfall_files.contains("src/Form.tsx"));
    assert!(scan4.flags.iter().any(|f| {
        f.file == "tests/Form.test.tsx"
            && f.category == "native-html-select"
            && f.severity == FlagSeverity::Info
            && f.in_test
    }));
}

#[test]
fn detects_real_pem_private_key_headers_without_self_matching_detector_code() {
    use ar_route::scanner::detect_hardcoded_secret;

    let pem_begin = "-----BEGIN ";
    let pem_end = "PRIVATE KEY-----";
    for label in ["", "RSA ", "EC ", "OPENSSH ", "ENCRYPTED ", "DSA ", "PGP "] {
        let real_header = format!("{pem_begin}{label}{pem_end}");
        assert_eq!(
            detect_hardcoded_secret(&real_header),
            Some("potential private key header"),
            "must detect real PEM header: {real_header}"
        );
    }
    let second_occurrence =
        format!(r#"let a = "{pem_begin}"; let k = "{pem_begin}RSA {pem_end}";"#);
    assert_eq!(
        detect_hardcoded_secret(&second_occurrence),
        Some("potential private key header")
    );

    let benign_single =
        format!(r#"if code.contains("{pem_begin}") && code.contains("{pem_end}") {{"#);
    let benign_removed = format!("-    {benign_single}");
    let benign_overlong = format!("{pem_begin}{} {pem_end}", "A".repeat(33));
    for benign_code in [benign_single, benign_removed, benign_overlong] {
        assert_eq!(
            detect_hardcoded_secret(&benign_code),
            None,
            "must NOT false-positive on detector source or overlong label: {benign_code}"
        );
    }
}

#[test]
fn f3_scanner_select_handles_jsx_components_ts_generics_and_multiline_open_tags() {
    use ar_route::scanner::FlagSeverity;

    let has_high_select = |diff: &str, file: &str| {
        let sum = parse_unified_diff(diff, false);
        let scan = scan_static_flags(&sum);
        scan.flags.iter().any(|f| {
            f.file == file
                && f.category == "native-html-select"
                && f.severity == FlagSeverity::High
                && !f.in_test
        })
    };

    // 1. Single-line JSX <Script /> and <Style /> components followed by <select />
    let jsx_components = "\
diff --git a/src/PageA.tsx b/src/PageA.tsx
--- /dev/null
+++ b/src/PageA.tsx
@@ -0,0 +1,2 @@
+export const A = () => <><Script src=\"/a.js\" /><select /></>;
+export const B = () => <><Style /><select /></>;
";
    assert!(
        has_high_select(jsx_components, "src/PageA.tsx"),
        "JSX <Script /> / <Style /> must not swallow following <select />"
    );

    // 2. TypeScript generics useState<Style> and useState<style> followed by <select />
    let ts_generics = "\
diff --git a/src/GenA.tsx b/src/GenA.tsx
--- /dev/null
+++ b/src/GenA.tsx
@@ -0,0 +1,3 @@
+const [s1] = useState<Style>(null);
+const [s2] = useState<style>(null);
+export const View = () => <select />;
";
    assert!(
        has_high_select(ts_generics, "src/GenA.tsx"),
        "TS generic useState<Style>/useState<style> must not enter style mode"
    );

    // 3. Multiline self-closing <style> and <script> with quoted '>' in attribute
    let multiline_self_closing_style = "\
diff --git a/web/multi_style.html b/web/multi_style.html
--- /dev/null
+++ b/web/multi_style.html
@@ -0,0 +1,4 @@
+<style
+ data-x=\"a>b\"
+ />
+<select />
";
    assert!(
        has_high_select(multiline_self_closing_style, "web/multi_style.html"),
        "multiline self-closing <style> with quoted '>' must not swallow <select />"
    );

    let multiline_self_closing_script = "\
diff --git a/src/MultiScript.tsx b/src/MultiScript.tsx
--- /dev/null
+++ b/src/MultiScript.tsx
@@ -0,0 +1,4 @@
+<script
+ src=\"/a?x=1>0\"
+ />
+<select />
";
    assert!(
        has_high_select(multiline_self_closing_script, "src/MultiScript.tsx"),
        "multiline self-closing <script> with quoted '>' must not swallow <select />"
    );

    // 4. Normal multiline <style> block containing commented <select /> -> 0 flags
    let normal_multiline_style = "\
diff --git a/src/Styled.vue b/src/Styled.vue
--- /dev/null
+++ b/src/Styled.vue
@@ -0,0 +1,5 @@
+<style
+ lang=\"scss\"
+>
+/* <select /> */
+</style>
";
    assert!(
        !has_high_select(normal_multiline_style, "src/Styled.vue"),
        "normal multiline <style> block must suppress commented <select />"
    );

    // 5. Normal multiline <script> block with prose mention, followed by real <select /> -> High
    let normal_multiline_script = "\
diff --git a/src/App.svelte b/src/App.svelte
--- /dev/null
+++ b/src/App.svelte
@@ -0,0 +1,6 @@
+<script
+ lang=\"ts\"
+>
+const tip = '零 <select>';
+</script>
+<select />
";
    assert!(
        has_high_select(normal_multiline_script, "src/App.svelte"),
        "real <select /> after normal multiline <script> block must trigger High"
    );
}

#[test]
fn f7_is_test_path_covers_esm_cjs_js_ts_and_test_prefix() {
    use ar_route::diff::is_test_path;
    use ar_route::scanner::FlagSeverity;

    for pos in [
        "scripts/test_e2b_build.mjs",
        "foo/bar.test.mjs",
        "foo/bar.spec.mts",
        "pkg/helper_test.cjs",
        "pkg/helper_tests.cts",
        "spec/widget.mjs",
        "specs/util.cjs",
    ] {
        assert!(is_test_path(pos), "expected test path: {pos}");
    }

    for neg in [
        "scripts/e2b-build.mjs",
        "scripts/check-skills.mjs",
        "orca-plugins/linear-issues/plugin/src/worker.mjs",
        "src/contest_utils.mjs",
        "ui-atlas/resources/tools/test-negative.mjs",
    ] {
        assert!(!is_test_path(neg), "expected non-test prod path: {neg}");
    }

    let diff = "\
diff --git a/scripts/test_e2b_build.mjs b/scripts/test_e2b_build.mjs
--- a/scripts/test_e2b_build.mjs
+++ b/scripts/test_e2b_build.mjs
@@ -1,1 +1,2 @@
 import fs from 'node:fs';
+fs.rmSync(tmp, { recursive: true, force: true });
";
    let summary = parse_unified_diff(diff, false);
    assert_eq!(summary.files.len(), 1);
    assert!(summary.files[0].is_test_file);
    let scan = scan_static_flags(&summary);
    assert_eq!(scan.prod_high_count, 0);
    assert!(scan.flags.iter().any(|f| {
        f.file == "scripts/test_e2b_build.mjs" && f.in_test && f.severity == FlagSeverity::Info
    }));
}
