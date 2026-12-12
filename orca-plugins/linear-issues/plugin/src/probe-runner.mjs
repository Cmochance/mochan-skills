/**
 * Shared probe runner, agent catalog, settings normalization, host context
 * collection, and workspace/session launcher for the `linear-issues` worker.
 */

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const PLUGIN_ROOT = path.resolve(__dirname, '..');

export const PROBE_TIMEOUT_MS = 25_000;
export const PROBE_MAX_STDOUT = 4 * 1024 * 1024;
export const PROBE_MAX_STDIN = 8 * 1024 * 1024; // Must match rust/src/cli.rs MAX_STDIN_BYTES
export const NEW_WORKTREE_TARGET = '__new_worktree__';
const MACOS_ORCA_BIN = '/Applications/Orca.app/Contents/Resources/bin/orca';

/** Verified 12-item subset from Orca host `orca-host.d.ts:249`. */
export const AGENT_CATALOG = Object.freeze([
  { id: 'antigravity', label: 'Antigravity' },
  { id: 'claude', label: 'Claude Code' },
  { id: 'codex', label: 'Codex' },
  { id: 'kiro', label: 'Kiro' },
  { id: 'gemini', label: 'Gemini CLI' },
  { id: 'cursor', label: 'Cursor' },
  { id: 'opencode', label: 'OpenCode' },
  { id: 'copilot', label: 'Copilot' },
  { id: 'droid', label: 'Droid' },
  { id: 'kimi', label: 'Kimi' },
  { id: 'qwen-code', label: 'Qwen Code' },
  { id: 'devin', label: 'Devin' },
]);

export const ALLOWED_AGENTS = Object.freeze(AGENT_CATALOG.map((a) => a.id));

function defaultIsExecutable(candidate) {
  try {
    const st = fs.statSync(candidate);
    if (!st.isFile()) return false;
    fs.accessSync(candidate, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveProbeBinary(pluginRoot = PLUGIN_ROOT, deps = {}) {
  const platform = deps.platform ?? process.platform;
  const exeName = platform === 'win32' ? 'linear-issues-probe.exe' : 'linear-issues-probe';
  const homedir = deps.homedir ?? os.homedir();
  const isExecutable = deps.isExecutable ?? defaultIsExecutable;

  const localCandidate = path.resolve(pluginRoot, '..', 'bin', exeName);
  if (isExecutable(localCandidate)) return localCandidate;
  const userBinCandidate = path.join(homedir, '.local', 'bin', exeName);
  if (isExecutable(userBinCandidate)) return userBinCandidate;
  return exeName;
}

export function resolveOrcaBinPath(deps = {}) {
  const platform = deps.platform ?? process.platform;
  const isExecutable = deps.isExecutable ?? defaultIsExecutable;
  return platform === 'darwin' && isExecutable(MACOS_ORCA_BIN) ? MACOS_ORCA_BIN : undefined;
}

/** Four-step Personal API Key validator (matches Rust `normalize_personal_api_key`). */
export function normalizePersonalApiKey(raw) {
  if (typeof raw !== 'string') return null;
  for (let i = 0; i < raw.length; i += 1) {
    const code = raw.charCodeAt(i);
    if ((code <= 0x1f && code !== 0x09) || code === 0x7f) return null;
  }
  let s = raw.replace(/^[ \t]+|[ \t]+$/g, '');
  if (/^bearer[ \t]/i.test(s)) s = s.slice(7).replace(/^[ \t]+|[ \t]+$/g, '');
  if (s.length < 12 || s.length > 512) return null;
  for (let i = 0; i < s.length; i += 1) {
    const code = s.charCodeAt(i);
    if (code < 0x21 || code > 0x7e || code === 0x22 || code === 0x5c) return null;
  }
  return s;
}

function clampInt(raw, fallback, min, max) {
  const n = Number(raw);
  return Number.isFinite(n) ? Math.min(max, Math.max(min, Math.trunc(n))) : fallback;
}

export function normalizeSettings(raw) {
  const obj = raw && typeof raw === 'object' ? raw : {};
  return {
    showStatusBar: obj.showStatusBar !== false,
    toggleRightSidebarOnStatusClick: obj.toggleRightSidebarOnStatusClick !== false,
    refreshIntervalSec: clampInt(obj.refreshIntervalSec, 90, 30, 900),
    useLinearIdxKey: obj.useLinearIdxKey !== false,
    defaultAgent: ALLOWED_AGENTS.includes(obj.defaultAgent) ? obj.defaultAgent : 'antigravity',
    projectMappingsJson: typeof obj.projectMappingsJson === 'string' ? obj.projectMappingsJson : '',
  };
}

export function defaultRunProbe(bin, args, stdinObj, signal, timeoutMs = PROBE_TIMEOUT_MS) {
  return new Promise((resolve) => {
    let settled = false;
    const done = (r) => { if (!settled) { settled = true; resolve(r); } };

    let child;
    try {
      child = spawn(bin, args, { stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true });
    } catch (err) {
      done({ err, stdout: '' });
      return;
    }

    let timer = null;
    const onAbortRef = { fn: null };
    child.on('error', (err) => {
      if (timer) clearTimeout(timer);
      if (onAbortRef.fn) signal?.removeEventListener('abort', onAbortRef.fn);
      done({ err, stdout: '' });
    });
    child.stdin.on('error', () => { /* settled via close/timeout/abort */ });
    child.stdout.on('error', () => { /* settled via close/timeout/abort */ });

    const chunks = [];
    let totalBytes = 0;
    let aborted = false;
    const onAbort = () => {
      aborted = true;
      try { child.kill('SIGKILL'); } catch { /* ignore */ }
      done({ err: Object.assign(new Error('Aborted'), { name: 'AbortError' }), stdout: '' });
    };
    onAbortRef.fn = onAbort;
    if (signal?.aborted) { onAbort(); return; }
    signal?.addEventListener('abort', onAbort, { once: true });

    const effTimeout = Math.max(1_000, Number(timeoutMs) || PROBE_TIMEOUT_MS);
    timer = setTimeout(() => {
      try { child.kill('SIGKILL'); } catch { /* ignore */ }
      done({ err: new Error('Probe timeout'), stdout: '' });
    }, effTimeout);

    child.stdout.on('data', (chunk) => {
      if (totalBytes < PROBE_MAX_STDOUT) {
        const take = Math.min(chunk.length, PROBE_MAX_STDOUT - totalBytes);
        chunks.push(chunk.subarray(0, take));
        totalBytes += take;
      }
    });
    child.on('close', (code) => {
      if (timer) clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
      if (aborted) return;
      const stdout = Buffer.concat(chunks).toString('utf8');
      done(code !== 0 && !stdout.trim() ? { err: new Error(`probe exited ${String(code)}`), stdout } : { err: null, stdout });
    });
    const body = stdinObj === undefined ? '' : (typeof stdinObj === 'string' ? stdinObj : JSON.stringify(stdinObj));
    try { child.stdin.end(body); } catch { /* ignore */ }
  });
}

export function findIssueByIdExact(snapshot, issueId) {
  if (typeof issueId !== 'string' || !issueId) return null;
  for (const g of snapshot?.groups || []) {
    for (const issue of g.issues || []) {
      if (issue.id === issueId) return issue;
    }
  }
  return null;
}

export function findIssueInSnapshot(snapshot, issueId) {
  if (typeof issueId !== 'string' || !issueId) return null;
  for (const g of snapshot?.groups || []) {
    for (const issue of g.issues || []) {
      if (issue.id === issueId || issue.identifier === issueId) return issue;
    }
  }
  return null;
}

export function isSameMutationContext(a, b) {
  if (!a || !b) return false;
  return (
    a.dataSource === b.dataSource &&
    a.authStateToken === b.authStateToken &&
    (a.organizationId ?? null) === (b.organizationId ?? null) &&
    (a.workspaceId ?? null) === (b.workspaceId ?? null) &&
    a.projectId === b.projectId
  );
}

export function buildAgentPrompt(issue) {
  const parts = [`Continue working on Linear issue ${issue.identifier}: ${issue.title}`];
  if (issue.url) parts.push(`URL: ${issue.url}`);
  if (issue.state?.name) parts.push(`Current state: ${issue.state.name}`);
  return parts.join('\n');
}

export function formatDataSourceLabel(dataSource, stale = false) {
  if (stale || dataSource === 'cache_offline') return 'Offline Cache';
  switch (dataSource) {
    case 'graphql_linear_idx': return 'GraphQL Linear-idx';
    case 'graphql_secret': return 'GraphQL Keyring';
    case 'orca_cli': return 'Orca CLI';
    default: return 'Unavailable';
  }
}

export function mapWorkspaceListForProbe(rawList) {
  return (rawList || []).map((w) => ({
    id: String(w.id || ''),
    kind: String(w.kind || 'worktree'),
    name: String(w.name || ''),
    project: w.project ?? null,
    projectId: w.projectId ?? null,
    path: String(w.path || ''),
    branch: w.branch ?? null,
    hostId: w.hostId ?? null,
    statusState: w.status?.state ?? null,
  }));
}

export async function gatherHostContext(orca) {
  const [ctx, projRes, wsRes] = await Promise.all([
    orca.host.call('workspace.readContext', {}).catch(() => null),
    orca.host.call('project.list', {}).catch(() => ({ projects: [], truncated: true })),
    orca.host.call('workspace.list', { includeStatus: true }).catch(() => ({ workspaces: [], truncated: true })),
  ]);
  const context = ctx && typeof ctx === 'object'
    ? {
        workspaceId: typeof ctx.workspaceId === 'string' ? ctx.workspaceId : null,
        branch: typeof ctx.branch === 'string' ? ctx.branch : '',
        displayName: typeof ctx.displayName === 'string' ? ctx.displayName : '',
      }
    : null;
  const projects = Array.isArray(projRes?.projects) ? projRes.projects : [];
  const workspaces = mapWorkspaceListForProbe(wsRes?.workspaces);
  const activeWs = context?.workspaceId ? workspaces.find((w) => w.id === context.workspaceId) : null;
  const orcaProjectKey = activeWs?.projectId
    ? `project:${activeWs.projectId}`
    : context?.workspaceId
      ? `workspace:${context.workspaceId}`
      : null;
  return {
    context,
    projects,
    projectsTruncated: Boolean(projRes?.truncated),
    workspaces,
    workspacesTruncated: Boolean(wsRes?.truncated),
    orcaProjectKey,
  };
}

export async function executeStartSession(orca, { snap, issue, target, agent, setup, onWorktreeChanged }) {
  const workspaces = Array.isArray(snap.projectWorkspaces) ? snap.projectWorkspaces : [];
  if (target === NEW_WORKTREE_TARGET) {
    if (!snap.workspaceInferenceComplete) return { ok: false, reason: 'inference_incomplete' };
    const activeProj = snap.activeOrcaProject;
    if (!activeProj || activeProj.kind !== 'git' || !activeProj.projectId) {
      return { ok: false, reason: 'non_git_project' };
    }
    const reusable = workspaces.find(
      (w) => w.branch === issue.suggestedBranchName || (!w.branch && w.name === issue.suggestedBranchName),
    );
    if (reusable) {
      if (!reusable.isCurrent) await orca.host.call('workspace.open', { workspaceId: reusable.workspaceId });
      const res = await orca.host.call('agent.launch', {
        workspaceId: reusable.workspaceId,
        agent,
        prompt: buildAgentPrompt(issue),
      });
      return { ok: true, reused: true, workspaceId: reusable.workspaceId, terminalId: res?.terminalId || null };
    }

    const params = {
      projectId: activeProj.projectId,
      name: issue.suggestedBranchName,
      open: true,
      agent,
      prompt: buildAgentPrompt(issue),
    };
    if (activeProj.hostId) params.hostId = activeProj.hostId;
    if (setup === 'skip') params.setup = 'skip';

    try {
      const res = await orca.host.call('workspace.create', params);
      onWorktreeChanged();
      return { ok: true, workspaceId: res?.workspaceId || null, terminalId: res?.terminalId || null };
    } catch (err) {
      const msg = String(err?.message || err || '');
      if (msg.toLowerCase().includes('setup script needs a decision')) {
        return { ok: false, needsSetupDecision: true, message: msg };
      }
      try {
        const wsRes = await orca.host.call('workspace.list', { includeStatus: true });
        const found = (wsRes?.workspaces || []).find(
          (w) => w.projectId === activeProj.projectId && (
            msg.includes(w.id) ||
            w.branch === issue.suggestedBranchName ||
            (!w.branch && w.name === issue.suggestedBranchName)
          ),
        );
        if (found) {
          onWorktreeChanged();
          return { ok: false, workspaceCreated: true, workspaceId: found.id, message: msg };
        }
      } catch { /* fall through */ }
      return { ok: false, reason: 'create_failed', message: msg };
    }
  }

  const ws = workspaces.find((w) => w.workspaceId === target);
  if (!ws) return { ok: false, reason: 'invalid_target' };
  const isFocused = ws.isCurrent || ws.workspaceId === snap.activeOrcaProject?.activeWorkspaceId;
  if (!isFocused) await orca.host.call('workspace.open', { workspaceId: ws.workspaceId });
  const res = await orca.host.call('agent.launch', {
    workspaceId: ws.workspaceId,
    agent,
    prompt: buildAgentPrompt(issue),
  });
  return { ok: true, workspaceId: ws.workspaceId, terminalId: res?.terminalId || null };
}
