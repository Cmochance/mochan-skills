// Run with the patched checkout on disk. No app startup, account, network or real transcripts.
const path = require('node:path')
const fs = require('node:fs')
const os = require('node:os')
const test = require('node:test')
const assert = require('node:assert/strict')
const { build } = require('esbuild')
const { JSDOM } = require('jsdom')
const React = require('react')
const src = process.env.ORCA_SOURCE
if (!src || !fs.existsSync(path.join(src,'src/main/runtime'))) throw Error('Set ORCA_SOURCE to an isolated, patched checkout')

const stub = {
  '@/components/ui/dialog': "const d=require('radix-ui/dialog');exports.Dialog=d.Root;exports.DialogContent=d.Content;exports.DialogTitle=d.Title",
  '@/lib/agent-session/open/activate-ai-vault-structured-session': 'exports.openDesktopStructuredSession=(...args)=>global.__open(...args)'
}
async function bundle(t, name, entry) {
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'closed-host-test-'))
  t.after(()=>fs.rmSync(dir,{recursive:true,force:true}))
  const outfile=path.join(dir,name+'.cjs')
  await build({ absWorkingDir:src, entryPoints:[entry], outfile, bundle:true, platform:'node',
    format:'cjs', jsx:'automatic', packages:'external', logLevel:'silent',
    plugins:[{name:'fixture-boundaries', setup(b){
      b.onResolve({filter:/.*/}, args=>{
        if (stub[args.path]) return {path:args.path,namespace:'test'}
        if (args.path.endsWith('/structured-agent-session-registry')) return {path:'host',namespace:'test'}
        // The two concrete journal branches below never use reservations, launches, or delivery.
        if (args.importer.endsWith('/structured-agent-session-close.ts') &&
            !args.path.endsWith('/structured-agent-session-host-tab-id')) {
          return {path:'unused', namespace:'test'}
        }
        if (args.importer.endsWith('/agent-session-store-command.ts') &&
            !args.path.endsWith('/closed-session') && !args.path.endsWith('/agent-session-tab-table')) {
          return {path:'unused', namespace:'test'}
        }
        if (args.importer.endsWith('/agent-session-tab-table.ts') &&
            args.path.endsWith('/structured-agent-session-projection')) return {path:'projection',namespace:'test'}
      })
      b.onLoad({filter:/.*/,namespace:'test'},({path:key})=>({
        contents:stub[key] || ({
          host:'exports.getStructuredAgentSessionHost=()=>global.__host',
          projection:'exports.structuredAgentSessionTabId=id=>"structured-agent-session-"+id',
          unused:'module.exports={}'
        })[key], resolveDir:src
      }))
    }}]})
  return require(outfile)
}

test('real journal tab-visibility command, project IPC reader, dialog and reopen request', async t=>{
  const dom=new JSDOM('<!DOCTYPE html><html><body></body></html>',{url:'https://fixture.invalid/',pretendToBeVisual:true})
  t.after(()=>dom.window.close())
  for(const k of ['window','document','HTMLElement','Element','Node','NodeFilter','HTMLInputElement',
    'MutationObserver','CustomEvent','Event','getComputedStyle','requestAnimationFrame','cancelAnimationFrame']) {
    global[k]=dom.window[k]
  }
  const {render,fireEvent,screen,waitFor,cleanup}=require('@testing-library/react')
  t.after(cleanup)
  const {applyAgentSessionStoreCommand:commit}=await bundle(t,'writer','src/main/runtime/agent-session/records/agent-session-store-command.ts')
  const {closedSessionPage:read}=await bundle(t,'reader','src/main/ipc/ai-vault/closed-session-page.ts')
  const {ClosedSessionPicker:Picker}=await bundle(t,'picker','src/renderer/src/components/right-sidebar/ai-vault/panel/ClosedSessionPicker.tsx')
  const state={sessionTabs:null,unreadableRecords:new Map(),records:new Map()}
  const W1='r::/tmp/A',W2='r::/tmp/B'
  for (let i=0;i<237;i++) {
    const sessionId='chat-'+String(i).padStart(3,'0')
    const workspaceId=i===236?'other::/tmp/A':i%2?W2:W1
    state.records.set(sessionId,{sessionId,provider:'codex',conversationName:'Review '+sessionId,
      location:{executionHostId:'local',workspaceId},lastTurn:{at:999,messageAt:i+1,model:'test-model'}})
    const cmd={kind:'tab-visibility',sessionId,legacyTabIds:[],tabId:'tab-'+i}
    commit(state,{...cmd,visible:true})
    commit(state,{...cmd,visible:false,userTabId:i===235?'wrong':cmd.tabId})
  }
  global.__host={deps:{store:{
    listConversations:()=>Array.from(state.records.values()),
    getConversation:id=>state.records.get(id),
    isSessionTabVisible:id=>Boolean(state.sessionTabs.tabIdFor(id)),
    isSessionTabRetired:id=>!state.sessionTabs.tabIdFor(id),
    isSessionInBackground:id=>state.sessionTabs.isInBackground(id),
    isSessionUnreadable:()=>false
  }}}
  const store={getRepos:()=>[{id:'r'},{id:'other'}], getProjectHostSetups:()=>[],
    getFolderWorkspaces:()=>[],getWorktreeMeta:id=>id===W2?{displayName:'Work B',linkedLinearIssue:'CHX-106'}:undefined}
  const args={activeWorkspace:W1,query:'',offset:0}
  const first=read(store,args)
  assert.equal(first.total,235)
  assert.equal(first.items.length,50)
  assert.equal(read(store,{...args,query:'chat-000'}).items.length,1)
  assert.equal(read(store,{...args,query:'CHX-106'}).total,117)
  assert.equal(read(store,{...args,offset:50,snapshot:'bad'}).refreshed,true)
  assert.throws(()=>read(store,{...args,offset:-1}))
  assert.throws(()=>read(store,{...args,activeWorkspace:'not-a-project'}))
  window.api={aiVault:{listClosedSessions:async req=>read(store,req)}}
  let attempts=0
  global.__open=async req=>{
    attempts++
    if (attempts===1) throw Error('offline')
    const {sessionId,workspaceId}=req.structuredSession
    assert.equal(workspaceId,W2)
    assert.equal(sessionId,'chat-001')
    commit(state,{kind:'tab-visibility',visible:true,sessionId,tabId:'fresh',legacyTabIds:[],now:42})
    return {kind:'opened',target:{sessionId,worktreeId:workspaceId,agent:'codex'}}
  }
  render(React.createElement(Picker,{workspaceId:W1}))
  fireEvent.click(screen.getByText('已关闭会话 · 本项目'))
  await screen.findByText('共 235 条')
  fireEvent.click(screen.getByText('下一页'))
  await screen.findByText('Review chat-184')
  const input=screen.getByRole('searchbox')
  fireEvent.change(input,{target:{value:'chat-001'}})
  await screen.findByText('共 1 条')
  assert.match(screen.getByRole('option').textContent,/Work B.*CHX-106/)
  fireEvent.keyDown(input,{key:'Enter'})
  await screen.findByRole('alert')
  assert.equal(read(store,args).total,235)
  fireEvent.click(screen.getByRole('option'))
  await waitFor(()=>assert.ok(!screen.queryByRole('dialog')))
  assert.equal(attempts,2)
  assert.equal(read(store,args).total,234)
  assert.equal(read(store,{...args,lookup:'chat-001'}).items[0].alreadyOpen,true)
  assert.equal(read(store,{...args,offset:50,snapshot:first.snapshot}).refreshed,true)
  commit(state,{kind:'tab-visibility',visible:false,sessionId:'chat-001',userTabId:'tab-1',legacyTabIds:[]})
  assert.equal(read(store,args).total,234)
})

test('host admission: exact tab identity, failed storage, background and replaced tab', async t=>{
  const {retireCapturedStructuredSessionSurface:retire}=await bundle(t,'close','src/main/runtime/agent-session/lifecycle/structured-agent-session-close.ts')
  for (const [wire, before, mode, captured] of [
    ['agent-session:S','structured-agent-session-S','ok',true],
    ['agent-chat-tab-v1-new','agent-chat-tab-v1-new','ok',true],
    ['agent-chat-tab-v1-old','agent-chat-tab-v1-new','ok',false],
    [undefined,'structured-agent-session-S','ok',false],
    ['agent-session:S','structured-agent-session-S','background',false],
    ['agent-session:S','structured-agent-session-S','failure',false],
    ['agent-session:S','structured-agent-session-S','replaced',false]
  ]) {
    let id=before
    let saved=null
    const host={
      deps:{logger:{warn(){}}},getSessionTabId:()=>id,
      setSessionTabVisibility:async (_id,_show,_tab,opts)=>{
        if(mode==='replaced') id='newer'
        opts.check()
        if(mode==='failure') throw Error('test disk failure')
        saved=opts.userTabId
        id=null
      }
    }
    const result=await retire(host,'S',{tableId:before},undefined, mode==='background',wire)
    assert.equal(result.committed,!['failure','replaced'].includes(mode))
    assert.equal(saved===before,captured)
  }
})
