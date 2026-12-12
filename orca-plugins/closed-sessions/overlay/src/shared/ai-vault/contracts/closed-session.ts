/** Native desktop owner only. All persisted state lives with the session's existing journal row. */
export type CloseMark = { revision: number; closed: boolean }

export function transition(
  mark: CloseMark | undefined,
  change: { retired: string | null; visible: boolean; background?: boolean; userTabId?: string }
): CloseMark | undefined {
  // Only the writer knows whether the captured surface actually disappeared in this commit.
  const closed = !change.visible && !change.background && Boolean(change.retired) &&
    change.retired === change.userTabId
  if (!closed && ((!change.visible && !change.background) || !mark?.closed)) return mark
  return { revision: (mark?.revision ?? 0) + 1, closed }
}

type Source = {
  sessionId: string
  location: { workspaceId: string; executionHostId: string }
  provider: string
  closeMark?: CloseMark
  conversationName?: string
  lastTurn?: { messageAt?: number; model?: string }
}

export type ClosedWorkspace = { project: string; label: string; issue: string | null }
export type ClosedRow = {
  sessionId: string
  workspaceId: string
  revision: number
  alreadyOpen?: true
  title: string
  agent: string
  model: string | null
  lastMessageAt: number | null
  label: string
  issue: string | null
}

export function toClosedRow(source: Source, workspace: ClosedWorkspace): ClosedRow {
  const at = source.lastTurn?.messageAt
  return {
    sessionId: source.sessionId,
    workspaceId: source.location.workspaceId,
    revision: source.closeMark?.revision ?? 0,
    title: source.conversationName?.trim() || source.provider,
    agent: source.provider,
    model: source.lastTurn?.model?.trim() || null,
    lastMessageAt: at && Number.isSafeInteger(at) && at > 0 && at <= 8640000000000000 ? at : null,
    label: workspace.label,
    issue: workspace.issue
  }
}

export function collect(
  sources: Iterable<Source>,
  project: string,
  resolve: (workspaceId: string) => ClosedWorkspace | null,
  held: (sessionId: string) => boolean
): ClosedRow[] {
  const rows: ClosedRow[] = []
  for (const source of sources) {
    const mark = source.closeMark
    if (source.location.executionHostId !== 'local' || mark?.closed !== true ||
        !Number.isSafeInteger(mark.revision) || mark.revision < 1 || held(source.sessionId)) continue
    const workspace = resolve(source.location.workspaceId)
    if (workspace && workspace.project === project) rows.push(toClosedRow(source, workspace))
  }
  return rows
}

export const PAGE_SIZE = 50
export function page(rows: readonly ClosedRow[], query: string, offset: number) {
  const needle = query.normalize('NFKC').trim().toLowerCase()
  const matches = rows.filter(row => {
    const suffix = row.issue?.match(/(?:^#|-)(\d+)$/)?.[1]
    return [row.title, row.model, row.label, row.issue, row.agent, suffix && '#' + suffix]
      .some(value => value?.normalize('NFKC').toLowerCase().includes(needle))
  })
  matches.sort((a,b) => (b.lastMessageAt ?? -1) - (a.lastMessageAt ?? -1) ||
    (a.sessionId < b.sessionId ? -1 : a.sessionId === b.sessionId ? 0 : 1))
  return { items: matches.slice(offset,offset+PAGE_SIZE), total: matches.length }
}

export function guardOpen(left: ClosedRow, right?: ClosedRow): boolean {
  return !!right && left.sessionId === right.sessionId && (right.alreadyOpen ? right.revision === left.revision + 1 : left.revision === right.revision) &&
    left.agent === right.agent && left.workspaceId === right.workspaceId
}

export type ClosedQuery = {
  activeWorkspace: string
  query: string
  offset: number
  snapshot?: string
  lookup?: string
}
export type ClosedResult = {
  items: ClosedRow[]
  total: number
  snapshot: string
  refreshed: boolean
}
export type ClosedReader = (args: ClosedQuery) => Promise<ClosedResult>
