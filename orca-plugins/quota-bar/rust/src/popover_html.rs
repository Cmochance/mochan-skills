//! Entirely local WKWebView document. No account data is interpolated into HTML.
use crate::agy_models::{
    LOCAL_CLI_ACCOUNT_TAG, PersistedModelStatsV1, resolve_effective_ag_tag, summarize_scope,
};
use crate::cache::{PersistedAgCacheV1, PersistedCacheV1, PersistedCodexCacheV1};
use crate::e2b::{matching_cached_e2b, read_and_validate_e2b_config};
use crate::icon_font_data::PROVIDER_ICONS_WOFF_BASE64;
use crate::model::{
    CollectConfig, E2bSnapshot, ProbeErrorCode, ProbePaths, ProviderTab, format_local_reset_clock,
    format_reset_countdown, hash_account_tag,
};
use crate::orca_accounts::Accounts;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Default)]
pub struct NavigationGate {
    loaded: bool,
}
impl NavigationGate {
    pub fn allow_navigation(&mut self, is_main_frame: bool, url: &str) -> bool {
        let allowed = !self.loaded && is_main_frame && url == "about:blank";
        self.loaded |= allowed;
        allowed
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", deny_unknown_fields)]
pub enum UiAction {
    Ready,
    SetSubView { view: SubView },
    RefreshTelemetry,
    Dropdown { open: bool },
    Close,
    ResizeHeight { height: u32 },
    Refresh,
    Select { provider: ProviderTab, id: String },
    Login { provider: ProviderTab },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum SubView {
    #[default]
    Quota,
    Analytics,
    Models,
    ContextWindow,
    SessionStats,
}
impl SubView {
    pub fn valid(self, tab: ProviderTab) -> bool {
        match tab {
            ProviderTab::Antigravity => {
                matches!(self, Self::Quota | Self::Analytics | Self::Models)
            }
            ProviderTab::Codex | ProviderTab::Kiro => matches!(self, Self::Quota | Self::Analytics),
            ProviderTab::OpenCode => matches!(self, Self::Analytics),
            ProviderTab::E2b => matches!(self, Self::Quota),
            ProviderTab::Session => matches!(self, Self::ContextWindow | Self::SessionStats),
            ProviderTab::Models => false,
        }
    }
    pub fn width(self) -> f64 {
        if matches!(self, Self::Quota | Self::Models) {
            440.
        } else {
            540.
        }
    }
}
/// Models is a second entry into Antigravity, never a provider in its own right.
pub fn effective_entry(tab: ProviderTab, view: SubView) -> ProviderTab {
    if tab == ProviderTab::Antigravity && view == SubView::Models {
        ProviderTab::Models
    } else {
        tab
    }
}
pub fn resolve_entry(
    entry: ProviderTab,
    views: &std::collections::HashMap<ProviderTab, SubView>,
) -> (ProviderTab, SubView) {
    if entry == ProviderTab::Models {
        return (ProviderTab::Antigravity, SubView::Models);
    }
    let view = views
        .get(&entry)
        .copied()
        .filter(|v| v.valid(entry) && *v != SubView::Models)
        .unwrap_or(match entry {
            ProviderTab::Session => SubView::ContextWindow,
            ProviderTab::OpenCode => SubView::Analytics,
            _ => SubView::Quota,
        });
    (entry, view)
}
/// A menu owns keyboard focus. Do not consume the file identity while redraw
/// is deferred, otherwise the frame immediately after dismissal misses it.
pub fn poll_snapshot(
    open: bool,
    painted: &mut Option<String>,
    read: impl FnOnce() -> Option<String>,
) -> bool {
    if open {
        return false;
    }
    let current = read();
    if *painted == current {
        return false;
    }
    *painted = current;
    true
}
impl UiAction {
    pub fn allowed(&self, tab: ProviderTab, current: SubView) -> bool {
        if !current.valid(tab) {
            return false;
        }
        match self {
            Self::Select { provider, .. } => {
                current == SubView::Quota
                    && *provider == tab
                    && matches!(tab, ProviderTab::Antigravity | ProviderTab::Codex)
            }
            Self::Login { provider } => {
                current == SubView::Quota
                    && *provider == tab
                    && matches!(
                        tab,
                        ProviderTab::Codex | ProviderTab::Kiro | ProviderTab::E2b
                    )
            }
            Self::SetSubView { view } => view.valid(tab),
            Self::Refresh => matches!(current, SubView::Quota | SubView::Models),
            Self::RefreshTelemetry => matches!(
                current,
                SubView::Analytics | SubView::ContextWindow | SubView::SessionStats
            ),
            Self::Dropdown { open } => {
                !*open || matches!(current, SubView::Analytics | SubView::Models)
            }
            _ => true,
        }
    }
}
fn pool(name: &str, used: f64, limit: f64, reset: Option<i64>, now: i64) -> Value {
    json!({"name":name,"used":used,"limit":limit,"reset":reset,
        "countdown":reset.and_then(|t|format_reset_countdown(t,now)),
        "clock":reset.and_then(|t|format_local_reset_clock(t,now))})
}
fn windows(
    ag: Option<&PersistedAgCacheV1>,
    cx: Option<&PersistedCodexCacheV1>,
    now: i64,
) -> Vec<Value> {
    let mut result = Vec::new();
    let slots = if let Some(a) = ag {
        vec![
            ("Gemini · 5h", a.gemini_5h.as_ref()),
            ("Gemini · 7d", a.gemini_7d.as_ref()),
            ("Claude/3P · 5h", a.third_party_5h.as_ref()),
            ("Claude/3P · 7d", a.third_party_7d.as_ref()),
        ]
    } else if let Some(c) = cx {
        vec![
            ("Session · 5h", c.session_5h.as_ref()),
            ("Weekly · 7d", c.weekly_7d.as_ref()),
        ]
    } else {
        vec![]
    };
    for (name, window) in slots {
        if let Some(w) = window {
            result.push(pool(name, w.used_pct, 100., w.resets_at_ms, now));
        }
    }
    result
}

#[derive(Serialize)]
pub struct PopoverStateJson {
    pub tab: ProviderTab,
    pub pools: Value,
    pub view: SubView,
    pub telemetry: Value,
    pub model_stats: Value,
    pub e2b: Value,
    pub rows: Vec<Value>,
    pub mode: crate::model::DisplayMode,
    pub warn_remaining_pct: u8,
    pub danger_remaining_pct: u8,
    pub host_cli_available: bool,
    pub loading: bool,
    pub message: String,
    pub uncombined: bool,
}

pub fn e2b_diag_message(stale: bool, code: ProbeErrorCode) -> &'static str {
    match code {
        ProbeErrorCode::AuthMissing => "未登录 E2B，请在终端执行 e2b auth login 后刷新。",
        ProbeErrorCode::HttpUnauthorized => "E2B 登录令牌已失效，请重新登录 E2B 后刷新。",
        ProbeErrorCode::HttpForbidden => "当前 E2B 项目无计费权限或工作区不唯一，无法获取账单。",
        ProbeErrorCode::UnsafeHeaderOrPayload => "本地 E2B 配置含非法端点或域名，已拒绝请求。",
        _ if stale => "E2B 接口暂不可用，已回退显示上次缓存快照。",
        _ => "E2B 接口请求失败，请稍后刷新重试。",
    }
}
impl PopoverStateJson {
    pub fn new(
        tab: ProviderTab,
        cfg: &CollectConfig,
        cache: &PersistedCacheV1,
        list: &Accounts,
        now: i64,
        available: bool,
    ) -> Self {
        let (tab, view) = resolve_entry(tab, &Default::default());
        let mut rows = Vec::new();
        let mut ag = windows(cache.antigravity.as_ref(), None, now);
        let mut cx = windows(None, cache.codex.as_ref(), now);
        // A known selection may have no local row. Never retain another owner's pools.
        for (provider, top, tag) in [
            (ProviderTab::Antigravity, &mut ag, cache.ag_account_tag),
            (ProviderTab::Codex, &mut cx, cache.codex_account_tag),
        ] {
            if let Some(selected) = list.selected_tag(provider)
                && selected != tag
            {
                top.clear();
            }
        }
        for account in &list.rows {
            let a = account.ag.as_ref().map(PersistedAgCacheV1::from_snapshot);
            let c = account
                .codex
                .as_ref()
                .map(PersistedCodexCacheV1::from_snapshot);
            let updated = a
                .as_ref()
                .map(|s| s.updated_at_ms)
                .or_else(|| c.as_ref().map(|s| s.updated_at_ms));
            let mut pools = windows(a.as_ref(), c.as_ref(), now);
            if account.active {
                let (current, tag) = if account.provider == ProviderTab::Codex {
                    (&mut cx, cache.codex_account_tag)
                } else {
                    (&mut ag, cache.ag_account_tag)
                };
                if tag == Some(hash_account_tag(account.provider.key(), &account.id))
                    && !current.is_empty()
                {
                    pools.clone_from(current);
                } else {
                    current.clone_from(&pools);
                }
            }
            rows.push(json!({"provider":account.provider,"id":account.id,"label":account.label,
                "tag":format!("{:016x}",hash_account_tag(account.provider.key(),&account.id)),"active":account.active,"pools":pools,"age":updated.filter(|t|*t>0).map(|t|now.saturating_sub(t).max(0)/60000)}));
        }
        let mut kiro = vec![];
        let mut uncombined = false;
        if let Some(k) = &cache.kiro {
            uncombined = !k.combined_total_known;
            for (label, u, l) in [
                ("Plan", k.plan_used, k.plan_limit),
                ("Trial", k.trial_used, k.trial_limit),
                ("Bonus", k.bonus_used, k.bonus_limit),
                ("Add-on", k.addon_used, k.addon_limit),
            ] {
                if l > 0. || u > 0. {
                    kiro.push(pool(label, u, l, k.resets_at_ms, now));
                }
            }
        }
        Self {
            tab,
            rows,
            pools: json!({"antigravity":ag,"codex":cx,"kiro":kiro}),
            view,
            telemetry: Value::Null,
            mode: cfg.display_mode,
            warn_remaining_pct: cfg.warn_remaining_pct,
            danger_remaining_pct: cfg.danger_remaining_pct,
            host_cli_available: available,
            loading: false,
            message: String::new(),
            uncombined,
            model_stats: Value::Null,
            e2b: Value::Null,
        }
    }
    pub fn with_e2b(
        mut self,
        cache: &PersistedCacheV1,
        paths: &ProbePaths,
        health: Option<(Option<u64>, bool, ProbeErrorCode)>,
    ) -> Self {
        self.apply_e2b(cache, paths, health, None);
        self
    }
    pub fn with_e2b_ephemeral(
        mut self,
        cache: &PersistedCacheV1,
        paths: &ProbePaths,
        health: Option<(Option<u64>, bool, ProbeErrorCode)>,
        ephemeral: Option<&E2bSnapshot>,
    ) -> Self {
        self.apply_e2b(cache, paths, health, ephemeral);
        self
    }
    fn apply_e2b(
        &mut self,
        cache: &PersistedCacheV1,
        paths: &ProbePaths,
        health: Option<(Option<u64>, bool, ProbeErrorCode)>,
        ephemeral: Option<&E2bSnapshot>,
    ) {
        match read_and_validate_e2b_config(&paths.e2b_config_path) {
            Ok(cfg) => {
                let matched_health = health.filter(|(scope, _, _)| *scope == cfg.scope_tag);
                let stale = matched_health.is_some_and(|(_, st, _)| st);
                let diag = matched_health.map(|(_, _, code)| code);
                let data = if let Some(cached) = matching_cached_e2b(cache, paths).ok().flatten() {
                    serde_json::to_value(cached).unwrap_or(Value::Null)
                } else if cfg.scope_tag.is_none()
                    && let Some(ephem) = ephemeral.filter(|e| e.scope_tag.is_none() && e.has_data())
                {
                    json!({
                        "has_project": ephem.has_project,
                        "credit_state_ok": ephem.credit_state_ok,
                        "remaining_usd": ephem.remaining_usd,
                        "ledger_balance_usd": ephem.ledger_balance_usd,
                        "total_granted_usd": ephem.total_granted_usd,
                        "month_to_date_usd": ephem.month_to_date_usd,
                        "today_utc_used_usd": ephem.today_utc_used_usd,
                        "lifetime_used_usd": ephem.lifetime_used_usd,
                        "lifetime_vcpu_usd": ephem.lifetime_vcpu_usd,
                        "lifetime_ram_usd": ephem.lifetime_ram_usd,
                        "today_sandboxes": ephem.today_sandboxes,
                        "month_sandboxes": ephem.month_sandboxes,
                        "lifetime_sandboxes": ephem.lifetime_sandboxes,
                        "running_sandboxes": ephem.running_sandboxes,
                        "paused_sandboxes": ephem.paused_sandboxes,
                        "nearest_expires_at_ms": ephem.nearest_expires_at_ms,
                        "daily_30d": ephem.daily_30d,
                        "invoices": ephem.invoices,
                    })
                } else {
                    Value::Null
                };
                self.e2b = json!({
                    "has_project": cfg.project_id.is_some(),
                    "stale": stale,
                    "diag": diag.map(ProbeErrorCode::as_code),
                    "data": data,
                });
                if self.tab == ProviderTab::E2b
                    && self.message.is_empty()
                    && let Some(code) = diag
                {
                    self.message = e2b_diag_message(stale, code).into();
                }
            }
            Err(code) => {
                self.e2b = json!({
                    "has_project": false,
                    "stale": false,
                    "diag": code.as_code(),
                    "data": Value::Null,
                });
                if self.tab == ProviderTab::E2b && self.message.is_empty() {
                    self.message = e2b_diag_message(false, code).into();
                }
            }
        }
    }
    /// Labels are joined only in memory, never written to the statistics cache.
    pub fn with_model_stats(
        mut self,
        stats: &PersistedModelStatsV1,
        cache: &PersistedCacheV1,
        list: &Accounts,
    ) -> Self {
        let selected = resolve_effective_ag_tag(stats, cache);
        let mut labels = std::collections::BTreeMap::new();
        labels.insert(LOCAL_CLI_ACCOUNT_TAG, "Local CLI / IDE".to_owned());
        for row in &list.rows {
            if row.provider == ProviderTab::Antigravity {
                labels.insert(hash_account_tag("antigravity", &row.id), row.label.clone());
            }
        }
        for tag in stats.dbs.values().map(|d| d.account_tag).chain([selected]) {
            labels
                .entry(tag)
                .or_insert_with(|| format!("Orca · {:08x}", tag as u32));
        }
        let mut scopes = Vec::new();
        for (tag, label) in labels {
            let mut view = json!(summarize_scope(stats, tag));
            // A u64 sent as a JS number would round and conflate distinct scopes.
            view["id"] = json!(format!("{tag:016x}"));
            view["label"] = json!(label);
            scopes.push(view);
        }
        self.model_stats = json!({"selected":format!("{selected:016x}"),"scopes":scopes});
        self
    }
}

pub fn encode_js_state_call(state: &Value) -> String {
    let payload = state
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    format!("window.showQuotas?.({payload})")
}
pub fn popover_html() -> String {
    r##"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'nonce-quota'; style-src 'unsafe-inline'; font-src data:; connect-src 'none'; img-src 'none'; frame-src 'none'; form-action 'none'; base-uri 'none'">
<style>
@font-face{font-family:Icons;src:url(data:font/woff;base64,__WOFF__) format("woff")}
:root{color-scheme:light dark;--line:#80858f38;--muted:#6d737e;--accent:#155cb6;--hover:#7386a616;--paper:#fafbfc;--ink:#22262c}
@media(prefers-color-scheme:dark){:root{--muted:#a0a8b5;--ink:#ededf0;--paper:#202226;--accent:#8ec0ff;--hover:#aebddd17}}
*{box-sizing:border-box}body{margin:0;color:var(--ink);font:13px -apple-system,system-ui,sans-serif;font-variant-numeric:tabular-nums;overflow:auto}
main{padding:14px 16px 12px;border:1px solid var(--line);border-radius:15px;background:var(--paper)}
nav,.row,.line,footer{display:flex;align-items:center;gap:6px}.row,.line,footer{justify-content:space-between}
button{font:inherit;cursor:pointer;border:0;border-radius:7px;background:transparent;color:inherit;padding:5px 7px;white-space:nowrap}
button:hover:not(:disabled),button[aria-pressed=true]{background:var(--hover);color:var(--accent)}button:disabled{cursor:default;opacity:.55}
button:focus-visible{outline:2px solid var(--accent)}nav{gap:2px;margin:0 -5px 12px;border-bottom:1px solid var(--line);padding-bottom:10px}
nav button{font-weight:560}i{font:14px Icons;margin-right:4px}nav > button:last-child{margin-left:auto;font-size:17px}
h2{font-size:13px;margin:0}small,.note,.meta{color:var(--muted);font-size:11px;line-height:1.5}
.mode{border:1px solid var(--line);border-radius:8px;padding:1px;font-size:11px}
.mode button{padding:3px 9px}.pool{padding:7px 0}.line{align-items:baseline}.track{height:6px;border-radius:5px;overflow:hidden;background:var(--line);margin-top:5px}
.fill{height:100%;border-radius:inherit;background:#31a879}.warn{background:#dd952b}.danger{background:#dc5656}
.section{margin-top:10px;padding-top:12px;border-top:1px solid var(--line)}.accounts{max-height:190px;overflow:auto}
.account{padding:9px 0;gap:11px}.account+.account{border-top:1px solid var(--line)}.detail{min-width:0;flex:1}
.name{overflow:hidden;white-space:nowrap;text-overflow:ellipsis;font-weight:540}.action{color:var(--accent);background:var(--hover)}
.note{margin:7px 0 1px}.meta{margin-top:4px;overflow-wrap:anywhere}footer{margin-top:9px}.status{color:var(--accent)}

:root{--green:#22865d;--violet:#8266c5;--faint:#989fa918;--hot:#126ac1}
@media(prefers-color-scheme:dark){:root{--green:#5ed49c;--hot:#77bdfb;--violet:#ba9fe8}}
nav .identity{margin-left:auto;max-width:230px;min-width:0;font-size:12px}
nav > button:last-child{margin-left:5px}
.tabs{display:flex;gap:1px;padding:2px;border-radius:9px;background:var(--faint)}
.tabs button{font-weight:550;padding:5px 12px}
.tabs [aria-pressed=true]{background:var(--paper);box-shadow:0 1px 4px #0002}
.pills,.filters{display:flex;align-items:center;gap:6px;overflow:auto;padding:2px}
.rateCombo{margin-left:auto;flex-shrink:0}
.priceOpt{display:flex !important;align-items:flex-start;justify-content:space-between;gap:12px;height:auto !important;padding:6px 10px !important;white-space:normal !important;line-height:1.35}
.priceOpt span:first-child{white-space:nowrap;font-weight:550;flex-shrink:0}
.priceOpt span:last-child{color:var(--muted);font-size:11px;text-align:right;white-space:normal;overflow-wrap:anywhere}
.modelsList{max-height:208px;overflow:auto;margin-top:4px}
.modelHead,.modelRow{display:grid;grid-template-columns:minmax(0,1fr) 52px 72px 58px 78px;align-items:center;gap:8px}
.modelHead{color:var(--muted);font-size:11px;padding:4px 0 5px;border-bottom:1px solid var(--line);position:sticky;top:0;background:var(--paper)}
.modelRow{padding:6px 0;font-size:12px}.modelRow+.modelRow{border-top:1px solid var(--line)}
.modelHead span:not(:first-child),.modelRow span:not(:first-child){text-align:right;overflow-wrap:anywhere}
.modelRow .mCost{font-weight:560}
.pills button,.combo{font-size:12px;border-radius:14px;background:var(--faint)}
.combo{max-width:200px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;padding:6px 10px;text-align:left}
.combo:after{content:'⌄';float:right;margin-left:7px;color:var(--muted)}
.kpis,.metrics{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:8px;margin-top:10px}
.kpi,.metric,.contextCard,.orchestratorRow,.subagentRow{padding:10px 11px;min-width:0;border:1px solid var(--line);border-radius:11px}
.kpi strong,.metric strong{font-size:16px;display:block;margin:4px 0 3px;overflow-wrap:anywhere;font-weight:610}
.spark{height:24px;display:block;width:100%;margin-top:6px}
.spark polyline{stroke:var(--accent);stroke-width:1.6;stroke-linejoin:round;fill:none;vector-effect:non-scaling-stroke}
.heatmap{display:grid;grid-auto-flow:column;gap:2px;margin-top:8px}
.heatmap{grid-template:repeat(7,7px)/repeat(53,1fr)}
.heat{display:block;min-width:0;border-radius:1.5px;background:var(--line)}
.heat[data-outside=true]{background:repeating-linear-gradient(135deg,transparent,transparent 2px,var(--line) 2px,var(--line) 3px)}
.contextCard,.orchestratorRow,.subagentRow{margin:9px 0}.contextCard{background:var(--faint)}
.orchestratorRow{border-style:dashed}.children{max-height:310px;overflow:auto}
.sliceBar{display:flex;height:8px;border-radius:5px;overflow:hidden;margin:8px 0;background:var(--line)}
.legend{display:grid;grid-template-columns:1fr 1fr;gap:4px 14px;font-size:11px}
.dot{width:7px;height:7px;border-radius:50%;display:inline-block;margin-right:5px}
.legend span:last-child{color:var(--muted)}.metric strong{font-size:14px}
@media(max-width:455px){.modelHead,.modelRow{grid-template-columns:minmax(0,1fr) 44px 62px 50px 68px;gap:6px}.combo{max-width:145px}.tabs button{padding-inline:8px}.kpi strong{font-size:14px}}
nav button{padding-inline:5px;font-size:12px}
.dd-trigger{max-width:210px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;text-align:left;background:var(--hover);color:var(--accent)}
.dd-trigger::before{content:"▾";float:right;margin-left:5px}
#dd-portal{position:fixed;z-index:9;overflow:auto;width:max-content;padding:4px;border:1px solid var(--line);border-radius:9px;background:var(--paper);box-shadow:0 5px 20px #0002}
#dd-portal button{display:block;text-align:left;width:100%;overflow:hidden;text-overflow:ellipsis}
#dd-portal [aria-selected=true]{background:var(--hover);color:var(--accent)}
.routes{max-height:250px;overflow:auto}.route{padding:8px 0}.route+.route{border-top:1px solid var(--line)}
.route .line{overflow-wrap:anywhere}.route strong{flex-shrink:0}.route .fill{background:var(--accent)}
/*__POPOVER_EXTRA_CSS__*/
</style></head><body><main id="panel" aria-label="Quota Bar"></main>
<div id="dd-portal" role="listbox" aria-label="统计范围" hidden></div>
<script nonce="quota">
'use strict';
const root=document.getElementById('panel');
const send=(action,args={})=>window.webkit.messageHandlers.quotaBar.postMessage(JSON.stringify({action,...args}));
function el(tag,cls,text){const n=document.createElement(tag);if(cls)n.className=cls;if(text!=null)n.textContent=text;return n}
function button(label,fn,pressed,disabled=false){
 const b=el('button','',label);b.type='button';b.disabled=disabled;b.onclick=fn;
 if(pressed!==undefined)b.setAttribute('aria-pressed',String(pressed));return b
}
let state,tab,used=false,viewScopeId;
const names={antigravity:'Antigravity',codex:'Codex',kiro:'Kiro',opencode:'OpenCode',e2b:'E2B'};
const number=n=>n.toLocaleString('en-US',{maximumFractionDigits:1});
const pct=p=>Math.max(0,Math.min(100,100-p.used*100/p.limit));
const value=p=>p.limit>0?Math.round(used?100-pct(p):pct(p))+'%':number(p.used)+' used';
const portal=document.getElementById('dd-portal');
let opener,view,period='30d',account='all',metric=0,page=0,tick;
const icons={antigravity:'\ue900',codex:'\ue901',kiro:'\ue902',opencode:'\ue903',e2b:'\ue904'};
const colors=['#6395e5','#4ab99c','#ebaf56','#9d83d9','#939da9','#db7998','#30aac0'];
const ratio=(x,y)=>y?Math.max(0,Math.min(100,100*x/y)):0;
const measure=(x,approx=false,unit='')=>x==null?'—':(approx?'≈':'')+number(x)+unit;
function tokens(n,approx=false){
 if(n==null)return '—';
 const p=approx?'≈':'';
 if(n<1000)return p+Math.round(n).toString();
 if(n<1e6){const k=Math.round(n/100)/10;return k>=1000?p+'1.00M':p+k.toFixed(1)+'k'}
 if(n<1e8){const m=Math.round(n/1e4)/100;return m>=100?p+'100.0M':p+m.toFixed(2)+'M'}
 const m=Math.round(n/1e5)/10;
 return p+m.toLocaleString('en-US',{minimumFractionDigits:1,maximumFractionDigits:1})+'M'
}
const money=(n,approx)=>{
 if(n==null)return '—';
 const d=n>0&&n<0.01?4:2;
 return (approx?'≈':'')+'$'+n.toLocaleString('en-US',{minimumFractionDigits:d,maximumFractionDigits:d})
};
window.formatCompactTokens=tokens;
window.formatMoney=money;
function compactCount(n){
 if(!Number.isFinite(n)||n<0)return '—';
 if(n<1e4)return number(n);
 if(n<999950)return number(n/1e3)+'k';
 return (n/1e6).toLocaleString('en-US',{maximumFractionDigits:2})+'M'
}
function durationMs(ms,approx=false){
 if(!Number.isFinite(ms)||ms<0)return '—';
 const prefix=approx?'≈':'',tenths=Math.round(ms/100),seconds=Math.round(ms/1000),minutes=Math.round(ms/60000);
 if(Math.round(ms)<1000)return prefix+Math.round(ms)+'ms';
 if(tenths<600)return prefix+number(tenths/10)+'s';
 if(seconds<3600)return prefix+Math.floor(seconds/60)+'m '+seconds%60+'s';
 if(minutes<1440)return prefix+Math.floor(minutes/60)+'h '+minutes%60+'m';
 const hours=Math.round(ms/3600000);
 return prefix+Math.floor(hours/24)+'d '+hours%24+'h'
}
window.formatDurationMs=durationMs;window.formatCompactCount=compactCount;
function computeListboxPlacement(r,size,card,padPx,gapPx){
 const lo=card.left+padPx,hi=card.right-padPx;
 const width=Math.min(hi-lo,Math.max(size.width,r.width));
 const left=Math.max(lo,Math.min(r.left,hi-width));
 const above=r.top-gapPx-Math.max(0,card.top);
 const below=Math.min(card.bottom,window.innerHeight)-r.bottom-gapPx;
 const up=below<size.height&&above>below;
 const height=Math.min(size.height,Math.max(0,up?above:below));
 return {width,left,height,top:up?r.top-gapPx-height:r.bottom+gapPx}
}
window.computeListboxPlacement=computeListboxPlacement;
function closeMenu(focus=false){
 if(!opener)return;
 const old=opener;opener=null;
 old.setAttribute('aria-expanded','false');portal.hidden=true;portal.replaceChildren();send('Dropdown',{open:false});if(focus)old.focus()
}
function priceMenu(ordered){
 const options=ordered.map(d=>[d.family,d.detail||d.short]);
 return combo('模型价格',options,null,null)
}
function combo(label,values,current,choose){
 const prices=choose===null;
 const caption=prices?label:values.find(x=>x[0]===current)?.[1]||values[0][1];
 const b=button(caption,()=>{
   const same=opener===b;closeMenu();if(same)return;
   opener=b;b.setAttribute('aria-expanded','true');portal.setAttribute('aria-label',label);
   const opts=values.map(([id,title],i)=>{
     const entry=button(prices?'':title,()=>{
       if(prices){closeMenu(true);return}
       choose(id);closeMenu();draw();document.getElementById(b.id)?.focus?.()
     });
     if(prices){
       const detail=title.startsWith(id+':')?title.slice(id.length+1).trim():title;
       entry.className='priceOpt';entry.append(el('span','',id),el('span','',detail))
     }
     entry.setAttribute('role','option');entry.setAttribute('aria-selected',String(id===current));
     entry.tabIndex=-1;entry.title=title;
     entry.onkeydown=e=>{
       const n={ArrowUp:i-1,ArrowDown:i+1,Home:0,End:values.length-1}[e.key];
       if(n!=null){e.preventDefault();opts[(n+opts.length)%opts.length].focus()}
     };return entry
   });
   portal.replaceChildren(...opts);Object.assign(portal.style,{height:'auto',width:'max-content',top:'0',left:'0'});
   portal.hidden=false;
   const cardRect=root.getBoundingClientRect();
   portal.style.maxWidth=prices?Math.max(160,cardRect.right-cardRect.left-32)+'px':'';
   const m=computeListboxPlacement(b.getBoundingClientRect(),portal.getBoundingClientRect(),cardRect,16,2);
   for(const key of ['top','left','width','height'])portal.style[key]=m[key]+'px';
   send('Dropdown',{open:true});
   opts[Math.max(0,values.findIndex(x=>x[0]===current))].focus()
 });
 b.title=caption;b.id='combo-'+label;b.className=prices?'combo rateCombo':'combo';b.setAttribute('role','combobox');
 b.setAttribute('aria-controls','dd-portal');b.setAttribute('aria-haspopup','listbox');
 b.setAttribute('aria-label',prices?label:label+'：'+caption);b.setAttribute('aria-expanded','false');
 b.onkeydown=e=>{if(e.key==='ArrowDown'||e.key==='ArrowUp'){e.preventDefault();b.onclick()}};
 return b
}
document.addEventListener('pointerdown',e=>{if(opener&&!opener.contains(e.target)&&!portal.contains(e.target))closeMenu()});
window.addEventListener('resize',()=>closeMenu());
window.addEventListener('scroll',()=>closeMenu());
function status(s,text){
 const foot=el('footer'),note=el('div','note',text);note.setAttribute('role','status');
 foot.append(note,button('↻ 刷新',()=>send('RefreshTelemetry'),undefined,s.loading));root.append(foot)
}
function range(s,now){
 const day=86400000,d=new Date(now);d.setHours(0,0,0,0);const today=+d;
 if(period==='yesterday')return [today-day,today];
 const reset=s.pools[tab]?.find(p=>/7d/.test(p.name)&&p.reset>now)?.reset;
 const starts={all:now-371*day,today,'24h':now-day,week:today-((d.getDay()+6)%7)*day,
 month:new Date(d.getFullYear(),d.getMonth(),1).getTime(),'30d':today-29*day,weekly:reset?reset-7*day:now-7*day};
 return [starts[period],now]
}
const buckets=(n=32)=>Array(n).fill(0);
/*__POPOVER_VIEWS_JS__*/
function draw(){
 closeMenu();if(tick!=null){window.clearInterval?.(tick);tick=null}
 const s=state,locked=s.loading||!s.host_cli_available;
 const nav=el('nav'),tabs=el('div','tabs'),session=tab==='session';
 const sub=session?[['contextWindow','上下文窗口'],['sessionStats','会话统计']]:tab==='opencode'?[['analytics','统计']]:tab==='e2b'?[['quota','额度']]:[['quota','额度'],['analytics','统计']];
 if(tab==='antigravity')sub.push(['models','模型']);
 for(const [key,label] of sub)tabs.append(button(label,()=>{
   if(view!==key){view=key;send('SetSubView',{view});draw()}
 },view===key));
 const identity=el('div','identity name',session?s.telemetry?.active_session?.title||'当前会话':names[tab]);
 if(icons[tab])identity.prepend(el('i','',icons[tab]));nav.append(tabs,identity);
 const close=button('×',()=>send('Close'));close.setAttribute('aria-label','关闭');nav.append(close);
 root.replaceChildren(nav);
 if(session){drawSession(s);return}
 if(tab==='e2b'){drawE2b(nav,s);return}
 if(view==='analytics'){drawAnalytics(s);return}
 if(view==='models'){drawModels(nav,s);return}
 const head=el('div','row'),mode=el('div','mode');
 mode.append(button('Left',()=>{used=false;draw()},!used),button('Used',()=>{used=true;draw()},used));
 head.append(el('h2','',names[tab]+' · 额度'),mode);root.replaceChildren(nav,head);
 const pools=s.pools[tab]||[];
 if(!pools.length)root.append(el('p','note',s.loading?'读取中…':'暂无已核实的额度，点击刷新重试。'));
 for(const p of pools){
  const row=el('section','pool'),line=el('div','line'),label=el('div','',p.name);
  if(p.countdown)label.append(el('small','',' · '+p.countdown+' 重置'+(p.clock?' ('+p.clock+')':'')));
  const counts=tab==='kiro'&&p.limit>0?number(used?p.used:Math.max(0,p.limit-p.used))+'/'+number(p.limit)+' · ':'';
  line.append(label,el('strong','',counts+value(p)));row.append(line);
  if(p.limit>0){
   const left=Math.round(pct(p)),track=el('div','track'),fill=el('div','fill'+(left<=s.danger_remaining_pct?' danger':left<=s.warn_remaining_pct?' warn':''));
   fill.style.width=(used?100-pct(p):pct(p))+'%';track.append(fill);row.append(track)
  }root.append(row)
 }
 if(tab==='kiro'&&s.uncombined)root.append(el('p','note','Total: uncombined · 独立额度不合并计算'));
 const section=el('div','section'),rows=el('div','accounts');
 if(tab!=='kiro'){
   section.append(el('h2','','账号对比'));
   for(const r of s.rows.filter(r=>r.provider===tab)){
     const row=el('div','row account'),detail=el('div','detail');
     detail.append(el('div','name',r.label),el('div','meta',r.pools.map(p=>p.name+' '+value(p)).join(' · ')||'—'));
     if(!r.active)detail.append(el('small','',r.age==null?'Host snapshot · 暂无时间':'Host snapshot · '+r.age+'m ago'));
     const action=button(r.active?'当前':'切换',()=>send('Select',{provider:tab,id:r.id}),undefined,locked||r.active);
     action.className='action';row.append(detail,action);rows.append(row)
   }
   section.append(rows,el('p','note','仅影响后续新会话。正在运行的终端不会换号。'))
 }
 if(tab==='antigravity')section.append(el('p','note','新增账号：在 Orca 设置 → AI Provider Accounts 中保存当前 agy 登录。'));
 else{
   const login=button(tab==='kiro'?'在终端登录 Kiro':'在终端添加 Codex 账号',()=>send('Login',{provider:tab}),undefined,locked);
   login.className='action';section.append(login,el('p','note','点击后将在当前本机工作树创建并聚焦交互终端。'))
 }
 root.append(section);
 const foot=el('footer'),status=el('div','note status',s.message||(!s.host_cli_available?'未找到可用的 Orca CLI，仅显示本地额度。':s.loading?'正在读取…':''));
 status.setAttribute('role','status');foot.append(status,button('↻ 刷新',()=>send('Refresh'),undefined,s.loading));root.append(foot)
}
window.showQuotas=s=>{
 if(typeof s.telemetry==='string'){try{s.telemetry=JSON.parse(s.telemetry)}catch{s.telemetry=null}}
 if(!state||s.reopen||s.tab!==tab){
   tab=s.tab;used=s.mode==='used';view=s.view||(tab==='session'?'contextWindow':tab==='opencode'?'analytics':'quota');
   account='all';page=0
 }
 if(state?.telemetry?.active_session?.title!==s.telemetry?.active_session?.title)page=0;
 if(s.reopen||s.model_stats?.selected!==state?.model_stats?.selected)viewScopeId=undefined;
 state=s;draw()
};
document.addEventListener('keydown',e=>{
 if(e.key==='Tab'&&opener)closeMenu(true);
 if(e.key==='Escape'){
   if(opener){e.preventDefault();e.stopPropagation();closeMenu(true)}else send('Close')
 }
});
new ResizeObserver(()=>send('ResizeHeight',{height:Math.ceil(root.getBoundingClientRect().height)})).observe(root);
send('Ready');
</script></body></html>"##
        .replace(
            "/*__POPOVER_EXTRA_CSS__*/",
            crate::popover_views::POPOVER_EXTRA_CSS,
        )
        .replace(
            "/*__POPOVER_VIEWS_JS__*/",
            crate::popover_views::POPOVER_VIEWS_JS,
        )
        .replace("__WOFF__", PROVIDER_ICONS_WOFF_BASE64)
}
