import { useEffect, useRef, useState } from 'react'
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog'
import { openDesktopStructuredSession } from '@/lib/agent-session/open/activate-ai-vault-structured-session'
import { guardOpen, PAGE_SIZE, type ClosedResult, type ClosedRow } from '../../../../../../shared/ai-vault/contracts/closed-session'

export function ClosedSessionPicker({ workspaceId }: { workspaceId: string }) {
  const [open, setOpen] = useState(false)
  const [query, setQuery] = useState('')
  const [offset, setOffset] = useState(0)
  const [version, refresh] = useState(0)
  const [result, setResult] = useState<ClosedResult>()
  const [notice, setNotice] = useState('')
  const [busy, setBusy] = useState('')
  const [selected, setSelected] = useState(0)
  const snapshot = useRef('')
  const trigger = useRef<HTMLButtonElement>(null)
  const list = useRef<HTMLDivElement>(null)
  const inFlight = useRef(false)
  const generation = useRef(0)
  const reader = window.api?.aiVault?.listClosedSessions

  useEffect(() => {
    if (!reader || !open) return
    let valid = true
    setResult(undefined)
    setSelected(0)
    setNotice('')
    const timer = setTimeout(() => {
      void reader({ activeWorkspace: workspaceId, query, offset, snapshot: snapshot.current })
        .then(value => {
          if (!valid) return
          snapshot.current = value.snapshot
          if (value.refreshed) {
            setOffset(0)
            return
          }
          setResult(value)
        }).catch(() => {
          if (valid) setNotice('当前项目或本机聊天记录不可用，请确认工作区后重试。')
        })
    }, query ? 120 : 0)
    return () => { valid = false; clearTimeout(timer) }
  }, [reader, open, query, offset, version, workspaceId])

  useEffect(() => () => { generation.current++ }, [])
  useEffect(() => {
    list.current?.querySelector('[aria-selected="true"]')?.scrollIntoView?.({ block: 'nearest' })
  }, [selected])

  if (!reader) return null
  const leave = () => {
    setOpen(false)
    setResult(undefined)
    setNotice('')
    setOffset(0)
    setQuery('')
    generation.current++
    trigger.current?.focus()
  }
  async function restore(row: ClosedRow) {
    if (!reader || inFlight.current) return
    const token = generation.current
    inFlight.current = true
    setBusy(row.sessionId)
    setNotice('')
    try {
      const current = await reader({ activeWorkspace: workspaceId, query: '', offset: 0,
        lookup: row.sessionId })
      if (token !== generation.current) return
      if (!guardOpen(row, current.items[0])) {
        setNotice('会话状态已变化，请刷新列表。')
        return
      }
      const opened = await openDesktopStructuredSession({
        kind: 'history',
        structuredSession: { sessionId: row.sessionId, workspaceId: row.workspaceId },
        agent: row.agent
      }, { target: { kind: 'local' } })
      if (token !== generation.current) return
      if (opened.kind !== 'opened' || opened.target.sessionId !== row.sessionId ||
          opened.target.worktreeId !== row.workspaceId ||
          (opened.target.agent && opened.target.agent !== row.agent)) {
        throw new Error('not_opened')
      }
      leave()
    } catch {
      if (token === generation.current) setNotice('未能确认恢复原会话。请检查原工作区后重试。')
    } finally {
      inFlight.current = false
      setBusy('')
    }
  }

  const rows = result?.items ?? []
  return <>
    <button ref={trigger} type="button" className="mx-2 mt-1 rounded px-2 py-1 text-left text-xs text-muted-foreground hover:bg-accent focus-visible:ring-2"
      onClick={() => setOpen(true)}>已关闭会话 · 本项目</button>
    <Dialog open={open} onOpenChange={(next: boolean) => { if (!next) leave() }}>
      <DialogContent className="flex max-h-[75vh] flex-col gap-3">
        <DialogTitle>本项目已关闭会话</DialogTitle>
        <p className="text-xs text-muted-foreground">仅含启用后主动关闭的本机原生聊天。旧记录和 CLI 请返回全部历史查看。</p>
        <input autoFocus type="search" aria-label="搜索已关闭会话"
          className="rounded border bg-background px-3 py-2 text-sm" maxLength={256}
          placeholder="搜索标题、模型、工作区或 issue" value={query}
          onChange={event => { setQuery(event.target.value); setOffset(0); setResult(undefined) }}
          onKeyDown={event => {
            if (event.nativeEvent.isComposing || !rows.length) return
            if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
              event.preventDefault()
              setSelected((selected + (event.key === 'ArrowDown' ? 1 : -1) + rows.length) % rows.length)
            } else if (event.key === 'Enter' && rows[selected]) {
              event.preventDefault()
              void restore(rows[selected])
            }
          }} />
        {notice ? <p role="alert" className="text-sm">{notice}</p> :
          !result ? <p role="status">正在读取…</p> :
          !rows.length ? <p role="status">{query ? '没有匹配的会话' : '本项目还没有可确认的已关闭会话'}</p> : null}
        <div ref={list} role="listbox" aria-label="关闭记录" className="min-h-0 overflow-auto">
          {rows.map((row, index) =>
            <button type="button" role="option" aria-selected={index === selected}
              className="flex w-full flex-col rounded p-2 text-left text-sm hover:bg-accent aria-selected:bg-accent"
              key={row.sessionId} disabled={Boolean(busy)} onFocus={() => setSelected(index)}
              onClick={() => void restore(row)}>
              <span className="max-w-full truncate">{busy === row.sessionId ? '正在打开…' : row.title}</span>
              <span className="text-xs text-muted-foreground">{[row.model || '未知模型',
                row.lastMessageAt ? new Date(row.lastMessageAt).toLocaleString() : '时间未知',
                row.label, row.issue].filter(Boolean).join(' · ')}</span>
            </button>)}
        </div>
        <div className="flex items-center gap-3 text-xs">
          <button type="button" disabled={!offset || !!busy} onClick={() => setOffset(offset-PAGE_SIZE)}>上一页</button>
          <span aria-live="polite">{result ? '共 ' + result.total + ' 条' : ''}</span>
          <button type="button" disabled={!result || offset+PAGE_SIZE >= result.total || !!busy}
            onClick={() => setOffset(offset+PAGE_SIZE)}>下一页</button>
          <button type="button" disabled={!!busy} onClick={() => { setOffset(0); refresh(n => n+1) }}>刷新</button>
          <button type="button" className="ml-auto" onClick={leave}>全部历史</button>
        </div>
      </DialogContent>
    </Dialog>
  </>
}
