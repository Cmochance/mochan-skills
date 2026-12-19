//! Orca sidebar conversation archival, Notebook move dialog state machine, and stale session sweeper.

use std::fs;
use std::time::{Duration, Instant};

use crate::config::{ArchiveFallback, WebConfig};
use crate::orca_browser::{
    BrowserLockGuard, GEMINI_APP_URL, WebDriverError, ensure_gemini_tab, goto_url,
    is_auth_or_captcha_blocked, snapshot_interactive, snapshot_interactive_with_urls,
};
use crate::orca_exec::{WebSessionState, run_orca_json};
use crate::orca_snapshot::{
    contains_keyword_bounded, extract_quoted_label, extract_ref_from_line, extract_url_slug,
    find_exact_label_ref_with_roles, find_ref_with_roles, is_gemini_origin,
    is_reusable_app_thread_url, line_has_role,
};
use crate::project_thread::is_registered_project_thread;
use crate::web_driver_routing::{classify_session_driver, current_driver_kind};
use crate::web_gemini::archive_web_session;
use crate::web_state::{now_epoch_secs, read_session_state, write_session_state};

const NOTEBOOK_ITEM_ROLES: &[&str] = &["option", "listitem", "menuitem", "button"];
const NOTEBOOK_CONFIRM_LABELS: &[&str] = &[
    "移动", "添加", "确认", "保存", "确定", "完成", "move", "add", "confirm", "save", "done",
];

fn fmt_orca_err(e: WebDriverError) -> String {
    if (e.code == "WEB_AUTH_OR_CAPTCHA" || e.session_state == WebSessionState::AuthBlocked)
        && !e.message.contains("WEB_AUTH_OR_CAPTCHA")
    {
        format!("WEB_AUTH_OR_CAPTCHA: {}", e.message)
    } else {
        e.message
    }
}

/// Extract a Gemini `/app/<slug>` exclusively from the snapshot `[url=...]` attribute (never from quoted titles).
fn extract_line_app_slug(line: &str) -> Option<String> {
    let meta = match line.rfind('"') {
        Some(q) => &line[q + 1..],
        None => line,
    };
    let lower = meta.to_ascii_lowercase();
    let idx = lower.find("url=")?;
    let rest = &meta[idx + 4..];
    let end = rest
        .find(|c: char| c == ',' || c == ']' || c.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let raw_url = rest[..end].trim();
    if is_reusable_app_thread_url(raw_url) {
        Some(extract_url_slug(raw_url))
    } else {
        None
    }
}

/// Archive (or move to Notebook / delete per `cfg.archive_fallback`) a finished review conversation
/// in the Gemini sidebar.
pub fn archive_sidebar_thread(
    cfg: &WebConfig,
    thread_tag: &str,
    session_url: &str,
    project_fallback: &str,
    task_fallback: &str,
) -> Result<String, String> {
    let _lock =
        BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(30)).map_err(fmt_orca_err)?;
    archive_sidebar_thread_unlocked(
        cfg,
        thread_tag,
        session_url,
        project_fallback,
        task_fallback,
    )
}

pub(crate) fn archive_sidebar_thread_unlocked(
    cfg: &WebConfig,
    thread_tag: &str,
    session_url: &str,
    project_fallback: &str,
    task_fallback: &str,
) -> Result<String, String> {
    let (page_id, _) = ensure_gemini_tab(cfg).map_err(fmt_orca_err)?;
    let (mut snap_url, mut snap_text) =
        snapshot_interactive_with_urls(cfg, &page_id).map_err(fmt_orca_err)?;

    if !is_gemini_origin(&snap_url) && !is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        goto_url(cfg, &page_id, GEMINI_APP_URL).map_err(fmt_orca_err)?;
        (snap_url, snap_text) =
            snapshot_interactive_with_urls(cfg, &page_id).map_err(fmt_orca_err)?;
    }

    if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        return Err(
            "WEB_AUTH_OR_CAPTCHA: Orca browser is not signed in to Gemini; cannot verify or archive sidebar thread"
                .to_string(),
        );
    }

    let tag_lower = thread_tag.to_ascii_lowercase();
    let project_lower = project_fallback.to_ascii_lowercase();
    let task_lower = task_fallback.to_ascii_lowercase();
    let url_slug = extract_url_slug(session_url);

    let Some((hover_ref, btn_ref)) = resolve_sidebar_more_button(
        &snap_text,
        &tag_lower,
        &url_slug,
        &project_lower,
        &task_lower,
    )?
    else {
        if cfg.archive_fallback == ArchiveFallback::Notebook {
            return Err("sidebar_thread_not_found_for_notebook".to_string());
        }
        return Ok("already_absent_from_sidebar".to_string());
    };

    if let Some(href) = hover_ref {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &["hover", "--page", &page_id, "--element", &href, "--json"],
            None,
        );
    }

    let click_elem = |elem_ref: &str| -> Result<(), String> {
        run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", &page_id, "--element", elem_ref, "--json"],
            None,
        )
        .map(|_| ())
        .map_err(fmt_orca_err)
    };
    let send_escape = || {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &["keypress", "--page", &page_id, "--key", "Escape", "--json"],
            None,
        );
    };

    click_elem(&btn_ref)?;

    let (menu_url, menu_snap) = snapshot_interactive(cfg, &page_id).map_err(fmt_orca_err)?;
    if is_auth_or_captcha_blocked(&menu_url, &menu_snap) {
        return Err(
            "WEB_AUTH_OR_CAPTCHA: Gemini session hit sign-in or verification challenge opening sidebar menu"
                .to_string(),
        );
    }
    let menu_roles = &["menuitem", "option", "button"];
    if cfg.archive_fallback == ArchiveFallback::Notebook {
        let nb_kws = &[
            "添加至笔记本",
            "添加到笔记本",
            "移至笔记本",
            "add to notebook",
            "move to notebook",
        ];
        let Some((nb_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, nb_kws) else {
            send_escape();
            return Err("add_to_notebook_menuitem_not_found".to_string());
        };
        click_elem(&nb_ref)?;
        let (dlg_url, dlg_snap) = snapshot_interactive(cfg, &page_id).map_err(fmt_orca_err)?;
        if is_auth_or_captcha_blocked(&dlg_url, &dlg_snap) {
            return Err(
                "WEB_AUTH_OR_CAPTCHA: Gemini session hit sign-in or verification challenge opening Notebook dialog"
                    .to_string(),
            );
        }
        let mut target_labels: Vec<&str> = Vec::new();
        let proj_trimmed = project_fallback.trim();
        if !proj_trimmed.is_empty() {
            target_labels.push(proj_trimmed);
        }
        target_labels.push("other-reviews");
        let Some(opt_ref) = select_notebook_option_in_dialog(&snap_text, &dlg_snap, &target_labels)
        else {
            send_escape();
            return Err(format!("target_notebook_not_found:{project_fallback}"));
        };
        if let Err(e) = click_elem(&opt_ref) {
            send_escape();
            return Err(e);
        }
        return wait_notebook_dialog_closed(
            cfg,
            &page_id,
            &snap_text,
            &target_labels,
            &click_elem,
            &send_escape,
        );
    }

    if let Some((arch_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, &["archive", "归档"])
    {
        click_elem(&arch_ref)?;
        return Ok("archived".to_string());
    }

    if cfg.archive_fallback == ArchiveFallback::Delete
        && let Some((del_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, &["delete", "删除"])
    {
        click_elem(&del_ref)?;
        let (_, confirm_snap) = snapshot_interactive(cfg, &page_id).map_err(fmt_orca_err)?;
        if let Some((confirm_ref, _)) = find_ref_with_roles(
            &confirm_snap,
            &["button"],
            &["confirm", "确认", "delete", "删除"],
        ) {
            click_elem(&confirm_ref)?;
        }
        return Ok("deleted".to_string());
    }

    Ok("skipped_no_archive_menu".to_string())
}

fn select_notebook_option_in_dialog(
    sidebar_snap: &str,
    dlg_snap: &str,
    target_labels: &[&str],
) -> Option<String> {
    let dlg_lines: Vec<&str> = dlg_snap.lines().collect();
    let last_dialog_idx = dlg_lines
        .iter()
        .rposition(|line| line_has_role(&line.to_ascii_lowercase(), &["dialog", "alertdialog"]));
    if let Some(idx) = last_dialog_idx {
        let dialog_scope = dlg_lines[idx + 1..].join("\n");
        for lbl in target_labels {
            if let Some((r, _)) =
                find_exact_label_ref_with_roles(&dialog_scope, &["option", "listitem"], &[lbl])
            {
                return Some(r);
            }
            if let Some((r, _)) =
                find_exact_label_ref_with_roles(&dialog_scope, &["menuitem", "button"], &[lbl])
            {
                return Some(r);
            }
        }
        return None;
    }
    for lbl in target_labels {
        if count_exact_label_lines(dlg_snap, &["option", "listitem"], &[lbl])
            > count_exact_label_lines(sidebar_snap, &["option", "listitem"], &[lbl])
            && let Some(r) = last_exact_label_ref(dlg_snap, &["option", "listitem"], &[lbl])
        {
            return Some(r);
        }
        if count_exact_label_lines(dlg_snap, &["menuitem", "button"], &[lbl])
            > count_exact_label_lines(sidebar_snap, &["menuitem", "button"], &[lbl])
            && let Some(r) = last_exact_label_ref(dlg_snap, &["menuitem", "button"], &[lbl])
        {
            return Some(r);
        }
    }
    None
}

fn count_exact_label_lines(snap: &str, roles: &[&str], labels: &[&str]) -> usize {
    let wanted: Vec<String> = labels
        .iter()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
        .collect();
    snap.lines()
        .filter(|line| {
            let lower = line.to_ascii_lowercase();
            line_has_role(&lower, roles)
                && extract_quoted_label(&lower).is_some_and(|q| wanted.iter().any(|w| w == q))
        })
        .count()
}

fn last_exact_label_ref(snap: &str, roles: &[&str], labels: &[&str]) -> Option<String> {
    snap.lines().rev().find_map(|line| {
        let lower = line.to_ascii_lowercase();
        let hit = line_has_role(&lower, roles)
            && extract_quoted_label(&lower)
                .is_some_and(|q| labels.iter().any(|l| l.trim().eq_ignore_ascii_case(q)));
        if hit {
            extract_ref_from_line(line)
        } else {
            None
        }
    })
}

fn wait_notebook_dialog_closed(
    cfg: &WebConfig,
    page_id: &str,
    sidebar_snap: &str,
    target_labels: &[&str],
    click_elem: &dyn Fn(&str) -> Result<(), String>,
    send_escape: &dyn Fn(),
) -> Result<String, String> {
    let item_base = count_exact_label_lines(sidebar_snap, NOTEBOOK_ITEM_ROLES, target_labels);
    let confirm_base = count_exact_label_lines(sidebar_snap, &["button"], NOTEBOOK_CONFIRM_LABELS);
    let started = Instant::now();
    let deadline = started + Duration::from_millis(3000);
    let confirm_after = Duration::from_millis(400);
    let step = Duration::from_millis(cfg.poll_interval_ms.clamp(50, 250));
    let mut confirm_clicked = false;
    let mut last_snap_err: Option<String> = None;

    while Instant::now() < deadline {
        std::thread::sleep(step);
        let (snap_url, snap) = match snapshot_interactive(cfg, page_id) {
            Ok((u, s)) => (u, s),
            Err(e) => {
                if e.code == "WEB_AUTH_OR_CAPTCHA"
                    || e.session_state == WebSessionState::AuthBlocked
                {
                    return Err(fmt_orca_err(e));
                }
                last_snap_err = Some(e.message);
                continue;
            }
        };
        if is_auth_or_captcha_blocked(&snap_url, &snap) {
            return Err(
                "WEB_AUTH_OR_CAPTCHA: Gemini session hit sign-in or verification challenge during Notebook move"
                    .to_string(),
            );
        }
        if snap_url.trim().is_empty() {
            last_snap_err = Some("missing_snapshot_url".to_string());
            continue;
        }
        if !is_gemini_origin(&snap_url) {
            return Err("tab_left_gemini_during_notebook_move".to_string());
        }
        if snap.trim().is_empty() {
            continue;
        }
        let lower_has_dialog = snap
            .lines()
            .any(|l| line_has_role(&l.to_ascii_lowercase(), &["dialog", "alertdialog"]));
        let cur_items = count_exact_label_lines(&snap, NOTEBOOK_ITEM_ROLES, target_labels);
        let cur_confirms = count_exact_label_lines(&snap, &["button"], NOTEBOOK_CONFIRM_LABELS);
        let has_pending_confirm = !confirm_clicked && cur_confirms > confirm_base;
        let has_main_ui = snap
            .lines()
            .any(|l| line_has_role(&l.to_ascii_lowercase(), &["textbox", "searchbox"]));
        let occluded_same_name = item_base > 0 && cur_items > 0 && !has_main_ui;

        let still_open =
            lower_has_dialog || has_pending_confirm || cur_items > item_base || occluded_same_name;
        if !still_open {
            return Ok("moved_to_notebook".to_string());
        }
        if has_pending_confirm
            && started.elapsed() >= confirm_after
            && Instant::now() < deadline
            && let Some(confirm_ref) =
                last_exact_label_ref(&snap, &["button"], NOTEBOOK_CONFIRM_LABELS)
        {
            confirm_clicked = true;
            if let Err(e) = click_elem(&confirm_ref) {
                send_escape();
                return Err(e);
            }
        }
    }
    send_escape();
    Err(match last_snap_err {
        Some(e) => format!("notebook_move_dialog_did_not_close; last_snapshot_error={e}"),
        None => "notebook_move_dialog_did_not_close".to_string(),
    })
}

pub fn sweep_stale_sessions(cfg: &WebConfig, active_project: &str, active_task: &str) {
    if cfg.stale_archive_days == 0 || !cfg.state_dir.is_dir() {
        return;
    }
    let cutoff = now_epoch_secs().saturating_sub(cfg.stale_archive_days.saturating_mul(86_400));
    let Ok(entries) = fs::read_dir(&cfg.state_dir) else {
        return;
    };
    let cur_driver = current_driver_kind(cfg);
    for ent in entries.flatten() {
        let path = ent.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.json"))
        {
            continue;
        }
        let Ok(st) = read_session_state(&path) else {
            continue;
        };
        if st.archived
            || st.in_progress
            || st.updated_at_epoch_secs == 0
            || st.updated_at_epoch_secs >= cutoff
            || st.project.is_empty()
            || st.task.is_empty()
            || (st.project == active_project && st.task == active_task)
        {
            continue;
        }
        // Pure in-memory skip for already protected or retry-exhausted entries.
        if st.archive_action.as_deref() == Some("protected_tasks_or_project_thread")
            || st
                .archive_action
                .as_deref()
                .is_some_and(|a| a.starts_with("sweep_exhausted_"))
        {
            continue;
        }

        // Cross-driver old state: ZERO browser calls, keep `archived = false` for manual archive!
        if classify_session_driver(cfg, &st) != cur_driver {
            let want_act = format!("skipped_cross_driver:{}", cur_driver.as_str());
            if st.archive_action.as_deref() != Some(want_act.as_str())
                && let Ok(_lock) = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(5))
                && let Ok(mut fresh) = read_session_state(&path)
                && !fresh.in_progress
                && !fresh.archived
                && fresh.updated_at_epoch_secs == st.updated_at_epoch_secs
            {
                fresh.archive_action = Some(want_act);
                let _ = write_session_state(&path, &fresh);
            }
            continue;
        }

        // Protect Tasks mode or registered project thread from background sweeping.
        if st
            .last_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"))
            || is_registered_project_thread(&cfg.state_dir, &st.project, &st.session_url)
        {
            if let Ok(_lock) = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(5))
                && let Ok(mut fresh) = read_session_state(&path)
                && !fresh.in_progress
                && !fresh.archived
            {
                fresh.archive_action = Some("protected_tasks_or_project_thread".to_string());
                let _ = write_session_state(&path, &fresh);
            }
            continue;
        }

        if let Err(err) = archive_web_session(cfg, &st.project, &st.task) {
            if err.contains("WEB_AUTH_OR_CAPTCHA")
                || err.contains("not signed in")
                || err.contains("CHROME_APPLE_EVENTS_JS_DISABLED")
                || err.contains("SAFARI_APPLE_EVENTS_JS_DISABLED")
            {
                break;
            }
            if let Ok(_lock) = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(5))
                && let Ok(mut fresh) = read_session_state(&path)
                && !fresh.in_progress
                && !fresh.archived
            {
                let next_act = if fresh.archive_action.as_deref() == Some("sweep_retry_1") {
                    "sweep_exhausted_2"
                } else {
                    "sweep_retry_1"
                };
                fresh.archive_action = Some(next_act.to_string());
                let _ = write_session_state(&path, &fresh);
            }
        }
    }
}

/// Returns `(optional_row_hover_ref, more_button_ref)` for the target sidebar conversation.
pub fn find_more_button_for_thread(
    snap_text: &str,
    tag_lower: &str,
    url_slug: &str,
    project_lower: &str,
    task_lower: &str,
) -> Option<(Option<String>, String)> {
    resolve_sidebar_more_button(snap_text, tag_lower, url_slug, project_lower, task_lower)
        .ok()
        .flatten()
}

fn resolve_sidebar_more_button(
    snap_text: &str,
    tag_lower: &str,
    url_slug: &str,
    project_lower: &str,
    task_lower: &str,
) -> Result<Option<(Option<String>, String)>, String> {
    let lines: Vec<&str> = snap_text.lines().collect();
    let unique_hit =
        |hits: Vec<(Option<String>, String)>| -> Result<Option<(Option<String>, String)>, String> {
            match hits.len() {
                0 => Ok(None),
                1 => Ok(hits.into_iter().next()),
                _ => Err("ambiguous_sidebar_thread_tag".to_string()),
            }
        };

    if !url_slug.is_empty() {
        let slug_hits = collect_more_buttons_with(&lines, |raw, _| {
            extract_line_app_slug(raw).as_deref() == Some(url_slug)
        });
        if let Some(first) = slug_hits.into_iter().next() {
            return Ok(Some(first));
        }
        let has_any_app_urls = lines.iter().any(|l| extract_line_app_slug(l).is_some());
        if has_any_app_urls {
            return Ok(None);
        }
        if !tag_lower.is_empty() {
            let tag_hits = collect_more_buttons_with(&lines, |raw, lower| {
                extract_line_app_slug(raw).is_none() && lower.contains(tag_lower)
            });
            return unique_hit(tag_hits);
        }
        return Ok(None);
    }

    if !tag_lower.is_empty() {
        let tag_hits = collect_more_buttons_with(&lines, |_, lower| lower.contains(tag_lower));
        return unique_hit(tag_hits);
    }

    if !project_lower.is_empty() && !task_lower.is_empty() {
        let fb_hits = collect_more_buttons_with(&lines, |_, lower| {
            contains_keyword_bounded(lower, project_lower)
                && contains_keyword_bounded(lower, task_lower)
        });
        return unique_hit(fb_hits);
    }

    Ok(None)
}

fn collect_more_buttons_with<F>(lines: &[&str], pred: F) -> Vec<(Option<String>, String)>
where
    F: Fn(&str, &str) -> bool,
{
    let is_more_btn = |s: &str| -> bool {
        line_has_role(s, &["button", "menuitem"])
            && (s.contains("more") || s.contains("options") || s.contains("更多"))
    };

    let mut hits: Vec<(Option<String>, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if !pred(line, &lower) {
            continue;
        }
        if is_more_btn(&lower)
            && let Some(r) = extract_ref_from_line(line)
        {
            if !hits.iter().any(|(_, existing)| existing == &r) {
                let prev_link_ref = (1..=2).find_map(|back| {
                    idx.checked_sub(back)
                        .and_then(|p| lines.get(p))
                        .filter(|l| line_has_role(&l.to_ascii_lowercase(), &["link"]))
                        .and_then(|l| extract_ref_from_line(l))
                });
                hits.push((prev_link_ref, r));
            }
            continue;
        }
        let row_ref = extract_ref_from_line(line);
        for offset in 1..=3 {
            if let Some(next_line) = lines.get(idx + offset) {
                let next_lower = next_line.to_ascii_lowercase();
                if next_lower.contains("link ") {
                    break;
                }
                if is_more_btn(&next_lower)
                    && let Some(r) = extract_ref_from_line(next_line)
                {
                    if !hits.iter().any(|(_, existing)| existing == &r) {
                        hits.push((row_ref, r));
                    }
                    break;
                }
            }
        }
    }
    hits
}
