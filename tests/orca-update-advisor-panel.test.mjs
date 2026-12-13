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
test('portal fits owner inner rectangle, respects anchor, and falls back to copying',async()=>{
 const card={left:20,top:31,right:251,bottom:341};
 for(const top of [36,164,302]){
  const box=api.advisor.place(card,{left:205,right:245,top,bottom:top+28},240,180);
  assert.ok(box.left>=20&&box.top>=31&&box.left+box.width<=251&&box.top+box.height<=341);
  assert.ok(box.top+box.height<=top||box.top>=top+28);
 }
 let copied;await api.advisor.openRelease('1.4.308',{shell:{openExternal:async()=>{throw Error()}}},s=>copied=s);
 assert.equal(copied,'https://github.com/stablyai/orca/releases/tag/v1.4.308');
 assert.match(html,/copy-fallback/);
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
 const current={...golden,keyring:true,backend:'auto',tagPreferences:{effectiveTags:[{slug:'browser',label:'Browser'}],skipTags:[]}};
 const win={addEventListener(){},orca:{plugin:{
  on(name,cb){handlers[name]=cb},async request(name,data){messages.push({name,data});return name==='advisor.state'?current:{ok:true}}
 }}};
 vm.runInNewContext(html.match(/<script>([\s\S]*?)<\/script>/)[1],{window:win,document:doc},{timeout:1000});
 await new Promise(resolve=>setImmediate(resolve));
 const nodes=el=>[el,...el.children.flatMap(nodes)];
 const find=(root,text)=>nodes(get(root)).find(n=>n.textContent===text);
 assert.ok(find('feed','57 / 100'));assert.ok(find('feed','有效更新'));
 await find('feed','+ 有效').onclick();await find('feed','× 跳过').onclick();await find('rules','Browser ×').onclick();
 assert.deepEqual(messages.filter(r=>r.name==='advisor.pref').map(r=>r.data.side),['effective','skip','remove']);
 get('key').onclick();assert.equal(get('keys').open,true);get('decision').value='test-only';
 await save.onclick();assert.equal(messages.at(-1).data.slot,'decision');assert.equal(get('decision').value,'');
 handlers['advisor.state']({...current,keyring:false,activePush:null});
 assert.equal(get('decision').disabled,true);assert.ok(find('feed','暂无待评估更新'));
});
