//! Entirely local WKWebView document. No account data is interpolated into HTML.
use crate::agy_models::{
    LOCAL_CLI_ACCOUNT_TAG, PersistedModelStatsV1, resolve_effective_ag_tag, summarize_scope,
};
use crate::cache::{PersistedAgCacheV1, PersistedCacheV1, PersistedCodexCacheV1};
use crate::icon_font_data::PROVIDER_ICONS_WOFF_BASE64;
use crate::model::{
    CollectConfig, ProviderTab, format_local_reset_clock, format_reset_countdown, hash_account_tag,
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
    Dropdown { open: bool },
    Tab { provider: ProviderTab },
    Close,
    ResizeHeight { height: u32 },
    Refresh,
    Select { provider: ProviderTab, id: String },
    Login { provider: ProviderTab },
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
    pub model_stats: Value,
    pub rows: Vec<Value>,
    pub mode: crate::model::DisplayMode,
    pub warn_remaining_pct: u8,
    pub danger_remaining_pct: u8,
    pub host_cli_available: bool,
    pub loading: bool,
    pub message: String,
    pub uncombined: bool,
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
                "active":account.active,"pools":pools,"age":updated.filter(|t|*t>0).map(|t|now.saturating_sub(t).max(0)/60000)}));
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
            mode: cfg.display_mode,
            warn_remaining_pct: cfg.warn_remaining_pct,
            danger_remaining_pct: cfg.danger_remaining_pct,
            host_cli_available: available,
            loading: false,
            message: String::new(),
            uncombined,
            model_stats: Value::Null,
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
nav button{font-weight:560}i{font:14px Icons;margin-right:4px}nav button:last-child{margin-left:auto;font-size:17px}
h2{font-size:13px;margin:0}small,.note,.meta{color:var(--muted);font-size:11px;line-height:1.5}
.mode{border:1px solid var(--line);border-radius:8px;padding:1px;font-size:11px}
.mode button{padding:3px 9px}.pool{padding:7px 0}.line{align-items:baseline}.track{height:6px;border-radius:5px;overflow:hidden;background:var(--line);margin-top:5px}
.fill{height:100%;border-radius:inherit;background:#31a879}.warn{background:#dd952b}.danger{background:#dc5656}
.section{margin-top:10px;padding-top:12px;border-top:1px solid var(--line)}.accounts{max-height:190px;overflow:auto}
.account{padding:9px 0;gap:11px}.account+.account{border-top:1px solid var(--line)}.detail{min-width:0;flex:1}
.name{overflow:hidden;white-space:nowrap;text-overflow:ellipsis;font-weight:540}.action{color:var(--accent);background:var(--hover)}
.note{margin:7px 0 1px}.meta{margin-top:4px;overflow-wrap:anywhere}footer{margin-top:9px}.status{color:var(--accent)}
nav button{padding-inline:5px;font-size:12px}
.dd-trigger{max-width:210px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;text-align:left;background:var(--hover);color:var(--accent)}
.dd-trigger::before{content:"▾";float:right;margin-left:5px}
#dd-portal{position:fixed;z-index:9;overflow:auto;width:max-content;padding:4px;border:1px solid var(--line);border-radius:9px;background:var(--paper);box-shadow:0 5px 20px #0002}
#dd-portal button{display:block;text-align:left;width:100%;overflow:hidden;text-overflow:ellipsis}
#dd-portal [aria-selected=true]{background:var(--hover);color:var(--accent)}
.routes{max-height:250px;overflow:auto}.route{padding:8px 0}.route+.route{border-top:1px solid var(--line)}
.route .line{overflow-wrap:anywhere}.route strong{flex-shrink:0}.route .fill{background:var(--accent)}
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
let state,tab,used=false,viewScopeId,opener;
const names={antigravity:'Antigravity',models:'后缀统计',codex:'Codex',kiro:'Kiro'};
const icons={antigravity:'\ue900',models:'\ue900',codex:'\ue901',kiro:'\ue902'};
const portal=document.getElementById('dd-portal');
function closeMenu(restore=false){
 if(!opener)return;
 opener.setAttribute('aria-expanded','false');
 if(restore)opener.focus();
 opener=undefined;portal.hidden=true;portal.replaceChildren();
 send('Dropdown',{open:false})
}
function toggleMenu(trigger,scopes,current){
 if(opener){closeMenu(true);return}
 opener=trigger;trigger.setAttribute('aria-expanded','true');
 const options=scopes.map(({id,label},index)=>{
   const option=button(label,()=>{viewScopeId=id;draw();scopeTrigger.focus()});
   option.setAttribute('role','option');option.setAttribute('aria-selected',String(current.id===id));
   option.tabIndex=-1;option.title=label;
   option.onkeydown=e=>{
     const next={ArrowDown:index+1,ArrowUp:index-1,Home:0,End:options.length-1}[e.key];
     if(next!==undefined){e.preventDefault();options[(next+options.length)%options.length].focus()}
   };
   return option
 });
 portal.replaceChildren(...options);
 const card=root.getBoundingClientRect(),r=trigger.getBoundingClientRect();
 const left=card.left+16,right=card.right-16,below=window.innerHeight-r.bottom-2,above=r.top-2;
 const flip=below<120&&above>below;
 Object.assign(portal.style,{minWidth:r.width+'px',maxWidth:(right-left)+'px',
   maxHeight:Math.max(0,(flip?above:below)-5)+'px',left:left+'px',
   top:flip?'auto':(r.bottom+2)+'px',bottom:flip?(window.innerHeight-above)+'px':'auto'});
 portal.hidden=false;
 portal.style.left=Math.max(left,Math.min(r.left,right-portal.getBoundingClientRect().width))+'px';
 send('Dropdown',{open:true});options[scopes.indexOf(current)].focus()
}
document.addEventListener('pointerdown',e=>{if(opener&&!opener.contains(e.target)&&!portal.contains(e.target))closeMenu()});
window.addEventListener('resize',()=>closeMenu());
window.addEventListener('scroll',()=>closeMenu());
let scopeTrigger;
function drawModels(nav,s){
 const stats=s.model_stats,scopes=stats?.scopes||[];
 const scope=scopes.find(r=>r.id===viewScopeId)||scopes.find(r=>r.id===stats.selected)||scopes[0];
 const head=el('div','row');
 head.append(el('h2','','实际下发模型'));
 root.replaceChildren(nav,head);
 if(scope){
   const trigger=button(scope.label,()=>toggleMenu(trigger,scopes,scope));
   scopeTrigger=trigger;trigger.className='dd-trigger';trigger.title=scope.label;
   trigger.setAttribute('aria-label','统计范围：'+scope.label);
   trigger.setAttribute('aria-expanded','false');trigger.setAttribute('aria-haspopup','listbox');
   trigger.setAttribute('aria-controls','dd-portal');
   trigger.onkeydown=e=>{if(['ArrowUp','ArrowDown'].includes(e.key)){e.preventDefault();trigger.onclick()}};
   head.append(trigger)
 }
 if(scope?.entries?.length){
   root.append(el('p','meta','已记录 '+number(scope.total)+' 次请求'+(scope.latest_model?' · 近期 '+scope.latest_model:'')));
   const rows=el('div','routes');
   for(const entry of scope.entries){
     const row=el('section','route'),line=el('div','line'),track=el('div','track'),fill=el('div','fill');
     line.append(el('span','',entry.raw_model),el('strong','',number(entry.count)+' 次'));
     fill.style.width=entry.total_pct+'%';track.append(fill);
     row.append(line,track,el('div','meta','全部 '+number(entry.total_pct)+'% · 同系列 '+number(entry.family_pct)+'%'));
     rows.append(row)
   }
   root.append(rows)
 }else root.append(el('p','note',s.loading?'正在读取…':'该范围暂无可核实的模型记录。'));
 if(scope?.incomplete)root.append(el('p','note','仅显示部分记录，下次刷新将继续读取。'));
 const foot=el('footer'),status=el('div','note','仅查看统计，不更改账号。近期按本机库更新时间估算。');
 foot.append(status,button('↻ 刷新',()=>send('Refresh'),undefined,s.loading));root.append(foot)
}
const number=n=>n.toLocaleString('en-US',{maximumFractionDigits:1});
const pct=p=>Math.max(0,Math.min(100,100-p.used*100/p.limit));
const value=p=>p.limit>0?Math.round(used?100-pct(p):pct(p))+'%':number(p.used)+' used';
function draw(){
 closeMenu();
 const s=state,locked=s.loading||!s.host_cli_available;
 const nav=el('nav');
 Object.keys(names).forEach(key=>{
  const b=button(names[key],()=>{tab=key;send('Tab',{provider:key});draw()},key===tab);
  b.prepend(el('i','',icons[key]));nav.append(b)
 });
 const close=button('×',()=>send('Close'));close.setAttribute('aria-label','关闭');nav.append(close);
 if(tab==='models'){drawModels(nav,s);return}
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
 if(!state||s.reopen){tab=s.tab;used=s.mode==='used'}
 if(s.reopen||s.model_stats?.selected!==state?.model_stats?.selected)viewScopeId=undefined;
 state=s;draw()
};
document.addEventListener('keydown',e=>{
 if(e.key==='Tab'&&opener)closeMenu(true);
 if(e.key==='Escape'){
   if(opener){e.preventDefault();e.stopPropagation();closeMenu(true)}
   else send('Close')
 }
});
new ResizeObserver(()=>send('ResizeHeight',{height:Math.ceil(root.getBoundingClientRect().height)})).observe(root);
send('Ready');
</script></body></html>"##.replace("__WOFF__",PROVIDER_ICONS_WOFF_BASE64)
}
