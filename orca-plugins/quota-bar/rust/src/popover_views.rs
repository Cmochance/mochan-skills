//! Cross-platform extra CSS and view renderers embedded into `popover_html()`.

pub const POPOVER_EXTRA_CSS: &str = r##"
.e2bBars{display:grid;grid-template-columns:repeat(30,minmax(0,1fr));align-items:end;gap:2px;height:44px;margin-top:8px;padding:4px 0;border-bottom:1px solid var(--line)}
.e2bBar{display:flex;align-items:flex-end;height:100%;min-width:0}
.e2bBarFill{width:100%;min-height:2px;border-radius:2px 2px 0 0;background:var(--accent);opacity:.85}
.e2bBarFill.zero{background:var(--line);opacity:.6}
.invList{max-height:140px;overflow:auto;margin-top:4px}
.invHead,.invRow{display:grid;grid-template-columns:76px 52px minmax(0,1fr) minmax(0,1fr) minmax(0,1fr);align-items:center;gap:6px}
.invHead{color:var(--muted);font-size:11px;padding:4px 0 5px;border-bottom:1px solid var(--line);position:sticky;top:0;background:var(--paper)}
.invRow{padding:5px 0;font-size:11.5px}.invRow+.invRow{border-top:1px solid var(--line)}
.invHead span:nth-child(n+3),.invRow span:nth-child(n+3){text-align:right;overflow-wrap:anywhere}
"##;

pub const POPOVER_VIEWS_JS: &str = r##"
function drawModels(nav,s){
 const stats=s.model_stats,scopes=stats?.scopes||[];
 const scope=scopes.find(r=>r.id===viewScopeId)||scopes.find(r=>r.id===stats.selected)||scopes[0];
 const head=el('div','row');
 head.append(el('h2','','Antigravity · 模型'));
 root.replaceChildren(nav,head);
 if(scope){
   const trigger=combo('统计范围',scopes.map(r=>[r.id,r.label]),scope.id,id=>viewScopeId=id);
   trigger.className='dd-trigger';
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
function drawAnalytics(s){
 const points=s.telemetry?.providers?.[tab]||[],filters=el('div','filters');
 const periods=[['weekly','本轮周额度'],['today','今天'],['24h','近 24 小时'],['yesterday','昨天'],['week','本周'],['month','本月'],['30d','近 30 天'],['all','全部']];
 const isOc=tab==='opencode',accLabel=isOc?'渠道':'账号';
 const accounts=new Map([['all',isOc?'全部渠道':'全部账号']]);
 const ocProvs=s.telemetry?.opencode_providers||{};
 const tags=new Map(s.rows.filter(r=>r.provider===tab).map(r=>[r.tag,r.label]));
 for(const row of points){
  const key=row[1]||'__unattributed__';
  if(!accounts.has(key))accounts.set(key,row[1]?(isOc?ocProvs[key]||'渠道 · '+key.slice(-6):tags.get(key)||'账号 · '+key.slice(-6)):'未归属')
 }
 if(!accounts.has(account))account='all';
 filters.append(combo('周期',periods,period,x=>period=x),combo(accLabel,[...accounts],account,x=>account=x));
 const now=Date.now(),[start,end]=range(s,now),span=Math.max(1,end-start),limit=now-90*86400000;
 const spark=[buckets(),buckets(),buckets()],heat=buckets(371),seen=buckets(371),models=new Map(),hitRates=new Map();
 const modelRates=s.telemetry?.model_rates||{};
 const fallbackRateKey=m=>{
  if(!m||typeof m!=='string')return null;
  const lo=m.toLowerCase();
  if(modelRates[lo])return lo;
  for(const k of Object.keys(modelRates)){if(lo===k||lo.startsWith(k+'-'))return k}
  return null
 };
 let total=0,requests=0,errors=0,fresh=0,cached=0,usd=0,priced=0;
 const slot=(t,n)=>Math.min(n-1,Math.max(0,Math.floor((t-start)/span*n)));
 for(const r of points){
   const [t,tag,model,count,input,hit]=r,cost=r[6],rateKey=typeof r[7]==='string'?r[7]:null,fail=Boolean(r[8]);
   if(t<start||t>end||account!=='all'&&account!==(tag||'__unattributed__'))continue;
   const k=slot(t,32),i=slot(t,371);
   requests++;total+=count;fresh+=input;cached+=hit;if(fail)errors++;
   spark[0][k]++;spark[1][k]+=count;
   if(cost!=null){
     priced++;usd+=cost;spark[2][k]+=cost;
     const rk=rateKey||fallbackRateKey(model);
     if(rk&&modelRates[rk])hitRates.set(rk,(hitRates.get(rk)||0)+count)
   }
   if(metric!==2||cost!=null){heat[i]+=[count,1,cost][metric];seen[i]++}
   if(!models.has(model))models.set(model,{name:model,n:0,tokens:0,fresh:0,cached:0,usd:0,priced:0});
   const h=models.get(model);h.n++;h.tokens+=count;h.fresh+=input;h.cached+=hit;
   if(cost!=null){h.priced++;h.usd+=cost}
 }
 if(tab!=='kiro'&&hitRates.size){
   const ordered=[...hitRates.entries()].sort((a,b)=>b[1]-a[1]||a[0].localeCompare(b[0])).map(([k])=>modelRates[k]);
   filters.append(priceMenu(ordered))
 }
 root.append(filters);
 const est=tab==='kiro',cards=el('div','kpis');
 const data=[['请求',number(requests),number(errors)+' 次错误'],['累计 Token',tokens(requests?total:null,est),'缓存 '+measure(fresh+cached?ratio(cached,fresh+cached):null,est,'%')],
 [est?'积分费用':'参考费用',money(priced?usd:null,!est),priced+' / '+requests+' 条可计价']];
 data.forEach(([name,val,note],i)=>{
   const card=el('div','kpi'),peak=Math.max(...spark[i],1e-9);
   const svg=name=>document.createElementNS('http://www.w3.org/2000/svg',name);
   const chart=svg('svg'),line=svg('polyline');
   chart.setAttribute('class','spark');chart.setAttribute('aria-hidden','true');
   chart.setAttribute('viewBox','0 0 124 24');chart.setAttribute('preserveAspectRatio','none');
   line.setAttribute('points',spark[i].map((n,j)=>j*4+','+(22-20*n/peak)).join(' '));chart.append(line);
   card.append(el('small','',name),el('strong','',val),el('small','',note),chart);cards.append(card)
 });root.append(cards);
 const header=el('div','section row'),mode=el('div','mode');
 ['Token','请求','费用'].forEach((key,i)=>mode.append(button(key,()=>{metric=i;draw()},metric===i)));
 header.append(el('h2','','用量分布'),mode);root.append(header);
 const grid=el('div','heatmap'),peak=Math.max(...heat,1e-9),readout=el('div','meta','悬停查看分段用量');
 heat.forEach((n,i)=>{
   const cell=el('span','heat'),t=start+i*span/371;
   const outside=t+span/371<=limit;cell.setAttribute('data-outside',String(outside));
   if(!outside&&n>0){cell.style.background='var(--hot)';cell.style.opacity=.22+.78*Math.sqrt(n/peak)}
   cell.title=outside?'超出 90 天归档窗口':new Date(t).toLocaleString()+' · '+(!seen[i]?'—':metric===2?money(n,!est):metric===0?tokens(n,est):measure(n,false));
   cell.onmouseenter=()=>{readout.textContent=cell.title};grid.append(cell)
 });root.append(grid,readout);
 root.append(el('h2','section','模型详情'));
 const list=el('div','modelsList'),head=el('div','modelHead');
 for(const title of ['模型','请求','累计 Token','缓存命中',est?'积分费用':'参考费用'])head.append(el('span','',title));
 list.append(head);
 for(const h of [...models.values()].sort((a,b)=>b.tokens-a.tokens||a.name.localeCompare(b.name))){
   const row=el('div','modelRow'),label=el('span','name',h.name);label.title=h.name;
   const pct=h.fresh+h.cached?ratio(h.cached,h.fresh+h.cached):null;
   const count=el('span','',compactCount(h.n));count.title=number(h.n);
   row.append(label,count,el('span','',tokens(h.tokens,est)),el('span','',measure(pct,est,'%')),el('span','mCost',money(h.priced?h.usd:null,!est)));
   list.append(row)
 }
 root.append(list);
 if(!models.size)root.append(el('p','note','当前范围暂无可核实的记录。'));
 status(s,'仅本机已同步记录 · 近 90 天，单源最多 20,000 条'+(period==='weekly'&&!s.pools[tab]?.some(p=>/7d/.test(p.name)&&p.reset>now)?' · 无重置时间，按近 7 天':''))
}
function drawContext(card,ctx,cls){
 const box=el('section',cls),head=el('div','row');
 head.append(el('h2','name',cls==='orchestratorRow'?'调度模型':card.title),el('small','name',card.model||names[card.provider]));box.append(head);
 const text=el('div','row meta'),total=ctx?.window,n=ctx?.used,est=ctx?.estimated;
 text.append(el('span','',n!=null&&total?'已使用 '+measure(ratio(n,total),est,'%'):'上下文占用未知'),
 el('span','',tokens(n,est)+' / '+tokens(total,est)));
 const bar=el('div','sliceBar'),legend=el('div','legend');
 if(ctx?.categories?.length){
 ctx.categories.forEach((item,i)=>{
   const part=el('span'),color=colors[i%colors.length];part.style.background=color;
   part.style.width=ratio(item.tokens,total||n)+'%';bar.append(part);
   const row=el('div','row'),label=el('span','',item.name),dot=el('span','dot');dot.style.background=color;label.prepend(dot);
   row.append(label,el('span','',tokens(item.tokens,est)));legend.append(row)
 })
 }else if(total&&n!=null){const part=el('span');part.style.width=ratio(n,total)+'%';part.style.background='var(--accent)';bar.append(part)}
 box.append(text,bar,legend);
 if(cls!=='orchestratorRow')box.append(el('div','meta','缓存复用 '+tokens(card.cached,est)+' · 本步新增 '+tokens(card.fresh,est)+(card.session_count>1?' · 已合并 '+card.session_count+' 个会话':'')));
 return box
}
function drawSession(s){
 const session=s.telemetry?.active_session;
 if(!session?.cards?.length){
   root.append(el('p','note',s.loading?'正在核实前台会话…':'当前工作区没有可匹配的本机会话。'));
   status(s,'仅显示可核实的会话，不按账号推断。');return
 }
 if(view==='contextWindow'){
   const [main,...children]=session.cards;root.append(drawContext(main,main.context,'contextCard'));
   if(main.orchestrator)root.append(drawContext(main,main.orchestrator,'orchestratorRow'));
   if(children.length){const list=el('div','children');for(const c of children)list.append(drawContext(c,c.context,'subagentRow'));root.append(list)}
 }else{
   if(!session.pages[page])page=0;
   const pills=el('div','pills');
   session.pages.forEach((p,i)=>pills.append(button(p.title,()=>{page=i;draw()},i===page)));root.append(pills);
   const p=session.pages[page],grid=el('div','metrics'),est=p.estimated_cache;
   const speed=v=>v>=1000?measure(v/1000,p.estimated_tps,'k t/s'):measure(v,p.estimated_tps,' t/s');
   const approxCost=p.estimated_cost??(page===0?session.cards.some(c=>c.provider!=='kiro'):session.cards[page-1]?.provider!=='kiro');
   const token=v=>tokens(p.requests?v:null,est);
   const data=[['轮次 / 步数',compactCount(p.turns)+' / '+compactCount(p.steps)],['累计 Token',token(p.fresh+p.cached+p.generated)],
    ['费用',money(p.direct_cost_usd,approxCost)],
    ['平均速度',speed(p.average_tps)],['峰值速度',speed(p.peak_tps)],['最近速度',speed(p.latest_tps)],
    ['缓存命中',measure(p.cache_hit_pct,est,'%')],['首 Token 延迟',durationMs(p.average_ttft)],['请求 / 错误',compactCount(p.requests)+' / '+compactCount(p.errors)],
    ['新增输入',token(p.fresh)],['缓存读取',token(p.cached)],['输出',token(p.visible)],['思考 Token',token(p.thinking)],['模型用时',durationMs(p.timed_ms||null,p.estimated_tps)],['工具用时',durationMs(p.tool_ms||null)]];
   for(const [label,value] of data){
    const item=el('div','metric');item.append(el('small','',label),el('strong','',value));grid.append(item)
   }
   root.append(grid);
   const clock=el('div','meta');root.append(clock);
   const update=()=>{const sec=Math.ceil(Math.max(0,300000-(Date.now()-p.latest_at))/1000);
    clock.textContent='压缩 '+p.compactions+' 次 · 缓存观察 '+(p.latest_at&&p.has_cache_window?'≈ '+Math.floor(sec/60)+':'+String(sec%60).padStart(2,'0'):'—')};
   update();if(p.has_cache_window)tick=window.setInterval?.(update,1000)
 }
 status(s,(session.retained?'最后活跃会话快照 · ':'')+'≈ 为推算值 · — 为不可得 · 仅含本机记录')
}
function drawE2b(nav,s){
 const locked=s.loading||!s.host_cli_available;
 const info=s.e2b||{},d=info.data;
 const head=el('div','row');
 head.append(el('h2','','E2B · 额度'),el('small','','工作区额度与费用（UTC）'));
 root.replaceChildren(nav,head);
 const cents=c=>c==null?'—':'$'+(c/100).toLocaleString('en-US',{minimumFractionDigits:2,maximumFractionDigits:2});
 const utcDate=ms=>{if(ms==null)return null;const dt=new Date(ms);return dt.getUTCFullYear()+'-'+String(dt.getUTCMonth()+1).padStart(2,'0')+'-'+String(dt.getUTCDate()).padStart(2,'0')};
 if(!d){
   root.append(el('p','note',s.loading?'正在读取 E2B 额度…':'暂无可核实的 E2B 额度，请登录或点击刷新重试。'));
 }else{
   const pool=el('section','pool'),line=el('div','line');
   const hasGrant=d.total_granted_usd!=null&&d.total_granted_usd>0;
   const danger=!d.credit_state_ok||(hasGrant&&d.remaining_usd!=null&&d.remaining_usd<0.5);
   if(hasGrant){
     const exp=utcDate(d.nearest_expires_at_ms);
     const lbl=el('div','','剩余赠金');
     if(exp)lbl.append(el('small','',' · 到期 '+exp));
     line.append(lbl,el('strong','',money(d.remaining_usd)+' / '+money(d.total_granted_usd)));
     pool.append(line);
     const track=el('div','track'),fill=el('div','fill'+(danger?' danger':''));
     fill.style.width=ratio(Math.max(0,d.remaining_usd||0),d.total_granted_usd)+'%';
     track.append(fill);pool.append(track)
   }else{
     line.append(el('div','','按量计费 · 当月已用'),el('strong','',money(d.month_to_date_usd)));
     pool.append(line);
     if(danger){const track=el('div','track'),fill=el('div','fill danger');fill.style.width='100%';track.append(fill);pool.append(track)}
   }
   const runStr=d.running_sandboxes==null?'—':number(d.running_sandboxes);
   const pauseStr=d.paused_sandboxes==null?'—':number(d.paused_sandboxes);
   pool.append(el('div','meta',(info.has_project?'当前项目沙盒：':'项目沙盒（未绑定项目）：')+'运行中 '+runStr+' · 暂停 '+pauseStr));
   root.append(pool);
   const cards=el('div','kpis');
   for(const [k,v,sub] of [
     ['今日（UTC）',money(d.today_utc_used_usd),compactCount(d.today_sandboxes)+' 次沙盒'],
     ['本月（UTC）',money(d.month_to_date_usd),compactCount(d.month_sandboxes)+' 次沙盒'],
     ['历史累计',money(d.lifetime_used_usd),compactCount(d.lifetime_sandboxes)+' 次沙盒'],
   ]){
     const card=el('div','kpi');card.append(el('small','',k),el('strong','',v),el('small','',sub));cards.append(card)
   }
   root.append(cards);
   const computeTotal=(d.lifetime_vcpu_usd||0)+(d.lifetime_ram_usd||0);
   const compBox=el('div','section');
   compBox.append(el('h2','','算力费用构成'));
   const bar=el('div','sliceBar'),vcpuPart=el('span'),ramPart=el('span');
   const vcpuPct=computeTotal>0?ratio(d.lifetime_vcpu_usd||0,computeTotal):0;
   const ramPct=computeTotal>0?Math.max(0,100-vcpuPct):0;
   vcpuPart.style.background=colors[0];vcpuPart.style.width=vcpuPct+'%';
   ramPart.style.background=colors[1];ramPart.style.width=ramPct+'%';
   bar.append(vcpuPart,ramPart);
   const legend=el('div','legend');
   for(const [idx,lbl,usdVal] of [[0,'CPU',d.lifetime_vcpu_usd||0],[1,'内存',d.lifetime_ram_usd||0]]){
     const r=el('div','row'),t=el('span','',lbl),dot=el('span','dot');
     dot.style.background=colors[idx];t.prepend(dot);
     r.append(t,el('span','',money(usdVal)+(computeTotal>0?' ('+Math.round(ratio(usdVal,computeTotal))+'%)':'')));
     legend.append(r)
   }
   compBox.append(bar,legend);root.append(compBox);
   const daily=d.daily_30d||[];
   if(daily.length){
     const chartSec=el('div','section');
     chartSec.append(el('h2','','近 30 天每日消耗（UTC）'));
     const bars=el('div','e2bBars'),peak=Math.max(...daily.map(b=>b.total_usd||0),1e-9);
     const readout=el('div','meta','悬停查看每日开销');
     for(const b of daily){
       const wrap=el('span','e2bBar'),col=el('span','e2bBarFill'+((b.total_usd||0)<=0?' zero':''));
       col.style.height=(b.total_usd>0?Math.max(8,Math.round(100*b.total_usd/peak)):4)+'%';
       const tip=b.date+' · '+money(b.total_usd||0)+' · '+compactCount(b.sandboxes||0)+' 次沙盒';
       wrap.title=tip;wrap.onmouseenter=()=>{readout.textContent=tip};
       wrap.append(col);bars.append(wrap)
     }
     chartSec.append(bars,readout);root.append(chartSec)
   }
   const invSec=el('div','section');
   invSec.append(el('h2','','账单与赠金抵扣'));
   const invList=el('div','invList'),invHead=el('div','invHead');
   for(const col of ['日期','状态','赠金抵扣','折后总额','待缴金额'])invHead.append(el('span','',col));
   invList.append(invHead);
   const invoices=d.invoices||[];
   for(const inv of invoices){
     const row=el('div','invRow');
     row.append(
       el('span','',inv.created_date||'—'),
       el('span','',inv.status||'—'),
       el('span','',cents(inv.credits_used_cents)),
       el('span','',cents(inv.total_cents)),
       el('span','',cents(inv.remaining_cents)),
     );
     invList.append(row)
   }
   invSec.append(invList);
   if(!invoices.length)invSec.append(el('p','note','暂无已出具账单记录。'));
   root.append(invSec)
 }
 const section=el('div','section');
 const login=button('在终端登录 E2B',()=>send('Login',{provider:'e2b'}),undefined,locked);
 login.className='action';
 section.append(login,el('p','note','点击后将在当前本机工作树创建并聚焦交互终端。'));
 root.append(section);
 const foot=el('footer');
 const stText=s.message||(info.stale?'已回退显示上次缓存快照':'')||(!s.host_cli_available?'未找到可用的 Orca CLI，仅显示本地额度。':s.loading?'正在读取…':'');
 const st=el('div','note status',stText);st.setAttribute('role','status');
 foot.append(st,button('↻ 刷新',()=>send('Refresh'),undefined,s.loading));
 root.append(foot)
}
"##;
