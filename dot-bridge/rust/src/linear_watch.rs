//! Linear issue/comment watch, marker attribution, `linear-idx` doc verification, and archive diffing.

use std::fs;
use std::time::Duration;

use serde_json::Value;

use crate::config::BridgeConfig;
use crate::prompt::{contains_token_boundary, has_exact_task_id, has_status_marker};
pub use crate::prompt::{extract_doc_slug_ids, is_valid_slug_id};
use crate::scanner::{MAX_DOC_BYTES, ensure_real_dir_chain, read_regular_file_bounded};
pub use crate::scanner::{snapshot_archive_dir, verify_archive_matches_mounted_doc};
use crate::state::TaskRecord;
use crate::{BridgeError, ExternalRunner, run_json_cmd};

const EXT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct LinearComment {
    pub id: String,
    pub body: String,
    pub body_truncated: bool,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct LinearIssueSnapshot {
    pub workspace_id: String,
    pub issue_uuid: String,
    pub issue_identifier: String,
    pub issue_url: String,
    pub comments: Vec<LinearComment>,
}

#[derive(Debug, Clone)]
pub struct MountedDocInfo {
    pub id: String,
    pub slug_id: String,
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributionOutcome {
    Pending,
    Blocked {
        comment_id: Option<String>,
        doc_slug_id: Option<String>,
        reason: String,
    },
    Completed {
        comment_id: String,
        doc_slug_id: String,
    },
}

pub fn fetch_issue_snapshot(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    issue_ref: &str,
    workspace_id: &str,
    is_baseline: bool,
) -> Result<LinearIssueSnapshot, BridgeError> {
    let args: Vec<String> = [
        "linear",
        "issue",
        issue_ref,
        "--workspace",
        workspace_id,
        "--comments",
        "--attachments",
        "--json",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let (code, exit) = if is_baseline {
        ("LINEAR_BASELINE_INCOMPLETE", 2)
    } else {
        ("TRANSIENT_EXTERNAL_ERROR", 4)
    };
    let val = run_json_cmd(runner, &cfg.orca_bin, &args, None, EXT_TIMEOUT, code, exit)?;

    let partial = val
        .pointer("/result/meta/partial")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let comments_err = val
        .pointer("/result/meta/includeErrors")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("comments")));
    let has_more = val
        .pointer("/result/meta/sections/comments/hasMore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if partial || comments_err || has_more {
        return Err(BridgeError::new(
            code,
            exit,
            format!(
                "incomplete linear snapshot (partial={partial}, comments_err={comments_err}, has_more={has_more})"
            ),
        ));
    }

    let get_s = |p: &str| {
        val.pointer(p)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let (ws, uuid, ident, url) = (
        get_s("/result/meta/resolved/workspaceId"),
        get_s("/result/issue/id"),
        get_s("/result/issue/identifier"),
        get_s("/result/issue/url"),
    );
    if ws.is_empty() || uuid.is_empty() || ident.is_empty() || url.is_empty() {
        return Err(BridgeError::new(
            code,
            exit,
            "missing resolved Linear identity fields",
        ));
    }

    let comments = val
        .pointer("/result/comments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    Some(LinearComment {
                        id: c.get("id")?.as_str()?.to_string(),
                        body: c
                            .get("body")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        body_truncated: c
                            .get("bodyTruncated")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        created_at: c
                            .get("createdAt")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(LinearIssueSnapshot {
        workspace_id: ws,
        issue_uuid: uuid,
        issue_identifier: ident,
        issue_url: url,
        comments,
    })
}

pub fn resolve_target_comment(
    snapshot: &LinearIssueSnapshot,
    explicit_ref: Option<&str>,
) -> Result<(String, String), BridgeError> {
    let chosen = if let Some(raw_ref) = explicit_ref {
        let needle = raw_ref
            .rsplit_once("#comment-")
            .map(|(_, frag)| frag)
            .unwrap_or(raw_ref)
            .trim()
            .to_ascii_lowercase();
        if needle.len() < 8 {
            return Err(BridgeError::new(
                "TARGET_COMMENT_INVALID",
                2,
                "comment reference too short",
            ));
        }
        let matches: Vec<&LinearComment> = snapshot
            .comments
            .iter()
            .filter(|c| {
                let id_l = c.id.to_ascii_lowercase();
                id_l == needle || id_l.starts_with(&needle)
            })
            .collect();
        if matches.len() != 1 || matches[0].body_truncated {
            return Err(BridgeError::new(
                "TARGET_COMMENT_INVALID",
                2,
                format!("comment '{raw_ref}' missing, ambiguous, or truncated"),
            ));
        }
        matches[0]
    } else {
        snapshot
            .comments
            .iter()
            .filter(|c| !c.body_truncated)
            .max_by(|a, b| a.created_at.cmp(&b.created_at))
            .ok_or_else(|| {
                BridgeError::new(
                    "NO_PLAN_COMMENT_ON_ISSUE",
                    2,
                    "no non-truncated comment on issue",
                )
            })?
    };
    let short = &chosen.id[..chosen.id.len().min(8)];
    Ok((
        chosen.id.clone(),
        format!("{}#comment-{short}", snapshot.issue_url),
    ))
}

pub fn fetch_issue_docs(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    issue_uuid: &str,
    expected_identifier: &str,
    is_baseline: bool,
) -> Result<Vec<MountedDocInfo>, BridgeError> {
    let args = vec![
        "doc".into(),
        "list".into(),
        issue_uuid.into(),
        "--json".into(),
    ];
    let (code, exit) = if is_baseline {
        ("LINEAR_IDX_BASELINE_ERROR", 2)
    } else {
        ("TRANSIENT_EXTERNAL_ERROR", 4)
    };
    let val = run_json_cmd(
        runner,
        &cfg.linear_idx_bin,
        &args,
        None,
        EXT_TIMEOUT,
        code,
        exit,
    )?;
    let got_ident = val.get("issue").and_then(Value::as_str).unwrap_or_default();
    if got_ident != expected_identifier {
        return Err(BridgeError::new(
            "LINEAR_IDENTITY_MISMATCH",
            1,
            format!("doc list issue '{got_ident}' != '{expected_identifier}'"),
        ));
    }
    let docs = val
        .get("documents")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|d| {
                    Some(MountedDocInfo {
                        id: d.get("id")?.as_str()?.to_string(),
                        slug_id: d.get("slugId")?.as_str()?.to_string(),
                        title: d
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        url: d
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(docs)
}

pub fn evaluate_attribution(
    task_id: &str,
    new_comments: &[LinearComment],
    settled_reply: Option<&str>,
) -> AttributionOutcome {
    if let Some(reply) = settled_reply
        && has_exact_task_id(reply, task_id)
        && has_status_marker(reply, "blocked")
    {
        let matched = new_comments
            .iter()
            .find(|c| !c.body_truncated && has_exact_task_id(&c.body, task_id));
        let slug = matched
            .and_then(|c| extract_doc_slug_ids(&c.body).into_iter().next())
            .or_else(|| extract_doc_slug_ids(reply).into_iter().next());
        return AttributionOutcome::Blocked {
            comment_id: matched.map(|c| c.id.clone()),
            doc_slug_id: slug,
            reason: reply.chars().take(400).collect(),
        };
    }
    for c in new_comments {
        if !c.body_truncated
            && has_exact_task_id(&c.body, task_id)
            && has_status_marker(&c.body, "blocked")
        {
            return AttributionOutcome::Blocked {
                comment_id: Some(c.id.clone()),
                doc_slug_id: extract_doc_slug_ids(&c.body).into_iter().next(),
                reason: c.body.chars().take(400).collect(),
            };
        }
    }

    let Some(reply) = settled_reply else {
        return AttributionOutcome::Pending;
    };
    if !has_exact_task_id(reply, task_id)
        || !has_status_marker(reply, "completed")
        || has_status_marker(reply, "blocked")
    {
        return AttributionOutcome::Pending;
    }
    for c in new_comments {
        if c.body_truncated
            || !has_exact_task_id(&c.body, task_id)
            || !has_status_marker(&c.body, "completed")
            || has_status_marker(&c.body, "blocked")
        {
            continue;
        }
        for slug in extract_doc_slug_ids(&c.body) {
            if contains_token_boundary(reply, &slug) {
                return AttributionOutcome::Completed {
                    comment_id: c.id.clone(),
                    doc_slug_id: slug,
                };
            }
        }
    }
    AttributionOutcome::Pending
}

pub fn fetch_and_verify_mounted_doc(
    runner: &dyn ExternalRunner,
    cfg: &BridgeConfig,
    record: &TaskRecord,
    docs: &[MountedDocInfo],
    slug_id: &str,
) -> Result<(String, String), BridgeError> {
    if !is_valid_slug_id(slug_id) {
        return Err(BridgeError::new(
            "MOUNTED_DOC_INVALID",
            1,
            format!("invalid slugId '{slug_id}'"),
        ));
    }
    if record.baseline_doc_slug_ids.iter().any(|s| s == slug_id) {
        return Err(BridgeError::new(
            "MOUNTED_DOC_NOT_NEW",
            1,
            "slugId already in baseline",
        ));
    }
    let Some(doc_entry) = docs.iter().find(|d| d.slug_id == slug_id) else {
        return Err(BridgeError::new(
            "MOUNTED_DOC_PENDING",
            4,
            "slugId not yet in doc list",
        ));
    };
    if record.baseline_doc_uuids.iter().any(|u| u == &doc_entry.id) {
        return Err(BridgeError::new(
            "MOUNTED_DOC_NOT_NEW",
            1,
            "document UUID in baseline",
        ));
    }

    let docs_dir = cfg
        .state_dir
        .join("tasks")
        .join(&record.task_id)
        .join("docs");
    ensure_real_dir_chain(&cfg.state_dir, &docs_dir)?;
    let cache_file = docs_dir.join(format!("{slug_id}.md"));
    if fs::symlink_metadata(&cache_file).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(BridgeError::new(
            "SYMLINK_REJECTED",
            1,
            "cache file is a symlink",
        ));
    }

    let args = vec![
        "doc".into(),
        "get".into(),
        slug_id.into(),
        "--json".into(),
        "--out".into(),
        cache_file.to_string_lossy().into_owned(),
    ];
    let receipt = run_json_cmd(
        runner,
        &cfg.linear_idx_bin,
        &args,
        None,
        EXT_TIMEOUT,
        "TRANSIENT_EXTERNAL_ERROR",
        4,
    )?;
    let rec_id = receipt
        .pointer("/document/id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let rec_slug = receipt
        .pointer("/document/slugId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let rec_issue = receipt
        .pointer("/document/issue/identifier")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let rec_bytes = receipt
        .get("bytes")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX);
    let rec_out = receipt
        .get("outPath")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if rec_bytes > MAX_DOC_BYTES {
        return Err(BridgeError::new(
            "MOUNTED_DOC_TOO_LARGE",
            1,
            format!("bytes {rec_bytes} > {MAX_DOC_BYTES}"),
        ));
    }
    if rec_id != doc_entry.id || rec_slug != slug_id || rec_issue != record.issue_identifier {
        return Err(BridgeError::new(
            "MOUNTED_DOC_RECEIPT_MISMATCH",
            1,
            "doc receipt identity mismatch",
        ));
    }
    let canon_exp = fs::canonicalize(&cache_file).map_err(|e| {
        BridgeError::new(
            "MOUNTED_DOC_RECEIPT_MISMATCH",
            1,
            format!("cache missing: {e}"),
        )
    })?;
    let canon_rec = fs::canonicalize(rec_out).map_err(|e| {
        BridgeError::new(
            "MOUNTED_DOC_RECEIPT_MISMATCH",
            1,
            format!("bad outPath: {e}"),
        )
    })?;
    if canon_exp != canon_rec {
        return Err(BridgeError::new(
            "MOUNTED_DOC_RECEIPT_MISMATCH",
            1,
            "receipt outPath mismatch",
        ));
    }
    let meta = fs::symlink_metadata(&cache_file).map_err(|e| {
        BridgeError::new(
            "MOUNTED_DOC_RECEIPT_MISMATCH",
            1,
            format!("stat failed: {e}"),
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(BridgeError::new(
            "SYMLINK_REJECTED",
            1,
            "cache file is not a regular file",
        ));
    }
    if meta.len() != rec_bytes {
        return Err(BridgeError::new(
            "MOUNTED_DOC_RECEIPT_MISMATCH",
            1,
            "file size != receipt bytes",
        ));
    }
    let body = read_regular_file_bounded(&cache_file, MAX_DOC_BYTES)?;
    Ok((doc_entry.id.clone(), body))
}
