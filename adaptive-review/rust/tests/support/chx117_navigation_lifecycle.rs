#[cfg(unix)]
use std::fs;

#[cfg(unix)]
use ar_route::orca_exec::WebSessionState;
#[cfg(unix)]
use ar_route::router::ReviewTier;
#[cfg(unix)]
use ar_route::web_gemini::run_web_review_detailed;
#[cfg(unix)]
use ar_route::web_state::state_file_path;

#[cfg(unix)]
use super::{TempDir, init_repo, make_cfg, make_req, safari_u1_driver, write_exec, write_state};

#[cfg(unix)]
#[test]
fn safari_r2_goto_failure_preserves_state_with_zero_upload_send_or_click() {
    let tmp = TempDir::new("fwd_goto_fail");
    let repo = tmp.join("repo");
    init_repo(&repo);

    for (label, expected_code, goto_resp) in [
        (
            "hydration-timeout",
            "SAFARI_HISTORY_HYDRATION_TIMEOUT",
            r#"{"ok":false,"error_code":"SAFARI_HISTORY_HYDRATION_TIMEOUT","error":"history_response_not_hydrated_or_unstable"}"#,
        ),
        (
            "nav-mark-failed",
            "WEB_TAB_URL_DRIFTED",
            r#"{"ok":false,"error_code":"WEB_TAB_URL_DRIFTED","error":"safari_nav_mark_failed"}"#,
        ),
    ] {
        let st_fwd = tmp.join(&format!("st-fwd-{label}"));
        let task = format!("FWD-{label}");
        write_state(
            &st_fwd,
            &task,
            "chrome:10:20",
            "https://gemini.google.com/app/chrome-r1",
            false,
            9_999_999_999,
            None,
            None,
        );
        let spath = state_file_path(&st_fwd, "mochan-skills", &task);
        let before_bytes = fs::read(&spath).unwrap();
        let fwd_log = tmp.join(&format!("fwd-{label}.log"));
        let osa_fwd = tmp.join(&format!("osa-fwd-{label}.sh"));
        write_exec(
            &osa_fwd,
            &r###"#!/bin/sh
while [ "$#" -gt 0 ]; do [ "$1" = "--" ] && shift && break; shift; done
echo "OP:$1" >> "__LOG__"
case "$1" in
  preflight) printf '%s\n' '{"ok":true}' ;;
  discover_or_verify) printf '%s\n' '{"ok":true,"found":true,"winId":"91001","url":"https://gemini.google.com/u/1/app","email":"reviewer-cn@example.com"}' ;;
  goto_url) printf '%s\n' '__GOTO__' ;;
  *) printf '%s\n' '{"ok":true}' ;;
esac
"###
            .replace("__LOG__", &fwd_log.display().to_string())
            .replace("__GOTO__", goto_resp),
        );
        let orca_log = tmp.join(&format!("orca-fwd-{label}.log"));
        let mock_orca = tmp.join(&format!("orca-fwd-{label}.sh"));
        write_exec(
            &mock_orca,
            &format!(
                "#!/bin/sh\necho \"$*\" >> \"{}\"\nexit 0\n",
                orca_log.display()
            ),
        );
        let cfg_fwd = make_cfg(&tmp, safari_u1_driver(), st_fwd.clone(), mock_orca, osa_fwd);
        let fail_fwd = run_web_review_detailed(
            &cfg_fwd,
            &make_req(&repo, &task, "R2", ReviewTier::Standard),
        )
        .unwrap_err();
        assert_eq!(fail_fwd.exit_code, 4, "{label}");
        assert_eq!(
            fail_fwd.error_code.as_deref(),
            Some(expected_code),
            "{label}"
        );
        assert_eq!(
            fail_fwd.session_state,
            Some(WebSessionState::NotStarted),
            "{label}"
        );
        let fl = fs::read_to_string(&fwd_log).unwrap();
        assert!(
            !fl.contains("upload_datatransfer") && !fl.contains("insert_prompt"),
            "{label}: {fl}"
        );
        assert!(
            !orca_log.exists(),
            "{label}: zero orca computer clicks allowed"
        );
        assert_eq!(
            fs::read(&spath).unwrap(),
            before_bytes,
            "{label}: state file must stay byte-identical"
        );
    }
}
