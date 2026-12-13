use ar_route::diff::parse_unified_diff;
use ar_route::router::{R2Action, ReviewTier, evaluate_r2_gate, route_diff};
use ar_route::scanner::scan_static_flags;

const LIB_HEADER: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
";

fn assert_pure_test_diff(label: &str, hunks: &str) {
    let diff = format!("{LIB_HEADER}{hunks}");
    let summary = parse_unified_diff(&diff, false);
    assert_eq!(summary.files.len(), 1, "{label}: expected 1 file");
    let file = &summary.files[0];
    assert!(
        file.added_lines.iter().all(|l| l.in_test_context),
        "{label}: all added lines must stay in_test_context; got {:?}",
        file.added_lines
    );
    assert!(
        file.removed_lines.iter().all(|l| l.in_test_context),
        "{label}: all removed lines must stay in_test_context; got {:?}",
        file.removed_lines
    );
    assert_eq!(summary.effective_prod_added(), 0, "{label}: prod added");
    assert_eq!(summary.effective_prod_removed(), 0, "{label}: prod removed");

    let scan = scan_static_flags(&summary);
    assert_eq!(scan.prod_high_count, 0, "{label}: prod_high_count");
    assert!(
        scan.flags.iter().all(|f| f.in_test),
        "{label}: all flags must be in_test; got {:?}",
        scan.flags
    );

    let route = route_diff(&summary, &scan, None);
    assert_eq!(route.tier, ReviewTier::Quick, "{label}: tier");

    let r2 = evaluate_r2_gate(&summary, &scan, 2, false);
    assert_eq!(r2.action, R2Action::MainAgentClose, "{label}: r2 round 2");
}

#[test]
fn inline_mod_tests_hunk_entry_reentry_and_exit_boundaries() {
    // A: Single hunk entering mid-body via `@@ ... @@ mod tests {` across two test fns
    assert_pure_test_diff(
        "A_single_hunk_mid_entry",
        "\
@@ -31,10 +31,13 @@ mod tests {
         let d = 4;
         let e = 5;
         assert_eq!(a + b + c + d + e, 15);
+        let z = Some(1).unwrap();
     }
 
     #[test]
     fn test_b() {
         assert_eq!(base(), 1);
+        let y = Some(2).unwrap();
+        let x = Some(3).unwrap();
     }
 }
",
    );

    // B: Two hunks skipping intermediate lines and re-entering via `@@ ... @@ mod tests {`
    assert_pure_test_diff(
        "B_two_hunk_reentry",
        "\
@@ -22,4 +22,5 @@ pub fn base() -> i32 { 1 }
 
 #[cfg(test)]
 mod tests {
+    use std::fmt::Write as _;
     use super::*;
@@ -28,8 +29,9 @@ mod tests {
         let d = 4;
         let e = 5;
         assert_eq!(a + b + c + d + e, 15);
     }
 
     #[test]
     fn test_b() {
+        let b = Some(2).unwrap();
         assert_eq!(base(), 1);
",
    );

    // D: Deletion side symmetry inside second test fn after `@@ ... @@ mod tests {`
    assert_pure_test_diff(
        "D_deletion_symmetry",
        "\
@@ -31,9 +31,8 @@ mod tests {
         let d = 4;
         let e = 5;
         assert_eq!(a + b + c + d + e, 15);
     }
 
     #[test]
     fn test_b() {
-        let y = Some(2).unwrap();
         assert_eq!(base(), 1);
",
    );

    // C: Column-0 closing `}` exits depth-unknown `mod tests` and restores prod tracking
    let diff_c = format!(
        "{LIB_HEADER}\
@@ -40,4 +40,7 @@ mod tests {{
     fn test_b() {{
         assert_eq!(base(), 1);
+        let q = Some(9).unwrap();
     }}
 }}
+
+fn after() -> i32 {{ Some(1).unwrap() }}
"
    );
    let summary_c = parse_unified_diff(&diff_c, false);
    let added_c = &summary_c.files[0].added_lines;
    let line_q = added_c.iter().find(|l| l.line == 42).expect("line 42 q");
    let line_after = added_c
        .iter()
        .find(|l| l.line == 46)
        .expect("line 46 fn after");
    assert!(line_q.in_test_context, "C: line 42 must be in_test_context");
    assert!(
        !line_after.in_test_context,
        "C: line 46 after column-0 `}}` must be prod"
    );
    let scan_c = scan_static_flags(&summary_c);
    let flag_after = scan_c
        .flags
        .iter()
        .find(|f| f.line == 46)
        .expect("C: expected static flag on line 46");
    assert!(
        !flag_after.in_test,
        "C: flag at line 46 must have in_test=false"
    );

    // E: Subsequent top-level prod hunk header resets depth-unknown `mod tests`
    let diff_e = format!(
        "{LIB_HEADER}\
@@ -31,3 +31,4 @@ mod tests {{
         let d = 4;
         let e = 5;
+        let z = Some(1).unwrap();
         assert_eq!(a + b + c + d + e, 15);
@@ -60,2 +61,3 @@ fn other() -> i32 {{
     let v = 1;
+    let w = Some(v).unwrap();
     v
"
    );
    let summary_e = parse_unified_diff(&diff_e, false);
    let added_e = &summary_e.files[0].added_lines;
    let line_z = added_e.iter().find(|l| l.line == 33).expect("line 33 z");
    let line_w = added_e.iter().find(|l| l.line == 62).expect("line 62 w");
    assert!(line_z.in_test_context, "E: line 33 must be in_test_context");
    assert!(
        !line_w.in_test_context,
        "E: line 62 after top-level prod hunk header must be prod"
    );
}
