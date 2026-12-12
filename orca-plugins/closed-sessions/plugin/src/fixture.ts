// Never point tests or preflight renders at the user's actual session history.
export const active = 'identity:demo-a'
export const sibling = 'identity:demo-b'
const workspace = (id: string, name: string) => ({
  id, projectId: 'demo-project', hostId: 'local', kind: 'worktree',
  name, path: '/synthetic/' + name, branch: name,
})

export function fixture() {
  return {
    'workspace.readContext': { workspaceId: active, displayName: 'Demo', branch: 'main', terminals: [] },
    'project.list': {
      projects: [{ id: 'demo-project', name: 'Demo', hostId: 'local', kind: 'git', path: '/synthetic' }],
      truncated: false,
    },
    'workspace.list': {
      workspaces: [workspace(active, 'main'), workspace(sibling, 'topic')],
      truncated: false,
    },
    'agent.listSessions': ({ workspaceId }: { workspaceId: string }) => ({
      sessions: Array.from({ length: workspaceId === active ? 50 : 1 }, (_, i) => ({
        hostId: 'local', workspaceId, agent: 'claude', sessionId: 'example-' + i,
        title: workspaceId === active ? 'Task ' + i : 'Demo 106', running: workspaceId === sibling,
        branch: workspaceId === active ? 'main' : 'topic', createdAt: null,
        updatedAt: workspaceId === active ? i : 100, messageCount: 0, totalTokens: 0,
      })),
      truncated: workspaceId === active,
    }),
    'agent.resume': { terminalId: 'demo-terminal', started: false },
  }
}
