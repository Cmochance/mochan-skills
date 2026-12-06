//! Lossless Markdown dual-scope timeline parser and serializer.

use std::collections::BTreeMap;

use crate::is_disallowed_format_char;
use crate::time_util::{format_rfc3339_utc, parse_timestamp};

const SCHEMA_MARKER: &str = "<!-- agy-context-audit:schema=1 -->";
const NEVER_STR: &str = "never";

/// Global (non-project / shared host-level) audit timestamp record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalEntry {
    /// Epoch seconds of the last completed global audit, or `None` when never audited.
    pub last_audited: Option<i64>,
    /// Epoch seconds when the timeline document was first initialized.
    pub first_seen: i64,
    /// Brief summary of the latest global audit.
    pub note: String,
}

/// Per-repository audit timestamp record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    /// Stable project identifier (workspace-relative path or repo basename).
    pub project: String,
    /// Epoch seconds of the last completed project audit, or `None` when never audited.
    pub last_audited: Option<i64>,
    /// Epoch seconds when the project was first registered.
    pub first_seen: i64,
    /// Canonical path to the main repository checkout.
    pub path: String,
    /// Brief summary of the latest project audit or registration note.
    pub note: String,
}

/// Append-only (newest-first) audit history entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Epoch seconds when `agy-audit mark` was recorded.
    pub timestamp: i64,
    /// Scope marked (`project`, `global`, or `all`).
    pub scope: String,
    /// Project identifier (or `global` when scope is `global`).
    pub target: String,
    /// Concise delta summary.
    pub note: String,
}

/// In-memory representation of `.context-audit-timeline.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    /// Configured audit interval recorded in the document header.
    pub interval_days: u64,
    /// Last modification timestamp of the document.
    pub updated_at: i64,
    /// Independent timeline entry for shared non-project/global assets.
    pub global: GlobalEntry,
    /// Sorted map of `project_id -> ProjectEntry`.
    pub projects: BTreeMap<String, ProjectEntry>,
    /// Newest-first history log.
    pub history: Vec<HistoryEntry>,
}

impl Timeline {
    /// Constructs a fresh timeline initialized with `global.last_audited = None` (`never`).
    #[must_use]
    pub fn new(now: i64, interval_days: u64) -> Self {
        Self {
            interval_days,
            updated_at: now,
            global: GlobalEntry {
                last_audited: None,
                first_seen: now,
                note: "auto-initialized".to_string(),
            },
            projects: BTreeMap::new(),
            history: Vec::new(),
        }
    }

    /// Ensures a project entry exists. If absent, inserts a new row with `last_audited = None`
    /// (`never`) and returns `true`; otherwise returns `false` without mutating `last_audited`.
    pub fn ensure_project(&mut self, project_id: &str, main_path: &str, now: i64) -> bool {
        if self.projects.contains_key(project_id) {
            return false;
        }
        self.projects.insert(
            project_id.to_string(),
            ProjectEntry {
                project: project_id.to_string(),
                last_audited: None,
                first_seen: now,
                path: main_path.to_string(),
                note: "first-seen (auto-created)".to_string(),
            },
        );
        self.updated_at = now;
        true
    }

    /// Parses a Markdown timeline file. An empty/whitespace-only string initializes a fresh
    /// [`Timeline`]; any non-empty unrecognized, malformed, or duplicate-key document fails closed
    /// with an error so hand-edited or unrelated files are never silently clobbered.
    ///
    /// # Errors
    /// Returns an error if required sections are missing, duplicate rows exist, unexpected scope
    /// identifiers appear in `## Global Scope`, or timestamps/table rows are malformed.
    pub fn parse(raw: &str, now: i64, default_interval: u64) -> Result<Self, String> {
        if raw.trim().is_empty() {
            return Ok(Self::new(now, default_interval));
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Section {
            Header,
            Global,
            Projects,
            History,
            Other,
        }

        let mut section = Section::Header;
        let mut saw_schema_marker = false;
        let mut saw_global_section = false;
        let mut saw_projects_section = false;
        let mut saw_global_table = false;
        let mut saw_projects_table = false;
        let mut saw_global_data = false;
        let mut saw_projects_data = false;
        let mut saw_history_data = false;
        let mut interval_days = default_interval;
        let mut updated_at = now;
        let mut global: Option<GlobalEntry> = None;
        let mut projects = BTreeMap::new();
        let mut history = Vec::new();

        for (idx, line) in raw.lines().enumerate() {
            let line_no = idx + 1;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == SCHEMA_MARKER {
                saw_schema_marker = true;
                continue;
            }
            if trimmed.starts_with("<!--") {
                continue;
            }
            if let Some(heading) = trimmed.strip_prefix("## ") {
                let h = heading.trim();
                section = if h.eq_ignore_ascii_case("Global Scope") {
                    saw_global_section = true;
                    Section::Global
                } else if h.eq_ignore_ascii_case("Projects") {
                    saw_projects_section = true;
                    Section::Projects
                } else if h.eq_ignore_ascii_case("History") {
                    Section::History
                } else {
                    Section::Other
                };
                continue;
            }

            match section {
                Section::Header => {
                    if let Some(val) = trimmed.strip_prefix("- `interval_days`:")
                        && let Ok(n) = val.trim().parse::<u64>()
                        && (1..=365).contains(&n)
                    {
                        interval_days = n;
                    } else if let Some(val) = trimmed.strip_prefix("- `updated_at`:")
                        && let Ok(ts) = parse_timestamp(val.trim())
                    {
                        updated_at = ts;
                    }
                }
                Section::Global => {
                    if !trimmed.starts_with('|') {
                        continue;
                    }
                    let cells = split_table_row(trimmed)
                        .ok_or_else(|| format!("malformed table row at line {line_no}"))?;
                    if is_separator_row(&cells)
                        || (!saw_global_data && is_header_row(&cells, "scope", "last_audited"))
                    {
                        saw_global_table = true;
                        continue;
                    }
                    if cells.len() != 4 {
                        return Err(format!(
                            "expected 4 columns in Global Scope row at line {line_no}, got {}",
                            cells.len()
                        ));
                    }
                    if cells[0] != "global" {
                        return Err(format!(
                            "unexpected scope {:?} in Global Scope at line {line_no} (expected \"global\")",
                            cells[0]
                        ));
                    }
                    if global.is_some() {
                        return Err(format!("duplicate `global` row at line {line_no}"));
                    }
                    saw_global_data = true;
                    global = Some(GlobalEntry {
                        last_audited: parse_optional_ts(&cells[1], line_no)?,
                        first_seen: parse_timestamp(&cells[2])
                            .map_err(|e| format!("line {line_no}: {e}"))?,
                        note: cells[3].clone(),
                    });
                }
                Section::Projects => {
                    if !trimmed.starts_with('|') {
                        continue;
                    }
                    let cells = split_table_row(trimmed)
                        .ok_or_else(|| format!("malformed table row at line {line_no}"))?;
                    if is_separator_row(&cells)
                        || (!saw_projects_data && is_header_row(&cells, "project", "last_audited"))
                    {
                        saw_projects_table = true;
                        continue;
                    }
                    if cells.len() != 5 {
                        return Err(format!(
                            "expected 5 columns in Projects row at line {line_no}, got {}",
                            cells.len()
                        ));
                    }
                    let id = cells[0].clone();
                    if id.is_empty() {
                        return Err(format!("empty project id at line {line_no}"));
                    }
                    if projects.contains_key(&id) {
                        return Err(format!("duplicate project row {id:?} at line {line_no}"));
                    }
                    saw_projects_data = true;
                    projects.insert(
                        id.clone(),
                        ProjectEntry {
                            project: id,
                            last_audited: parse_optional_ts(&cells[1], line_no)?,
                            first_seen: parse_timestamp(&cells[2])
                                .map_err(|e| format!("line {line_no}: {e}"))?,
                            path: cells[3].clone(),
                            note: cells[4].clone(),
                        },
                    );
                }
                Section::History => {
                    if !trimmed.starts_with('|') {
                        continue;
                    }
                    let cells = split_table_row(trimmed)
                        .ok_or_else(|| format!("malformed table row at line {line_no}"))?;
                    if is_separator_row(&cells)
                        || (!saw_history_data && is_header_row(&cells, "timestamp", "scope"))
                    {
                        continue;
                    }
                    if cells.len() != 4 {
                        return Err(format!(
                            "expected 4 columns in History row at line {line_no}, got {}",
                            cells.len()
                        ));
                    }
                    saw_history_data = true;
                    history.push(HistoryEntry {
                        timestamp: parse_timestamp(&cells[0])
                            .map_err(|e| format!("line {line_no}: {e}"))?,
                        scope: cells[1].clone(),
                        target: cells[2].clone(),
                        note: cells[3].clone(),
                    });
                }
                Section::Other => {}
            }
        }

        let has_structure = saw_schema_marker || (saw_global_table && saw_projects_table);
        if !saw_global_section || !saw_projects_section || !has_structure {
            return Err(
                "unrecognized timeline markdown (missing `## Global Scope` / `## Projects` tables or schema marker)"
                    .to_string(),
            );
        }

        let global = global.unwrap_or(GlobalEntry {
            last_audited: None,
            first_seen: now,
            note: "auto-initialized".to_string(),
        });

        Ok(Self {
            interval_days,
            updated_at,
            global,
            projects,
            history,
        })
    }

    /// Serializes the timeline into canonical Markdown with escaped table cells.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::with_capacity(512 + self.projects.len() * 120);
        out.push_str("# Context Audit Timeline\n\n");
        out.push_str(SCHEMA_MARKER);
        out.push_str("\n\n");
        out.push_str(&format!("- `interval_days`: {}\n", self.interval_days));
        out.push_str(&format!(
            "- `updated_at`: {}\n\n",
            format_rfc3339_utc(self.updated_at)
        ));

        out.push_str("## Global Scope\n\n");
        out.push_str("| scope | last_audited | first_seen | note |\n");
        out.push_str("| :--- | :--- | :--- | :--- |\n");
        out.push_str(&format!(
            "| global | {} | {} | {} |\n\n",
            format_optional_ts(self.global.last_audited),
            format_rfc3339_utc(self.global.first_seen),
            escape_cell(&self.global.note)
        ));

        out.push_str("## Projects\n\n");
        out.push_str("| project | last_audited | first_seen | path | note |\n");
        out.push_str("| :--- | :--- | :--- | :--- | :--- |\n");
        for entry in self.projects.values() {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                escape_cell(&entry.project),
                format_optional_ts(entry.last_audited),
                format_rfc3339_utc(entry.first_seen),
                escape_cell(&entry.path),
                escape_cell(&entry.note)
            ));
        }

        out.push_str("\n## History\n\n");
        out.push_str("| timestamp | scope | target | note |\n");
        out.push_str("| :--- | :--- | :--- | :--- |\n");
        for item in &self.history {
            out.push_str(&format!(
                "| {} | {} | {} | {} |\n",
                format_rfc3339_utc(item.timestamp),
                escape_cell(&item.scope),
                escape_cell(&item.target),
                escape_cell(&item.note)
            ));
        }

        out
    }

    /// Prepends a history entry and trims the list to `max_history`.
    pub fn push_history(&mut self, entry: HistoryEntry, max_history: usize) {
        self.history.insert(0, entry);
        if self.history.len() > max_history {
            self.history.truncate(max_history);
        }
    }

    /// Renders the timeline, trimming oldest `## History` rows if needed to stay within
    /// `max_bytes`. Returns `Err` if the document still exceeds `max_bytes` with empty history.
    ///
    /// # Errors
    /// Returns an error if the rendered timeline without history exceeds `max_bytes`.
    pub fn render_bounded(&mut self, max_bytes: u64) -> Result<String, String> {
        loop {
            let rendered = self.render();
            if rendered.len() as u64 <= max_bytes {
                return Ok(rendered);
            }
            if self.history.is_empty() {
                return Err(format!(
                    "timeline document ({} bytes) exceeds {} byte limit even with empty history",
                    rendered.len(),
                    max_bytes
                ));
            }
            self.history.pop();
        }
    }
}

fn format_optional_ts(ts: Option<i64>) -> String {
    ts.map_or_else(|| NEVER_STR.to_string(), format_rfc3339_utc)
}

fn parse_optional_ts(raw: &str, line_no: usize) -> Result<Option<i64>, String> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case(NEVER_STR) || s == "-" || s.is_empty() {
        return Ok(None);
    }
    parse_timestamp(s)
        .map(Some)
        .map_err(|e| format!("line {line_no}: {e}"))
}

fn is_header_row(cells: &[String], col0: &str, col1: &str) -> bool {
    cells.len() >= 2 && cells[0].eq_ignore_ascii_case(col0) && cells[1].eq_ignore_ascii_case(col1)
}

fn is_separator_row(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|c| !c.is_empty() && c.bytes().all(|b| matches!(b, b'-' | b':' | b' ')))
}

/// Escapes `\` and `|` and strips control/bidi format characters for safe Markdown table cells.
#[must_use]
pub fn escape_cell(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            '\r' | '\n' | '\t' => out.push(' '),
            c if c.is_control() || is_disallowed_format_char(c) => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

fn split_table_row(line: &str) -> Option<Vec<String>> {
    let rest = line.strip_prefix('|')?;
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    let mut closed = false;

    for ch in rest.chars() {
        if escaped {
            match ch {
                '\\' | '|' => cur.push(ch),
                other => {
                    cur.push('\\');
                    cur.push(other);
                }
            }
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '|' => {
                cells.push(cur.trim().to_string());
                cur.clear();
                closed = true;
            }
            other => {
                cur.push(other);
                closed = false;
            }
        }
    }

    if escaped || !closed || !cur.trim().is_empty() {
        return None;
    }
    Some(cells)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_escaped_pipes_backslashes_and_project_named_project() {
        let now = 1_796_539_200;
        let mut tl = Timeline::new(now, 7);
        tl.global.last_audited = Some(now - 86_400);
        tl.global.note = "MCP 4->0 | note\\end\\".to_string();
        // Regression for COR-2: repo literally named `project` must not be skipped as a header.
        tl.ensure_project("project", "/tmp/project", now);
        tl.projects.get_mut("project").expect("row").last_audited = Some(now);
        tl.ensure_project("Project", "/tmp/Project", now);
        tl.push_history(
            HistoryEntry {
                timestamp: now,
                scope: "global".to_string(),
                target: "global".to_string(),
                note: "line1\nline2 | a\\b".to_string(),
            },
            200,
        );

        let rendered = tl.render();
        let parsed = Timeline::parse(&rendered, now + 10, 7).expect("parse round-trip");
        assert_eq!(parsed.global.last_audited, Some(now - 86_400));
        assert_eq!(parsed.global.note, "MCP 4->0 | note\\end\\");
        assert_eq!(parsed.projects["project"].last_audited, Some(now));
        assert_eq!(parsed.projects["Project"].last_audited, None);
        assert_eq!(parsed.history[0].note, "line1 line2 | a\\b");
    }

    #[test]
    fn rejects_duplicates_unexpected_global_scope_and_unrecognized_markdown() {
        assert!(Timeline::parse("# Random README\n\nHello world.\n", 100, 7).is_err());
        assert!(
            Timeline::parse(
                "## Global Scope\n\nNotes.\n\n## Projects\n\nMore notes.\n",
                100,
                7
            )
            .is_err()
        );

        let dup_proj = "\
## Global Scope
| scope | last_audited | first_seen | note |
| :--- | :--- | :--- | :--- |
| global | never | 2026-12-01T00:00:00Z | ok |

## Projects
| project | last_audited | first_seen | path | note |
| :--- | :--- | :--- | :--- | :--- |
| alpha | 2026-12-01 | 2026-12-01 | /a | one |
| alpha | 2026-12-02 | 2026-12-01 | /a | two |
";
        assert!(Timeline::parse(dup_proj, 100, 7).is_err());

        let bad_global = "\
## Global Scope
| scope | last_audited | first_seen | note |
| :--- | :--- | :--- | :--- |
| Global | 2026-12-05 | 2026-12-01 | done |

## Projects
| project | last_audited | first_seen | path | note |
| :--- | :--- | :--- | :--- | :--- |
";
        assert!(Timeline::parse(bad_global, 100, 7).is_err());
    }
}
