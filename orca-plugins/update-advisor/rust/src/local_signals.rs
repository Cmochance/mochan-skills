use crate::{model::*, subprocess::process};
use serde_json::Value;
use std::{
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::UNIX_EPOCH,
};

pub trait LocalSignalReader {
    fn version(&self) -> Res<String>;
    fn read(&self) -> Signals;
}
pub struct LocalFiles<'a>(pub &'a Options);
fn regular(p: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(p).ok().filter(|m| m.is_file())
}
fn json_file(p: &Path) -> Option<Value> {
    let mut buf = Vec::new();
    if regular(p)?.len() > 512 * 1024 {
        return None;
    }
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(p)
        .ok()?
        .take(512 * 1024)
        .read_to_end(&mut buf)
        .ok()?;
    serde_json::from_slice(&buf).ok()
}
pub fn profile_db(opts: &Options) -> Option<PathBuf> {
    if !opts.profile_db_path.as_os_str().is_empty() {
        return regular(&opts.profile_db_path).map(|_| opts.profile_db_path.clone());
    }
    if opts.profiles_dir.is_symlink() {
        return None;
    }
    fs::read_dir(&opts.profiles_dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            if !e.file_type().ok()?.is_dir() {
                return None;
            }
            let path = e.path().join("profile-state.db");
            let m = regular(&path)?;
            Some((m.modified().ok()?, path))
        })
        .max()
        .map(|(_, p)| p)
}
fn read_ui(path: &Path) -> Option<Value> {
    // Project only two update fields and boolean feature flags, not the full
    // settings/telemetry documents or any individual identifiers.
    let sql = r#"SELECT
 MAX(CASE WHEN domain='ui' THEN json_extract(payload,'$.lastUpdateCheckAt') END) AS checked,
 MAX(CASE WHEN domain='ui' THEN json_extract(payload,'$.dismissedUpdateVersion') END) AS dismissed,
 MAX(CASE WHEN domain='settings' THEN json_extract(payload,'$.botsEnabled') END) AS bots,
 MAX(CASE WHEN domain='featureInteractionTelemetryBuckets' THEN json_extract(payload,'$."agent-orchestration"') IS NOT NULL END) AS orchestration,
 MAX(CASE WHEN domain='featureInteractionTelemetryBuckets' THEN json_extract(payload,'$.browser') IS NOT NULL END) AS browser,
 MAX(CASE WHEN domain='featureInteractionTelemetryBuckets' THEN json_extract(payload,'$."workspace-creation"') IS NOT NULL END) AS worktrees,
 MAX(CASE WHEN domain='featureInteractionTelemetryBuckets' THEN json_extract(payload,'$."usage-tracking"') IS NOT NULL END) AS usage,
 MAX(CASE WHEN domain='featureInteractionTelemetryBuckets' THEN json_extract(payload,'$.mcp') IS NOT NULL END) AS mcp,
 MAX(CASE WHEN domain='featureInteractionTelemetryBuckets' THEN json_extract(payload,'$."terminal-tabs"') IS NOT NULL END) AS terminal
 FROM profile_state_documents WHERE domain IN ('ui','settings','featureInteractionTelemetryBuckets') AND json_valid(payload);"#;
    if !path.is_absolute() {
        return None;
    }
    let mut cmd = Command::new("/usr/bin/sqlite3");
    cmd.env_clear()
        .args(["-init", "/dev/null", "-readonly", "-json"])
        .arg(path)
        .arg(sql);
    let out = process(&mut cmd, vec![], 2).ok()?;
    serde_json::from_slice::<Value>(&out).ok()?.get(0).cloned()
}
impl LocalSignalReader for LocalFiles<'_> {
    fn version(&self) -> Res<String> {
        let o = self.0;
        if let Some(v) =
            json_file(&o.local_build_path).and_then(|v| normalize(v["version"].as_str()?))
        {
            return Ok(v);
        }
        if regular(&o.info_plist_path).is_some() {
            let mut cmd = Command::new("/usr/bin/plutil");
            cmd.env_clear()
                .args(["-extract", "CFBundleShortVersionString", "raw", "--"])
                .arg(&o.info_plist_path);
            if let Ok(out) = process(&mut cmd, vec![], 2)
                && let Some(v) = normalize(&String::from_utf8_lossy(&out))
            {
                return Ok(v);
            }
        }
        Err("local_version_unavailable")
    }
    fn read(&self) -> Signals {
        let o = self.0;
        let db = profile_db(o).and_then(|p| read_ui(&p)).unwrap_or_default();
        let flag = |k: &str| db[k] == 1 || db[k] == true;
        let pending_version = json_file(&o.pending_path).and_then(|v| {
            normalize(v["version"].as_str().unwrap_or("")).or_else(|| {
                normalize(
                    v["fileName"]
                        .as_str()?
                        .strip_prefix("Orca-")?
                        .split('-')
                        .next()?,
                )
            })
        });
        let pending_mtime_ms = regular(&o.pending_path).and_then(|m| {
            m.modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis()
                .try_into()
                .ok()
        });
        Signals {
            sample: SignalTuple {
                pending_version,
                pending_mtime_ms,
                ui_update_check_at_ms: db["checked"].as_i64().filter(|v| *v > 0),
                ui_dismissed_version: db["dismissed"].as_str().and_then(normalize),
            },
            profile: Profile {
                uses_bots: flag("bots"),
                orchestration: flag("orchestration"),
                browser: flag("browser"),
                worktrees: flag("worktrees"),
                usage: flag("usage"),
                mcp: flag("mcp"),
                terminal: flag("terminal"),
            },
        }
    }
}
