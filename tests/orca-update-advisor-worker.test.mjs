import test from 'node:test';
import assert from 'node:assert/strict';
import {EventEmitter} from 'node:events';
import * as runner from '../orca-plugins/update-advisor/plugin/src/probe-runner.mjs';
import {createController} from '../orca-plugins/update-advisor/plugin/src/worker.mjs';
import {watchSignals,approvedOrigin} from '../orca-plugins/update-advisor/plugin/src/probe-runner.mjs';
const tick=()=>new Promise(r=>setImmediate(r));
function fixture(protection='os-keyring',{copy,snapshot={}}={}){
 const calls=[],ops={},keys=new Map(),db=new Map(),posts=[],settings={customApiBaseUrl:'https://example.org/v1'};
 let signal,release,closed=0;
 const reg=(name,fn)=>{ops[name]=fn;return{dispose(){delete ops[name]}}};
 const orca={
  settings:{get:async()=>settings,onDidChange:fn=>reg('change',fn)},commands:{register:reg},panels:{handle:reg,post:(_,s)=>posts.push(s)},
  host:{has:()=>true,call:async m=>m==='secrets.protection'?{status:protection}:{}},
  secrets:{get:k=>keys.get(k),set:(k,v)=>keys.set(k,v),delete:k=>keys.delete(k)},
  storage:{get:k=>db.get(k),set:(k,v)=>db.set(k,v),delete:k=>db.delete(k)}
 };
 const c=createController(orca,{copy,watch:(_,fn)=>{signal=fn;return()=>closed++},run:async(cmd,opts)=>{
  calls.push({cmd,opts});if(cmd==='check-push'&&calls.filter(x=>x.cmd===cmd).length===1)await new Promise(r=>{release=r});
  return {badge:{visible:false},activePush:null,needsSemantic:cmd==='set-tag-pref'&&opts.side!=='remove',ok:true,...snapshot};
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

function policyFixture() {
  const calls = [], ops = {}, bar = [], held = new Map(), hold = new Set(), fail = new Set();
  let aborted = 0;
  const settings = {analysisBackend:'auto'};
  const reg = (id, cb) => { ops[id] = cb; return {dispose(){ delete ops[id]; }}; };
  function snap(cmd) {
    if (fail.delete(cmd)) return {ok:false,error:'state_busy'};
    if (cmd === 'get-state') return {ok:true,badge:{visible:false},pushGeneration:0};
    if (cmd === 'startup-sync') return {ok:true,badge:{visible:false},pushGeneration:0,activePush:null};
    return {ok:true,badge:{visible:true,text:'1.5.0 · 建议跳过'},pushGeneration:1,activePush:{remoteVersion:'1.5.0'}};
  }
  const c = createController({
    settings:{get:async()=>settings,onDidChange:fn=>reg('change',fn)},
    commands:{register:reg}, panels:{handle:reg,post(){}},
    host:{call:async(m,a)=>{
      if (m === 'statusBar.update') bar.push(a.visible);
      return m === 'secrets.protection' ? {status:'unavailable'} : {};
    }},
    secrets:{},storage:{},
  }, {
    watch:(_,fn)=>{ ops.signal = fn; return ()=>{}; },
    run:(cmd,opts,signal)=>{
      calls.push({cmd,backend:opts.analysisBackend,sync:!!opts.syncPolicy,manual:!!opts.manualRetry});
      if (!hold.delete(cmd)) return Promise.resolve(snap(cmd));
      return new Promise(resolve=>{
        held.set(cmd,()=>resolve(snap(cmd)));
        signal.addEventListener('abort',()=>{ aborted++; resolve({ok:false,error:'cancelled'}); });
      });
    },
  });
  const flush = async()=>{ for (let i=0; i<30; i++) await tick(); };
  const n = cmd=>calls.filter(x=>x.cmd===cmd).length;
  return {c,ops,calls,bar,hold,fail,settings,flush,n,release:cmd=>held.get(cmd)(),aborted:()=>aborted};
}

test('cold startup interrupted by policy change reruns startup-sync without get-state',async()=>{
  const f=policyFixture(); f.hold.add('startup-sync');
  await f.c.start(); await f.flush();
  f.settings.analysisBackend='offline_only'; await f.ops.change(); await f.flush();
  assert.equal(f.aborted(),1);
  assert.equal(f.n('get-state'),0);
  assert.deepEqual(f.calls.map(x=>x.cmd),['startup-sync','startup-sync']);
  assert.equal(f.calls.at(-1).backend,'offline_only');
  assert.equal(f.bar.at(-1),false);
  f.c.deactivate();
});

test('file events during interrupted cold start are consumed by the rerun startup-sync',async()=>{
  const f=policyFixture(); f.hold.add('startup-sync');
  await f.c.start(); await f.flush();
  f.ops.signal(); f.settings.analysisBackend='opencode'; await f.ops.change(); await f.flush();
  assert.deepEqual(f.calls.map(x=>x.cmd),['startup-sync','startup-sync']);
  assert.equal(f.n('get-state'),0);
  f.ops.signal(); await f.flush();
  assert.deepEqual(f.calls.map(x=>x.cmd),['startup-sync','startup-sync','check-push']);
  assert.equal(f.calls.at(-1).backend,'opencode');
  f.c.deactivate();
});

test('warm policy change waits for get-state barrier before exactly one check-push',async()=>{
  const f=policyFixture(); await f.c.start(); await f.flush();
  f.hold.add('check-push'); f.ops.signal(); await f.flush();
  f.hold.add('get-state'); f.settings.analysisBackend='offline_only';
  const changed=f.ops.change(); await f.flush();
  assert.equal(f.aborted(),1);
  assert.equal(f.n('check-push'),1);
  assert.equal(f.n('get-state'),1);
  assert.equal(f.calls.at(-1).sync,true);
  f.release('get-state'); await changed; await f.flush();
  const rechecks=f.calls.filter(x=>x.cmd==='check-push').slice(1);
  assert.equal(rechecks.length,1);
  assert.equal(rechecks[0].backend,'offline_only');
  assert.equal(rechecks[0].manual,false);
  assert.equal(rechecks[0].sync,false);
  assert.equal(f.bar.at(-1),true);
  f.c.deactivate();
});

test('two consecutive policy changes release only the newest revision',{timeout:3000},async()=>{
  const f=policyFixture(); await f.c.start(); await f.flush();
  f.hold.add('check-push'); f.ops.signal(); await f.flush();
  f.hold.add('get-state'); f.settings.analysisBackend='offline_only';
  const first=f.ops.change(); await f.flush();
  f.settings.analysisBackend='opencode'; await f.ops.change(); await f.flush();
  assert.equal(f.aborted(),2);
  await first; await f.flush();
  assert.equal(f.n('get-state'),2);
  const rechecks=f.calls.filter(x=>x.cmd==='check-push').slice(1);
  assert.equal(rechecks.length,1);
  assert.equal(rechecks[0].backend,'opencode');
  f.c.deactivate();
});

test('failed policy sync keeps the signal pending without a busy loop',async()=>{
  const f=policyFixture(); await f.c.start(); await f.flush();
  f.fail.add('get-state'); await f.ops.change(); await f.flush();
  assert.equal(f.n('get-state'),1); assert.equal(f.n('check-push'),0);
  f.fail.add('get-state'); f.ops.signal(); await f.flush();
  assert.equal(f.n('get-state'),2); assert.equal(f.n('check-push'),0);
  f.ops.signal(); await f.flush();
  assert.equal(f.n('get-state'),3); assert.equal(f.n('check-push'),1);
  f.c.deactivate();
});

test('deactivate during a held barrier stops without further probes',async()=>{
  const f=policyFixture(); await f.c.start(); await f.flush();
  f.hold.add('check-push'); f.ops.signal(); await f.flush();
  f.hold.add('get-state'); void f.ops.change(); await f.flush();
  assert.equal(f.aborted(),1);
  f.c.deactivate(); await f.flush();
  assert.equal(f.aborted(),2);
  assert.equal(f.n('check-push'),1);
  assert.equal(f.n('get-state'),1);
});

test('manual reanalyze cancelled by policy change is reported, not replayed',async()=>{
  const f=policyFixture(); await f.c.start(); await f.flush();
  f.hold.add('reanalyze'); f.ops['advisor.retry'](); await f.flush();
  f.settings.analysisBackend='offline_only'; await f.ops.change(); await f.flush();
  assert.equal(f.n('reanalyze'),1);
  assert.equal(f.n('check-push'),1);
  assert.equal(f.calls.find(x=>x.cmd==='check-push').manual,false);
  assert.equal(f.ops['advisor.state']().reanalyzeCancelled,true);
  f.ops['advisor.retry'](); await f.flush();
  assert.equal(f.n('reanalyze'),2);
  assert.equal(f.ops['advisor.state']().reanalyzeCancelled,false);
  f.c.deactivate();
});

function processStub(complete){
 return (file,args,opts)=>{
  const child=new EventEmitter();
  child.stdout=new EventEmitter();child.stdout.setEncoding=()=>{};
  child.stdin=new EventEmitter();
  child.stdin.end=text=>queueMicrotask(()=>complete({child,file,args,opts,text}));
  return child;
 };
}
test('probe timeout covers both retry pages, model, and decisions; SIGTERM on cancellation',async()=>{
 assert.match(String(runner.runProbe),/findBinary/);
 const signal=new AbortController().signal;
 const result=await runner.runProbe('get-state',{},signal,{findBinary:()=>'/mock/update-advisor-probe',
  spawnImpl:processStub(({child,file,args,opts,text})=>{
   assert.equal(file,'/mock/update-advisor-probe');assert.deepEqual(args,['get-state']);assert.equal(text,'{}');
   assert.equal(opts.signal,signal);assert.equal(opts.timeout,125000);assert.equal(opts.killSignal,'SIGTERM');
   child.stdout.emit('data','{"ok":true}');child.emit('close',0);
  })});
 assert.equal(result.ok,true);
});
test('clipboard is strictly version-only and fails closed on stream errors or nonzero exit',async()=>{
 for(const outcome of ['ok','failure','stream','spawn']){
  const result=await runner.copyToClipboard('1.4.309',{platform:'darwin',spawnImpl:processStub(({child,file,args,opts,text})=>{
   assert.equal(file,'/usr/bin/pbcopy');assert.deepEqual(args,[]);assert.equal(opts.timeout,2000);
   assert.deepEqual(Object.keys(opts.env),['LANG']);assert.equal(text,'1.4.309');
   if(outcome==='stream')child.stdin.emit('error',Error());
   if(outcome==='spawn')child.emit('error',Error());
   child.emit('close',outcome==='failure'?1:0);
  })});
  assert.equal(result.ok,outcome==='ok');
 }
 for(const version of ['1.4.1\n','v1.4.1','1.4.1;exit','',4]){
  assert.equal((await runner.copyToClipboard(version,{platform:'darwin',spawnImpl:assert.fail})).ok,false);
 }
 assert.equal((await runner.copyToClipboard('1.4.1',{platform:'linux',spawnImpl:assert.fail})).ok,false);
});
test('advisor.copy trusts the current range, not panel input; badge and saved labels stay authoritative',async()=>{
 const copied=[];
 const snapshot={localVersion:'1.4.307',activePush:{localVersion:'1.4.305',remoteVersion:'1.4.310',versions:['1.4.306','1.4.307','1.4.308'],
   suggestedTags:[{slug:'new',label:'Browser',version:'1.4.308',versions:['1.4.309']}]},
   tagPreferences:{effectiveTags:[{slug:'old',label:'Browser'}]}};
 const f=fixture('os-keyring',{copy:v=>{copied.push(v);return {ok:true}},snapshot});
 await f.c.start();await tick();
 const copy=f.ops['advisor.copy'];
 for(const version of ['1.4.310','1.4.309','1.4.308'])assert.ok((await copy({version})).ok);
 for(const version of ['1.4.307','1.4.306','1.4.311','1.4.310;cmd',null,[]])assert.equal((await copy({version})).error,'invalid_version');
 for(const [slug,side] of [['new','skip'],['old','effective'],['new','remove']]){
  await f.ops['advisor.pref']({slug,side});
  assert.equal(f.calls.filter(c=>c.cmd==='set-tag-pref').at(-1).opts.label,'Browser');
 }
 f.c.deactivate();assert.equal((await copy({version:'1.4.310'})).ok,false);
 assert.deepEqual(copied,['1.4.310','1.4.309','1.4.308']);
});
test('advisor.key preserves precise errors without returning key material',async()=>{
 for(const status of ['unavailable','os-keyring']){
  const f=fixture(status,{snapshot:{ok:false,error:'decision_failed'}});await f.c.start();await tick();
  const key=opts=>f.ops['advisor.key']({action:'test',slot:'decision',key:'fake-test',...opts});
  if(status==='unavailable')assert.equal((await key()).error,'keyring_unavailable');
  else{
   assert.equal((await key({key:'x y'})).error,'invalid_key_format');
   assert.equal((await key({slot:'advisor'})).error,'origin_unapproved');
   assert.equal((await key()).error,'decision_failed');
   f.settings.analysisBackend='offline_only';await f.ops.change();
   assert.equal((await key()).error,'offline_only');
  }
  f.c.deactivate();
 }
});
