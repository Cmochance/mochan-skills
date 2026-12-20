use crate::http_curl::{Clock, HttpClient, SubprocessRunner};
use crate::model::{CollectConfig, ProbePaths, ProviderTab};
use serde_json::Value;
use std::path::PathBuf;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountError {
    HostCliMissing,
    RuntimeUnavailable,
    InvalidSelection,
    SwitchFailed,
    SelectSucceededRefreshFailed,
    NoActiveWorkspace,
    TerminalCreateFailed,
    Timeout,
    Unavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchOutcome {
    Switched,
    SwitchedPendingRefresh,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Unknown,
    NoSelection,
    Id(String),
}

#[derive(Debug, Clone, Default)]
pub struct Accounts {
    pub rows: Vec<Row>,
    /// Retain known host selections even when the row is not available locally.
    pub selection: Vec<(ProviderTab, Selection)>,
}
#[derive(Debug, Clone)]
pub struct Row {
    pub id: String,
    pub provider: ProviderTab,
    pub active: bool,
    pub label: String,
    pub global_matches: bool,
    pub home: Option<PathBuf>,
    pub ag: Option<crate::model::AgSnapshot>,
    pub codex: Option<crate::model::CodexSnapshot>,
}
pub struct Host<'a> {
    pub paths: &'a ProbePaths,
    pub cfg: &'a CollectConfig,
    pub clock: &'a dyn Clock,
    pub runner: &'a dyn SubprocessRunner,
    pub http: &'a dyn HttpClient,
}
use crate::model::{
    AgSnapshot, CodexPlanTierCode, CodexSnapshot, PoolWindow, ProbeErrorCode, hash_account_tag,
};
use std::time::Duration;

pub fn resolve_orca_bin(override_path: Option<PathBuf>) -> Option<PathBuf> {
    let path = override_path.or_else(|| {
        cfg!(target_os = "macos")
            .then(|| PathBuf::from("/Applications/Orca.app/Contents/Resources/bin/orca"))
    })?;
    if !path.is_absolute() || path.to_str()?.chars().any(char::is_control) {
        return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    meta.is_file().then_some(path)
}

fn call(
    paths: &ProbePaths,
    runner: &dyn SubprocessRunner,
    args: &[&str],
    otherwise: AccountError,
) -> Result<Value, AccountError> {
    let bin = paths
        .orca_bin
        .as_deref()
        .and_then(|p| p.to_str())
        .ok_or(AccountError::HostCliMissing)?;
    let output = runner
        .run(bin, args, &[], None, Duration::from_secs(4))
        .map_err(|e| {
            if e == ProbeErrorCode::DeadlineExceeded {
                AccountError::Timeout
            } else {
                otherwise
            }
        })?;
    let payload: Value = serde_json::from_slice(&output.stdout)
        .or_else(|_| serde_json::from_slice(&output.stderr))
        .map_err(|_| otherwise)?;
    if output.status_code == Some(0) && payload["ok"] == true {
        return Ok(payload);
    }
    let code = payload["error"]["code"].as_str().unwrap_or("");
    Err(match code {
        "runtime_unavailable" => AccountError::RuntimeUnavailable,
        "no_active_workspace"
        | "no_active_worktree"
        | "active_worktree_required"
        | "active_workspace_required"
            if otherwise == AccountError::TerminalCreateFailed
                && args.starts_with(&["terminal", "create"]) =>
        {
            AccountError::NoActiveWorkspace
        }
        "invalid_argument" | "not_found" if otherwise == AccountError::SwitchFailed => {
            AccountError::InvalidSelection
        }
        _ => otherwise,
    })
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn text<'a>(v: &'a Value, field: &str) -> Option<&'a str> {
    v[field].as_str().filter(|s| !s.trim().is_empty())
}
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.@:".contains(&c))
}
fn parse_window(w: &Value) -> Option<PoolWindow> {
    let used_pct = w["usedPercent"].as_f64()?.clamp(0., 100.);
    let resets_at_ms = w["resetsAt"].as_i64().filter(|n| *n > 0).map(|n| {
        if n < 1_000_000_000_000 {
            n.saturating_mul(1000)
        } else {
            n
        }
    });
    Some(PoolWindow {
        used_pct,
        resets_at_ms,
    })
}
fn parse_ag(v: &Value) -> Option<AgSnapshot> {
    let mut ag = AgSnapshot {
        gemini_5h: None,
        gemini_7d: None,
        third_party_5h: None,
        third_party_7d: None,
        updated_at_ms: v["updatedAt"].as_i64().unwrap_or_default(),
        stale: false,
        diag: None,
    };
    for bucket in rows(&v["buckets"]) {
        if let Some(w) = parse_window(bucket) {
            let window = match bucket["windowMinutes"].as_i64() {
                Some(300) => "5h",
                Some(10080) => "weekly",
                _ => text(bucket, "windowName").unwrap_or_default(),
            };
            crate::antigravity::assign_bucket(
                &mut ag,
                text(bucket, "id").unwrap_or_default(),
                text(bucket, "group")
                    .or_else(|| text(bucket, "name"))
                    .unwrap_or_default(),
                window,
                w,
            );
        }
    }
    ag.has_any_pool().then_some(ag)
}
fn parse_cx(v: &Value) -> Option<CodexSnapshot> {
    let cx = CodexSnapshot {
        session_5h: parse_window(&v["session"]),
        weekly_7d: parse_window(&v["weekly"]),
        plan_tier: CodexPlanTierCode::from_raw(text(v, "planType")),
        updated_at_ms: v["updatedAt"].as_i64().unwrap_or_default(),
        stale: false,
        diag: None,
    };
    cx.has_any_window().then_some(cx)
}
fn named_rates<'a>(list: &'a Value, id: &str) -> Option<&'a Value> {
    let mut iter = rows(list).iter().filter(|v| v["accountId"] == id);
    let rates = &iter.next()?["rateLimits"];
    (iter.next().is_none() && text(rates, "accountId").is_none_or(|owner| owner == id))
        .then_some(rates)
}
fn same_identity(a: &Value, b: &Value) -> bool {
    if b["identityKnown"] == false {
        return false;
    }
    match (text(a, "subject"), text(b, "subject")) {
        (Some(a), Some(b)) => a == b,
        _ => text(a, "email")
            .zip(text(b, "email"))
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)),
    }
}
impl Accounts {
    /// None: unknown, preserve binding. Some(None): explicitly unbound.
    pub fn selected_tag(&self, provider: ProviderTab) -> Option<Option<u64>> {
        let (_, selection) = self.selection.iter().find(|(p, _)| *p == provider)?;
        match selection {
            Selection::Unknown => None,
            Selection::NoSelection => Some(None),
            Selection::Id(id) => Some(Some(hash_account_tag(provider.key(), id))),
        }
    }

    pub fn active(&self, provider: ProviderTab) -> Option<&Row> {
        self.rows
            .iter()
            .find(|row| row.provider == provider && row.active)
    }
}

// Only an absent key permits fallback. Null and invalid values are distinct.
fn ag_selection_value(value: Option<&Value>) -> Option<Selection> {
    match value? {
        Value::Null => Some(Selection::NoSelection),
        Value::String(id) if valid_id(id) => Some(Selection::Id(id.clone())),
        _ => Some(Selection::Unknown),
    }
}

fn codex_selection_value(value: Option<&Value>) -> Option<Selection> {
    match value? {
        Value::Null => Some(Selection::Id("system".into())),
        Value::String(id) if id == "default" => Some(Selection::Id("system".into())),
        Value::String(id) if valid_id(id) => Some(Selection::Id(id.clone())),
        _ => Some(Selection::Unknown),
    }
}

pub fn parse_accounts(payload: &Value) -> Accounts {
    use ProviderTab::*;
    let data = &payload["result"];
    let limits = &data["rateLimits"];
    let mut result = Accounts::default();
    for provider in [Antigravity, Codex] {
        let group = &data[provider.key()];
        if !group.is_object() {
            continue;
        }
        let selection = match provider {
            // An explicit null must win over a stale activeAccountId.
            Antigravity => ag_selection_value(group.get("selectedAccountId"))
                .or_else(|| ag_selection_value(group.get("activeAccountId")))
                .unwrap_or(Selection::NoSelection),
            Codex => codex_selection_value(
                group
                    .get("activeAccountIdsByRuntime")
                    .and_then(|m| m.get("host")),
            )
            .or_else(|| codex_selection_value(group.get("activeAccountId")))
            .unwrap_or(Selection::NoSelection),
            Kiro | Models | OpenCode | E2b | Session => Selection::Unknown,
        };
        result.selection.push((provider, selection.clone()));
        let selected = match &selection {
            Selection::Id(id) => Some(id.as_str()),
            _ => None,
        };
        let mut candidates = rows(&group["accounts"])
            .iter()
            .filter_map(|row| {
                let id = text(row, "id")?;
                if id == "system"
                    || id == "default"
                    || !valid_id(id)
                    || text(row, "managedHomeRuntime").is_some_and(|s| s != "host" && s != "local")
                {
                    return None;
                }
                Some((id, row))
            })
            .collect::<Vec<_>>();
        if provider == Codex {
            candidates.push(("system", &group["systemDefault"]))
        }
        for &(id, account) in &candidates {
            if candidates
                .iter()
                .filter(|(candidate, _)| *candidate == id)
                .count()
                != 1
            {
                continue;
            }
            let active = selected == Some(id);
            let fallback = if id == "system" { "System default" } else { id };
            let label = text(account, "displayName")
                .or_else(|| text(account, "email"))
                .unwrap_or(fallback);
            let mut row = Row {
                id: id.to_owned(),
                provider,
                active,
                label: crate::format::sanitize_text(label, 100),
                global_matches: false,
                home: None,
                ag: None,
                codex: None,
            };
            row.home = text(account, "managedHomePath")
                .map(PathBuf::from)
                .filter(|p| {
                    p.is_absolute()
                        && !p.components().any(|c| c == std::path::Component::ParentDir)
                        && candidates
                            .iter()
                            .filter(|(_, other)| text(other, "managedHomePath") == p.to_str())
                            .count()
                            == 1
                });
            if provider == Antigravity {
                row.global_matches = same_identity(account, &group["currentAccount"]);
                row.ag = named_rates(&limits["antigravityAccounts"], id).and_then(parse_ag);
            } else {
                let current = &limits["codex"];
                // The active host row is scoped by activeAccountIdsByRuntime.host. Never
                // substitute a conflicting explicit account ID or a different inactive row.
                let active_rates =
                    active && text(current, "accountId").is_none_or(|owner| owner == id);
                row.codex = if active_rates {
                    parse_cx(current)
                } else {
                    None
                }
                .or_else(|| named_rates(&limits["inactiveCodexAccounts"], id).and_then(parse_cx));
            }
            result.rows.push(row);
        }
    }
    result
}
pub fn list_accounts(
    paths: &ProbePaths,
    runner: &dyn SubprocessRunner,
) -> Result<Accounts, AccountError> {
    let result = call(
        paths,
        runner,
        &["account", "list", "--json"],
        AccountError::Unavailable,
    )?;
    if !result["result"].is_object() {
        return Err(AccountError::Unavailable);
    }
    Ok(parse_accounts(&result))
}

pub fn select_orca_account(
    host: &Host<'_>,
    list: &Accounts,
    provider: ProviderTab,
    id: &str,
) -> Result<SwitchOutcome, AccountError> {
    select_with_accounts(host, list, provider, id).map(|(outcome, _)| outcome)
}
pub(crate) fn select_with_accounts(
    host: &Host<'_>,
    list: &Accounts,
    provider: ProviderTab,
    id: &str,
) -> Result<(SwitchOutcome, Option<Accounts>), AccountError> {
    if !valid_id(id)
        || !matches!(provider, ProviderTab::Antigravity | ProviderTab::Codex)
        || (provider == ProviderTab::Antigravity && id == "system")
        || !list
            .rows
            .iter()
            .any(|r| r.provider == provider && r.id == id)
    {
        return Err(AccountError::InvalidSelection);
    }
    call(
        host.paths,
        host.runner,
        &[
            "account",
            "select",
            "--agent",
            provider.key(),
            "--account",
            id,
            "--json",
        ],
        AccountError::SwitchFailed,
    )?;
    let tag = hash_account_tag(provider.key(), id);
    let marker = crate::cache::update_cache_locked(&host.paths.cache_file, |cache| {
        cache.switch(provider, tag, host.clock.now_epoch_ms())
    })
    .map_err(|_| AccountError::SelectSucceededRefreshFailed)?;
    if provider == ProviderTab::Antigravity {
        crate::agy_models::record_ag_selection_switch(
            host.paths,
            crate::agy_models::AgModelSelectionV1::Bound(tag),
            marker.ag_switch_epoch,
        );
    }
    let stats = (provider == ProviderTab::Antigravity
        && (host.cfg.enable_agy || host.cfg.enable_agy_model))
        .then(|| crate::agy_models::load_cached_model_stats(host.paths).unwrap_or_default());
    // Re-read only the list on failure. A successful select must never be replayed.
    let reread = || {
        list_accounts(host.paths, host.runner)
            .ok()
            .filter(|accounts| accounts.active(provider).is_some_and(|r| r.id == id))
    };
    let Some(accounts) = reread().or_else(reread) else {
        return Ok((SwitchOutcome::SwitchedPendingRefresh, None));
    };
    let cfg = CollectConfig {
        enable_agy: provider == ProviderTab::Antigravity,
        enable_codex: provider == ProviderTab::Codex,
        enable_kiro: false,
        enable_e2b: false,
        force_refresh: true,
        cached_only: false,
        ..host.cfg.clone()
    };
    crate::cli::collect_scoped(
        &Host { cfg: &cfg, ..*host },
        marker,
        stats,
        Some(&accounts),
        host.clock.now_instant() + Duration::from_secs(20),
    );
    Ok((SwitchOutcome::Switched, Some(accounts)))
}

pub fn open_provider_login_terminal(
    host: &Host<'_>,
    provider: ProviderTab,
) -> Result<(), AccountError> {
    use AccountError::*;
    if !matches!(
        provider,
        ProviderTab::Kiro | ProviderTab::Codex | ProviderTab::E2b
    ) {
        return Err(InvalidSelection);
    }
    let bin = host
        .paths
        .orca_bin
        .as_deref()
        .and_then(|p| p.to_str())
        .ok_or(HostCliMissing)?;
    let workspace = call(
        host.paths,
        host.runner,
        &[
            "worktree",
            "show",
            "--worktree",
            "active",
            "--environment",
            "local",
            "--json",
        ],
        TerminalCreateFailed,
    )?;
    let result = &workspace["result"];
    let tree = result.get("worktree").unwrap_or(result);
    let owner = tree
        .get("hostId")
        .or_else(|| tree.pointer("/host/id"))
        .or_else(|| tree.get("host"))
        .and_then(Value::as_str);
    if owner != Some("local") {
        return Err(TerminalCreateFailed);
    }
    let id = text(tree, "id")
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or(TerminalCreateFailed)?;
    let selector = format!("id:{id}");
    let (command, title) = match provider {
        ProviderTab::Kiro => ("kiro-cli login".into(), "Kiro Login"),
        ProviderTab::E2b => ("e2b auth login".into(), "E2B Login"),
        _ => (
            format!(
                "'{}' account add --agent codex",
                bin.replace('\'', "'\"'\"'")
            ),
            "Codex Login",
        ),
    };
    call(
        host.paths,
        host.runner,
        &[
            "terminal",
            "create",
            "--environment",
            "local",
            "--worktree",
            &selector,
            "--title",
            title,
            "--command",
            &command,
            "--focus",
            "--json",
        ],
        TerminalCreateFailed,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_and_kiro_reject_selection_before_cli() {
        use crate::http_curl::{CurlHttpClient, OsSubprocessRunner, SystemClock};
        let runner = OsSubprocessRunner;
        let mut paths = ProbePaths::default_from_env();
        paths.orca_bin = None;
        let h = Host {
            paths: &paths,
            cfg: &CollectConfig::default(),
            runner: &runner,
            http: &CurlHttpClient::new(&runner),
            clock: &SystemClock,
        };
        for p in [
            ProviderTab::Kiro,
            ProviderTab::Models,
            ProviderTab::OpenCode,
            ProviderTab::E2b,
            ProviderTab::Session,
        ] {
            assert!(matches!(
                select_with_accounts(&h, &Accounts::default(), p, "A"),
                Err(AccountError::InvalidSelection)
            ));
        }
    }

    #[test]
    fn e2b_login_terminal_spawns_e2b_auth_login() {
        use crate::http_curl::{CurlHttpClient, ProcessOutput, SystemClock};
        use std::sync::Mutex;
        struct RecRunner(Mutex<Vec<Vec<String>>>);
        impl SubprocessRunner for RecRunner {
            fn run(
                &self,
                _program: &str,
                args: &[&str],
                _: &[(&str, &str)],
                _: Option<&[u8]>,
                _: Duration,
            ) -> Result<ProcessOutput, ProbeErrorCode> {
                self.0
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|s| (*s).to_owned()).collect());
                let out = if args.first() == Some(&"worktree") {
                    r#"{"ok":true,"result":{"worktree":{"id":"wt-1","hostId":"local"}}}"#
                } else {
                    r#"{"ok":true}"#
                };
                Ok(ProcessOutput {
                    status_code: Some(0),
                    stdout: out.as_bytes().to_vec(),
                    stderr: Vec::new(),
                })
            }
        }
        let runner = RecRunner(Mutex::new(Vec::new()));
        let mut paths = ProbePaths::default_from_env();
        paths.orca_bin = Some("/usr/bin/true".into());
        let h = Host {
            paths: &paths,
            cfg: &CollectConfig::default(),
            runner: &runner,
            http: &CurlHttpClient::new(&runner),
            clock: &SystemClock,
        };
        open_provider_login_terminal(&h, ProviderTab::E2b).unwrap();
        let calls = runner.0.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].windows(2).any(|w| w == ["--title", "E2B Login"]));
        assert!(
            calls[1]
                .windows(2)
                .any(|w| w == ["--command", "e2b auth login"])
        );
    }
}
