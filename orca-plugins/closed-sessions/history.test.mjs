import { test } from 'node:test'
import assert from 'node:assert/strict'
import activate from './plugin/src/worker.mjs'

const home = 'identity:alpha'
const team = 'identity:beta'
const tree = (id, projectId = 'p', hostId = 'local') =>
  ({ id, name: id === home ? '首页' : '分支乙', kind: 'worktree', projectId, hostId, branch: 'topic' })
const entry = (workspaceId, n, fields = {}) => ({
  hostId: 'local', workspaceId, agent: 'claude', sessionId: 'synthetic-' + n,
  title: 'Task ' + n, branch: 'topic-' + n, updatedAt: n, running: false, ...fields,
})

function rig(opts = {}) {
  const calls = [], posted = [], commands = {}, events = {}
  const state = {
    'workspace.readContext': { workspaceId: home },
    'project.list': { projects: [{ id: 'p', name: '测试', hostId: 'local', kind: 'git' }] },
    'workspace.list': { workspaces: [tree(home), tree(team), tree('foreign', 'q'), tree('remote', 'p', 'ssh:missing')] },
    'agent.listSessions': ({ workspaceId: w }) => w === team
      ? { sessions: [entry(team, 300, { running: true })] }
      : { sessions: Array.from({ length: 200 }, (_, i) => entry(home, i)), truncated: true },
    'agent.resume': { terminalId: 'demo-terminal', started: true },
    ...opts,
  }
  activate({
    host: {
      has: m => m in state,
      async call(m, args) {
        calls.push([m, args])
        const value = state[m]
        return typeof value === 'function' ? value(args) : value
      },
    },
    events: { on: (event, h) => { events[event] = h } },
    panels: { handle: (name, h) => { commands[name] = h }, post: (...args) => posted.push(args) },
  })
  const run = (method, args = {}, id = 'sidebar') =>
    commands['history.' + method](args, { panel: { id }, signal: new AbortController().signal })
  const open = id => run('open', {}, id)
  const resume = (key, id) => run('resume', { key }, id)
  const by = m => calls.filter(([name]) => name === m).map(([, args]) => args)
  return { run, open, resume, state, by, posted, events }
}

test('local project, search before pagination, clipped sources, no identities in UI', async () => {
  const { open, run, by } = rig()
  const p = await open()
  assert.equal(p.total, 201)
  assert.equal(p.rows.length, 50)
  assert.equal(p.partial, true)
  assert.equal(p.rows[0].title, 'Task 300')
  assert.deepEqual(by('agent.listSessions'), [home, team].map(workspaceId => ({ workspaceId, limit: 200 })))
  assert.ok(!JSON.stringify(p).includes('synthetic-'))
  const last = await run('page', { snapshot: p.snapshot, offset: 200 })
  assert.equal(last.rows.length, 1)
  assert.equal(last.rows[0].updated, null)
  for (const query of ['ＴＡＳＫ ３００', '分支乙', 'topic-300']) {
    assert.equal((await run('page', { snapshot: p.snapshot, query })).total, 1)
  }
  assert.equal((await run('page', { snapshot: p.snapshot, query: '.*' })).total, 0)
  assert.equal((await run('page', { snapshot: p.snapshot, idle: true })).total, 200)
  assert.equal(by('agent.listSessions').length, 2)
})

test('missing, ambiguous, hidden, or remote context never falls back to global history', async () => {
  for (const bad of [
    { 'workspace.readContext': null }, { 'workspace.readContext': {} },
    { 'workspace.list': { workspaces: [tree(home), tree(home, 'q')] } },
    { 'workspace.list': { workspaces: [tree(home, 'p', 'ssh:x')] } },
    { 'workspace.list': { workspaces: [tree(home, 'p', null)] } },
    { 'workspace.list': { workspaces: [tree(home, null)] } },
    { 'workspace.list': { workspaces: [{ ...tree(home), kind: 'folder' }] } },
    { 'project.list': { projects: [{ id: 'p', hostId: 'local', hidden: true }] } },
    { 'project.list': { projects: [{ id: 'p', hostId: 'runtime:r' }] } },
  ]) {
    const t = rig(bad)
    assert.equal((await t.open()).status, 'unavailable')
    assert.equal(t.by('agent.listSessions').length, 0)
  }
})

test('deduplicate only trusted tuples, reject unsupported providers and unbound rows', async () => {
  const t = rig({
    'agent.listSessions': ({ workspaceId: w }) => ({
      sessions: [
        entry(w, 1), entry(w, 1), entry(w, 2, { agent: 'not-supported' }),
        entry('wrong', 4), entry(w, 5, { hostId: 'ssh:X' }), entry(w, 6, { sessionId: '' }),
        entry(w, 7, { agent: 'codex', title: '', updatedAt: 0 }), entry(null, 8),
      ]
    })
  })
  const p = await t.open()
  assert.equal(p.total, 4)
  assert.equal(p.partial, true)
  assert.equal(p.rows.at(-1).title, '未命名会话')
  assert.equal(p.rows.at(-1).updated, null)
  assert.equal(new Set(p.rows.map(r => r.key)).size, 4)
})

test('one bad tree does not erase results or echo a host error', async () => {
  const t = rig({
    'agent.listSessions': ({ workspaceId: w }) => {
      if (w === home) throw Error('private-path')
      return { sessions: [entry(w, 7)] }
    }
  })
  const p = await t.open()
  assert.equal(p.total, 1)
  assert.equal(p.partial, true)
  assert.doesNotMatch(JSON.stringify(p), /private-path/)
})

test('a row key is scoped to the originating panel, generation and live project', async () => {
  const t = rig()
  const first = await t.open()
  const key = first.rows[0].key
  assert.equal((await t.resume(key, 'other')).status, 'stale')
  assert.equal((await t.resume('unknown')).status, 'stale')
  const p = await t.open()
  assert.equal((await t.resume(key)).status, 'stale')
  assert.equal((await t.run('page', { snapshot: first.snapshot })).status, 'stale')
  t.state['workspace.readContext'] = { workspaceId: team }
  assert.equal((await t.resume(p.rows[0].key)).status, 'stale')
  assert.equal(t.by('agent.resume').length, 0)
})

test('session or worktree disappearance blocks stale resume and forged parameters', async () => {
  for (const gone of [
    { 'agent.listSessions': { sessions: [] } },
    { 'workspace.list': { workspaces: [tree(home)] } },
    { 'workspace.list': { workspaces: [tree(home), tree(team, 'q')] } },
    { 'project.list': { projects: [] } },
  ]) {
    const t = rig()
    const key = (await t.open()).rows[0].key
    Object.assign(t.state, gone)
    assert.equal((await t.run('resume', { key, agent: 'codex', sessionId: 'user-value' })).status, 'stale')
    assert.equal(t.by('agent.resume').length, 0)
  }
})

test('never launch twice, even across panels; reuse existing terminal without taking focus', async () => {
  let release
  const latch = new Promise(resolve => { release = resolve })
  const t = rig({ 'agent.resume': async () => { await latch; return { terminalId: 't', started: false } } })
  const a = await t.open(), b = await t.open('other')
  const pending = t.resume(a.rows[0].key)
  await new Promise(r => setImmediate(r))
  assert.equal((await t.resume(b.rows[0].key, 'other')).status, 'busy')
  release()
  assert.equal((await pending).status, 'existing')
  assert.equal((await t.resume(a.rows[0].key)).status, 'existing')
  assert.deepEqual(t.by('agent.resume'), [{ workspaceId: team, agent: 'claude', sessionId: 'synthetic-300' }])
  assert.equal(t.by('terminal.focus').length, 0)
})

test('retry a definite failure; timeout requires refresh and does not retry', async () => {
  const t = rig({ 'agent.resume': () => { throw Error('denied') } })
  const p = await t.open()
  const key = p.rows[0].key
  assert.equal((await t.resume(key)).status, 'failed')
  t.state['agent.resume'] = { terminalId: 'x', started: true }
  assert.equal((await t.resume(key)).status, 'started')
  t.state['agent.resume'] = () => { throw Object.assign(Error('timeout'), { code: 'timeout' }) }
  assert.equal((await t.resume(p.rows[1].key)).status, 'uncertain')
  assert.equal((await t.resume(p.rows[1].key)).status, 'stale')
  assert.equal(t.by('agent.resume').length, 3)
})

test('workspace changes invalidate snapshots, repeated terminal updates do not', async () => {
  const t = rig()
  const p = await t.open()
  t.events['workspace.changed']({ context: { workspaceId: home } })
  assert.equal(t.posted.length, 0)
  t.events['workspace.changed']({ context: { workspaceId: team } })
  assert.equal(t.posted[0][0], 'history.changed')
  assert.equal((await t.run('page', { snapshot: p.snapshot })).status, 'stale')
  assert.equal((await t.resume(p.rows[0].key)).status, 'stale')
})

test('reject racing reads after a project switch, including old responses', async () => {
  let release
  const latch = new Promise(resolve => { release = resolve })
  const t = rig({ 'agent.listSessions': async ({ workspaceId: w }) => { await latch; return { sessions: [entry(w, 2)] } } })
  const pending = t.open()
  await new Promise(r => setImmediate(r))
  t.state['workspace.readContext'] = { workspaceId: 'foreign' }
  t.events['workspace.changed']({ context: { workspaceId: 'foreign' } })
  release()
  const p = await pending
  assert.equal(p.status, 'stale')
  assert.ok(!p.rows?.length)
})

test('truncated host catalogs, many worktrees and bounded parallelism', async () => {
  let active = 0, peak = 0
  const spaces = [tree(home), ...Array.from({ length: 12 }, (_, i) => tree('ws' + i))]
  const t = rig({
    'workspace.list': { truncated: true, workspaces: spaces },
    'agent.listSessions': async ({ workspaceId: w }) => {
      peak = Math.max(peak, ++active)
      await new Promise(r => setImmediate(r))
      active--
      return { sessions: [entry(w, 1)] }
    }
  })
  let p = await t.open()
  for (let i = 0; p.remaining && i < 8; i++)p = await t.run('more', { snapshot: p.snapshot })
  assert.equal(peak, 2)
  assert.equal(p.partial, true)
  assert.equal(p.total, 13)
})

test('skip invalid fields and cap transport even at maximum page size', async () => {
  const t = rig({
    'agent.listSessions': ({ workspaceId: w }) => ({
      sessions: Array.from({ length: 50 }, (_, i) =>
        entry(w, i, { title: '字'.repeat(5000), branch: '长'.repeat(5000) }))
    })
  })
  const p = await t.open()
  assert.ok(Buffer.byteLength(JSON.stringify(p)) < 1024 * 1024)
  assert.equal((await t.run('page', { query: 'a'.repeat(5000), snapshot: p.snapshot })).status, 'invalid')
})

// A cached success must not be presented as a success in a different workspace.
test('changing context also invalidates a previous successful resume', async () => {
  const t = rig()
  const { key } = (await t.open()).rows[0]
  assert.equal((await t.resume(key)).status, 'started')
  t.state['workspace.readContext'] = null
  assert.equal((await t.resume(key)).status, 'stale')
  assert.equal(t.by('agent.resume').length, 1)
})

test('catalog truncation explains missing identity, unknown host method denies access', async () => {
  const t = rig({ 'workspace.list': { truncated: true, workspaces: [tree('other')] } })
  assert.equal((await t.open()).status, 'incomplete')
  assert.equal(t.by('agent.listSessions').length, 0)
  const u = rig({ 'project.list': { truncated: true, projects: [] } })
  assert.equal((await u.open()).status, 'incomplete')
  assert.equal(u.by('agent.listSessions').length, 0)
  const v = rig()
  delete v.state['agent.listSessions']
  assert.equal((await v.open()).status, 'denied')
})

test('snapshot expires; duplicate project and changed row binding never launch', async () => {
  const t = rig()
  const first = await t.open()
  const now = Date.now
  try {
    Date.now = () => now() + 121000
    assert.equal((await t.run('page', { snapshot: first.snapshot })).status, 'stale')
    assert.equal((await t.resume(first.rows[0].key)).status, 'stale')
  } finally { Date.now = now }
  const second = await t.open()
  t.state['agent.listSessions'] = { sessions: [entry(team, 300, { hostId: 'runtime:other' })] }
  assert.equal((await t.resume(second.rows[0].key)).status, 'stale')
  t.state['project.list'].projects.push({ ...t.state['project.list'].projects[0] })
  assert.equal((await t.open()).status, 'unavailable')
  assert.equal(t.by('agent.resume').length, 0)
})

test('bounded concurrency includes simultaneous panels', async () => {
  let n = 0, max = 0
  const t = rig({
    'agent.listSessions': async ({ workspaceId }) => {
      max = Math.max(max, ++n)
      await new Promise(r => setImmediate(r))
      n--
      return { sessions: [entry(workspaceId, 1)] }
    }
  })
  const both = await Promise.all([t.open('a'), t.open('b')])
  assert.equal(max, 2)
  assert.ok(both.every(p => p.total === 2))
})
test('large projects stop scanning at the memory ceiling and remain visibly partial', async () => {
  const trees = [tree(home), ...Array.from({ length: 55 }, (_, i) => tree('branch-' + i))]
  const t = rig({
    'workspace.list': { workspaces: trees },
    'agent.listSessions': ({ workspaceId: w }) => ({
      sessions: Array.from({ length: 200 }, (_, i) => entry(w, i)), truncated: false,
    }),
  })
  let p = await t.open()
  for (let i = 0; p.remaining && i < 10; i++) p = await t.run('more', { snapshot: p.snapshot })
  assert.equal(p.total, 10000)
  assert.equal(p.partial, true)
  assert.equal(p.remaining, 0)
  assert.equal(t.by('agent.listSessions').length, 50)
})
