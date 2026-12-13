import test from 'node:test';
import assert from 'node:assert/strict';
import {createController} from '../orca-plugins/update-advisor/plugin/src/worker.mjs';
import {watchSignals,approvedOrigin} from '../orca-plugins/update-advisor/plugin/src/probe-runner.mjs';
const tick=()=>new Promise(r=>setImmediate(r));
function fixture(protection='os-keyring'){
 const calls=[],ops={},keys=new Map(),db=new Map(),posts=[],settings={customApiBaseUrl:'https://example.org/v1'};
 let signal,release,closed=0;
 const reg=(name,fn)=>{ops[name]=fn;return{dispose(){delete ops[name]}}};
 const orca={
  settings:{get:async()=>settings,onDidChange:fn=>reg('change',fn)},commands:{register:reg},panels:{handle:reg,post:(_,s)=>posts.push(s)},
  host:{has:()=>true,call:async m=>m==='secrets.protection'?{status:protection}:{}},
  secrets:{get:k=>keys.get(k),set:(k,v)=>keys.set(k,v),delete:k=>keys.delete(k)},
  storage:{get:k=>db.get(k),set:(k,v)=>db.set(k,v),delete:k=>db.delete(k)}
 };
 const c=createController(orca,{watch:(_,fn)=>{signal=fn;return()=>closed++},run:async(cmd,opts)=>{
  calls.push({cmd,opts});if(cmd==='check-push'&&calls.filter(x=>x.cmd===cmd).length===1)await new Promise(r=>{release=r});
  return {badge:{visible:false},activePush:null,needsSemantic:cmd==='set-tag-pref'&&opts.side!=='remove',ok:true};
 }});
 return {c,calls,ops,keys,posts,settings,signal:()=>signal(),release:()=>release(),closed:()=>closed};
}
test('startup, event burst and pendingRecheck converge without polling',async()=>{
 const f=fixture();await f.c.start();await tick();assert.equal(f.calls[0].cmd,'startup-sync');
 f.signal();await tick();f.signal();f.signal();f.release();await tick();await tick();
 assert.equal(f.calls.filter(t=>t.cmd==='check-push').length,2);
 f.c.deactivate();assert.equal(Object.keys(f.ops).length,0);assert.equal(f.closed(),1);
});
test('credential gates, independent slots, origin invalidation and explicit offline mode',async()=>{
 const off=fixture('unavailable');await off.c.start();
 assert.equal((await off.ops['advisor.key']({action:'save',slot:'decision',key:'fixture'})).ok,false);assert.equal(off.keys.size,0);off.c.deactivate();
 const f=fixture();await f.c.start();
 const handle=f.ops['advisor.key'];
 assert.equal((await handle({action:'save',slot:'decision',key:'fixture-one'})).ok,true);
 assert.equal((await handle({action:'save',slot:'advisor',key:'fixture-two',origin:'https://wrong.invalid'})).ok,false);
 assert.equal((await handle({action:'save',slot:'advisor',key:'fixture-two',origin:'https://example.org'})).ok,true);
 assert.equal(f.keys.get('geminiDecisionApiKey'),'fixture-one');assert.equal(f.keys.get('advisorApiKey'),'fixture-two');
 assert.ok(!JSON.stringify(f.posts).includes('fixture-'));
 f.settings.customApiBaseUrl='https://different.example.org/v1';await f.ops.change();await tick();
 assert.ok(!f.calls.at(-1).opts.advisorKey);f.settings.analysisBackend='offline_only';await f.ops.change();await tick();
 assert.equal((await handle({action:'test',slot:'decision',key:'fixture'})).ok,false);f.c.deactivate();
 assert.equal(approvedOrigin('http://example.org'),null);assert.equal(approvedOrigin('https://a:b@example.org'),null);
});
test('parent watcher tolerates WAL recreation and disposes retries',async()=>{
 let closed=0,fired=0;const listeners=[];
 const stop=watchSignals(['/tmp/synthetic/profile-state.db'],()=>fired++,{watch:(_p,fn)=>{listeners.push(fn);return{on(){},close(){closed++}}},delay:5,exists:()=>true});
 listeners[0]('rename','profile-state.db-wal');listeners[0]('change','profile-state.db-wal');
 await new Promise(r=>setTimeout(r,25));assert.equal(fired,1);stop();assert.ok(closed>=1);
});

test('only a changed, non-exact preference schedules a semantic follow-up',async()=>{
 const calls=[],ops={},posts=[];
 const reg=(id,cb)=>{ops[id]=cb;return {dispose(){delete ops[id]}}};
 const c=createController({settings:{get:async()=>({}),onDidChange:fn=>reg('settings',fn)},
  commands:{register:reg},panels:{handle:reg,post:(k,p)=>posts.push(p)},host:{call:async()=>({status:'os-keyring'})},
  secrets:{get:async()=> 'fake-value'},storage:{get:async()=>null}},{
  watch:()=>()=>{},
  run:async(cmd,opts)=>{calls.push(cmd);return {ok:true,pushGeneration:1,prefGeneration:1,
   activePush:{suggestedTags:[{slug:'browser',label:'Browser'}]},tagPreferences:{effectiveTags:[{slug:'browser',label:'Browser'}]},
   badge:{visible:true,text:'1.4.308 · 有效更新'},needsSemantic:cmd==='set-tag-pref' && opts.side==='effective'}}
 });
 await c.start();await tick();
 assert.equal((await ops['advisor.pref']({slug:'invented',side:'effective'})).ok,false);
 await ops['advisor.pref']({slug:'browser',side:'effective'});await tick();
 await ops['advisor.pref']({slug:'browser',side:'remove'});await tick();
 assert.deepEqual(calls,['startup-sync','set-tag-pref','refresh-semantic','set-tag-pref']);
 assert.ok(!JSON.stringify(posts).includes('fake-value'));c.deactivate();
});
