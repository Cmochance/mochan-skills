/**
 * Shared probe runner, agent catalog, settings normalization, host context
 * collection, and workspace/session launcher for the `linear-issues` worker.
 */

import { randomUUID, createHash } from 'node:crypto';
import { spawn, execFile } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
export const PLUGIN_ROOT = path.resolve(__dirname, '..');

export const PROBE_TIMEOUT_MS = 25_000;
export const PROBE_MAX_STDOUT = 16 * 1024 * 1024;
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

  const localCandidate = path.resolve(pluginRoot, '..', '..', 'linear-issues', 'bin', exeName);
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
      if (totalBytes + chunk.length > PROBE_MAX_STDOUT) {
        done({ err: Object.assign(new Error('Probe output too large'), { code: 'STDOUT_TOO_LARGE' }), stdout: '' });
        child.kill('SIGKILL');
      } else {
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

const STATE_GROUP_ORDER = ['started', 'unstarted', 'backlog', 'triage'];
const STATE_GROUP_LABELS = { started: 'In Progress', unstarted: 'Todo', backlog: 'Backlog', triage: 'Triage' };
const cleanHex = (c) => (typeof c === 'string' && /^#[0-9a-fA-F]{6}$/.test(c.trim()) ? c.trim().toLowerCase() : '#8a8f98');
export const isClosedStateType = (t) => ['completed', 'canceled', 'duplicate'].includes(String(t || '').trim().toLowerCase());
const truncChars = (s, max) => {
  const str = String(s ?? '');
  if (/^[\x00-\x7f]*$/.test(str)) return str.length <= max ? str : `${str.slice(0, Math.max(0, max - 3))}...`;
  const chars = Array.from(str);
  return chars.length <= max ? str : `${chars.slice(0, Math.max(0, max - 1)).join('')}…`;
};

export function buildMappedStatusBar(snap) {
  const c = snap?.counts || {}, plus = c.isLowerBound ? '+' : '';
  const started = c.started || 0, total = c.totalOpen || 0;
  const parts = [
    snap?.matchedLinearProject ? truncChars(snap.matchedLinearProject.name, 40) : 'Linear Project',
    `${started} In Progress / ${total}${plus} Open`,
  ];
  const cur = snap?.currentWorkspaceIssueId ? findIssueByIdExact(snap, snap.currentWorkspaceIssueId) : null;
  if (cur?.identifier) parts.push(`Current: ${truncChars(cur.identifier, 24)}`);
  const src = formatDataSourceLabel(snap?.dataSource, false);
  parts.push(`Source: ${snap?.stale ? `${src} (stale)` : src}`);
  return {
    text: `Linear: ${started}/${total}${plus}`,
    tone: started > 0 ? 'accent' : (total === 0 ? 'success' : 'neutral'),
    tooltip: parts.join(' · '),
  };
}

export function applyIssueStateToSnapshot(snapshot, issueId, newState, removedFromOpen) {
  if (!snapshot || !Array.isArray(snapshot.groups)) return snapshot;
  const next = structuredClone(snapshot);
  let moved = null;
  for (const g of next.groups) {
    const idx = (g.issues || []).findIndex((i) => i.id === issueId);
    if (idx >= 0) { [moved] = g.issues.splice(idx, 1); g.count = g.issues.length; break; }
  }
  if (!moved) return snapshot;
  if (!removedFromOpen && newState) {
    const t = String(newState.stateType || '').toLowerCase();
    const stType = STATE_GROUP_ORDER.includes(t) ? t : 'unstarted';
    moved.state = { id: newState.id, name: newState.name, stateType: stType, color: cleanHex(newState.color) };
    let tg = next.groups.find((g) => g.stateType === stType);
    if (!tg) {
      tg = { stateType: stType, label: STATE_GROUP_LABELS[stType], count: 0, isLowerBound: Boolean(next.issuesTruncated), issues: [] };
      next.groups.push(tg);
      next.groups.sort((a, b) => STATE_GROUP_ORDER.indexOf(a.stateType) - STATE_GROUP_ORDER.indexOf(b.stateType));
    }
    tg.issues.push(moved); tg.issues.sort(compareIssuesInGroup);
    tg.count = tg.issues.length;
  }
  next.groups = next.groups.filter((g) => g.issues.length > 0);
  const counts = { totalOpen: 0, started: 0, unstarted: 0, backlog: 0, triage: 0, isLowerBound: Boolean(next.counts?.isLowerBound) };
  for (const g of next.groups) {
    counts.totalOpen += g.issues.length;
    if (g.stateType in counts) counts[g.stateType] += g.issues.length;
  }
  next.counts = counts;
  if (removedFromOpen && next.currentWorkspaceIssueId === issueId) {
    next.currentWorkspaceIssueId = next.groups.flatMap((g) => g.issues).find((i) => i.isCurrentWorkspace)?.id ?? null;
  }
  if (next.mappingStatus === 'mapped') next.statusBar = buildMappedStatusBar(next);
  return next;
}

export function applyIssueStateToCliPayload(payload, issueId, newState, removedFromOpen) {
  if (!payload || !Array.isArray(payload.issues) || !payload.issues.some((i) => i.id === issueId)) return payload;
  const issues = removedFromOpen
    ? payload.issues.filter((i) => i.id !== issueId)
    : payload.issues.map((i) => (i.id === issueId
      ? { ...i, state: { id: newState.id, name: newState.name, stateType: newState.stateType, color: newState.color } }
      : i));
  return { ...payload, issues };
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

export const HANDLE_SAFE_MAX_BYTES = 850 * 1024;
export const POST_SAFE_MAX_BYTES = 220 * 1024;
export const utf8JsonBytes = value => Buffer.byteLength(JSON.stringify(value), 'utf8');
export function compareIssuesInGroup(a, b) {
  return Number(!!b.isCurrentWorkspace) - Number(!!a.isCurrentWorkspace)
    || (a.priority || 5) - (b.priority || 5)
    || String(b.updatedAt || '').localeCompare(String(a.updatedAt || ''))
    || String(a.identifier || '').localeCompare(String(b.identifier || ''));
}
function patchFields(old, row) {
  const next = { ...old };
  for (const key of ['priority','priorityLabel','assignee','milestone','updatedAt']) {
    if (Object.hasOwn(row, key)) next[key] = row[key];
  }
  return next;
}
export function applyIssueFieldsToSnapshot(snapshot, row) {
  return { ...snapshot, groups: snapshot.groups.map(g => ({
    ...g, issues:g.issues.map(i => i.id === row.id ? patchFields(i,row) : i).sort(compareIssuesInGroup)
  })) };
}
export function applyIssueFieldsToCliPayload(payload, row) {
  return { ...payload, issues: payload.issues.map(i => i.id === row.id ? patchFields(i,row) : i) };
}
export function insertCreatedIssueToCliPayload(payload,row) {
  return { ...payload, issues:[row,...payload.issues.filter(i => i.id !== row.id)] };
}
export function insertCreatedIssueToSnapshot(snapshot, row) {
  if (isClosedStateType(row.state?.stateType) || findIssueByIdExact(snapshot,row.id)) return snapshot;
  const normalized = { ...row, isCurrentWorkspace:false, matchedWorkspaces:[], suggestedBranchName:row.branchName || row.identifier.toLowerCase() };
  const temporary = { ...snapshot, groups:[...snapshot.groups,{issues:[normalized]}] };
  return applyIssueStateToSnapshot(temporary, row.id, row.state, false);
}

// Keep a full private copy. Wire reduction never mutates the source for page/chunk RPCs.
export function prepareWireViewState(view) {
  if (!view.snapshot) return view;
  const wire = structuredClone(view), snap = wire.snapshot;
  delete snap.createContext;
  delete snap.authStateToken;
  snap.mutationContext = null;
  snap.cliMemoryPayload = null;
  const active = new Set((snap.groups || []).flatMap(g => g.issues.map(i => i.teamKey)));
  for (const team of snap.teams || []) {
    if (snap.matchedLinearProject?.teamIds?.includes(team.id)) active.add(team.key);
  }
  if (!snap.matchedLinearProject && snap.teams?.length) active.add(snap.teams[0].key);
  const status = { ...snap.teamMetadataStatus }, paged = Object.create(null);
  for (const field of ['teamStates','teamMembers','teamLabels','teamStatesStatus']) {
    for (const key of Object.keys(snap[field] || {})) if (!active.has(key)) {
      delete snap[field][key];
      status[key] = 'deferred';
    }
  }
  snap.teamMetadataStatus=status;
  const fits = () => utf8JsonBytes(wire) <= HANDLE_SAFE_MAX_BYTES;
  if (fits()) return wire;
  for (const group of snap.groups || []) for (const i of group.issues) {
    if (i.description) Object.assign(i,{description:null,hasDescription:true,descriptionDeferred:true});
  }
  if (fits()) return wire;
  snap.teamMetadataPaginated=paged;
  snap.projects = snap.matchedLinearProject ? [snap.matchedLinearProject] : [];
  snap.projectsTruncated=true;
  if (snap.teams?.length>50) {
    snap.teams.sort((a,b) => Number(active.has(b.key))-Number(active.has(a.key)));
    snap.teams=snap.teams.slice(0,50); snap.teamsTruncated=true;
  }
  // Each iteration strictly decreases a finite array. Never drop truncation flags.
  while (!fits()) {
    let changed=false;
    for (const key of active) for (const field of ['teamMembers','teamLabels']) {
      const a=snap[field]?.[key];
      if (Array.isArray(a) && a.length) { a.length=Math.floor(a.length/2); paged[key]=true; changed=true; }
    }
    if (changed) continue;
    for (const g of snap.groups || []) if (g.issues.length) {
      g.issues.length=Math.floor(g.issues.length/2); changed=true; g.isLowerBound=true;
      snap.issuesTruncated=true; snap.counts.isLowerBound=true;
    }
    if (!changed) return {contextEpoch:view.contextEpoch,snapshotSeq:view.snapshotSeq,loading:false,
      snapshot:{mappingStatus:'source_unavailable',diagnosticCode:'response_too_large',stale:true,groups:[],counts:{}}};
  }
  return wire;
}

export function writeSystemClipboard(value, spawnImpl=spawn, platform=process.platform) {
  if (!value || Buffer.byteLength(value)>2048 || /[\u0000-\u001f\u007f]/u.test(value)) return Promise.resolve(false);
  const [bin,args] = platform==='darwin' ? ['/usr/bin/pbcopy',[]] : platform==='win32'
    ? ['clip.exe',[]] : process.env.WAYLAND_DISPLAY ? ['wl-copy',[]] : ['xclip',['-selection','clipboard']];
  return new Promise(resolve => {
    try {
      const child=spawnImpl(bin,args,{stdio:['pipe','ignore','ignore'],windowsHide:true,timeout:4000,
        env:{...process.env,LANG:'en_US.UTF-8',LC_CTYPE:'UTF-8'}});
      child.once('error',()=>resolve(false));
      child.stdin.once('error',()=>resolve(false));
      child.once('close',code=>resolve(code===0));
      child.stdin.end(Buffer.from(value,platform==='win32'?'utf16le':'utf8'));
    } catch { resolve(false); }
  });
}

function chooseFiles(signal) {
  // The selection originates in the native chooser, never in a panel-provided path.
  const script='const app=Application.currentApplication();app.includeStandardAdditions=true;JSON.stringify(app.chooseFile({multipleSelectionsAllowed:true}).map(p=>p.toString()))';
  const [bin,args] = process.platform==='darwin' ? ['/usr/bin/osascript',['-l','JavaScript','-e',script]]
    : process.platform==='win32' ? ['powershell.exe',['-NoProfile','-STA','-Command',
      'Add-Type -AssemblyName System.Windows.Forms; $f=New-Object System.Windows.Forms.OpenFileDialog; $f.Multiselect=$true; if($f.ShowDialog() -eq "OK"){ConvertTo-Json -InputObject @($f.FileNames)}']]
    : ['zenity',['--file-selection','--multiple','--separator=\u001f']];
  return new Promise((resolve,reject)=>execFile(bin,args,{signal,timeout:100000,maxBuffer:32768,windowsHide:true},(err,stdout)=>{
    if(err)return reject(err);
    let parsed;
    try { parsed = bin==='zenity'?stdout.trimEnd().split('\u001f'):JSON.parse(stdout); } catch(e){ return reject(e); }
    resolve(parsed);
  }));
}
export function discardFile(file) {
  for (const p of [file.stagedPath,file.stagedPath.replace(/\.bin$/,'.upload')]) {
    try {fs.unlinkSync(p);}catch { /* already removed */ }
  }
  try {fs.rmdirSync(path.dirname(file.stagedPath));}catch { /* other tokens still active */ }
}
export async function pickAndStageLocalFiles(signal,limit=5,picker=chooseFiles) {
  const paths=await picker(signal), result=[];
  if (!Array.isArray(paths)||!paths.length||paths.length>limit) throw new Error('Invalid selection');
  const dir=fs.mkdtempSync(path.join(os.tmpdir(),'orca-linear-issues-stage-'));
  try {
    fs.chmodSync(dir,0o700);
    const stat=fs.lstatSync(dir), c=fs.constants;
    if (!stat.isDirectory() || (process.getuid && stat.uid!==process.getuid())) throw new Error('Unsafe staging');
    for (const src of paths) {
      signal?.throwIfAborted();
      const token=randomUUID(),stagedPath=path.join(dir,token+'.bin');
      const before=fs.lstatSync(src);
      if(!before.isFile())throw new Error('Not a file');
      const fd=fs.openSync(src,c.O_RDONLY|(c.O_NOFOLLOW||0)|(c.O_NONBLOCK||0));
      try {
        const info=fs.fstatSync(fd),size=info.size;
        if(!info.isFile()||info.ino!==before.ino||info.dev!==before.dev||size<1||size>20*1024*1024)throw new Error('Invalid file');
        const dest=fs.openSync(stagedPath,c.O_WRONLY|c.O_CREAT|c.O_EXCL,0o600);
        const rec={token,stagedPath,name:path.basename(src),expectedSizeBytes:size};
        result.push(rec);
        try {
          const buf=Buffer.alloc(65536),hash=createHash('sha256');let total=0;
          for(;;){
            const n=fs.readSync(fd,buf,0,Math.min(buf.length,size-total+1),null);
            if(!n)break;
            total+=n;
            if(total>size||fs.writeSync(dest,buf,0,n)!==n)throw new Error('Size changed');
            hash.update(buf.subarray(0,n));
          }
          if(total!==size)throw new Error('Size changed');
          rec.expectedSha256=hash.digest('hex');
        }finally{fs.closeSync(dest);}
      }finally{fs.closeSync(fd);}
    }
    return result;
  }catch(e){result.forEach(discardFile);try{fs.rmdirSync(dir);}catch{}throw e;}
}
