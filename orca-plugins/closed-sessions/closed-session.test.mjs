import { test } from 'node:test'
import assert from 'node:assert/strict'
import { transition, collect, page, guardOpen, toClosedRow } from './overlay/src/shared/ai-vault/contracts/closed-session.ts'

const closed = { revision: 1, closed: true }
const close = { userTabId: 'tab-1', retired: 'tab-1', visible: false, background: false }
const workspace = { project: 'P', label: 'feature-A', issue: 'CHX-106' }
const rec = (id, at) => ({
  sessionId: id, provider: 'codex', conversationName: '修复 ' + id, closeMark: closed,
  location: { executionHostId: 'local', workspaceId: 'w' },
  lastTurn: { messageAt: at, at: 999999, model: 'Model-A' }
})
const row = (id, at) => toClosedRow(rec(id, at), workspace)

test('only a proven user close of this exact tab counts; no legacy or failed evidence', () => {
  assert.deepEqual(transition(undefined, close), closed)
  for (const override of [{userTabId:undefined}, {retired:null}, {userTabId:'stale'}, {background:true}]) {
    assert.ok(!transition(undefined, {...close,...override})?.closed)
  }
  assert.equal(transition(closed,{...close,retired:null}), closed)
  const open = transition(closed,{...close,visible:true})
  assert.deepEqual(open,{revision:2,closed:false})
  assert.deepEqual(transition(open,close),{revision:3,closed:true})
  assert.equal(transition(open,{...close,retired:'new-tab'}),open)
})

test('unknown existing history, non-local and still-held records are never synthesized', () => {
  const records = [rec('visible',4),rec('sleeping',5),rec('valid',2),
    {...rec('unknown',10),closeMark:undefined},
    {...rec('wrong',8),location:{workspaceId:'other',executionHostId:'local'}},
    {...rec('ssh',6),location:{workspaceId:'w',executionHostId:'ssh:test'}}]
  const found = collect(records,'P',id => id==='w'?workspace:{...workspace,project:'Q'},
    id => ['visible','sleeping'].includes(id))
  assert.deepEqual(found.map(r=>r.sessionId), ['valid'])
  assert.equal(collect(records,'Q',()=>null,()=>false).length,0)
})

test('scope, newest message not status time, tie ordering, aliases, missing data and 201+', () => {
  const rows = Array.from({length:235},(_,i)=>row('S'+String(i).padStart(3,'0'),i))
  rows.push(row('Unknown',undefined),row('Tied',234))
  const snapshot = JSON.stringify(rows)
  const result = []
  for (let offset=0;offset<rows.length;offset+=50) result.push(...page(rows,'',offset).items)
  assert.equal(result.length,237)
  assert.equal(new Set(result.map(r=>r.sessionId)).size,237)
  assert.deepEqual(result.slice(0,2).map(r=>r.sessionId),['S234','Tied'])
  assert.equal(result.at(-1).lastMessageAt,null)
  assert.equal(page(rows,'修复 S000',0).items[0].sessionId,'S000')
  for(const q of ['  chx-106 ', '#106', 'model-a', 'FEATURE-A', '修复']) assert.equal(page(rows,q,0).total,237)
  assert.equal(page(rows,'[.*',0).total,0)
  assert.equal(JSON.stringify(rows),snapshot)
})

test('close generation and original host identity survive persistence, stale clicks rejected', () => {
  const r = row('one',77)
  const saved = JSON.parse(JSON.stringify(r))
  assert.equal(guardOpen(saved,r),true)
  for(const change of [{revision:3},{workspaceId:'other'},{sessionId:'other'},{agent:'claude'}]) {
    assert.equal(guardOpen(saved,{...r,...change}),false)
  }
  assert.equal(guardOpen(saved,undefined),false)
  assert.equal(guardOpen(saved,{...r,alreadyOpen:true,revision:2}),true)
  assert.equal(guardOpen(saved,{...r,alreadyOpen:true,revision:4}),false)
  assert.ok(!JSON.stringify(r).includes('999999'))
})
