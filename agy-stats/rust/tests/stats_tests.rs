//! Host-isolated integration tests for `agy-stats`.
//! Ported from legacy `tests/test_agy_stats.py` + parallel cache, read-only SQLite,
//! CLI validation, and real PTY `termios` restoration tests.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use agy_stats::ansi::{HEAT_LEVELS, strip_ansi, visible_len};
use agy_stats::cli::parse_args;
use agy_stats::render::{RenderOptions, format_num, render_report};
use agy_stats::time_util::today_local;
use agy_stats::usage::{UsageStats, collect_usage, normalize_model_name};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct StatsFixture {
    data_dir: PathBuf,
}

impl Drop for StatsFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data_dir);
    }
}

impl StatsFixture {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agy-stats-test-{}-{}-{}",
            std::process::id(),
            tag,
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { data_dir: dir }
    }

    fn write_transcript(&self, conv_id: &str, lines: &[String]) -> PathBuf {
        let p = self
            .data_dir
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut content = lines.join("\n");
        content.push('\n');
        fs::write(&p, content).unwrap();
        p
    }

    fn run_bin(&self, args: &[&str], env_overrides: &[(&str, &str)]) -> (i32, String, String) {
        let bin = env!("CARGO_BIN_EXE_agy-stats");
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.env_remove("COLUMNS");
        for &(k, v) in env_overrides {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("spawn agy-stats");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn build_rich_stats(&self) -> (UsageStats, Map<String, Value>) {
        let today = today_local();
        let yesterday = today.add_days(-1);
        let last_week = today.add_days(-7);
        self.write_transcript(
            "conv-rich",
            &[
                json!({"type": "USER_INPUT", "created_at": format!("{}T08:00:00Z", today.to_iso())})
                    .to_string(),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "created_at": format!("{}T08:05:00Z", today.to_iso()),
                    "model": "gemini-4-hydrogen-medium-long-variant",
                    "input_tokens": 125_000_000u64,
                    "cache_read_tokens": 980_000_000u64,
                    "output_tokens": 23_400_000u64,
                    "tool_calls": [{"name": "read_file"}, {"name": "edit_file"}],
                })
                .to_string(),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "created_at": format!("{}T09:00:00Z", yesterday.to_iso()),
                    "model": "gemini-4-carbon-high",
                    "input_tokens": 45_000u64,
                    "cache_read_tokens": 120_000u64,
                    "output_tokens": 12_000u64,
                })
                .to_string(),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "created_at": format!("{}T10:00:00Z", last_week.to_iso()),
                    "model": "gemini-4-neon-xhigh",
                    "input_tokens": 8_000u64,
                    "cache_read_tokens": 20_000u64,
                    "output_tokens": 2_000u64,
                })
                .to_string(),
            ],
        );
        let stats = collect_usage(&self.data_dir, false, "", true, None);
        let quota_val = json!({
            "updated_at": format!("{}T09:00:00Z", today.to_iso()),
            "quota": {
                "gemini_5h": {"remaining_fraction": 0.9, "reset_in_seconds": 3600},
                "gemini_weekly_long_bucket_name": {"remaining_fraction": 0.15, "reset_in_seconds": 90000},
            },
        });
        (stats, quota_val.as_object().unwrap().clone())
    }
}

#[test]
fn test_collect_usage_and_cache_invalidation_and_parallel_scan() {
    let f = StatsFixture::new("cache-inv");
    let today_iso = format!("{}T10:00:00+00:00", today_local().to_iso());
    let t_path = f.write_transcript(
        "conv-1",
        &[
            json!({"type": "USER_INPUT", "created_at": today_iso}).to_string(),
            "{malformed json line".to_string(),
            json!({
                "type": "PLANNER_RESPONSE",
                "created_at": today_iso,
                "model": "gemini-4-hydrogen-medium",
                "input_tokens": 1000,
                "cache_read_tokens": 2000,
                "output_tokens": 500,
                "tool_calls": [{"name": "read_file"}, {"name": "run_command"}],
            })
            .to_string(),
        ],
    );

    let res1 = collect_usage(&f.data_dir, false, "", false, None);
    assert_eq!(res1.sessions, 1);
    assert_eq!(
        res1.models.get("Gemini 4 Hydrogen"),
        Some(&[1, 1000, 2000, 500, 2])
    );

    let cache_file = f.data_dir.join("cache/usage_stats_cache.json");
    assert!(cache_file.is_file());

    // Append another step -> cache must invalidate because size/mtime changes
    {
        let mut fp = fs::OpenOptions::new().append(true).open(&t_path).unwrap();
        writeln!(
            fp,
            "{}",
            json!({
                "type": "PLANNER_RESPONSE",
                "created_at": today_iso,
                "model": "gemini-4-carbon-high",
                "input_tokens": 300,
                "cache_read_tokens": 0,
                "output_tokens": 100,
            })
        )
        .unwrap();
    }

    let res2 = collect_usage(&f.data_dir, false, "", true, None);
    assert_eq!(
        res2.models.get("gemini-4-hydrogen-medium"),
        Some(&[1, 1000, 2000, 500, 2])
    );
    assert_eq!(
        res2.models.get("gemini-4-carbon-high"),
        Some(&[1, 300, 0, 100, 0])
    );

    // Parallel scan across 8 conversations produces deterministic sums
    for idx in 0..8 {
        f.write_transcript(
            &format!("par-{idx}"),
            &[json!({
                "type": "PLANNER_RESPONSE",
                "created_at": today_iso,
                "model": "gemini-4-argon-high",
                "input_tokens": 100,
                "cache_read_tokens": 50,
                "output_tokens": 25,
            })
            .to_string()],
        );
    }
    let res3 = collect_usage(&f.data_dir, false, "", false, None);
    assert_eq!(res3.sessions, 9);
    assert_eq!(
        res3.models.get("Gemini 4 Argon"),
        Some(&[8, 800, 400, 200, 0])
    );
}

#[test]
fn test_subagent_and_project_filtering_with_readonly_sqlite() {
    let f = StatsFixture::new("sqlite-filter");
    let today_iso = format!("{}T12:00:00Z", today_local().to_iso());
    f.write_transcript(
        "main-conv",
        &[json!({
            "type": "PLANNER_RESPONSE",
            "created_at": today_iso,
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 500,
            "cache_read_tokens": 0,
            "output_tokens": 100,
        })
        .to_string()],
    );
    f.write_transcript(
        "sub-conv",
        &[json!({
            "type": "PLANNER_RESPONSE",
            "created_at": today_iso,
            "model": "gemini-flash-worker-agy",
            "input_tokens": 900,
            "cache_read_tokens": 0,
            "output_tokens": 200,
        })
        .to_string()],
    );

    let db_path = f.data_dir.join("conversation_summaries.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE conversation_summaries \
         (conversation_id TEXT PRIMARY KEY, workspace_uris TEXT, parent_conversation_id TEXT, nesting_depth INTEGER)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries VALUES ('main-conv', 'file:///proj/alpha', '', 0)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries VALUES ('sub-conv', 'file:///proj/beta', 'main-conv', 1)",
        [],
    )
    .unwrap();
    drop(conn);

    // Warm full cache first
    let full = collect_usage(&f.data_dir, false, "", false, None);
    assert_eq!(full.sessions, 2);

    // Filter queries must work and must NOT evict unfiltered entries from cache
    let no_sub = collect_usage(&f.data_dir, true, "", false, None);
    assert_eq!(no_sub.sessions, 1);
    assert!(no_sub.models.contains_key("Gemini 4 Neon"));
    assert!(!no_sub.models.contains_key("Worker Flash"));

    let proj_filtered = collect_usage(&f.data_dir, false, "beta", false, None);
    assert_eq!(proj_filtered.sessions, 1);
    assert!(proj_filtered.models.contains_key("Worker Flash"));

    let cache_json: Value = serde_json::from_str(
        &fs::read_to_string(f.data_dir.join("cache/usage_stats_cache.json")).unwrap(),
    )
    .unwrap();
    let cached_files = cache_json["files"].as_object().unwrap();
    assert!(cached_files.contains_key("main-conv"));
    assert!(cached_files.contains_key("sub-conv"));
}

#[test]
fn test_render_report_with_by_model_and_quota() {
    let f = StatsFixture::new("render-quota");
    let today_iso = format!("{}T09:00:00Z", today_local().to_iso());
    f.write_transcript(
        "conv-render",
        &[json!({
            "type": "PLANNER_RESPONSE",
            "created_at": today_iso,
            "model": "gemini-4-hydrogen-high",
            "input_tokens": 2000,
            "cache_read_tokens": 4000,
            "output_tokens": 500,
        })
        .to_string()],
    );
    let stats = collect_usage(&f.data_dir, false, "", false, None);
    let quota_snap = json!({
        "updated_at": today_iso,
        "quota": {
            "gemini_5h": {"remaining_fraction": 0.9, "reset_in_seconds": 3600},
            "gemini_weekly": {"remaining_fraction": 0.95, "reset_in_seconds": 86400},
        },
    });
    let out = render_report(
        &stats,
        &RenderOptions {
            metric: "tokens",
            weeks: 26,
            by_model: true,
            exact_models: false,
            exclude_subagents: false,
            quota_snapshot: quota_snap.as_object(),
            interactive_hint: false,
            width: Some(100),
            today_override: None,
        },
    );
    assert!(out.contains("ANTIGRAVITY USAGE & ACTIVITY"));
    assert!(out.contains("Activity Heatmap"));
    assert!(out.contains("Model Weekly Distribution"));
    assert!(out.contains("Model Breakdown"));
    assert!(out.contains("Quota Snapshot"));
    assert!(out.contains("Gemini 4 Hydrogen"));
}

#[test]
fn test_narrow_width_and_columns_never_overflow() {
    let f = StatsFixture::new("narrow-width");
    let (stats, quota_snap) = f.build_rich_stats();
    let data_s = f.data_dir.to_string_lossy().to_string();

    // Explicit widths via library
    for &(label, width_val, max_allowed) in &[
        ("explicit_40", 40usize, 40usize),
        ("explicit_50", 50, 50),
        ("ultra_narrow_20", 20, 20),
    ] {
        let out = render_report(
            &stats,
            &RenderOptions {
                metric: "all-tokens",
                weeks: 26,
                by_model: true,
                exact_models: true,
                exclude_subagents: true,
                quota_snapshot: Some(&quota_snap),
                interactive_hint: true,
                width: Some(width_val),
                today_override: None,
            },
        );
        for (idx, line) in out.lines().enumerate() {
            let plain = strip_ansi(line);
            assert!(
                !plain.contains('\x1b'),
                "{label} line {} has malformed ANSI: {line:?}",
                idx + 1
            );
            assert!(
                !plain.contains("8;5;"),
                "{label} line {} leaked ANSI fragment: {plain:?}",
                idx + 1
            );
            assert!(
                visible_len(line) <= max_allowed,
                "{label} line {} overflowed {max_allowed}: len={} plain={plain:?}",
                idx + 1,
                visible_len(line)
            );
        }
        if label == "ultra_narrow_20" {
            let plain_all = strip_ansi(&out);
            let marker = "(Last ";
            let pos = plain_all.find(marker).expect("missing (Last Nw)");
            let rest = &plain_all[pos + marker.len()..];
            let w_end = rest.find("w)").expect("missing w)");
            let vis_w: usize = rest[..w_end].parse().unwrap();
            assert!(
                (4..8).contains(&vis_w),
                "unexpected ultra-narrow vis_w={vis_w}"
            );
        }
    }

    // Env COLUMNS=40 & COLUMNS=50 via real binary
    for &(env_cols, max_allowed) in &[("40", 40usize), ("50", 50usize)] {
        let (rc, stdout, stderr) = f.run_bin(
            &[
                "--data-dir",
                &data_s,
                "--metric",
                "all-tokens",
                "--by-model",
                "--exact-models",
            ],
            &[("COLUMNS", env_cols)],
        );
        assert_eq!(rc, 0, "stderr: {stderr}");
        for (idx, line) in stdout.lines().enumerate() {
            assert!(
                visible_len(line) <= max_allowed,
                "COLUMNS={env_cols} line {} overflowed {max_allowed}: len={} plain={:?}",
                idx + 1,
                visible_len(line),
                strip_ansi(line)
            );
        }
    }
}

#[test]
fn test_heatmap_and_by_model_ansi_run_length_dedup() {
    let mut models = BTreeMap::new();
    models.insert("Gemini 4 Neon".to_string(), [1, 100, 0, 50, 0]);
    let stats = UsageStats {
        daily: BTreeMap::new(),
        models,
        sessions: 1,
    };
    let out = render_report(
        &stats,
        &RenderOptions {
            metric: "tokens",
            weeks: 26,
            by_model: true,
            exact_models: false,
            exclude_subagents: false,
            quota_snapshot: None,
            interactive_hint: false,
            width: Some(100),
            today_override: None,
        },
    );
    let raw_lines: Vec<&str> = out.lines().collect();

    let mon_line = raw_lines
        .iter()
        .copied()
        .find(|l| strip_ansi(l).starts_with("  Mon  "))
        .expect("missing Mon row");
    assert_eq!(
        mon_line.matches(HEAT_LEVELS[0]).count(),
        1,
        "Expected single ANSI prefix for consecutive empty cells, got: {mon_line:?}"
    );
    assert!(
        !strip_ansi(mon_line).ends_with(' '),
        "Heatmap row should not have trailing spaces"
    );

    let model_grid_line = raw_lines
        .iter()
        .copied()
        .find(|l| {
            let p = strip_ansi(l);
            p.contains("Gemini 4 Neon") && p.contains('▪')
        })
        .expect("missing model grid row");
    assert_eq!(model_grid_line.matches(HEAT_LEVELS[0]).count(), 1);
    assert!(!strip_ansi(model_grid_line).ends_with(' '));
}

#[test]
fn test_heatmap_header_and_legend_wrap_at_narrow_width() {
    let stats = UsageStats::default();
    let wide = strip_ansi(&render_report(
        &stats,
        &RenderOptions {
            metric: "tokens",
            weeks: 26,
            by_model: false,
            exact_models: false,
            exclude_subagents: false,
            quota_snapshot: None,
            interactive_hint: false,
            width: Some(100),
            today_override: None,
        },
    ));
    let wide_hdr = wide
        .lines()
        .find(|l| l.contains("Activity Heatmap"))
        .unwrap();
    assert!(wide_hdr.contains("(Last 26w)"));
    assert!(wide_hdr.contains("Less"));
    assert!(wide_hdr.contains("More"));

    for narrow_w in [40usize, 50usize] {
        let narrow = strip_ansi(&render_report(
            &stats,
            &RenderOptions {
                metric: "tokens",
                weeks: 26,
                by_model: false,
                exact_models: false,
                exclude_subagents: false,
                quota_snapshot: None,
                interactive_hint: false,
                width: Some(narrow_w),
                today_override: None,
            },
        ));
        let narrow_lines: Vec<&str> = narrow.lines().collect();
        let hdr_idx = narrow_lines
            .iter()
            .position(|l| l.contains("Activity Heatmap"))
            .unwrap();
        assert!(!narrow_lines[hdr_idx].contains("Less"));
        assert!(narrow_lines[hdr_idx + 1].contains("Less"));
        assert!(narrow_lines[hdr_idx + 1].contains("More"));
        assert!(narrow_lines[hdr_idx + 1].starts_with("  Less "));
    }
}

#[test]
fn test_cli_flags_json_non_tty_interactive_and_symlink_cache_safety() {
    let f = StatsFixture::new("cli-flags");
    let _ = f.build_rich_stats();
    let data_s = f.data_dir.to_string_lossy().to_string();

    // Valid defaults & width parsing
    let def = parse_args(&[]).unwrap();
    assert_eq!(def.width, None);
    let w40 = parse_args(&["--width".to_string(), "40".to_string()]).unwrap();
    assert_eq!(w40.width, Some(40));

    // Invalid flags -> exit 2
    for bad_args in [
        vec!["--no-interactive"],
        vec!["--width", "0"],
        vec!["--width", "-10"],
        vec!["--width", "abc"],
        vec!["--metric", "bogus"],
        vec!["--json=true"],
    ] {
        let (rc, _, stderr) = f.run_bin(&bad_args, &[]);
        assert_eq!(rc, 2, "expected exit 2 for {bad_args:?}, stderr={stderr}");
    }

    // --with-interactive on non-TTY -> exit 1 with TTY error
    let (rc_nt, stdout_nt, stderr_nt) =
        f.run_bin(&["--data-dir", &data_s, "--with-interactive"], &[]);
    assert_eq!(rc_nt, 1);
    assert!(stdout_nt.is_empty());
    assert!(stderr_nt.contains("--with-interactive"));
    assert!(stderr_nt.contains("TTY"));

    // --json outputs exact schema
    let (rc_j, stdout_j, stderr_j) = f.run_bin(&["--data-dir", &data_s, "--json"], &[]);
    assert_eq!(rc_j, 0, "stderr: {stderr_j}");
    let parsed_j: Value = serde_json::from_str(&stdout_j).unwrap();
    assert_eq!(parsed_j["sessions"], 1);
    assert!(parsed_j["daily"].is_object());
    assert!(parsed_j["models"].is_object());

    // Static execution with --by-model --width 40 never overflows
    let (rc_s, stdout_s, stderr_s) =
        f.run_bin(&["--data-dir", &data_s, "--by-model", "--width", "40"], &[]);
    assert_eq!(rc_s, 0, "stderr: {stderr_s}");
    assert!(!stdout_s.contains("[q] quit"));
    for line in stdout_s.lines() {
        assert!(visible_len(line) <= 40);
    }

    // Symlinked cache target MUST NOT be overwritten
    let victim = f.data_dir.join("victim.txt");
    fs::write(&victim, "untouched").unwrap();
    let cache_path = f.data_dir.join("cache/usage_stats_cache.json");
    let _ = fs::remove_file(&cache_path);
    symlink(&victim, &cache_path).unwrap();
    let _ = collect_usage(&f.data_dir, false, "", false, None);
    assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");

    // Helper sanity checks
    assert_eq!(format_num(999), "999");
    assert_eq!(format_num(1_000), "1K");
    assert_eq!(format_num(1_500), "1.5K");
    assert_eq!(format_num(2_500_000), "2.5M");
    assert_eq!(
        normalize_model_name("claude-opus-4-6", false),
        "Claude Opus"
    );
    assert_eq!(normalize_model_name("foo-bar-baz", false), "Foo Bar Baz");
}

#[test]
fn test_real_pty_interactive_mode_and_termios_restoration() {
    let f = StatsFixture::new("pty-tui");
    let _ = f.build_rich_stats();
    let data_s = f.data_dir.to_string_lossy().to_string();

    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    // SAFETY: `openpty` allocates a fresh PTY master/slave fd pair.
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");

    // Capture initial slave termios flags (ECHO | ICANON expected on fresh PTY)
    let mut orig_tios: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(slave_fd, &mut orig_tios) }, 0);
    orig_tios.c_lflag |= libc::ECHO | libc::ICANON;
    assert_eq!(
        unsafe { libc::tcsetattr(slave_fd, libc::TCSANOW, &orig_tios) },
        0
    );

    let slave_in = unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) };
    let slave_out = unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) };
    let slave_err = unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) };

    let bin = env!("CARGO_BIN_EXE_agy-stats");
    let mut child = Command::new(bin)
        .args(["--data-dir", &data_s, "--width", "80", "--with-interactive"])
        .stdin(slave_in)
        .stdout(slave_out)
        .stderr(slave_err)
        .spawn()
        .expect("spawn agy-stats on PTY");

    // Wait briefly for initial frame then send 'm' (switch metric) and 'q' (quit)
    let mut master_file = unsafe { fs::File::from_raw_fd(master_fd) };
    let mut captured = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut sent_keys = false;

    while Instant::now() < deadline {
        let mut pfd = libc::pollfd {
            fd: master_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if prc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut chunk = [0u8; 4096];
            let n = unsafe {
                libc::read(
                    master_fd,
                    chunk.as_mut_ptr().cast::<libc::c_void>(),
                    chunk.len(),
                )
            };
            if n > 0 {
                captured.extend_from_slice(&chunk[..n as usize]);
            }
        }
        if !sent_keys && String::from_utf8_lossy(&captured).contains("[q] quit") {
            let _ = master_file.write_all(b"m");
            let _ = master_file.flush();
            thread::sleep(Duration::from_millis(80));
            let _ = master_file.write_all(b"q");
            let _ = master_file.flush();
            sent_keys = true;
        }
        if let Ok(Some(status)) = child.try_wait() {
            assert!(
                status.success(),
                "interactive TUI exited non-zero: {status:?}"
            );
            break;
        }
    }

    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("interactive TUI did not exit cleanly after 'q'");
    }

    // Verify slave PTY ECHO & ICANON flags were restored by TermiosGuard::drop
    let mut after_tios: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(slave_fd, &mut after_tios) }, 0);
    unsafe {
        libc::close(slave_fd);
    }
    drop(master_file);

    assert_ne!(
        after_tios.c_lflag & libc::ECHO,
        0,
        "ECHO was not restored after interactive exit"
    );
    assert_ne!(
        after_tios.c_lflag & libc::ICANON,
        0,
        "ICANON was not restored after interactive exit"
    );

    let output_text = strip_ansi(&String::from_utf8_lossy(&captured));
    assert!(output_text.contains("[q] quit"));
    assert!(
        output_text.contains("All Tokens (In+Cache+Out)"),
        "pressing 'm' did not cycle metric; output:\n{output_text}"
    );
    let _ = Path::new(&data_s);
}

#[test]
fn test_standard_review_regressions_f1_to_f8() {
    let f = StatsFixture::new("review-f1-f8");
    let today_iso = format!("{}T10:00:00Z", today_local().to_iso());

    // F4: TOOL_RESULT containing \u escape and model-less PLANNER_RESPONSE MUST NOT create phantom day/session
    f.write_transcript(
        "phantom-only",
        &[
            format!(r#"{{"type":"TOOL_RESULT","created_at":"{today_iso}","output":"a\u003cb"}}"#),
            json!({"type": "PLANNER_RESPONSE", "created_at": today_iso, "model": ""}).to_string(),
        ],
    );
    let phantom_res = collect_usage(&f.data_dir, false, "", false, None);
    assert_eq!(phantom_res.sessions, 0, "F4 phantom session counted");
    assert!(phantom_res.daily.is_empty(), "F4 phantom day inserted");

    // F5: Dynamic SQLite column types (TEXT nesting_depth, INTEGER conversation_id) must NOT drop rows
    f.write_transcript(
        "101",
        &[json!({
            "type": "PLANNER_RESPONSE",
            "created_at": today_iso,
            "model": "gemini-4-neon-xhigh",
            "input_tokens": 200,
            "output_tokens": 50,
        })
        .to_string()],
    );
    f.write_transcript(
        "sub-text-depth",
        &[json!({
            "type": "PLANNER_RESPONSE",
            "created_at": today_iso,
            "model": "gemini-flash-worker-agy",
            "input_tokens": 300,
            "output_tokens": 50,
        })
        .to_string()],
    );
    let db_path = f.data_dir.join("conversation_summaries.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE conversation_summaries \
         (conversation_id ANY, workspace_uris ANY, parent_conversation_id ANY, nesting_depth ANY)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries VALUES (101, 'file:///proj/int-id', NULL, '0')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries VALUES ('sub-text-depth', 'file:///proj/sub', '', '1')",
        [],
    )
    .unwrap();
    drop(conn);

    let no_sub = collect_usage(&f.data_dir, true, "", false, None);
    assert_eq!(no_sub.sessions, 1);
    assert!(no_sub.models.contains_key("Gemini 4 Neon"));
    assert!(!no_sub.models.contains_key("Worker Flash"));

    let proj_int = collect_usage(&f.data_dir, false, "int-id", false, None);
    assert_eq!(proj_int.sessions, 1);
    assert!(proj_int.models.contains_key("Gemini 4 Neon"));

    // F6: u64::MAX tokens MUST NOT overflow in compute_streaks or render_report
    f.write_transcript(
        "extreme-tok",
        &[json!({
            "type": "PLANNER_RESPONSE",
            "created_at": today_iso,
            "model": "gemini-4-hydrogen-high",
            "input_tokens": u64::MAX,
            "output_tokens": 100u64,
        })
        .to_string()],
    );
    let data_s = f.data_dir.to_string_lossy().to_string();

    // F1 & F7: Huge --width, --weeks, --days, and COLUMNS MUST NOT overflow or OOM
    let (rc_big, out_big, err_big) = f.run_bin(
        &[
            "--data-dir",
            &data_s,
            "--width",
            "5000000000000000000",
            "--weeks",
            "5000000000000000000",
            "--days",
            "999999999",
            "--by-model",
        ],
        &[("COLUMNS", "999999999999")],
    );
    assert_eq!(rc_big, 0, "F1/F7 extreme args failed: {err_big}");
    assert!(out_big.contains("ANTIGRAVITY USAGE & ACTIVITY"));
    assert!(out_big.contains("Active:"));

    // F8(2): Symlinked cache/ parent directory MUST NOT be written through
    let f_sym = StatsFixture::new("cache-dir-symlink");
    f_sym.write_transcript(
        "c1",
        &[json!({"type": "USER_INPUT", "created_at": today_iso}).to_string()],
    );
    let outside_dir = f_sym.data_dir.join("outside-target");
    fs::create_dir_all(&outside_dir).unwrap();
    symlink(&outside_dir, f_sym.data_dir.join("cache")).unwrap();
    let _ = collect_usage(&f_sym.data_dir, false, "", false, None);
    assert!(
        !outside_dir.join("usage_stats_cache.json").exists(),
        "F8(2) wrote through symlinked cache/ dir"
    );

    // F2 & F3: Real PTY test verifying arrow key `\x1b[A` does NOT quit, and SIGINT exits promptly
    // with ECHO|ICANON restored!
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let mut orig_tios: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(slave_fd, &mut orig_tios) }, 0);
    orig_tios.c_lflag |= libc::ECHO | libc::ICANON;
    assert_eq!(
        unsafe { libc::tcsetattr(slave_fd, libc::TCSANOW, &orig_tios) },
        0
    );

    let slave_in = unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) };
    let slave_out = unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) };
    let slave_err = unsafe { Stdio::from_raw_fd(libc::dup(slave_fd)) };
    let bin = env!("CARGO_BIN_EXE_agy-stats");
    let mut child = Command::new(bin)
        .args(["--data-dir", &data_s, "--width", "80", "--with-interactive"])
        .stdin(slave_in)
        .stdout(slave_out)
        .stderr(slave_err)
        .spawn()
        .unwrap();

    let mut master_file = unsafe { fs::File::from_raw_fd(master_fd) };
    let mut captured = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stage = 0u8;

    while Instant::now() < deadline {
        let mut pfd = libc::pollfd {
            fd: master_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 80) } > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut chunk = [0u8; 4096];
            let n = unsafe {
                libc::read(
                    master_fd,
                    chunk.as_mut_ptr().cast::<libc::c_void>(),
                    chunk.len(),
                )
            };
            if n > 0 {
                captured.extend_from_slice(&chunk[..n as usize]);
            }
        }
        if stage == 0 && String::from_utf8_lossy(&captured).contains("[q] quit") {
            // Send Up-Arrow escape sequence `\x1b[A` — MUST NOT quit TUI!
            let _ = master_file.write_all(b"\x1b[A");
            let _ = master_file.flush();
            thread::sleep(Duration::from_millis(120));
            assert!(
                child.try_wait().unwrap().is_none(),
                "F3: arrow key escape sequence prematurely exited TUI"
            );
            // Send SIGINT directly -> must wake self-pipe and exit promptly (well under 2s)
            if let Ok(pid) = libc::pid_t::try_from(child.id()) {
                unsafe {
                    libc::kill(pid, libc::SIGINT);
                }
            }
            stage = 1;
        }
        if let Ok(Some(st)) = child.try_wait() {
            assert!(st.success(), "F2: SIGINT exit status was non-zero: {st:?}");
            break;
        }
    }
    assert!(
        child.try_wait().unwrap().is_some(),
        "F2: SIGINT did not exit TUI promptly (possible signal-to-poll hang)"
    );

    let mut after_tios: libc::termios = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::tcgetattr(slave_fd, &mut after_tios) }, 0);
    unsafe {
        libc::close(slave_fd);
    }
    drop(master_file);
    assert_ne!(after_tios.c_lflag & libc::ECHO, 0);
    assert_ne!(after_tios.c_lflag & libc::ICANON, 0);
}

#[test]
fn test_normalize_and_aggregate_gemini_helium_variants_from_raw_cache() {
    use agy_stats::usage::{CachedFile, ModelDayCounts, ParsedDay, save_cache};
    use std::os::unix::fs::MetadataExt;

    for raw in [
        "gemini-helium",
        "gemini-helium-minimal",
        "gemini-helium-low",
        "gemini-helium-medium",
        "gemini-helium-high",
        "gemini-helium-xhigh",
    ] {
        assert_eq!(
            normalize_model_name(raw, false),
            "Gemini Helium",
            "expected Gemini Helium for {raw}"
        );
        assert_eq!(
            normalize_model_name(raw, true),
            raw,
            "exact mode must preserve {raw}"
        );
    }
    assert_ne!(
        normalize_model_name("gemini-heliumfoo", false),
        "Gemini Helium"
    );

    // True cache-hit fixture: empty transcript on disk ensures any rescan would yield zero rows.
    let f = StatsFixture::new("helium-raw-cache");
    let cid = "conv-helium-cache";
    let t_path = f
        .data_dir
        .join("brain")
        .join(cid)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    fs::create_dir_all(t_path.parent().unwrap()).unwrap();
    fs::write(&t_path, b"").unwrap();
    let st = fs::metadata(&t_path).unwrap();
    let mtime_ns = (st.mtime() as i128) * 1_000_000_000 + (st.mtime_nsec() as i128);
    let size = st.len();

    let day = today_local().to_iso();
    let mut day_models = BTreeMap::new();
    day_models.insert(
        "gemini-helium-low".to_string(),
        ModelDayCounts {
            steps: 1,
            in_tok: 10,
            cache: 2,
            out_tok: 3,
            tools: 0,
        },
    );
    day_models.insert(
        "gemini-helium-medium".to_string(),
        ModelDayCounts {
            steps: 2,
            in_tok: 20,
            cache: 4,
            out_tok: 6,
            tools: 1,
        },
    );
    let mut days = BTreeMap::new();
    days.insert(
        day.clone(),
        ParsedDay {
            messages: 1,
            models: day_models,
        },
    );
    let mut files = BTreeMap::new();
    files.insert(
        cid.to_string(),
        CachedFile {
            mtime_ns,
            size,
            days,
        },
    );
    let cache_path = f.data_dir.join("cache").join("usage_stats_cache.json");
    save_cache(&cache_path, &files);

    let merged = collect_usage(&f.data_dir, false, "", false, None);
    assert_eq!(merged.models.len(), 1);
    assert_eq!(merged.models.get("Gemini Helium"), Some(&[3, 30, 6, 9, 1]));
    let merged_day = merged.daily.get(&day).expect("expected cached day");
    assert_eq!(merged_day.models.len(), 1);
    assert_eq!(
        merged_day.models.get("Gemini Helium"),
        Some(&[3, 30, 6, 9, 1])
    );

    let exact = collect_usage(&f.data_dir, false, "", true, None);
    assert_eq!(exact.models.len(), 2);
    assert_eq!(
        exact.models.get("gemini-helium-low"),
        Some(&[1, 10, 2, 3, 0])
    );
    assert_eq!(
        exact.models.get("gemini-helium-medium"),
        Some(&[2, 20, 4, 6, 1])
    );
}
