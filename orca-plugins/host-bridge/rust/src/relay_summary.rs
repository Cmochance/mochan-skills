//! Staging -> Cloud `O_NOFOLLOW` overlay summary extractors and `pr-ledger.md` parser.

use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use crate::relay_focus::is_valid_uuid;
use crate::relay_redact::{redact_text, sanitize_single_line};

const MAX_MD_BYTES: usize = 65_536;
const MAX_BULLET_CHARS: usize = 160;
const MAX_BULLETS: usize = 6;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerInfo {
    pub project: String,
    pub issue: String,
    pub branch: Option<String>,
    pub root_session_id: Option<String>,
    pub stage1_bullets: Vec<String>,
    pub stage2_bullets: Vec<String>,
    pub role_sessions: Vec<(String, String, String)>,
    pub created_at_ms: Option<u64>,
    pub updated_at_ms: u64,
    pub from_cloud: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleStepShipperReport {
    pub status_code: String,
    pub bullets: Vec<String>,
}

pub fn read_regular_utf8_nofollow(path: &Path, max_bytes: usize) -> Option<(String, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0);
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = opts.open(path).ok()?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok().map(|s| (s, mtime_ms))
}

/// Per-file overlay read: tries `staging_root/<project>/<issue>/<file>` first,
/// falling back to `cloud_root/<project>/<issue>/<file>` seamlessly on `ENOENT`.
pub fn read_overlay_file(
    staging_root: &Path,
    cloud_root: &Path,
    project: &str,
    issue: &str,
    filename: &str,
) -> Option<(String, u64, bool)> {
    if project.is_empty() || issue.is_empty() || filename.contains('/') || filename.contains("..") {
        return None;
    }
    let stg = staging_root.join(project).join(issue).join(filename);
    if let Some((text, ts)) = read_regular_utf8_nofollow(&stg, MAX_MD_BYTES) {
        return Some((text, ts, false));
    }
    let cld = cloud_root.join(project).join(issue).join(filename);
    read_regular_utf8_nofollow(&cld, MAX_MD_BYTES).map(|(text, ts)| (text, ts, true))
}

fn clean_bullet(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() || t.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) {
        return String::new();
    }
    let stripped = t
        .strip_prefix("- ")
        .or_else(|| t.strip_prefix("* "))
        .or_else(|| t.strip_prefix("• "))
        .unwrap_or(t)
        .replace("**", "")
        .replace('`', "");
    sanitize_single_line(&stripped, MAX_BULLET_CHARS)
}

fn extract_section_bullets(md: &str, heading_prefix: &str, limit: usize) -> Vec<String> {
    let redacted = redact_text(md);
    let mut in_section = false;
    let mut out = Vec::new();
    for line in redacted.lines() {
        let t = line.trim();
        if t.starts_with("## ") {
            if t.starts_with(heading_prefix) {
                in_section = true;
                continue;
            }
            if in_section {
                break;
            }
        }
        if !in_section || t.is_empty() || t.starts_with("```") {
            continue;
        }
        let item = clean_bullet(t);
        if !item.is_empty() && item != "待填" {
            out.push(item);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn parse_backtick_value(line: &str) -> Option<String> {
    let start = line.find('`')?;
    let rest = &line[start + 1..];
    let end = rest.find('`')?;
    let val = rest[..end].trim();
    (!val.is_empty()).then(|| val.to_string())
}

pub fn parse_pr_ledger(
    project: &str,
    issue: &str,
    md: &str,
    mtime_ms: u64,
    from_cloud: bool,
) -> LedgerInfo {
    let redacted = redact_text(md);
    let mut info = LedgerInfo {
        project: project.to_string(),
        issue: issue.to_string(),
        updated_at_ms: mtime_ms,
        created_at_ms: Some(mtime_ms),
        from_cloud,
        ..Default::default()
    };

    for line in redacted.lines() {
        let t = line.trim();
        if t.starts_with("# ")
            && let Some(l) = t.find('（')
            && let Some(r) = t[l + '（'.len_utf8()..].find('）')
        {
            let br = t[l + '（'.len_utf8()..l + '（'.len_utf8() + r].trim();
            if !br.is_empty() {
                info.branch = Some(sanitize_single_line(br, 96));
            }
        }
        if (t.contains("发起主会话") || t.contains("orca_session_id"))
            && let Some(val) = parse_backtick_value(t)
        {
            let raw = val.strip_prefix("orca_session_id:").unwrap_or(&val);
            if is_valid_uuid(raw) {
                info.root_session_id = Some(raw.to_ascii_lowercase());
            }
        }
        if t.starts_with("| `") {
            let cols: Vec<&str> = t.split('|').map(str::trim).collect();
            if cols.len() >= 5 {
                let role = cols[1].trim_matches('`').trim();
                let sid_raw = cols[2].trim_matches('`').trim();
                let status = cols[4].trim_matches('`').trim();
                if !role.is_empty() && is_valid_uuid(sid_raw) {
                    info.role_sessions.push((
                        role.to_string(),
                        sid_raw.to_ascii_lowercase(),
                        sanitize_single_line(status, MAX_BULLET_CHARS),
                    ));
                }
            }
        }
    }
    info.stage1_bullets = extract_section_bullets(&redacted, "## 阶段 1", 4);
    info.stage2_bullets = extract_section_bullets(&redacted, "## 阶段 2", 4);
    info
}

fn scan_ledgers_under(root: &Path, from_cloud: bool, out: &mut Vec<LedgerInfo>) {
    let Ok(rm) = fs::symlink_metadata(root) else {
        return;
    };
    if rm.file_type().is_symlink() || !rm.is_dir() {
        return;
    }
    let Ok(projects) = fs::read_dir(root) else {
        return;
    };
    for proj_ent in projects.flatten() {
        let ppath = proj_ent.path();
        let Ok(pm) = fs::symlink_metadata(&ppath) else {
            continue;
        };
        if pm.file_type().is_symlink() || !pm.is_dir() {
            continue;
        }
        let Some(proj_name) = ppath.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if proj_name.starts_with('.') {
            continue;
        }
        let Ok(issues) = fs::read_dir(&ppath) else {
            continue;
        };
        for iss_ent in issues.flatten() {
            let ipath = iss_ent.path();
            let Ok(im) = fs::symlink_metadata(&ipath) else {
                continue;
            };
            if im.file_type().is_symlink() || !im.is_dir() {
                continue;
            }
            let Some(iss_name) = ipath.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let ledger_path = ipath.join(format!("{iss_name}-pr-ledger.md"));
            if let Some((md, mtime)) = read_regular_utf8_nofollow(&ledger_path, MAX_MD_BYTES) {
                out.push(parse_pr_ledger(
                    proj_name,
                    &iss_name.to_ascii_uppercase(),
                    &md,
                    mtime,
                    from_cloud,
                ));
            }
        }
    }
}

pub fn discover_ledgers(staging_root: &Path, cloud_root: &Path) -> Vec<LedgerInfo> {
    let mut out = Vec::new();
    scan_ledgers_under(staging_root, false, &mut out);
    scan_ledgers_under(cloud_root, true, &mut out);
    out
}

pub fn read_single_step_shipper_report(
    orca_bots_dir: &Path,
    issue: &str,
) -> Option<SingleStepShipperReport> {
    let dir = orca_bots_dir.join("shipper").join("reports");
    let meta = fs::symlink_metadata(&dir).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let prefix = format!("{}-", issue.to_ascii_uppercase());
    let mut candidates: Vec<(u64, String)> = Vec::new();
    for ent in fs::read_dir(&dir).ok()?.flatten() {
        let p = ent.path();
        let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.to_ascii_uppercase().starts_with(&prefix) || !fname.ends_with(".md") {
            continue;
        }
        if let Some((md, ts)) = read_regular_utf8_nofollow(&p, MAX_MD_BYTES) {
            candidates.push((ts, md));
        }
    }
    candidates.sort_by_key(|(ts, _)| *ts);
    let (_, md) = candidates.pop()?;
    let redacted = redact_text(&md);
    let mut lines = redacted.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let status_code = first
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .to_ascii_uppercase();
    let mut bullets = Vec::new();
    for l in lines.take(MAX_BULLETS) {
        let b = clean_bullet(l);
        if !b.is_empty() {
            bullets.push(b);
        }
    }
    Some(SingleStepShipperReport {
        status_code,
        bullets,
    })
}

pub fn extract_role_summary(
    staging_root: &Path,
    cloud_root: &Path,
    orca_bots_dir: &Path,
    project: &str,
    issue: &str,
    role: &str,
    round: u32,
) -> Vec<String> {
    let r = round.max(1);
    let read = |fname: &str| read_overlay_file(staging_root, cloud_root, project, issue, fname);
    match role {
        "architect" => {
            if let Some((md, _, _)) = read(&format!("{issue}-research.md"))
                .or_else(|| read(&format!("handoff-architect-r{r}.md")))
            {
                let b = extract_section_bullets(&md, "## 〇", MAX_BULLETS);
                if !b.is_empty() {
                    return b;
                }
            }
            Vec::new()
        }
        "plan-verifier" => {
            let md_opt = read(&format!("plan-verify-r{r}.md"))
                .or_else(|| read(&format!("fix-verify-r{r}.md")))
                .or_else(|| read("plan-verify-r1.md"));
            let Some((md, _, _)) = md_opt else {
                return Vec::new();
            };
            let redacted = redact_text(&md);
            let mut out = Vec::new();
            if let Some(first) = redacted.lines().map(str::trim).find(|l| !l.is_empty()) {
                out.push(clean_bullet(first));
            }
            for line in redacted.lines().map(str::trim) {
                if line.starts_with("### ") {
                    out.push(clean_bullet(line.trim_start_matches("### ")));
                    if out.len() >= MAX_BULLETS {
                        break;
                    }
                }
            }
            out
        }
        "alyse" => {
            if let Some((md, _, _)) =
                read(&format!("alyse-note-r{r}.md")).or_else(|| read("alyse-note-r1.md"))
            {
                return redact_text(&md)
                    .lines()
                    .map(clean_bullet)
                    .filter(|s| !s.is_empty())
                    .take(MAX_BULLETS)
                    .collect();
            }
            if let Some((md, _, _)) = read(&format!("{issue}-plan.md"))
                .or_else(|| read(&format!("{issue}-plan-final.md")))
            {
                return extract_section_bullets(&md, "### 审校修订留痕", MAX_BULLETS);
            }
            Vec::new()
        }
        "developer" => {
            let Some((md, _, _)) = read(&format!("dev-r{r}.md")).or_else(|| read("dev-r1.md"))
            else {
                return Vec::new();
            };
            let redacted = redact_text(&md);
            let mut out = Vec::new();
            for line in redacted.lines().map(str::trim) {
                if line.contains("HEAD=")
                    || line.contains("Local Checks")
                    || line.contains("Target Acceptance")
                {
                    let b = clean_bullet(line);
                    if !b.is_empty() && !out.contains(&b) {
                        out.push(b);
                    }
                }
            }
            for b in extract_section_bullets(&redacted, "## 完成项", 3) {
                if out.len() >= MAX_BULLETS {
                    break;
                }
                if !out.contains(&b) {
                    out.push(b);
                }
            }
            out.truncate(MAX_BULLETS);
            out
        }
        "reviewer" => {
            let Some((md, _, _)) =
                read(&format!("review-r{r}.md")).or_else(|| read("review-r1.md"))
            else {
                return Vec::new();
            };
            let redacted = redact_text(&md);
            let mut out = Vec::new();
            for line in redacted.lines().map(str::trim) {
                if line.starts_with("# ")
                    || line.starts_with("- **结论汇总**")
                    || line.starts_with("### F")
                {
                    let b = clean_bullet(line.trim_start_matches('#').trim());
                    if !b.is_empty() {
                        out.push(b);
                        if out.len() >= MAX_BULLETS {
                            break;
                        }
                    }
                }
            }
            out
        }
        "shipper" => read_single_step_shipper_report(orca_bots_dir, issue)
            .map(|r| r.bullets)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}
