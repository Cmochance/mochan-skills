//! Read-only Antigravity plugin and Orca bot resident rule collectors.

use super::{
    list_dir_or_diag, open_child_dir_skip_regular_or_diag, open_dir_or_diag, push_diag,
    sample_rule_in_dir, sampled, scan_md_subdir,
};
use crate::budget_model::{BudgetDiagnostic, RuleFileCategory, SampledRuleFile};
use crate::path_guard::{LeafObservation, MAX_CONFIG_FILE_BYTES, VerifiedDir, observe_utf8_in_dir};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
struct AgyPluginEntry {
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct AgyConfigPluginsOnly {
    #[serde(default)]
    plugins: BTreeMap<String, AgyPluginEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct AgyPluginManifest {
    #[serde(default)]
    disabled: bool,
}

enum ManifestLookup {
    Valid(AgyPluginManifest),
    Invalid,
    NotAPlugin,
}

fn load_agy_plugins_config(
    home_dir: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> (BTreeMap<String, AgyPluginEntry>, bool) {
    let cfg_dir_path = home_dir.join(".gemini/config");
    let cfg_path = cfg_dir_path.join("config.json");
    let cfg_dir = match VerifiedDir::open_existing(&cfg_dir_path) {
        Ok(d) => d,
        Err("not_found") => return (BTreeMap::new(), false),
        Err(code) => {
            push_diag(diags, &cfg_dir_path, code);
            return (BTreeMap::new(), true);
        }
    };
    match observe_utf8_in_dir(&cfg_dir, b"config.json", MAX_CONFIG_FILE_BYTES) {
        LeafObservation::Missing { .. } => (BTreeMap::new(), false),
        LeafObservation::Rejected(code) => {
            push_diag(diags, &cfg_path, code);
            (BTreeMap::new(), true)
        }
        LeafObservation::Valid(f) => match serde_json::from_str::<AgyConfigPluginsOnly>(&f.text) {
            Ok(parsed) => (parsed.plugins, false),
            Err(_) => {
                push_diag(diags, &cfg_path, "config_json_invalid");
                (BTreeMap::new(), true)
            }
        },
    }
}

fn read_manifest_in_dir(
    dir: &VerifiedDir,
    path: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> Option<ManifestLookup> {
    match observe_utf8_in_dir(dir, b"plugin.json", MAX_CONFIG_FILE_BYTES) {
        LeafObservation::Missing { .. } => None,
        LeafObservation::Rejected(code) => {
            push_diag(diags, path, code);
            Some(ManifestLookup::Invalid)
        }
        LeafObservation::Valid(f) => match serde_json::from_str::<AgyPluginManifest>(&f.text) {
            Ok(m) => Some(ManifestLookup::Valid(m)),
            Err(_) => {
                push_diag(diags, path, "plugin_manifest_invalid");
                Some(ManifestLookup::Invalid)
            }
        },
    }
}

fn inspect_plugin_manifest(
    plugin_dir: &VerifiedDir,
    plugin_path: &Path,
    diags: &mut Vec<BudgetDiagnostic>,
) -> ManifestLookup {
    let ap_path = plugin_path.join(".antigravity-plugin");
    match VerifiedDir::open_existing(&ap_path) {
        Ok(ap_dir) => {
            if let Some(found) = read_manifest_in_dir(&ap_dir, &ap_path.join("plugin.json"), diags)
            {
                return found;
            }
        }
        Err("not_found") => {}
        Err(code) => {
            push_diag(diags, &ap_path, code);
            return ManifestLookup::Invalid;
        }
    }
    read_manifest_in_dir(plugin_dir, &plugin_path.join("plugin.json"), diags)
        .unwrap_or(ManifestLookup::NotAPlugin)
}

pub(super) fn collect_agy_plugins(
    home_dir: &Path,
    single_files: &mut Vec<SampledRuleFile>,
    agy_plugin_rules: &mut Vec<SampledRuleFile>,
    diags: &mut Vec<BudgetDiagnostic>,
) {
    let (cfg_plugins, degraded) = load_agy_plugins_config(home_dir, diags);
    let root = home_dir.join(".gemini/config/plugins");
    let Some(dir) = open_dir_or_diag(&root, diags) else {
        return;
    };
    let Some(entries) = list_dir_or_diag(&dir, &root, diags) else {
        return;
    };
    for name in entries.into_iter().filter(|n| !n.starts_with('.')) {
        let ppath = root.join(&name);
        let Some(pdir) = open_child_dir_skip_regular_or_diag(&dir, &name, &ppath, diags) else {
            continue;
        };
        let enabled = match inspect_plugin_manifest(&pdir, &ppath, diags) {
            ManifestLookup::NotAPlugin => continue,
            ManifestLookup::Valid(m) if !degraded => cfg_plugins
                .get(&name)
                .and_then(|p| p.enabled)
                .unwrap_or(!m.disabled),
            ManifestLookup::Valid(_) | ManifestLookup::Invalid => cfg_plugins
                .get(&name)
                .and_then(|p| p.enabled)
                .unwrap_or(true),
        };
        if !enabled {
            continue;
        }
        scan_md_subdir(
            &ppath.join("rules"),
            true,
            diags,
            |rname, full, bytes, sha| {
                let item = sampled(
                    RuleFileCategory::AgyPluginRule,
                    format!("plugin:{name}:{rname}"),
                    format!("plugin:{name}/{rname}"),
                    full,
                    bytes,
                    sha,
                );
                single_files.push(item.clone());
                agy_plugin_rules.push(item);
            },
        );
    }
}

pub(super) fn collect_orca_bots(
    home_dir: &Path,
    single_files: &mut Vec<SampledRuleFile>,
    diags: &mut Vec<BudgetDiagnostic>,
) {
    let root = home_dir.join(".orca/bots");
    let Some(dir) = open_dir_or_diag(&root, diags) else {
        return;
    };
    let Some(bots) = list_dir_or_diag(&dir, &root, diags) else {
        return;
    };
    for bot in bots.into_iter().filter(|n| !n.starts_with('.')) {
        let bpath = root.join(&bot);
        let Some(bdir) = open_child_dir_skip_regular_or_diag(&dir, &bot, &bpath, diags) else {
            continue;
        };
        let soul = bpath.join("SOUL.md");
        if let Some((bytes, sha)) = sample_rule_in_dir(&bdir, "SOUL.md", &soul, false, diags) {
            single_files.push(sampled(
                RuleFileCategory::OrcaBotRule,
                format!("bot:{bot}:SOUL.md"),
                format!("bot:{bot}/SOUL.md"),
                &soul,
                bytes,
                sha,
            ));
        }
        scan_md_subdir(
            &bpath.join("projects"),
            false,
            diags,
            |pname, full, bytes, sha| {
                single_files.push(sampled(
                    RuleFileCategory::OrcaBotRule,
                    format!("bot:{bot}:projects/{pname}"),
                    format!("bot:{bot}/projects/{pname}"),
                    full,
                    bytes,
                    sha,
                ));
            },
        );
        let agents_path = bpath.join(".agents");
        if open_dir_or_diag(&agents_path, diags).is_some() {
            scan_md_subdir(
                &agents_path.join("rules"),
                true,
                diags,
                |rname, full, bytes, sha| {
                    single_files.push(sampled(
                        RuleFileCategory::OrcaBotRule,
                        format!("bot:{bot}:.agents/rules/{rname}"),
                        format!("bot:{bot}/.agents/rules/{rname}"),
                        full,
                        bytes,
                        sha,
                    ));
                },
            );
        }
    }
}
