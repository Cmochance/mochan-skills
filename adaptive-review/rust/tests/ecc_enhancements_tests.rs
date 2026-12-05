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
