use std::collections::HashSet;

use rusqlite::{Connection, params};

use crate::model::{ArchiveError, SearchHit, SearchQuery};

use super::schema::{
    SEARCH_CHUNKS_FTS_SQL, SEARCH_CHUNKS_SUBSTR_SQL, SEARCH_SESSIONS_FTS_SQL,
    SEARCH_SESSIONS_SUBSTR_SQL, row_to_chunk_hit, row_to_meta_hit,
};
use super::tokenize::build_fts_match_expr;

fn workspace_matches(workspace: &str, needle_lower: Option<&str>) -> bool {
    needle_lower.is_none_or(|needle| workspace.to_lowercase().contains(needle))
}

fn merge_and_rank_hits(mut hits: Vec<SearchHit>, limit: usize) -> Vec<SearchHit> {
    hits.sort_by(|a, b| {
        a.score
            .total_cmp(&b.score)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
            .then_with(|| a.session_id.cmp(&b.session_id))
            .then_with(|| a.chunk_seq.cmp(&b.chunk_seq))
    });
    let mut seen = HashSet::with_capacity(hits.len());
    let mut deduped = Vec::with_capacity(hits.len().min(limit));
    for h in hits {
        if seen.insert((h.session_id.clone(), h.chunk_seq)) {
            deduped.push(h);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    deduped
}

#[allow(clippy::too_many_arguments)]
fn search_fts_channels(
    conn: &Connection,
    fts_expr: &str,
    q_trim: &str,
    query: &SearchQuery,
    source_filter: Option<&str>,
    workspace_lower: Option<&str>,
    include_meta: bool,
    include_chunks: bool,
    limit: usize,
) -> Result<Vec<SearchHit>, ArchiveError> {
    let mut hits = Vec::new();
    if include_meta {
        let mut stmt = conn.prepare(SEARCH_SESSIONS_FTS_SQL)?;
        let mut rows = stmt.query(params![
            fts_expr,
            query.provider,
            source_filter,
            query.since_ms,
        ])?;
        let mut count = 0usize;
        while let Some(r) = rows.next()? {
            let ws: String = r.get(5)?;
            if !workspace_matches(&ws, workspace_lower) {
                continue;
            }
            let score: f64 = r.get(7)?;
            hits.push(row_to_meta_hit(r, score, 8, 9, q_trim)?);
            count += 1;
            if count >= limit {
                break;
            }
        }
    }
    if include_chunks {
        let mut stmt = conn.prepare(SEARCH_CHUNKS_FTS_SQL)?;
        let mut rows = stmt.query(params![
            fts_expr,
            query.provider,
            source_filter,
            query.kind,
            query.since_ms,
        ])?;
        let mut count = 0usize;
        while let Some(r) = rows.next()? {
            let ws: String = r.get(5)?;
            if !workspace_matches(&ws, workspace_lower) {
                continue;
            }
            let score: f64 = r.get(10)?;
            let text: String = r.get(11)?;
            hits.push(row_to_chunk_hit(r, score, &text, 12, 13, q_trim)?);
            count += 1;
            if count >= limit {
                break;
            }
        }
    }
    Ok(hits)
}

#[allow(clippy::too_many_arguments)]
fn search_substr_channels(
    conn: &Connection,
    q_trim: &str,
    query: &SearchQuery,
    source_filter: Option<&str>,
    workspace_lower: Option<&str>,
    include_meta: bool,
    include_chunks: bool,
    limit: usize,
) -> Result<Vec<SearchHit>, ArchiveError> {
    let needle_lower = q_trim.to_lowercase();
    let mut hits = Vec::new();
    if include_meta {
        let mut stmt = conn.prepare(SEARCH_SESSIONS_SUBSTR_SQL)?;
        let mut rows = stmt.query(params![query.provider, source_filter, query.since_ms])?;
        let mut count = 0usize;
        while let Some(r) = rows.next()? {
            let title: String = r.get(4)?;
            let ws: String = r.get(5)?;
            if !workspace_matches(&ws, workspace_lower) {
                continue;
            }
            if !title.to_lowercase().contains(&needle_lower)
                && !ws.to_lowercase().contains(&needle_lower)
            {
                continue;
            }
            hits.push(row_to_meta_hit(r, 0.0, 7, 8, q_trim)?);
            count += 1;
            if count >= limit {
                break;
            }
        }
    }
    if include_chunks {
        let mut stmt = conn.prepare(SEARCH_CHUNKS_SUBSTR_SQL)?;
        let mut rows = stmt.query(params![
            query.provider,
            source_filter,
            query.kind,
            query.since_ms,
        ])?;
        let mut count = 0usize;
        while let Some(r) = rows.next()? {
            let ws: String = r.get(5)?;
            if !workspace_matches(&ws, workspace_lower) {
                continue;
            }
            let text: String = r.get(10)?;
            if !text.to_lowercase().contains(&needle_lower) {
                continue;
            }
            hits.push(row_to_chunk_hit(r, 0.0, &text, 11, 12, q_trim)?);
            count += 1;
            if count >= limit {
                break;
            }
        }
    }
    Ok(hits)
}

pub(super) fn execute_search(
    conn: &Connection,
    query: &SearchQuery,
) -> Result<Vec<SearchHit>, ArchiveError> {
    let limit = if query.limit == 0 {
        20
    } else {
        query.limit.min(500)
    };
    let q_trim = query.query.trim();
    if q_trim.is_empty() {
        return Err(ArchiveError::InvalidArgs(
            "search query cannot be empty".to_string(),
        ));
    }
    let source_filter = query.source.map(|s| s.as_str().to_string());
    let workspace_lower = query.workspace.as_deref().map(str::to_lowercase);
    let include_meta = query.kind.is_none() || query.kind.as_deref() == Some("meta");
    let include_chunks = query.kind.as_deref() != Some("meta");

    let mut hits = Vec::new();
    if !query.substring
        && let Some(fts_expr) = build_fts_match_expr(q_trim)
    {
        hits = search_fts_channels(
            conn,
            &fts_expr,
            q_trim,
            query,
            source_filter.as_deref(),
            workspace_lower.as_deref(),
            include_meta,
            include_chunks,
            limit,
        )?;
    }

    if query.substring || hits.is_empty() {
        hits = search_substr_channels(
            conn,
            q_trim,
            query,
            source_filter.as_deref(),
            workspace_lower.as_deref(),
            include_meta,
            include_chunks,
            limit,
        )?;
    }
    Ok(merge_and_rank_hits(hits, limit))
}
