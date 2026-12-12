import { createHash } from 'node:crypto'
import { collect, page, toClosedRow, PAGE_SIZE, type ClosedQuery, type ClosedResult,
  type ClosedWorkspace } from '../../../shared/ai-vault/contracts/closed-session'
import { toAiVaultProjectKey } from '../../../shared/ai-vault/scanning/ai-vault-project-key'
import { getRepoExecutionHostId } from '../../../shared/execution-host/execution-host'
import { isRepoHidden } from '../../../shared/project/catalog/hidden-projects'
import { getRepoIdFromWorktreeId, getWorktreePathBasenameFromId } from '../../../shared/worktree/id'
import type { WorkspaceLinkedItem } from '../../../shared/worktree/types'
import { getStructuredAgentSessionHost } from '../../native-chat/agent-session-wire/host/structured-agent-session-registry'
import type { Store } from '../../persistence/loading-store/store'

function issue(item?: WorkspaceLinkedItem | null): string | null {
  if (item?.type !== 'issue') return null
  return item.linearIdentifier || item.jiraIdentifier || (item.number ? '#' + item.number : null)
}

// This desktop-only channel is not registered in the plugin, paired-device or web RPC catalogs.
// Resolve IDs in the owner's catalog. Never trust a supplied project, host, cwd or command.
function localWorkspaces(store: Store) {
  const repos = new Map(store.getRepos().filter(repo =>
    !isRepoHidden(repo) && getRepoExecutionHostId(repo) === 'local').map(repo => [repo.id, repo]))
  const projects = new Map(store.getProjectHostSetups()
    .filter(setup => setup.hostId === 'local' && (!setup.executionHostId || setup.executionHostId === 'local'))
    .map(setup => [setup.repoId, setup.projectId]))
  const folders = new Map(store.getFolderWorkspaces().filter(f =>
    !f.connectionId && !f.botOwner && (!f.executionHostId || f.executionHostId === 'local')
  ).map(f => [f.id, f]))
  const cache = new Map<string, ClosedWorkspace>()
  return (id: string): ClosedWorkspace | null => {
    const cached = cache.get(id)
    if (cached) return cached
    const folder = folders.get(id.replace(/^folder:/, ''))
    if (folder) {
      const value = {
        project: toAiVaultProjectKey(folder.projectId) ?? 'folder:' + folder.id,
        label: folder.name, issue: issue(folder.linkedTask)
      }
      cache.set(id, value)
      return value
    }
    const repoId = getRepoIdFromWorktreeId(id)
    if (!repos.has(repoId)) return null
    const meta = store.getWorktreeMeta(id)
    if (meta?.hostId && meta.hostId !== 'local') return null
    const project = toAiVaultProjectKey(projects.get(repoId), repoId)
    if (!project) return null
    const value = {
      project,
      label: meta?.displayName || getWorktreePathBasenameFromId(id) || '—',
      issue: meta?.linkedLinearIssue || issue(meta?.linkedWorkItem) ||
        (meta?.linkedIssue ? '#' + meta.linkedIssue : null)
    }
    cache.set(id, value)
    return value
  }
}

export function closedSessionPage(store: Store | undefined, args: ClosedQuery): ClosedResult {
  if (!store || !args || typeof args.activeWorkspace !== 'string' || !args.activeWorkspace ||
      args.activeWorkspace.length > 4096 || typeof args.query !== 'string' ||
      args.query.length > 256 || !Number.isSafeInteger(args.offset) || args.offset < 0 ||
      args.offset % PAGE_SIZE !== 0 ||
      (args.lookup !== undefined && (typeof args.lookup !== 'string' || !args.lookup || args.lookup.length > 512)) ||
      (args.snapshot !== undefined && (typeof args.snapshot !== 'string' || args.snapshot.length > 64))) {
    throw new Error('invalid_closed_session_query')
  }
  const resolve = localWorkspaces(store)
  const active = resolve(args.activeWorkspace)
  const host = getStructuredAgentSessionHost()
  if (!active || !host) throw new Error('closed_sessions_unavailable')
  const journal = host.deps.store
  const rows = collect(journal.listConversations(), active.project, resolve,
    id => !journal.isSessionTabRetired(id) || journal.isSessionInBackground(id) ||
      journal.isSessionUnreadable(id))
  if (args.lookup) {
    const items = rows.filter(row => row.sessionId === args.lookup)
    // Another window may already have reopened this very generation. Focus it, never launch a duplicate.
    if (items.length === 0 && journal.isSessionTabVisible(args.lookup) && !journal.isSessionUnreadable(args.lookup)) {
      const current = journal.getConversation(args.lookup)
      const workspace = current && resolve(current.location.workspaceId)
      if (current?.location.executionHostId === 'local' && current.closeMark?.closed === false &&
          workspace?.project === active.project) {
        items.push({ ...toClosedRow(current, workspace), alreadyOpen: true })
      }
    }
    return { items, total: items.length, snapshot: '', refreshed: false }
  }
  const hash = createHash('sha256').update(JSON.stringify([active.project, args.query]))
  for (const row of rows) hash.update(JSON.stringify(row))
  const snapshot = hash.digest('hex')
  const refreshed = args.offset > 0 && args.snapshot !== snapshot
  return { ...page(rows, args.query, refreshed ? 0 : args.offset), snapshot, refreshed }
}
