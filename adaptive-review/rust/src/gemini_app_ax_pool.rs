//! Sidebar `-1/-2/-3` numbered pool + legacy un-suffixed scanner for `Gemini.app` AX snapshots.

use serde_json::Value;

use super::{
    SidebarThreadMatch, extract_tree_text, is_sidebar_root, parse_ax_lines, parse_disabled_set,
    parse_sidebar_row_label, strip_role_prefix,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolRowLookup {
    NotFound,
    FoundEnabled(SidebarThreadMatch),
    FoundDisabled(SidebarThreadMatch),
    Ambiguous(Vec<u64>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarPoolScan {
    pub numbered: [(String, PoolRowLookup); 3],
    pub legacy_unsuffixed: (String, PoolRowLookup),
}

impl SidebarPoolScan {
    /// Return `true` when at least one numbered slot (`-1`, `-2`, or `-3`) exists in the
    /// Sidebar `All` section in any state (enabled, disabled, or ambiguous).
    pub fn has_any_numbered_slot(&self) -> bool {
        self.numbered
            .iter()
            .any(|(_, lookup)| !matches!(lookup, PoolRowLookup::NotFound))
    }

    /// Look up a specific slot name (numbered or legacy un-suffixed) case-insensitively.
    pub fn lookup_slot(&self, slot_name: &str) -> Option<&PoolRowLookup> {
        let want = slot_name.trim();
        for (name, lookup) in &self.numbered {
            if name.eq_ignore_ascii_case(want) {
                return Some(lookup);
            }
        }
        if self.legacy_unsuffixed.0.eq_ignore_ascii_case(want) {
            return Some(&self.legacy_unsuffixed.1);
        }
        None
    }
}

fn classify_matches(mut rows: Vec<(SidebarThreadMatch, bool)>) -> PoolRowLookup {
    match rows.len() {
        0 => PoolRowLookup::NotFound,
        1 => {
            let (m, disabled) = rows.remove(0);
            if disabled {
                PoolRowLookup::FoundDisabled(m)
            } else {
                PoolRowLookup::FoundEnabled(m)
            }
        }
        _ => PoolRowLookup::Ambiguous(rows.into_iter().map(|(m, _)| m.index).collect()),
    }
}

/// Scan the Sidebar `All` / `全部` section of a `Gemini.app` AX snapshot for `<project>-1`,
/// `<project>-2`, `<project>-3`, and legacy un-suffixed `<project>`.
/// Strictly skips the `Notebooks` / `笔记本` section and non-interactive roles (`text`, `heading`).
pub fn scan_sidebar_pool_in_snapshot(state_val: &Value, base_project: &str) -> SidebarPoolScan {
    let base = base_project.trim();
    let slot1 = format!("{base}-1");
    let slot2 = format!("{base}-2");
    let slot3 = format!("{base}-3");

    let disabled_set = parse_disabled_set(state_val);
    let tree = extract_tree_text(state_val);
    let lines = parse_ax_lines(tree, &disabled_set);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SidebarSection {
        Unknown,
        Notebooks,
        All,
    }

    let mut sidebar_indent: Option<usize> = None;
    let mut sidebar_section = SidebarSection::Unknown;

    let mut m1: Vec<(SidebarThreadMatch, bool)> = Vec::new();
    let mut m2: Vec<(SidebarThreadMatch, bool)> = Vec::new();
    let mut m3: Vec<(SidebarThreadMatch, bool)> = Vec::new();
    let mut m_legacy: Vec<(SidebarThreadMatch, bool)> = Vec::new();

    for line in &lines {
        let (role, label) = strip_role_prefix(line.rest);
        let role_l = role.to_ascii_lowercase();
        let badges = parse_sidebar_row_label(label);
        let clean = badges.clean_title;
        let clean_l = clean.to_ascii_lowercase();

        if let Some(sb_ind) = sidebar_indent
            && line.indent <= sb_ind
        {
            sidebar_indent = None;
            sidebar_section = SidebarSection::Unknown;
        }

        if sidebar_indent.is_none() && is_sidebar_root(line) {
            sidebar_indent = Some(line.indent);
            sidebar_section = SidebarSection::Unknown;
            continue;
        }

        if sidebar_indent.is_none() {
            continue;
        }

        if matches!(clean_l.as_str(), "notebooks" | "笔记本") {
            sidebar_section = SidebarSection::Notebooks;
            continue;
        }
        if matches!(clean_l.as_str(), "all" | "全部") {
            sidebar_section = SidebarSection::All;
            continue;
        }

        if sidebar_section != SidebarSection::All || base.is_empty() {
            continue;
        }
        let Some(idx) = line.index else {
            continue;
        };
        if !matches!(
            role_l.as_str(),
            "button" | "listitem" | "row" | "cell" | "link" | "menuitem"
        ) {
            continue;
        }

        let item = (
            SidebarThreadMatch {
                index: idx,
                is_selected: badges.is_selected,
                raw_label: line.rest.to_string(),
            },
            line.disabled,
        );
        if clean.eq_ignore_ascii_case(&slot1) {
            m1.push(item);
        } else if clean.eq_ignore_ascii_case(&slot2) {
            m2.push(item);
        } else if clean.eq_ignore_ascii_case(&slot3) {
            m3.push(item);
        } else if clean.eq_ignore_ascii_case(base) {
            m_legacy.push(item);
        }
    }

    SidebarPoolScan {
        numbered: [
            (slot1, classify_matches(m1)),
            (slot2, classify_matches(m2)),
            (slot3, classify_matches(m3)),
        ],
        legacy_unsuffixed: (base.to_string(), classify_matches(m_legacy)),
    }
}
