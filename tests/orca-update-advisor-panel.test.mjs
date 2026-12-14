import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const base=new URL('../orca-plugins/update-advisor/',import.meta.url);
const read=f=>fs.readFileSync(new URL(f,base),'utf8');
const html=read('plugin/panel/index.html');
const golden=JSON.parse(read('rust/tests/fixtures/snapshot_v1_sample.json'));
const api={};vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1],{window:api},{timeout:1000});
test('bounded modules, theme, no native select or HTML injection',()=>{
 for(const folder of ['rust/src','plugin/src','plugin/panel']) for(const name of fs.readdirSync(new URL(folder,base)))assert.ok(read(folder+'/'+name).trim().split('\n').length<750,name);
 assert.doesNotMatch(html,/<select\b|innerHTML|<script[^>]*src=/i);assert.match(html,/id="dd-portal"/);
 assert.ok(new Set(html.match(/--orca-[a-z-]+/g)).size>=22);
 assert.doesNotMatch(read('plugin/src/worker.mjs'),/setInterval/);
});
test('portal fits the card horizontally; 2px above or below even on short screens',()=>{
 const bounds={left:20,top:6,right:251,bottom:341};
 for(const top of [36,164,302]){
  const box=api.advisor.place(bounds,{left:205,right:245,top,bottom:top+28},240,180);
  assert.ok(box.left>=20&&box.top>=6&&box.left+box.width<=251&&box.top+box.height<=341);
  assert.ok(box.top+box.height===top-2||box.top===top+30);
 }
 assert.equal(api.advisor.place(bounds,{left:40,right:140,top:50,bottom:80},30,10).width,100);
 assert.doesNotMatch(html,/copy-fallback|openRelease|openExternal/);
});
test('dual credential dialog, tag actions and shared weighted snapshot',()=>{
 for(const token of ['Test Decision API','Save to Keyring','Clear','gemini-decision-1','type="password"','+ 有效','× 跳过']) assert.ok(html.includes(token),token);
 const v=api.advisor.describe(golden);assert.match(v,/57/);assert.match(v,/有效更新/);
});

test('real panel event handlers render the fixture, dispatch preference actions and mask the key',async()=>{
 const messages=[],root=new Map(),handlers={};
 const node=(tag='div')=>({
  tag,children:[],style:{},dataset:{},value:'',textContent:'',attributes:{},
  setAttribute(k,v){this.attributes[k]=v},append(...items){this.children.push(...items)},
  replaceChildren(...items){this.children=items},showModal(){this.open=true},close(){this.open=false;this.onclose?.()},
  focus(){},select(){},contains(){return false}
 });
 const get=id=>{if(!root.has(id))root.set(id,node());return root.get(id)};
 const save=node('button');save.dataset.action='save';save.parentElement=node();save.parentElement.dataset.slot='decision';
 const doc={getElementById:get,createElement:node,addEventListener(){},querySelectorAll(q){return q==='[data-action]'?[save]:[]}};
 const current={...golden,activePush:{...golden.activePush,localVersion:golden.localVersion},keyring:true,backend:'auto',tagPreferences:{effectiveTags:[{slug:'browser',label:'Browser'}],skipTags:[]}};
 const win={addEventListener(){},orca:{plugin:{
  on(name,cb){handlers[name]=cb},async request(name,data){messages.push({name,data});return name==='advisor.state'?current:{ok:true}}
 }}};
 vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1],{window:win,document:doc},{timeout:1000});
 await new Promise(resolve=>setImmediate(resolve));
 const nodes=el=>[el,...el.children.flatMap(nodes)];
 const find=(root,text)=>nodes(get(root)).find(n=>n.textContent===text);
 assert.ok(find('feed','57 / 100'));assert.ok(find('feed','有效更新'));
 await find('feed','+ 有效').onclick();await find('feed','× 跳过').onclick();get('prefs-btn').onclick();assert.equal(get('feed').hidden,true);assert.equal(get('prefs-page').hidden,false);
 await find('rules','Browser ×').onclick();get('prefs-back').onclick();assert.equal(get('feed').hidden,false);
 assert.deepEqual(messages.filter(r=>r.name==='advisor.pref').map(r=>r.data.side),['effective','skip','remove']);
 get('key').onclick();assert.equal(get('keys').open,true);get('decision').value='test-only';
 await save.onclick();assert.equal(messages.at(-1).data.slot,'decision');assert.equal(get('decision').value,'');
 handlers['advisor.state']({...current,keyring:false,activePush:null});
 assert.equal(get('decision').disabled,true);assert.ok(find('feed','暂无待评估更新'));
});

function sample(){
 return {localVersion:'1.4.305',activePush:{localVersion:'1.4.305',remoteVersion:'1.4.309',versions:['1.4.309','1.4.307','1.4.306'],
   finalScore:78,verdict:'有效更新',modelScore:78,hasCriticalFix:true,summary:'仅最新的全段摘要',source:'offline_fallback',
   coverageStatus:'complete',activeDomains:['代理编排'],releaseDigests:[
    {version:'1.4.309',modelScore:78,summary:'新版独有'},{version:'1.4.307',modelScore:41,hasCriticalFix:true},
    {version:'1.4.306',modelScore:35,summary:'Linux'}],
   suggestedTags:[
    {slug:'linux',label:'Linux',version:'1.4.309',versions:['1.4.309','1.4.306'],summary:'只属于新版'},
    {slug:'mcp',label:'MCP',version:'1.4.307',summary:'请核对原始发布说明'},
    {slug:'agent',label:'代理编排',version:'1.4.309',summary:'1.4.309 · 代理编排 相关变更',matched:'effective',matchSource:'exact'},
    {slug:'tool',label:'工具',version:'1.4.309',summary:'实际变更',matched:'similar_effective',probability:.93}
   ]}};
}
test('range score excludes later and installed changes; legacy caches never borrow full verdict',()=>{
 const project=api.advisor.projectRange,state=sample();
 assert.equal(project(state,'1.4.306').finalScore,35);
 assert.equal(project(state,'1.4.306').verdict,'建议跳过');
 assert.equal(project(state,'1.4.307').finalScore,65);
 assert.equal(project(state,'1.4.309').finalScore,78);
 const p=state.activePush;
 const tag={slug:'a',label:'A',version:'1.4.306',matched:'effective'};
 p.suggestedTags.push(tag,{...tag,slug:'b'});
 assert.equal(project(state,'1.4.306').finalScore,95);
 p.suggestedTags.push(...['c','d','e'].map(slug=>({...tag,slug,matched:'skip'})));
 assert.equal(project(state,'1.4.306').finalScore,45);
 delete p.releaseDigests;
 assert.equal(project(state,'1.4.309').finalScore,78);
 for(const v of [project(state,'1.4.306'),project({...state,localVersion:'1.4.307'},'1.4.309')]){
  assert.equal(v.scoreAvailable,false);assert.equal(v.finalScore,null);assert.equal(v.verdict,null);assert.match(v.reason,/↻/);
 }
});
const tick=()=>new Promise(resolve=>setImmediate(resolve));
async function panel(current){
 const messages=[],root=new Map(),handlers={},copies=[];
 const node=tag=>({tag,children:[],style:{},dataset:{},attributes:{},textContent:'',
  setAttribute(k,v){this.attributes[k]=v},append(...items){this.children.push(...items)},replaceChildren(...items){this.children=items},
  getBoundingClientRect(){return this.attributes.role==='combobox'?{top:298,bottom:327,left:216,right:304}:{left:10,right:311,top:260,bottom:430,width:210,height:476}},
  scrollHeight:476,scrollWidth:210,focus(){doc.activeElement=this},contains(){return false}
 });
 const get=id=>{if(!root.has(id))root.set(id,node('div'));return root.get(id)};
 const doc={getElementById:get,createElement:node,querySelectorAll:()=>[],addEventListener(k,f){handlers[k]=f}};
 const win={innerHeight:362,innerWidth:320,addEventListener(){},orca:{plugin:{
  on(k,f){handlers[k]=f},async request(k,data){
   messages.push({k,data});if(k==='advisor.state')return current;
   if(k==='advisor.copy')return new Promise(resolve=>copies.push(resolve));
   return {ok:true};
  }
 }}};
 vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1],{window:win,document:doc},{timeout:1000});
 await tick();
 const tree=n=>[n,...n.children.flatMap(tree)];
 const nodes=()=>tree(get('feed'));
 const find=t=>nodes().find(n=>n.textContent===t);
 const text=()=>nodes().filter(n=>!n.hidden).map(n=>n.textContent).join('\n');
 const open=()=>{find('已发布版本 ▾').onclick();return get('dd-portal')};
 const pick=v=>open().children.find(n=>n.textContent.includes(v)).onclick();
 return {get,find,nodes,text,open,pick,handlers,messages,copies,render:handlers['advisor.state']};
}
test('real menu is capped BEFORE flipping; old summary and raw engine details stay out',async()=>{
 const state=sample();const h=await panel(state);
 assert.match(h.text(),/改动内容/);assert.match(h.text(),/建议原因/);
 assert.doesNotMatch(h.text(),/基础 |offline_fallback|完整覆盖|近似有效|这次改了什么|相关变更|核对原始发布说明/);
 assert.ok(h.find('实际变更'));assert.ok(h.find('已处理更新项 (1)'));
 const actions=h.nodes().find(n=>n.id==='processed');
 assert.equal(actions.tag,'details');assert.ok(!actions.open);
 await h.find('改为跳过').onclick();await h.find('撤销').onclick();
 assert.deepEqual(h.messages.filter(x=>x.k==='advisor.pref').map(x=>x.data.side),['skip','remove']);
 const portal=h.open(),s=portal.style;
 assert.equal(parseFloat(s.height),220);assert.equal(parseFloat(s.top)+parseFloat(s.height),296);
 assert.ok(parseFloat(s.left)+parseFloat(s.width)<=298);
 assert.equal(portal.children[0].attributes['aria-selected'],'true');
 h.handlers.keydown({key:'Escape',preventDefault(){}});assert.ok(portal.hidden);
 h.pick('1.4.306');assert.ok(h.find('35 / 100'));assert.ok(h.find('建议跳过'));
 assert.doesNotMatch(h.text(),/仅最新|只属于新版|新版独有|代理编排/);
 h.render({...state,prefGeneration:1});assert.ok(h.find('1.4.305 → 1.4.306'));
 h.pick('1.4.307');assert.ok(h.find('65 / 100'));
 const partial=sample();partial.activePush.versions.shift();partial.activePush.coverageStatus='partial';
 partial.activePush.suggestedTags=[];const other=await panel(partial);
 assert.ok(other.find('1.4.305 → 1.4.309'));assert.ok(other.find('更新至 1.4.309'));
});
test('legacy snapshots hide scores, verdict and bar for both moved boundaries until refreshed',async()=>{
 const state=sample();delete state.activePush.releaseDigests;
 const h=await panel(state);assert.ok(h.find('78 / 100'));assert.ok(h.find('有效更新'));
 h.pick('1.4.306');
 const check=()=>{assert.ok(!h.nodes().some(n=>['score','verdict','bar'].includes(n.className)));assert.match(h.text(),/↻/);assert.doesNotMatch(h.text(),/仅最新/)};
 check();assert.ok(h.find('Linux'));
 h.render({...state,localVersion:'1.4.307'});check();assert.ok(h.find('1.4.307 → 1.4.309'));
 h.render({...sample(),localVersion:'1.4.307'});assert.ok(h.find('100 / 100'));
});
test('A1 successful copy, fallback, toggle and stale completion isolation',async()=>{
 const state=sample(),h=await panel(state);
 const update=()=>h.find('更新至 1.4.309').onclick();
 let job=update();assert.equal(h.messages.at(-1).data.version,'1.4.309');
 h.copies.shift()({ok:true});await job;assert.match(h.text(),/已复制版本号 1.4.309.*Switch/);
 await update();assert.doesNotMatch(h.text(),/Switch/);
 job=update();h.copies.shift()({ok:false});await job;assert.match(h.text(),/目标版本 1.4.309.*Switch/);
 await update();job=update();h.pick('1.4.306');h.copies.shift()({ok:true});await job;
 assert.doesNotMatch(h.text(),/Switch/);assert.ok(h.find('更新至 1.4.306'));
});
test('diagnostics describe the precise failure without echoing model or secret input',()=>{
 const {formatNotice,formatKeyError}=api.advisor;
 const codes=['no_cache','github_invalid','releases_unavailable','probe_missing','probe_failed','state_busy','local_version_unavailable',
 'custom_failed','custom_invalid','process_unavailable','process_timeout','process_failed','non_text_model','model_invalid','network'];
 const messages=codes.map(error=>formatNotice({error}));
 assert.equal(new Set(messages).size,codes.length);
 for(const m of messages)assert.match(m,/[\u4e00-\u9fff]/);
 for(const code of ['keyring_unavailable','invalid_key_format','origin_unapproved','offline_only','decision_failed','decision_invalid','network']){
  assert.match(formatKeyError(code),/[\u4e00-\u9fff]/);
 }
 assert.match(formatNotice({activePush:{source:'offline_fallback',fallbackReason:'process_timeout'}}),/超时/);
 assert.doesNotMatch(formatKeyError('private-message'),/private-message/);
});
