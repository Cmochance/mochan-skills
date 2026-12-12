import { assert, hostError, mockHost, mount, mountWorker, test } from 'orca/testing'
import type { JsonValue } from 'orca'
import * as main from './worker.mjs'
import * as panel from './panel'
import { active, fixture, sibling } from './fixture'

const filter = { label: '仅显示未检测到运行终端的会话' }
const search = { label: '搜索会话' }
async function open(capabilities?: string[]) {
  const host = mockHost({ results: fixture(), capabilities })
  const worker = await mountWorker(main, { host })
  const requests = Object.fromEntries(['history.open', 'history.page', 'history.more', 'history.resume']
    .map(name => [name, (input: JsonValue) => worker.request(name, input, { panel: 'history' })]))
  const view = await mount(panel, { host: mockHost({ requests }) })
  async function close() {
    assert.deepEqual(view.refusals, [])
    assert.deepEqual(view.errors, [])
    assert.deepEqual(worker.logs, [])
    await view.unmount()
    await worker.deactivate()
  }
  return { host, worker, view, close }
}

test('panel can page, filter and submit a literal query without launching', async () => {
  const { host, view, close } = await open()
  assert.ok(view.find({ label: 'Demo 106' }))
  assert.ok(view.find({ text: /部分结果/ }))
  assert.equal(view.findAll({ type: 'ListItem' }).length, 50)
  await view.press({ text: '下一页' })
  assert.ok(view.find({ label: 'Task 0' }))
  assert.ok(view.find({ text: /更新时间未知/ }))
  await view.toggle(filter)
  assert.equal(view.find({ label: 'Demo 106' }), null)
  await view.type(search, 'ＤＥＭＯ １０６', { submit: true })
  assert.ok(view.find({ text: /没有匹配/ }))
  await view.toggle(filter)
  assert.ok(view.find({ label: 'Demo 106' }))
  assert.equal(host.callsOf('agent.listSessions').length, 2)
  assert.deepEqual(host.callsOf('agent.resume'), [])
  assert.deepEqual(host.refusals, [])
  await close()
})

test('row press resumes in the owning tree, without focus, shell, raw ids or duplicate calls', async () => {
  const { host, view, close } = await open()
  await view.press({ label: 'Demo 106' })
  assert.ok(view.find({ text: /已有终端/ }))
  assert.deepEqual(host.callsOf('agent.resume'), [
    { workspaceId: sibling, sessionId: 'example-0', agent: 'claude' },
  ])
  assert.deepEqual(host.callsOf('terminal.focus'), [])
  assert.ok(!JSON.stringify(view.tree()).includes('example-'))
  assert.deepEqual(host.refusals, [])
  await close()
})

test('workspace change clears results and query; terminal-only events do not', async () => {
  const { host, view, worker, close } = await open()
  await view.type(search, 'topic')
  await worker.emit('workspace.changed', { context: { ...fixture()['workspace.readContext'], workspaceId: active } })
  assert.equal(worker.posts.length, 0)
  host.respond('workspace.readContext', null)
  await worker.emit('workspace.changed', { context: null })
  assert.equal(worker.posts[0].event, 'history.changed')
  await view.post('history.changed', {})
  assert.equal(view.find({ label: 'Demo 106' }), null)
  assert.ok(view.find({ text: /本机 Git/ }))
  host.respond('workspace.readContext', fixture()['workspace.readContext'])
  await view.press({ text: '刷新' })
  assert.equal(view.valueOf(search), '')
  assert.ok(view.find({ label: 'Task 5' }))
  await close()
})

test('host enforces launch permission, panel reports denial', async () => {
  const { host, view, close } = await open(['workspace:read', 'history:read'])
  await view.press({ label: 'Task 17' })
  assert.ok(view.find({ text: /权限/ }))
  assert.equal(host.refusals[0].code, 'capability_denied')
  await close()
})

test('display an uncertain launch without replaying it', async () => {
  const { host, view, close } = await open()
  host.respond('agent.resume', () => { throw hostError('timeout') })
  await view.press({ label: 'Task 20' })
  assert.ok(view.find({ text: /先检查终端/ }))
  assert.equal(view.find({ label: 'Task 20' }), null)
  assert.equal(host.callsOf('agent.resume').length, 1)
  await close()
})
