import { defineCheck } from 'orca/testing'
import { fixture } from './fixture'

export default defineCheck({
  unavailable: { results: { 'workspace.readContext': null } },
  blank: { results: { ...fixture(), 'agent.listSessions': { sessions: [], truncated: false } } },
  loaded: { results: fixture(), theme: 'dark' },
})
