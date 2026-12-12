import {
  atom, read, set, plugin, Button, Heading, Input, List, ListItem, Row, Stack, Switch, Text,
  type PanelContext,
} from 'orca'

type Session = {
  key: string; title: string; agent: string; workspace: string; branch: string
  updated: number | null; running: boolean | null
}
type Page = {
  status: 'ok'; snapshot: string; project: string; offset: number; total: number
  partial: boolean; failed: number; remaining: number; rows: Session[]
}
const messages = {
  unavailable: '请先选择一个可识别的本机 Git 工作树。远程或隐藏项目暂不支持。',
  incomplete: '宿主返回的项目或工作区列表不完整，无法核实当前项目。请稍后刷新。',
  stale: '工作区已切换或列表已过期，请刷新后重试。',
  denied: '请检查 Orca 版本和插件的工作区读取、历史读取及启动权限。',
  busy: '请求正在处理，请稍后再试。',
  invalid: '搜索内容过长或页码无效，请刷新后重试。',
  failed: '读取失败，请刷新后重试。',
  started: '会话已在所属工作树的终端中启动。',
  existing: '已复用所属工作树的已有终端。',
  uncertain: '无法确认恢复结果，请先检查终端，再刷新列表。',
}
type Status = keyof typeof messages
const page = atom<Page | null>(null)
const query = atom('')
const idle = atom(false)
const busy = atom<'open' | 'more' | 'page' | 'resume' | null>(null)
const notice = atom('')
const success = atom(false)
let generation = 0

async function load(action: 'open' | 'more' | 'page' = 'open', offset = 0) {
  const ticket = ++generation
  const snapshot = read(page)?.snapshot ?? ''
  if (action === 'open') set(page, null)
  set(busy, action)
  set(notice, '')
  set(success, false)
  try {
    const result = await plugin.request('history.' + action, {
      snapshot, offset, idle: read(idle), query: read(query),
    }) as Page | { status: Status }
    if (ticket !== generation) return
    if (result.status === 'ok') set(page, result)
    else {
      set(page, null)
      set(notice, messages[result.status] || messages.failed)
    }
  } catch {
    if (ticket !== generation) return
    set(page, null)
    set(notice, messages.failed)
  } finally {
    if (ticket === generation) set(busy, null)
  }
}

async function resume(key: string) {
  if (read(busy)) return
  const ticket = ++generation
  set(busy, 'resume')
  set(notice, '')
  set(success, false)
  try {
    const result = await plugin.request('history.resume', { key }) as { status: Status }
    if (ticket !== generation) return
    const status = result.status
    set(success, status === 'started' || status === 'existing')
    set(notice, status === 'failed' ? '恢复失败，请检查终端后重试。' : messages[status])
    if (status === 'uncertain' || status === 'stale' || status === 'denied') set(page, null)
  } catch {
    if (ticket !== generation) return
    set(page, null)
    set(notice, messages.uncertain)
  } finally {
    if (ticket === generation) set(busy, null)
  }
}

export function setup(ctx: PanelContext) {
  ctx.subscriptions.push(plugin.on('history.changed', () => {
    set(query, '')
    set(idle, false)
    void load()
  }))
  void load()
  return () => { generation++ }
}

function when(ts: number | null) {
  if (!ts) return '更新时间未知'
  const d = new Date(ts)
  const two = (n: number) => String(n).padStart(2, '0')
  return '更新于 ' + [d.getFullYear(), two(d.getMonth()+1), two(d.getDate())].join('-') +
    ' ' + two(d.getHours()) + ':' + two(d.getMinutes())
}

function description(row: Session) {
  const state = row.running === null ? '终端状态未知' :
    row.running ? '检测到运行终端' : '未检测到运行终端'
  return [row.agent, row.workspace, row.branch || '分支未知', when(row.updated), state].join(' · ')
}

function search(value: string) {
  set(query, value)
  return load('page')
}

export default function Panel() {
  const data = read(page)
  const pending = read(busy)
  const lock = !!pending && pending !== 'page'
  const text = read(notice)
  const last = data ? data.offset + data.rows.length : 0
  return <Stack gap="sm">
    <Row justify="between" align="center">
      <Heading>{data?.project || '项目会话历史'}</Heading>
      <Button icon="refresh" variant="outline" disabled={!!pending} onPress={() => load()}>刷新</Button>
    </Row>
    {text && <Text tone={read(success) ? 'success' : 'warning'}>{text}</Text>}
    {pending && <Text muted>{pending === 'resume' ? '正在核对并恢复会话…' : '正在读取历史…'}</Text>}
    {data && <Stack gap="sm">
      <Input label="搜索会话" type="search" maxLength={200} value={read(query)}
        placeholder="标题、Agent、工作树或分支" disabled={lock}
        onChange={search} onSubmit={search} />
      <Switch label="仅显示未检测到运行终端的会话" checked={read(idle)} disabled={lock}
        onChange={value => { set(idle, value); void load('page') }} />
      {data.partial && <Text tone="warning">{'部分结果：' +
        (data.failed ? data.failed + ' 个工作树读取失败。' : '') +
        '列表可能被截断，或有未核实、暂不支持的记录。'}</Text>}
      {data.remaining > 0 && <Button disabled={!!pending} onPress={() => load('more')}>
        {'继续载入（还剩 ' + data.remaining + ' 个工作树）'}
      </Button>}
      <Text muted size="xs">选择会话可在原工作树的终端中继续。宿主缓存约 30 秒。</Text>
      {data.total === 0 ? <Text>{read(query) || read(idle) ? '没有匹配的会话。' : '已载入的工作树中暂无可用会话。'}</Text> :
        <Stack gap="sm">
          <Row justify="between" wrap align="center">
            <Button size="sm" disabled={!!pending || !data.offset}
              onPress={() => load('page', data.offset - 50)}>上一页</Button>
            <Text>{(data.offset+1) + '–' + last + ' / ' + data.total}</Text>
            <Button size="sm" disabled={!!pending || last >= data.total}
              onPress={() => load('page', last)}>下一页</Button>
          </Row>
          <List label="项目会话">
            {data.rows.map(row => <ListItem key={row.key} title={row.title} icon="terminal"
              description={description(row)} disabled={!!pending} onPress={() => resume(row.key)} />)}
          </List>
        </Stack>}
    </Stack>}
  </Stack>
}
