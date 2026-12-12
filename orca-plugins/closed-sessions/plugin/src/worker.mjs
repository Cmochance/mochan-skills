// No filesystem, network, shell, storage, private IPC or client patch.
// All identifiers remain on this side of the panel bridge.
import { randomUUID } from 'node:crypto'

const PAGE = 50, PER_TREE = 200, MAX_TREES = 500
const BATCH = 8, TTL = 120_000, MAX_ROWS = 10_000, MAX_PANELS = 4
// agent.listSessions.agent is a string; agent.resume accepts a narrower union.
// See Orca 1.4.305, orca/host HostMethods["agent.resume"].
const RESUMABLE = new Set([
  'claude', 'codebuddy', 'codex', 'qoder', 'qoder-cn', 'qwen-code', 'gemini', 'antigravity',
  'opencode', 'opencode2', 'pi', 'mimo-code', 'droid', 'grok', 'devin', 'omp', 'prime-agent',
  'copilot', 'cursor', 'kimi', 'muse', 'zcode', 'dsh', 'jcode', 'kiro', 'hermes',
])
const id = v => typeof v === 'string' && v.length <= 1024 && !!v.trim() && !/[\x00-\x1f\x7f]/.test(v)
const display = v => typeof v === 'string'
  ? v.slice(0, 512).replace(/[\x00-\x1f\x7f\u202a-\u202e\u2066-\u2069]/g, ' ').trim() : ''
const fold = v => v.normalize('NFKC').toLowerCase().trim()
const one = rows => rows.length === 1 ? rows[0] : null
const isLocal = w => w?.hostId === 'local' && w.kind === 'worktree' && id(w.id) && id(w.projectId)
const unavailable = { status: 'unavailable' }
const stale = { status: 'stale' }
const invalid = { status: 'invalid' }
const denied = e => ['capability_denied', 'not_permitted', 'consent_required', 'unknown_method'].includes(e?.code)

async function projectScope(call) {
  const active = (await call('workspace.readContext'))?.workspaceId
  if (!id(active)) return null
  const [ws, ps] = await Promise.all([call('workspace.list'), call('project.list')])
  const incomplete = { status: 'incomplete' }
  const current = one(ws.workspaces.filter(w => w?.id === active))
  if (!current && ws.truncated) return incomplete
  if (!isLocal(current)) return null
  const project = one(ps.projects.filter(p => p?.id === current.projectId && p.hostId === 'local'))
  if (!project && ps.truncated) return incomplete
  if (!project || project.hidden || project.kind !== 'git') return null
  const counts = new Map()
  for (const w of ws.workspaces) counts.set(w?.id, (counts.get(w?.id) || 0) + 1)
  const local = ws.workspaces.filter(w => isLocal(w) && w.projectId === project.id)
  const trees = local.filter(w => counts.get(w.id) === 1).slice(0, MAX_TREES)
  if (!trees.includes(current)) return null
  // Always put the currently selected worktree in the first batch.
  trees.unshift(...trees.splice(trees.indexOf(current), 1))
  return {
    active, project: project.id, name: display(project.name), trees,
    partial: !!(ws.truncated || ps.truncated || trees.length !== local.length),
  }
}

function trusted(row, tree) {
  return row?.hostId === 'local' && row.workspaceId === tree.id &&
    RESUMABLE.has(row.agent) && id(row.sessionId)
}

function append(s, tree, result) {
  if (!Array.isArray(result?.sessions)) { s.partial = true; return }
  if (result.truncated || result.sessions.length > PER_TREE) s.partial = true
  for (const row of result.sessions.slice(0, PER_TREE)) {
    if (!trusted(row, tree)) { s.partial = true; continue }
    const identity = JSON.stringify(['local', s.project, tree.id, row.agent, row.sessionId])
    if (s.items.has(identity)) continue
    if (s.items.size >= MAX_ROWS) { s.partial = true; break }
    const title = display(row.title) || '未命名会话'
    const workspace = display(tree.name) || '未命名工作树'
    const branch = display(row.branch) || display(tree.branch)
    const updated = Number.isFinite(row.updatedAt) && row.updatedAt > 0 &&
      row.updatedAt <= 8.64e15 ? row.updatedAt : null
    const summary = {
      key: randomUUID(), title, workspace, branch, agent: row.agent, updated,
      running: typeof row.running === 'boolean' ? row.running : null,
    }
    const item = {
      summary, identity, workspaceId: tree.id, sessionId: row.sessionId, agent: row.agent,
      search: fold([title, workspace, branch, row.agent].join('\n')),
    }
    s.items.set(identity, item)
    s.keys.set(summary.key, item)
  }
}

function page(s, { query = '', idle = false, offset = 0 }) {
  if (typeof query !== 'string' || query.length > 200 || typeof idle !== 'boolean' ||
    !Number.isSafeInteger(offset) || offset < 0 || offset > MAX_ROWS || offset % PAGE) return invalid
  const q = fold(query)
  const all = s.sorted.filter(r => (!idle || r.summary.running === false) && r.search.includes(q))
  return {
    status: 'ok', snapshot: s.token, project: s.name, remaining: s.trees.length - s.cursor,
    partial: s.partial, failed: s.failed, total: all.length, offset,
    rows: all.slice(offset, offset + PAGE).map(r => r.summary),
  }
}

export default function activate(orca) {
  const snapshots = new Map()
  const inFlight = new Set()
  let activeId

  function invalidate(key) {
    const prior = snapshots.get(key)
    if (prior) clearTimeout(prior.expiry)
    snapshots.delete(key)
  }
  function live(s, ctx) {
    return snapshots.get(ctx.panel.id) === s && !ctx.signal?.aborted && Date.now() < s.expiresAt
  }
  function call(ctx) {
    return (method, params = {}) => {
      if (!orca.host.has(method)) throw Object.assign(Error('unsupported'), { code: 'unknown_method' })
      return orca.host.call(method, params, {
        signal: ctx.signal, timeoutMs: method === 'agent.resume' ? 14_000 : 3_000,
      })
    }
  }
  // Limit outstanding history reads across panels, including resume checks.
  let slots = 2
  const waiting = []
  async function history(invoke, s, ctx, workspaceId) {
    if (slots > 0) slots--
    else await new Promise(resolve => waiting.push(resolve))
    try {
      if (!live(s, ctx)) throw Error('stale')
      return await invoke('agent.listSessions', { workspaceId, limit: PER_TREE })
    } finally {
      const next = waiting.shift()
      if (next) next()
      else slots++
    }
  }

  orca.events.on('workspace.changed', ({ context }) => {
    const next = context?.workspaceId ?? null
    if (activeId === next) return
    const first = activeId === undefined
    activeId = next
    if (first && snapshots.size === 0) return
    for (const key of snapshots.keys()) invalidate(key)
    orca.panels.post('history.changed', {})
  })

  async function collect(s, ctx, args) {
    if (s.scanning) return { status: 'busy' }
    s.scanning = true
    const invoke = call(ctx)
    const end = Math.min(s.cursor + BATCH, s.trees.length)
    try {
      while (s.cursor < end && live(s, ctx)) {
        const pair = s.trees.slice(s.cursor, Math.min(end, s.cursor + 2))
        const batches = await Promise.allSettled(pair.map(w => history(invoke, s, ctx, w.id)))
        if (!live(s, ctx)) return stale
        for (const [i, b] of batches.entries()) {
          if (b.status === 'rejected') {
            if (denied(b.reason)) return { status: 'denied' }
            s.failed++; s.partial = true
          } else append(s, pair[i], b.value)
        }
        s.cursor += pair.length
        if (s.items.size >= MAX_ROWS && s.cursor < s.trees.length) {
          s.partial = true; s.cursor = s.trees.length
        }
      }
      if (!live(s, ctx) || (await invoke('workspace.readContext'))?.workspaceId !== s.active ||
        !live(s, ctx)) return stale
      s.sorted = [...s.items.values()].sort((a, b) =>
        (b.summary.updated ?? 0) - (a.summary.updated ?? 0) || (a.identity < b.identity ? -1 : 1))
      return page(s, args)
    } finally { s.scanning = false }
  }

  function handle(method, fn) {
    orca.panels.handle('history.' + method, async (input = {}, ctx) => {
      if (!input || typeof input !== 'object' || Array.isArray(input)) return invalid
      try { return await fn(input, ctx) }
      catch (e) { return { status: denied(e) ? 'denied' : 'failed' } }
    })
  }

  handle('open', async (input, ctx) => {
    const key = ctx.panel.id
    invalidate(key)
    if (snapshots.size >= MAX_PANELS) invalidate(snapshots.keys().next().value)
    const s = {
      token: randomUUID(), expiresAt: Date.now() + TTL, cursor: 0, failed: 0,
      items: new Map(), keys: new Map(), sorted: [], done: new Map(),
    }
    snapshots.set(key, s)
    s.expiry = setTimeout(() => { if (snapshots.get(key) === s) invalidate(key) }, TTL)
    s.expiry.unref?.()
    const scope = await projectScope(call(ctx))
    if (!live(s, ctx)) return stale
    if (!scope) return unavailable
    if (scope.status) return scope
    activeId = scope.active
    Object.assign(s, scope)
    return collect(s, ctx, input)
  })

  for (const name of ['page', 'more']) {
    handle(name, async (args, ctx) => {
      const s = snapshots.get(ctx.panel.id)
      if (!s?.active || args.snapshot !== s.token || !live(s, ctx)) return stale
      if ((await call(ctx)('workspace.readContext'))?.workspaceId !== s.active || !live(s, ctx)) return stale
      if (s.scanning) return { status: 'busy' }
      return name === 'more' ? collect(s, ctx, args) : page(s, args)
    })
  }

  handle('resume', async ({ key }, ctx) => {
    const s = snapshots.get(ctx.panel.id)
    const row = s?.keys.get(key)
    if (!row || !live(s, ctx)) return stale
    const { identity, workspaceId, sessionId, agent } = row
    if (inFlight.has(identity)) return { status: 'busy' }
    inFlight.add(identity)
    const invoke = call(ctx)
    try {
      const scope = await projectScope(invoke)
      if (!scope || !live(s, ctx) || scope.active !== s.active || scope.project !== s.project ||
        !scope.trees.some(t => t.id === workspaceId)) return stale
      const batch = await history(invoke, s, ctx, workspaceId)
      const match = one(batch.sessions.filter(r => trusted(r, { id: workspaceId }) &&
        r.sessionId === sessionId && r.agent === agent))
      if (!match || (await invoke('workspace.readContext'))?.workspaceId !== s.active ||
        !live(s, ctx)) return stale
      if (s.done.has(identity)) return s.done.get(identity)
      let result
      try { result = await invoke('agent.resume', { workspaceId, agent, sessionId }) }
      catch (e) {
        if (!['timeout', 'unavailable', 'cancelled'].includes(e?.code)) throw e
      }
      if (!result?.terminalId || typeof result.started !== 'boolean') {
        // After a timeout a launch may have succeeded. Never launch again on this snapshot.
        for (const [k, other] of snapshots) if (other.items.has(identity)) invalidate(k)
        return { status: 'uncertain' }
      }
      const answer = { status: result.started ? 'started' : 'existing' }
      for (const other of snapshots.values()) if (other.items.has(identity)) other.done.set(identity, answer)
      return answer
    } finally { inFlight.delete(identity) }
  })
}
