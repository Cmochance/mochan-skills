use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::model::{
    BindingSource, LinearProjectSummaryV1, MappingStatus, MatchedWorkspaceV1, OrcaWorkspaceEntryV1,
    ProjectWorkspaceOptionV1, QueryInputV1, RawLinearIssueV1, ResolvedOrcaProjectV1,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMatchOutcome {
    pub mapping_status: MappingStatus,
    pub binding_source: Option<BindingSource>,
    pub matched_project: Option<LinearProjectSummaryV1>,
    pub projects_truncated: bool,
}

pub fn normalize_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '-' | '_') && !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

pub fn basename_of_path(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return None;
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn candidate_project_names(active: &ResolvedOrcaProjectV1) -> Vec<String> {
    let mut out = Vec::new();
    let name = active.name.trim();
    if !name.is_empty() {
        out.push(name.to_string());
    }
    if let Some(base) = basename_of_path(&active.path)
        && !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&base))
    {
        out.push(base);
    }
    out
}

pub fn resolve_active_orca_project(input: &QueryInputV1) -> Option<ResolvedOrcaProjectV1> {
    let ctx = input.context.as_ref()?;
    let ws_id = ctx
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let ws = input.workspaces.iter().find(|w| w.id == ws_id);

    if let Some(ws_entry) = ws {
        let active_branch = if !ctx.branch.trim().is_empty() {
            ctx.branch.trim().to_string()
        } else {
            ws_entry.branch.clone().unwrap_or_default()
        };

        if let Some(ref pid) = ws_entry.project_id
            && let Some(proj) = input.projects.iter().find(|p| &p.id == pid)
        {
            return Some(ResolvedOrcaProjectV1 {
                orca_project_key: format!("project:{}", proj.id),
                project_id: Some(proj.id.clone()),
                name: proj.name.clone(),
                kind: proj.kind.clone(),
                host_id: proj.host_id.clone().or_else(|| ws_entry.host_id.clone()),
                path: proj.path.clone(),
                active_workspace_id: Some(ws_entry.id.clone()),
                active_branch,
            });
        }

        let fallback_name = ws_entry
            .project
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| basename_of_path(&ws_entry.path))
            .unwrap_or_else(|| ws_entry.name.clone());
        let key = ws_entry
            .project_id
            .as_deref()
            .map(|pid| format!("project:{pid}"))
            .unwrap_or_else(|| format!("workspace:{}", ws_entry.id));

        return Some(ResolvedOrcaProjectV1 {
            orca_project_key: key,
            project_id: ws_entry.project_id.clone(),
            name: fallback_name,
            kind: ws_entry.kind.clone(),
            host_id: ws_entry.host_id.clone(),
            path: ws_entry.path.clone(),
            active_workspace_id: Some(ws_entry.id.clone()),
            active_branch,
        });
    }

    // Focused workspaceId is present, but not found in `workspaces` (e.g. truncated list).
    Some(ResolvedOrcaProjectV1 {
        orca_project_key: format!("workspace:{ws_id}"),
        project_id: None,
        name: ctx.display_name.clone(),
        kind: "unknown".to_string(),
        host_id: None,
        path: String::new(),
        active_workspace_id: Some(ws_id.to_string()),
        active_branch: ctx.branch.trim().to_string(),
    })
}

/// Extract Linear issue identifiers (`[A-Z][A-Z0-9]{1,9}-\d+`, ASCII case-insensitive)
/// with strict alphanumeric word boundaries so `CHX-10` never matches `CHX-108`.
pub fn extract_issue_identifiers(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut results = Vec::new();
    let mut seen = BTreeSet::new();
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_word_start && b.is_ascii_alphabetic() {
            let start = i;
            let mut j = i + 1;
            while j < len && j - start < 10 && bytes[j].is_ascii_alphanumeric() {
                j += 1;
            }
            let prefix_len = j - start;
            if (2..=10).contains(&prefix_len) && j < len && bytes[j] == b'-' {
                let dash_pos = j;
                let mut k = dash_pos + 1;
                while k < len && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                let digits_len = k - (dash_pos + 1);
                let at_word_end = k == len || !bytes[k].is_ascii_alphanumeric();
                if (1..=9).contains(&digits_len) && at_word_end {
                    let id = text[start..k].to_ascii_uppercase();
                    if seen.insert(id.clone()) {
                        results.push(id);
                    }
                    i = k;
                    continue;
                }
            }
        }
        i += 1;
    }

    results
}

fn branch_or_name_matches_issue(
    issue_identifier_upper: &str,
    issue_branch_lower: Option<&str>,
    candidate_branch: Option<&str>,
    candidate_name: &str,
) -> bool {
    if let Some(br) = candidate_branch.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(issue_br) = issue_branch_lower
            && br.to_ascii_lowercase() == issue_br
        {
            return true;
        }
        if extract_issue_identifiers(br)
            .iter()
            .any(|id| id == issue_identifier_upper)
        {
            return true;
        }
    }
    extract_issue_identifiers(candidate_name)
        .iter()
        .any(|id| id == issue_identifier_upper)
}

pub fn match_workspaces_for_issue(
    issue: &RawLinearIssueV1,
    active_project: &ResolvedOrcaProjectV1,
    workspaces: &[OrcaWorkspaceEntryV1],
) -> (bool, Vec<MatchedWorkspaceV1>) {
    let id_upper = issue.identifier.trim().to_ascii_uppercase();
    let issue_branch_lower = issue
        .branch_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let active_ws_id = active_project.active_workspace_id.as_deref();
    let mut current_match: Option<MatchedWorkspaceV1> = None;
    let mut others: Vec<MatchedWorkspaceV1> = Vec::new();

    for ws in workspaces {
        let is_current = active_ws_id == Some(ws.id.as_str());
        let same_project = match (&active_project.project_id, &ws.project_id) {
            (Some(ap), Some(wp)) => ap == wp,
            _ => is_current,
        };
        if !same_project && !is_current {
            continue;
        }

        let effective_branch = if is_current && !active_project.active_branch.is_empty() {
            Some(active_project.active_branch.as_str())
        } else {
            ws.branch.as_deref()
        };

        let matched = branch_or_name_matches_issue(
            &id_upper,
            issue_branch_lower.as_deref(),
            effective_branch,
            &ws.name,
        ) || (is_current
            && branch_or_name_matches_issue(
                &id_upper,
                issue_branch_lower.as_deref(),
                ws.branch.as_deref(),
                &ws.name,
            ));

        if matched {
            let entry = MatchedWorkspaceV1 {
                workspace_id: ws.id.clone(),
                name: ws.name.clone(),
                branch: effective_branch
                    .map(ToString::to_string)
                    .or_else(|| ws.branch.clone()),
                path: ws.path.clone(),
                status_state: ws.status_state.clone(),
                is_current,
            };
            if is_current {
                current_match = Some(entry);
            } else {
                others.push(entry);
            }
        }
    }

    others.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.workspace_id.cmp(&b.workspace_id))
    });

    let mut is_current_workspace = false;
    let mut matched = Vec::with_capacity(others.len() + 1);
    if let Some(cur) = current_match {
        is_current_workspace = true;
        matched.push(cur);
    }
    matched.extend(others);

    (is_current_workspace, matched)
}

fn trim_trailing_slashes(raw: &str) -> &str {
    raw.trim().trim_end_matches(['/', '\\'])
}

pub fn collect_project_workspaces(
    active_project: &ResolvedOrcaProjectV1,
    workspaces: &[OrcaWorkspaceEntryV1],
) -> Vec<ProjectWorkspaceOptionV1> {
    let active_ws_id = active_project.active_workspace_id.as_deref();
    let proj_path = trim_trailing_slashes(&active_project.path);
    let is_git = active_project.kind == "git";
    let mut out = Vec::new();

    for ws in workspaces {
        let is_current = active_ws_id == Some(ws.id.as_str());
        let same_project = match (&active_project.project_id, &ws.project_id) {
            (Some(ap), Some(wp)) => ap == wp,
            _ => is_current,
        };
        if !same_project && !is_current {
            continue;
        }
        let ws_path = trim_trailing_slashes(&ws.path);
        let is_main = if is_git {
            if !proj_path.is_empty() && !ws_path.is_empty() {
                ws_path == proj_path
            } else {
                ws.name.trim().eq_ignore_ascii_case("main")
            }
        } else {
            false
        };
        let branch = if is_current && !active_project.active_branch.is_empty() {
            Some(active_project.active_branch.clone())
        } else {
            ws.branch.clone()
        };
        out.push(ProjectWorkspaceOptionV1 {
            workspace_id: ws.id.clone(),
            name: ws.name.clone(),
            branch,
            path: ws.path.clone(),
            is_main,
            is_current,
            status_state: ws.status_state.clone(),
        });
    }

    out.sort_by(|a, b| {
        let a_label = a
            .branch
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&a.name)
            .to_ascii_lowercase();
        let b_label = b
            .branch
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&b.name)
            .to_ascii_lowercase();
        b.is_main
            .cmp(&a.is_main)
            .then_with(|| b.is_current.cmp(&a.is_current))
            .then_with(|| a_label.cmp(&b_label))
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.workspace_id.cmp(&b.workspace_id))
    });

    out
}

pub fn sort_projects_stable(projects: &mut [LinearProjectSummaryV1]) {
    projects.sort_by(|a, b| {
        let ws_a = a
            .workspace_name
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let ws_b = b
            .workspace_name
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        ws_a.cmp(&ws_b)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn merge_projects_dedup(
    target: &mut Vec<LinearProjectSummaryV1>,
    incoming: impl IntoIterator<Item = LinearProjectSummaryV1>,
) {
    let mut by_id: BTreeMap<String, LinearProjectSummaryV1> =
        target.drain(..).map(|p| (p.id.clone(), p)).collect();
    for p in incoming {
        by_id.entry(p.id.clone()).or_insert(p);
    }
    *target = by_id.into_values().collect();
    sort_projects_stable(target);
}

pub(crate) fn lookup_settings_mapping(
    settings_json: Option<&str>,
    candidate_names: &[String],
) -> Option<String> {
    let raw = settings_json?.trim();
    if raw.is_empty() {
        return None;
    }
    let map: BTreeMap<String, serde_json::Value> = serde_json::from_str(raw).ok()?;
    for cand in candidate_names {
        for (k, v) in &map {
            if k.eq_ignore_ascii_case(cand)
                && let Some(val_str) = v.as_str()
            {
                let trimmed = val_str.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn find_by_settings_target(
    projects: &[LinearProjectSummaryV1],
    target: &str,
) -> Option<LinearProjectSummaryV1> {
    if let Some(exact_id) = projects.iter().find(|p| p.id == target) {
        return Some(exact_id.clone());
    }
    let norm = normalize_name(target);
    projects
        .iter()
        .find(|p| normalize_name(&p.name) == norm)
        .cloned()
}

fn find_auto_match(
    projects: &[LinearProjectSummaryV1],
    candidate_names: &[String],
) -> Option<LinearProjectSummaryV1> {
    for cand in candidate_names {
        let norm = normalize_name(cand);
        if norm.is_empty() {
            continue;
        }
        if let Some(found) = projects.iter().find(|p| normalize_name(&p.name) == norm) {
            return Some(found.clone());
        }
    }
    None
}

pub type IdSupplementFn<'a> = &'a mut dyn FnMut(&str) -> Result<Option<LinearProjectSummaryV1>, ()>;
pub type QuerySupplementFn<'a> =
    &'a mut dyn FnMut(Option<&str>, &str) -> Result<(Vec<LinearProjectSummaryV1>, bool), ()>;

pub fn resolve_project_binding(
    active_project: &ResolvedOrcaProjectV1,
    settings_mappings_json: Option<&str>,
    initial_projects: Vec<LinearProjectSummaryV1>,
    initial_truncated: bool,
    supplement_by_id: IdSupplementFn<'_>,
    supplement_by_query: QuerySupplementFn<'_>,
) -> ProjectMatchOutcome {
    let mut catalog = initial_projects;
    sort_projects_stable(&mut catalog);
    let cand_names = candidate_project_names(active_project);

    // 1. Explicit settings mapping (projectMappingsJson)
    if let Some(target) = lookup_settings_mapping(settings_mappings_json, &cand_names) {
        if let Some(hit) = find_by_settings_target(&catalog, &target) {
            return ProjectMatchOutcome {
                mapping_status: MappingStatus::Mapped,
                binding_source: Some(BindingSource::Settings),
                matched_project: Some(hit),
                projects_truncated: initial_truncated,
            };
        }

        if !initial_truncated {
            return ProjectMatchOutcome {
                mapping_status: MappingStatus::BindingInvalid,
                binding_source: Some(BindingSource::Settings),
                matched_project: None,
                projects_truncated: false,
            };
        }

        if let Ok(Some(direct)) = supplement_by_id(&target) {
            merge_projects_dedup(&mut catalog, [direct.clone()]);
            return ProjectMatchOutcome {
                mapping_status: MappingStatus::Mapped,
                binding_source: Some(BindingSource::Settings),
                matched_project: Some(direct),
                projects_truncated: initial_truncated,
            };
        }

        match supplement_by_query(None, &target) {
            Ok((extra, query_truncated)) => {
                merge_projects_dedup(&mut catalog, extra);
                if let Some(hit) = find_by_settings_target(&catalog, &target) {
                    return ProjectMatchOutcome {
                        mapping_status: MappingStatus::Mapped,
                        binding_source: Some(BindingSource::Settings),
                        matched_project: Some(hit),
                        projects_truncated: initial_truncated,
                    };
                }
                return ProjectMatchOutcome {
                    mapping_status: if query_truncated {
                        MappingStatus::CatalogTruncated
                    } else {
                        MappingStatus::BindingInvalid
                    },
                    binding_source: Some(BindingSource::Settings),
                    matched_project: None,
                    projects_truncated: initial_truncated || query_truncated,
                };
            }
            Err(()) => {
                return ProjectMatchOutcome {
                    mapping_status: MappingStatus::CatalogTruncated,
                    binding_source: Some(BindingSource::Settings),
                    matched_project: None,
                    projects_truncated: true,
                };
            }
        }
    }

    // 2. Auto match by normalized project name / repo folder basename
    if let Some(hit) = find_auto_match(&catalog, &cand_names) {
        return ProjectMatchOutcome {
            mapping_status: MappingStatus::Mapped,
            binding_source: Some(BindingSource::Auto),
            matched_project: Some(hit),
            projects_truncated: initial_truncated,
        };
    }

    if initial_truncated {
        let mut any_query_truncated = false;
        for cand in &cand_names {
            match supplement_by_query(None, cand) {
                Ok((extra, q_trunc)) => {
                    merge_projects_dedup(&mut catalog, extra);
                    if let Some(hit) = find_auto_match(&catalog, &cand_names) {
                        return ProjectMatchOutcome {
                            mapping_status: MappingStatus::Mapped,
                            binding_source: Some(BindingSource::Auto),
                            matched_project: Some(hit),
                            projects_truncated: initial_truncated,
                        };
                    }
                    if q_trunc {
                        any_query_truncated = true;
                    }
                }
                Err(()) => {
                    any_query_truncated = true;
                }
            }
        }
        if any_query_truncated {
            return ProjectMatchOutcome {
                mapping_status: MappingStatus::CatalogTruncated,
                binding_source: None,
                matched_project: None,
                projects_truncated: true,
            };
        }
    }

    ProjectMatchOutcome {
        mapping_status: MappingStatus::Unmapped,
        binding_source: None,
        matched_project: None,
        projects_truncated: initial_truncated,
    }
}
