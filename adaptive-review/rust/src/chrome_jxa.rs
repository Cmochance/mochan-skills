//! macOS Google Chrome profile resolution and JXA (`osascript -l JavaScript`) helpers.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::bounded_io::{
    DEFAULT_PIPE_GRACE, collect_pipes_with_shared_grace, spawn_bounded_reader,
};
use crate::chrome_jxa_script::JXA_DISPATCH_SCRIPT;
use crate::config::WebConfig;
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_poll::{GEMINI_APP_URL, ResponseBaseline, build_poll_turn_js_for_turn};
use crate::orca_snapshot::{is_auth_or_captcha_blocked, is_reusable_app_thread_url};

pub(crate) const PER_JXA_TIMEOUT_SECS: u64 = 30;
pub(crate) const MAX_JXA_PIPE_BYTES: u64 = 4 * 1024 * 1024;
static NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChromeProfile {
    pub directory: String,
    pub display_name: String,
    pub email: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ChromeTabTarget {
    pub win_id: String,
    pub tab_id: String,
    pub url: String,
}

impl ChromeTabTarget {
    pub fn to_page_id(&self) -> String {
        format!("chrome:{}:{}", self.win_id, self.tab_id)
    }

    pub fn parse_page_id(raw: &str) -> Option<(String, String)> {
        let rest = raw.strip_prefix("chrome:")?;
        let (w, t) = rest.split_once(':')?;
        if w.is_empty() || t.is_empty() {
            return None;
        }
        Some((w.to_string(), t.to_string()))
    }
}

/// Resolve a user-configured Chrome profile selector (directory key, display name, GAIA name,
/// email, or email prefix before `@`) against Chrome's `Local State` `profile.info_cache`.
///
/// # Errors
/// Returns an error string when `Local State` cannot be parsed or no profile matches `query`.
pub fn resolve_chrome_profile_dir(
    local_state_path: &Path,
    query: &str,
) -> Result<ResolvedChromeProfile, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("chrome_profile selector must not be empty".to_string());
    }
    let raw = fs::read_to_string(local_state_path).map_err(|e| {
        format!(
            "failed to read Chrome Local State '{}': {e}",
            local_state_path.display()
        )
    })?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        format!(
            "invalid JSON in Chrome Local State '{}': {e}",
            local_state_path.display()
        )
    })?;
    let cache = val
        .pointer("/profile/info_cache")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            format!(
                "missing profile.info_cache in Chrome Local State '{}'",
                local_state_path.display()
            )
        })?;

    let q_lower = q.to_ascii_lowercase();
    let mut entries: Vec<(&String, &Value)> = cache.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    // Priority 1: exact directory key match (e.g. "Profile 2" or "Default")
    for (dir, info) in &entries {
        if dir.eq_ignore_ascii_case(q) {
            return Ok(build_resolved_profile(dir, info));
        }
    }
    // Priority 2: exact email or exact email local-part before `@` (e.g. "reviewer-cn" -> "reviewer-cn@example.com")
    for (dir, info) in &entries {
        if let Some(email) = info
            .get("user_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let email_lower = email.to_ascii_lowercase();
            let local_part = email_lower.split('@').next().unwrap_or("");
            if email_lower == q_lower || (!local_part.is_empty() && local_part == q_lower) {
                return Ok(build_resolved_profile(dir, info));
            }
        }
    }
    // Priority 3: exact profile display `name` or `gaia_name`
    for (dir, info) in &entries {
        let name = info
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let gaia = info
            .get("gaia_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if (!name.is_empty() && name.to_lowercase() == q.to_lowercase())
            || (!gaia.is_empty() && gaia.to_lowercase() == q.to_lowercase())
        {
            return Ok(build_resolved_profile(dir, info));
        }
    }

    let available: Vec<String> = entries
        .iter()
        .map(|(dir, info)| {
            let name = info.get("name").and_then(Value::as_str).unwrap_or("");
            let user = info.get("user_name").and_then(Value::as_str).unwrap_or("");
            format!("{dir} (name='{name}', user='{user}')")
        })
        .collect();
    Err(format!(
        "Chrome profile '{q}' not found in '{}'; available profiles: {}",
        local_state_path.display(),
        available.join(", ")
    ))
}

fn json_str_or(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

fn build_resolved_profile(dir: &str, info: &Value) -> ResolvedChromeProfile {
    let display_name = json_str_or(info, "name", dir).trim().to_string();
    let email = info
        .get("user_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    ResolvedChromeProfile {
        directory: dir.to_string(),
        display_name,
        email,
    }
}

pub fn resolve_configured_profile(
    cfg: &WebConfig,
) -> Result<Option<ResolvedChromeProfile>, WebDriverError> {
    let Some(ref selector) = cfg.chrome_profile else {
        return Ok(None);
    };
    let Some(ref ls_path) = cfg.chrome_runtime.local_state_path else {
        return Err(WebDriverError::new(
            "CHROME_PROFILE_NOT_FOUND",
            format!(
                "chrome_profile '{selector}' configured, but Chrome Local State path is unknown"
            ),
        )
        .with_session(WebSessionState::NotStarted, None, None));
    };
    resolve_chrome_profile_dir(ls_path, selector)
        .map(Some)
        .map_err(|msg| {
            WebDriverError::new("CHROME_PROFILE_NOT_FOUND", msg).with_session(
                WebSessionState::NotStarted,
                None,
                None,
            )
        })
}

pub fn next_window_tag_nonce() -> String {
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("[AR-CHROME-{}-{seq}]", std::process::id())
}

pub(crate) fn wait_child_with_timeout(
    child: &mut Child,
    timeout: Duration,
    timeout_code: &'static str,
    timeout_msg: String,
    wait_code: &'static str,
    wait_prefix: &str,
) -> Result<ExitStatus, WebDriverError> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(WebDriverError::new(timeout_code, timeout_msg));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WebDriverError::new(
                    wait_code,
                    format!("{wait_prefix}: {e}"),
                ));
            }
        }
    }
}

pub fn run_jxa_op(cfg: &WebConfig, op_args: &[&str]) -> Result<Value, WebDriverError> {
    let mut cmd = Command::new(&cfg.chrome_runtime.osascript_bin);
    cmd.args(["-l", "JavaScript", "-e", JXA_DISPATCH_SCRIPT, "--"])
        .args(op_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "CHROME_OSASCRIPT_FAILED",
            format!(
                "failed to spawn osascript '{}': {e}",
                cfg.chrome_runtime.osascript_bin.display()
            ),
        )
    })?;

    let out_h = spawn_bounded_reader(child.stdout.take(), MAX_JXA_PIPE_BYTES);
    let err_h = spawn_bounded_reader(child.stderr.take(), MAX_JXA_PIPE_BYTES);

    let status = wait_child_with_timeout(
        &mut child,
        Duration::from_secs(PER_JXA_TIMEOUT_SECS),
        "CHROME_OSASCRIPT_TIMEOUT",
        format!(
            "osascript op '{}' timed out after {}s",
            op_args.first().unwrap_or(&""),
            PER_JXA_TIMEOUT_SECS
        ),
        "CHROME_OSASCRIPT_FAILED",
        "failed waiting on osascript",
    )?;

    let (stdout_bytes, stderr_bytes) =
        collect_pipes_with_shared_grace(out_h, err_h, None, DEFAULT_PIPE_GRACE);
    let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    if !status.success() {
        if is_apple_events_js_disabled_error(&stderr_str)
            || is_apple_events_js_disabled_error(&stdout_str)
        {
            return Err(WebDriverError::new(
                "CHROME_APPLE_EVENTS_JS_DISABLED",
                "Chrome 'Allow JavaScript from Apple Events' is disabled (error 12); enable it once in Chrome menu: 查看 (View) -> 开发者 (Developer) -> 允许 Apple 事件中的 JavaScript",
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        let detail = if stderr_str.is_empty() {
            stdout_str
        } else {
            stderr_str
        };
        return Err(WebDriverError::new(
            "CHROME_OSASCRIPT_FAILED",
            format!(
                "osascript op '{}' exited with {}: {}",
                op_args.first().unwrap_or(&""),
                status,
                detail
            ),
        ));
    }

    serde_json::from_str::<Value>(&stdout_str).map_err(|e| {
        WebDriverError::new(
            "CHROME_INVALID_JSON",
            format!(
                "invalid JSON from osascript op '{}': {e} (raw: {})",
                op_args.first().unwrap_or(&""),
                stdout_str
            ),
        )
    })
}

fn is_apple_events_js_disabled_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("允许 Apple 事件中的 JavaScript")
        || lower.contains("allow javascript from apple events")
        || (lower.contains("javascript") && msg.contains("(12)"))
}

fn discover_params<'a>(
    preferred_page_id: Option<&str>,
    profile: Option<&'a ResolvedChromeProfile>,
) -> (String, String, &'a str, &'static str) {
    let (w, t) = preferred_page_id
        .and_then(ChromeTabTarget::parse_page_id)
        .unwrap_or_default();
    let email = profile.and_then(|p| p.email.as_deref()).unwrap_or_default();
    let strict = if profile.is_some() && email.is_empty() {
        "1"
    } else {
        "0"
    };
    (w, t, email, strict)
}

pub fn ensure_chrome_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    profile: Option<&ResolvedChromeProfile>,
) -> Result<ChromeTabTarget, WebDriverError> {
    let _ = run_jxa_op(cfg, &["preflight"])?;
    let (want_win, want_tab, want_email, strict_no_email) =
        discover_params(preferred_page_id, profile);

    if let Some(found) = probe_discover(
        cfg,
        &want_win,
        &want_tab,
        want_email,
        "pre",
        "",
        strict_no_email,
    )? {
        return Ok(found);
    }

    let pre_win_csv = list_existing_chrome_win_ids_csv(cfg);
    launch_background_chrome_window(cfg, profile)?;

    let wait_deadline = Instant::now() + Duration::from_secs(15);
    let step_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(25, 350));
    loop {
        if let Some(found) = probe_discover(
            cfg,
            "",
            "",
            want_email,
            "post",
            &pre_win_csv,
            strict_no_email,
        )? {
            return Ok(found);
        }
        if Instant::now() >= wait_deadline {
            return Err(WebDriverError::new(
                "CHROME_WINDOW_OPEN_TIMEOUT",
                "timed out waiting for dedicated background Chrome Gemini window to finish loading",
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        thread::sleep(step_sleep);
    }
}

pub fn find_existing_chrome_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    profile: Option<&ResolvedChromeProfile>,
) -> Result<Option<ChromeTabTarget>, WebDriverError> {
    let _ = run_jxa_op(cfg, &["preflight"])?;
    let (want_win, want_tab, want_email, strict_no_email) =
        discover_params(preferred_page_id, profile);
    probe_discover(
        cfg,
        &want_win,
        &want_tab,
        want_email,
        "wait",
        "",
        strict_no_email,
    )
}

fn list_existing_chrome_win_ids_csv(cfg: &WebConfig) -> String {
    run_jxa_op(cfg, &["list_win_ids"])
        .ok()
        .filter(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false))
        .map(|v| {
            v.get("winIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default()
        })
        .unwrap_or_else(|| "__LIST_FAILED__".to_string())
}

fn probe_discover(
    cfg: &WebConfig,
    want_win: &str,
    want_tab: &str,
    want_email: &str,
    phase: &str,
    pre_win_csv: &str,
    strict_no_email: &str,
) -> Result<Option<ChromeTabTarget>, WebDriverError> {
    let res = run_jxa_op(
        cfg,
        &[
            "discover_or_verify",
            want_win,
            want_tab,
            want_email,
            phase,
            pre_win_csv,
            strict_no_email,
        ],
    )?;
    if !res.get("found").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(None);
    }
    let target = ChromeTabTarget {
        win_id: json_str_or(&res, "winId", ""),
        tab_id: json_str_or(&res, "tabId", ""),
        url: json_str_or(&res, "url", GEMINI_APP_URL),
    };
    if res
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || is_auth_or_captcha_blocked(&target.url, "")
    {
        let page_id = target.to_page_id();
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "Chrome profile is not signed in to Gemini or encountered a verification challenge",
        )
        .with_session(
            WebSessionState::AuthBlocked,
            Some(target.url),
            Some(page_id),
        ));
    }
    Ok(Some(target))
}

fn launch_background_chrome_window(
    cfg: &WebConfig,
    profile: Option<&ResolvedChromeProfile>,
) -> Result<(), WebDriverError> {
    let mut cmd = Command::new(&cfg.chrome_runtime.open_bin);
    cmd.args(["-g", "-na", "Google Chrome", "--args"]);
    if let Some(p) = profile {
        cmd.arg(format!("--profile-directory={}", p.directory));
    }
    cmd.args(["--new-window", GEMINI_APP_URL])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "CHROME_LAUNCH_FAILED",
            format!(
                "failed launching Google Chrome via '{}': {e}",
                cfg.chrome_runtime.open_bin.display()
            ),
        )
        .with_session(WebSessionState::NotStarted, None, None)
    })?;
    let err_h = spawn_bounded_reader(child.stderr.take(), 64 * 1024);
    let status = wait_child_with_timeout(
        &mut child,
        Duration::from_secs(15),
        "CHROME_LAUNCH_TIMEOUT",
        "timed out waiting for `open -g Google Chrome` after 15s".to_string(),
        "CHROME_LAUNCH_FAILED",
        "failed waiting on open Google Chrome",
    )
    .map_err(|e| e.with_session(WebSessionState::NotStarted, None, None))?;
    let (_, stderr_bytes) = collect_pipes_with_shared_grace(None, err_h, None, DEFAULT_PIPE_GRACE);
    if !status.success() {
        return Err(WebDriverError::new(
            "CHROME_LAUNCH_FAILED",
            format!(
                "open Google Chrome exited with {}: {}",
                status,
                String::from_utf8_lossy(&stderr_bytes).trim()
            ),
        )
        .with_session(WebSessionState::NotStarted, None, None));
    }
    Ok(())
}

pub fn jxa_goto_url(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    url: &str,
) -> Result<String, WebDriverError> {
    let res = run_jxa_op(cfg, &["goto_url", &target.win_id, &target.tab_id, url])?;
    Ok(json_str_or(&res, "url", url))
}

fn check_jxa_op_ok(
    res: Value,
    target: &ChromeTabTarget,
    fallback_code: &'static str,
) -> Result<Value, WebDriverError> {
    if res.get("ok").and_then(Value::as_bool).unwrap_or(true) {
        return Ok(res);
    }
    let code = match res.get("error_code").and_then(Value::as_str) {
        Some("WEB_MODE_UNAVAILABLE") => "WEB_MODE_UNAVAILABLE",
        Some("WEB_MODEL_UNAVAILABLE") => "WEB_MODEL_UNAVAILABLE",
        Some("WEB_THINKING_UNAVAILABLE") => "WEB_THINKING_UNAVAILABLE",
        Some("WEB_TAB_URL_DRIFTED") => "WEB_TAB_URL_DRIFTED",
        Some("WEB_AUTH_OR_CAPTCHA") => "WEB_AUTH_OR_CAPTCHA",
        _ => fallback_code,
    };
    let detail = res
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("JXA operation failed");
    let mut err = WebDriverError::new(code, detail);
    err.browser_page_id = Some(target.to_page_id());
    if let Some(u) = res
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        err.session_url = Some(u.to_string());
    }
    Err(err)
}

pub fn jxa_prepare_new_chat(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    effective_model: &str,
    mode: &str,
    thinking_level: Option<&str>,
) -> Result<String, WebDriverError> {
    let res = run_jxa_op(
        cfg,
        &[
            "prepare_chat",
            &target.win_id,
            &target.tab_id,
            effective_model,
            thinking_level.unwrap_or(""),
            mode,
        ],
    )?;
    let ok = check_jxa_op_ok(res, target, "CHROME_PREPARE_CHAT_FAILED")?;
    Ok(json_str_or(&ok, "url", GEMINI_APP_URL))
}

pub fn jxa_set_model_in_thread(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    effective_model: &str,
) -> Result<(), WebDriverError> {
    let res = run_jxa_op(
        cfg,
        &["set_model", &target.win_id, &target.tab_id, effective_model],
    )?;
    check_jxa_op_ok(res, target, "WEB_MODEL_UNAVAILABLE")?;
    Ok(())
}

pub fn jxa_set_thinking_in_thread(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    thinking_level: Option<&str>,
) -> Result<(), WebDriverError> {
    let Some(lvl) = thinking_level else {
        return Ok(());
    };
    let res = run_jxa_op(cfg, &["set_thinking", &target.win_id, &target.tab_id, lvl])?;
    check_jxa_op_ok(res, target, "WEB_THINKING_UNAVAILABLE")?;
    Ok(())
}

pub fn jxa_reload_tab(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    expected_url: &str,
) -> Result<String, WebDriverError> {
    let res = run_jxa_op(
        cfg,
        &["reload_tab", &target.win_id, &target.tab_id, expected_url],
    )?;
    match check_jxa_op_ok(res, target, "CHROME_RELOAD_FAILED") {
        Ok(ok) => Ok(json_str_or(&ok, "url", "")),
        Err(mut e) if e.code == "WEB_TAB_URL_DRIFTED" => {
            if let Some(observed) = e.session_url.take() {
                let sanitized = observed
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("");
                if !sanitized.is_empty() {
                    e.message = format!("{} (observed: {sanitized})", e.message);
                }
            }
            e.session_url =
                is_reusable_app_thread_url(expected_url).then(|| expected_url.to_string());
            Err(e)
        }
        Err(e) => Err(e),
    }
}

pub fn jxa_capture_baseline(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
) -> Result<ResponseBaseline, WebDriverError> {
    let res = run_jxa_op(cfg, &["baseline", &target.win_id, &target.tab_id])?;
    let count = res
        .get("baselineCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    Ok(ResponseBaseline {
        count,
        last_text: json_str_or(&res, "lastText", ""),
    })
}

pub fn jxa_upload_bundle_datatransfer(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    bundle_path: &Path,
) -> Result<(), WebDriverError> {
    let path_str = bundle_path.to_str().ok_or_else(|| {
        WebDriverError::new(
            "BUNDLE_PATH_UTF8_ERROR",
            format!("bundle path '{}' is not valid UTF-8", bundle_path.display()),
        )
    })?;
    let fname = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("review_bundle.md");
    let res = run_jxa_op(
        cfg,
        &[
            "upload_datatransfer",
            &target.win_id,
            &target.tab_id,
            path_str,
            fname,
        ],
    )?;
    if !res.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let err = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("attachment preview did not mount");
        return Err(WebDriverError::new(
            "CHROME_UPLOAD_FAILED",
            format!("failed mounting bundle via DataTransfer in Chrome: {err}"),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(target.url.clone()),
            Some(target.to_page_id()),
        ));
    }
    Ok(())
}

pub fn jxa_insert_prompt(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    prompt: &str,
) -> Result<u64, WebDriverError> {
    let res = run_jxa_op(
        cfg,
        &[
            "insert_prompt",
            &target.win_id,
            &target.tab_id,
            &cfg.skill_handle,
            prompt,
        ],
    )?;
    if !res.get("ok").and_then(Value::as_bool).unwrap_or(true) {
        let detail = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("composer remained empty after insertion");
        return Err(WebDriverError::new(
            "CHROME_PROMPT_INSERT_FAILED",
            format!("failed inserting review prompt into Chrome Gemini composer: {detail}"),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(target.url.clone()),
            Some(target.to_page_id()),
        ));
    }
    Ok(res
        .get("queryCountBefore")
        .and_then(Value::as_u64)
        .unwrap_or(0))
}

pub fn jxa_verify_sent(cfg: &WebConfig, target: &ChromeTabTarget, query_count_before: u64) -> bool {
    let q_str = query_count_before.to_string();
    run_jxa_op(
        cfg,
        &["verify_sent", &target.win_id, &target.tab_id, &q_str],
    )
    .ok()
    .and_then(|v| v.get("submitted").and_then(Value::as_bool))
    .unwrap_or(false)
}

pub fn jxa_poll_turn_once(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    baseline: &ResponseBaseline,
) -> Result<Value, WebDriverError> {
    jxa_poll_turn_once_for_turn(cfg, target, baseline, None)
}

pub fn jxa_poll_turn_once_for_turn(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    baseline: &ResponseBaseline,
    expected_tag: Option<&str>,
) -> Result<Value, WebDriverError> {
    let js = build_poll_turn_js_for_turn(baseline, 0, expected_tag);
    run_jxa_op(cfg, &["poll_turn", &target.win_id, &target.tab_id, &js])
}

pub fn jxa_archive_thread(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    thread_tag: &str,
    url_slug: &str,
    project: &str,
) -> Result<String, String> {
    let fb = cfg.archive_fallback.as_str();
    let res = run_jxa_op(
        cfg,
        &[
            "archive_thread",
            &target.win_id,
            &target.tab_id,
            thread_tag,
            url_slug,
            fb,
            project,
        ],
    )
    .map_err(|e| format!("{}: {}", e.code, e.message))?;
    if !res.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let detail = json_str_or(&res, "error", "unknown JXA archive failure");
        return Err(format!("Chrome sidebar archive failed: {detail}"));
    }
    Ok(json_str_or(&res, "action", "deleted"))
}
