/**
 * Orca Desktop trusted-worker entry for the `linear-issues` plugin.
 * Zero external dependencies (pure Node ESM).
 */

import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const PLUGIN_ROOT = path.resolve(__dirname, '..');

const PROBE_TIMEOUT_MS = 25_000;
const PROBE_MAX_STDOUT = 4 * 1024 * 1024;
const PROBE_MAX_STDIN = 8 * 1024 * 1024; // Must match rust/src/cli.rs MAX_STDIN_BYTES
const STATUS_BAR_ID = 'project-summary';
const STORAGE_BINDINGS_KEY = 'projectBindings';
const KEYRING_SLOT_NAME = 'linearApiKey';
const MACOS_ORCA_BIN = '/Applications/Orca.app/Contents/Resources/bin/orca';

export const ALLOWED_AGENTS = [
  'antigravity', 'codex', 'claude', 'gemini', 'kiro', 'opencode', 'cursor',
];

const MODE_PRIORITY = { cached: 1, normal: 2, force: 3 };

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

function resolveOrcaBinPath(deps = {}) {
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
  if (/^bearer[ \t]/i.test(s)) {
    s = s.slice(7).replace(/^[ \t]+|[ \t]+$/g, '');
  }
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

function normalizeSettings(raw) {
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

export function defaultRunProbe(bin, args, stdinObj, signal) {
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
    child.stdin.on('error', () => { /* EPIPE/ECONNRESET settled via close/timeout/abort */ });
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
    timer = setTimeout(() => {
      try { child.kill('SIGKILL'); } catch { /* ignore */ }
      done({ err: new Error('Probe timeout'), stdout: '' });
    }, PROBE_TIMEOUT_MS);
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

function findIssueInSnapshot(snapshot, issueId) {
  for (const g of snapshot?.groups || []) {
    for (const issue of g.issues || []) {
      if (issue.id === issueId || issue.identifier === issueId) return issue;
    }
  }
  return null;
}

function buildAgentPrompt(issue) {
  const parts = [`Continue working on Linear issue ${issue.identifier}: ${issue.title}`];
  if (issue.url) parts.push(`URL: ${issue.url}`);
  if (issue.state?.name) parts.push(`Current state: ${issue.state.name}`);
  return parts.join('\n');
}

function mapWorkspaceListForProbe(rawList) {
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

export function createLinearIssuesController(orca, deps = {}) {
  const pluginRoot = deps.pluginRoot ?? PLUGIN_ROOT;
  const probeBin = deps.probeBin ?? resolveProbeBinary(pluginRoot);
  const runProbeImpl = deps.runProbeImpl ?? defaultRunProbe;
  const setIntervalImpl = deps.setIntervalImpl ?? setInterval;
  const clearIntervalImpl = deps.clearIntervalImpl ?? clearInterval;
  const orcaBin = deps.orcaBin ?? resolveOrcaBinPath();

  let settings = normalizeSettings(null);
  let contextEpoch = 1;
  let lastOrcaProjectKey = null;
  let latestSnapshot = null;
  let lastFailureCode = null;
  let loading = false;
  let keyProtectionStatus = 'unknown';
  let inMemoryCliCache = null;

  let timer = null;
  let activeFlightEpoch = null;
  let queued = null;
  let activeAbort = null;
  let disposed = false;
  const disposables = [];

  function postPanel(payload) {
    if (disposed || !orca?.panels?.post) return;
    try { orca.panels.post('linearIssues.state', payload); } catch { /* no open panels */ }
  }

  function viewSnapshot() {
    if (latestSnapshot) return latestSnapshot;
    if (lastFailureCode) {
      return { schemaVersion: 1, mappingStatus: 'source_unavailable', diagnosticCode: lastFailureCode, groups: [], counts: {} };
    }
    return null;
  }

  function buildViewState(epoch) {
    return { contextEpoch: epoch, loading, snapshot: viewSnapshot(), defaultAgent: settings.defaultAgent, keyProtectionStatus };
  }

  function postStateForEpoch(runEpoch) {
    if (disposed || runEpoch !== contextEpoch) return;
    postPanel({ kind: 'snapshot', ...buildViewState(runEpoch) });
  }

  async function publishFailure(runEpoch, code, statusBarPayload) {
    if (disposed || runEpoch !== contextEpoch) return;
    if (!latestSnapshot) lastFailureCode = code;
    if (statusBarPayload) await pushStatusBar(statusBarPayload);
    postStateForEpoch(runEpoch);
  }

  async function pushStatusBar(sbPayload) {
    if (disposed || !orca?.host?.has?.('statusBar.update')) return;
    try {
      if (!settings.showStatusBar) {
        await orca.host.call('statusBar.update', { id: STATUS_BAR_ID, visible: false });
        return;
      }
      await orca.host.call('statusBar.update', {
        id: STATUS_BAR_ID,
        text: sbPayload?.text || 'Linear: --',
        tone: sbPayload?.tone || 'neutral',
        tooltip: sbPayload?.tooltip || 'Linear Issues',
        visible: true,
      });
    } catch { /* ignore */ }
  }

  async function checkSecretsProtection() {
    try {
      const res = await orca.host.call('secrets.protection', {});
      keyProtectionStatus = res && typeof res === 'object' && res.status === 'os-keyring'
        ? 'os-keyring'
        : 'unavailable';
    } catch {
      keyProtectionStatus = 'unavailable';
    }
    return keyProtectionStatus;
  }

  async function readSecretApiKey() {
    if ((await checkSecretsProtection()) !== 'os-keyring') return null;
    try {
      const val = await orca.secrets.get(KEYRING_SLOT_NAME);
      return typeof val === 'string' && val.length > 0 ? val : null;
    } catch {
      return null;
    }
  }

  async function readStorageBindings() {
    try {
      const raw = await orca.storage.get(STORAGE_BINDINGS_KEY);
      return raw && typeof raw === 'object' && !Array.isArray(raw) ? raw : {};
    } catch {
      return {};
    }
  }

  function bumpEpoch({ clearCliCache = true } = {}) {
    contextEpoch += 1;
    if (clearCliCache) inMemoryCliCache = null;
    latestSnapshot = null;
    lastFailureCode = null;
    loading = true;
    queued = null;
    activeFlightEpoch = null;
    if (activeAbort !== null) {
      activeAbort.abort();
      activeAbort = null;
    }
    postPanel({ kind: 'loading', contextEpoch });
    return contextEpoch;
  }

  function resetTimer() {
    if (timer !== null) {
      clearIntervalImpl(timer);
      timer = null;
    }
    if (!disposed) {
      timer = setIntervalImpl(() => trigger({ mode: 'normal' }), settings.refreshIntervalSec * 1000);
    }
  }

  function validCliCacheForKey(orcaProjectKey) {
    if (!inMemoryCliCache || !orcaProjectKey || inMemoryCliCache.orcaProjectKey !== orcaProjectKey) {
      return null;
    }
    if (Date.now() > inMemoryCliCache.expiresAtMs) {
      inMemoryCliCache = null;
      return null;
    }
    return inMemoryCliCache.payload;
  }

  async function gatherHostContext() {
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

  async function runFlight(initialMode, initialEpoch) {
    let current = { mode: initialMode, epoch: initialEpoch };
    activeFlightEpoch = initialEpoch;

    try {
      while (current !== null && !disposed) {
        const { mode, epoch: runEpoch } = current;
        if (runEpoch !== contextEpoch) break;
        loading = true;

        const hostCtx = await gatherHostContext();
        if (disposed || runEpoch !== contextEpoch) break;
        if (hostCtx.orcaProjectKey !== lastOrcaProjectKey) {
          inMemoryCliCache = null;
          lastOrcaProjectKey = hostCtx.orcaProjectKey;
        }

        const [storageBindings, secretApiKey] = await Promise.all([
          readStorageBindings(),
          readSecretApiKey(),
        ]);
        if (disposed || runEpoch !== contextEpoch) break;

        const args = ['query'];
        if (mode === 'force') args.push('--force-refresh');
        else if (mode === 'cached') args.push('--cached-only');

        const queryInput = {
          context: hostCtx.context,
          projects: hostCtx.projects,
          projectsTruncated: hostCtx.projectsTruncated,
          workspaces: hostCtx.workspaces,
          workspacesTruncated: hostCtx.workspacesTruncated,
          storageBindings,
          settingsMappingsJson: settings.projectMappingsJson || null,
          secretApiKey,
          useLinearIdxKey: settings.useLinearIdxKey,
          orcaBin: orcaBin || null,
          ttlSecs: settings.refreshIntervalSec,
          inMemoryRawIssues: mode === 'force' ? null : validCliCacheForKey(hostCtx.orcaProjectKey),
        };

        const byteLen = (o) => Buffer.byteLength(JSON.stringify(o), 'utf8');
        let inputBytes = byteLen(queryInput);
        if (inputBytes > PROBE_MAX_STDIN && queryInput.inMemoryRawIssues) {
          inMemoryCliCache = null;
          queryInput.inMemoryRawIssues = null;
          inputBytes = byteLen(queryInput);
        }

        let probeResult;
        if (inputBytes > PROBE_MAX_STDIN) {
          probeResult = { err: Object.assign(new Error('Probe input too large'), { code: 'INPUT_TOO_LARGE' }), stdout: '' };
        } else {
          const ac = new AbortController();
          activeAbort = ac;
          probeResult = await runProbeImpl(probeBin, args, queryInput, ac.signal);
          if (activeAbort === ac) activeAbort = null;
        }
        const { err, stdout } = probeResult;
        if (disposed || runEpoch !== contextEpoch) break;

        loading = false;
        if (err) {
          if (err.code === 'INPUT_TOO_LARGE') {
            orca.log('[warn] linear-issues-probe input exceeds 8 MiB');
            await publishFailure(runEpoch, 'invalid_input', {
              text: 'Linear: error',
              tone: 'warning',
              tooltip: 'Host context too large for linear-issues-probe.',
            });
          } else if (err.code === 'ENOENT') {
            orca.log('[warn] linear-issues-probe binary not found');
            await publishFailure(runEpoch, 'cli_unavailable', {
              text: 'Linear: build needed',
              tone: 'warning',
              tooltip: 'linear-issues-probe not found. Run make install-linear-issues in mochan-skills.',
            });
          } else if (err.name !== 'AbortError' && err.code !== 'ABORT_ERR') {
            orca.log('[warn] linear-issues-probe query failed');
            await publishFailure(
              runEpoch,
              err.message === 'Probe timeout' ? 'deadline_exceeded' : 'subprocess_failed',
              { text: 'Linear: error', tone: 'warning', tooltip: 'linear-issues-probe failed. Click to retry.' },
            );
          }
        } else {
          let parsed = null;
          try { parsed = JSON.parse(stdout); } catch { orca.log('[warn] invalid probe JSON'); }
          if (parsed && typeof parsed === 'object' && parsed.schemaVersion === 1) {
            if (parsed.dataSource === 'orca_cli' && parsed.cliMemoryPayload) {
              inMemoryCliCache = {
                orcaProjectKey: parsed.cliMemoryPayload.orcaProjectKey,
                expiresAtMs: Date.now() + settings.refreshIntervalSec * 1000,
                payload: parsed.cliMemoryPayload,
              };
            }
            const cleanSnap = { ...parsed, cliMemoryPayload: null };
            latestSnapshot = cleanSnap;
            lastFailureCode = null;
            await pushStatusBar(cleanSnap.statusBar);
            postStateForEpoch(runEpoch);
          } else {
            await publishFailure(runEpoch, 'malformed_response', {
              text: 'Linear: error',
              tone: 'warning',
              tooltip: 'linear-issues-probe returned invalid output.',
            });
          }
        }

        if (disposed || runEpoch !== contextEpoch) break;
        current = queued && queued.epoch === contextEpoch ? queued : null;
        queued = null;
      }
    } finally {
      if (activeFlightEpoch === initialEpoch) activeFlightEpoch = null;
    }
  }

  function trigger({ mode = 'normal', epoch = contextEpoch } = {}) {
    if (disposed || epoch !== contextEpoch) return;
    if (activeFlightEpoch === epoch) {
      if (mode === 'normal' && queued === null) return;
      if (queued === null || queued.epoch < epoch || MODE_PRIORITY[mode] > MODE_PRIORITY[queued.mode]) {
        queued = { mode, epoch };
      }
      return;
    }
    void runFlight(mode, epoch);
  }

  function registerHandlers() {
    const reg = (d) => { if (d) disposables.push(d); };
    reg(orca.commands.register('linearIssues.refresh', () => trigger({ mode: 'force', epoch: contextEpoch })));
    reg(orca.commands.register('linearIssues.statusBarPress', async () => {
      trigger({ mode: 'force', epoch: contextEpoch });
      if (settings.toggleRightSidebarOnStatusClick && orca.host.has('commands.run')) {
        await orca.host.call('commands.run', { action: 'sidebar.right.toggle' }).catch(() => {});
      }
    }));

    const onWorkspaceChanged = async (payload) => {
      if (disposed) return;
      const nextWsId = payload?.workspaceId || null;
      const curProjId = latestSnapshot?.activeOrcaProject?.projectId || null;
      let sameProject = false;
      if (nextWsId && curProjId) {
        try {
          const wsRes = await orca.host.call('workspace.list', { includeStatus: false });
          sameProject = Boolean((wsRes?.workspaces || []).find((w) => w.id === nextWsId && w.projectId === curProjId));
        } catch { sameProject = false; }
      }
      const nextEpoch = bumpEpoch({ clearCliCache: !sameProject });
      trigger({ mode: sameProject ? 'cached' : 'normal', epoch: nextEpoch });
    };

    reg(orca.events.on('workspace.changed', (p) => { void onWorkspaceChanged(p); }));
    reg(orca.events.on('workspace.created', () => trigger({ mode: 'cached', epoch: contextEpoch })));
    reg(orca.events.on('workspace.removed', () => trigger({ mode: 'cached', epoch: contextEpoch })));

    reg(orca.settings.onDidChange(async (change) => {
      if (disposed) return;
      try { settings = normalizeSettings(await orca.settings.get()); } catch { return; }
      resetTimer();
      await pushStatusBar(settings.showStatusBar ? latestSnapshot?.statusBar : null);
      if (change?.key === 'useLinearIdxKey' || change?.key === 'projectMappingsJson') {
        trigger({ mode: 'force', epoch: bumpEpoch({ clearCliCache: true }) });
      }
    }));

    reg(orca.panels.handle('linearIssues.getState', async () => buildViewState(contextEpoch)));
    reg(orca.panels.handle('linearIssues.refresh', async (input) => {
      trigger({ mode: input?.forceRefresh === false ? 'normal' : 'force', epoch: contextEpoch });
      return { ok: true, contextEpoch };
    }));
    reg(orca.panels.handle('linearIssues.setProjectBinding', async (input) => {
      if (input?.panelEpoch !== undefined && input.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
      const key = typeof input?.orcaProjectKey === 'string' ? input.orcaProjectKey.trim() : '';
      const projectId = typeof input?.projectId === 'string' ? input.projectId.trim() : '';
      if (!key || !projectId) return { ok: false, reason: 'invalid_params' };
      const bindings = await readStorageBindings();
      bindings[key] = {
        workspaceId: typeof input.workspaceId === 'string' ? input.workspaceId : null,
        projectId,
        projectName: typeof input.projectName === 'string' ? input.projectName : null,
      };
      await orca.storage.set(STORAGE_BINDINGS_KEY, bindings);
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(orca.panels.handle('linearIssues.clearProjectBinding', async (input) => {
      if (input?.panelEpoch !== undefined && input.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
      const key = typeof input?.orcaProjectKey === 'string' ? input.orcaProjectKey.trim() : '';
      if (!key) return { ok: false, reason: 'invalid_params' };
      const bindings = await readStorageBindings();
      delete bindings[key];
      await orca.storage.set(STORAGE_BINDINGS_KEY, bindings);
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(orca.panels.handle('linearIssues.getIssueDetail', async (input) => {
      const reqEpoch = input?.panelEpoch ?? contextEpoch;
      if (reqEpoch !== contextEpoch) return { ok: false, stale: true };
      const issueId = typeof input?.issueId === 'string' ? input.issueId.trim() : '';
      if (!issueId) return { ok: false, reason: 'invalid_params' };
      const secretApiKey = await readSecretApiKey();
      if (disposed || reqEpoch !== contextEpoch) return { ok: false, stale: true };
      const { err, stdout } = await runProbeImpl(probeBin, ['issue-detail'], {
        issueId,
        workspaceId: latestSnapshot?.matchedLinearProject?.workspaceId || null,
        secretApiKey,
        useLinearIdxKey: settings.useLinearIdxKey,
        orcaBin: orcaBin || null,
      }, undefined);
      if (disposed || reqEpoch !== contextEpoch) return { ok: false, stale: true };
      if (err) return { ok: false, reason: 'probe_failed' };
      try { return JSON.parse(stdout); } catch { return { ok: false, reason: 'invalid_json' }; }
    }));
    reg(orca.panels.handle('linearIssues.openWorkspace', async (input) => {
      if (input?.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
      const issue = findIssueInSnapshot(latestSnapshot, input?.issueId);
      const wsId = typeof input?.workspaceId === 'string' ? input.workspaceId : '';
      if (!issue || !wsId || !issue.matchedWorkspaces?.some((w) => w.workspaceId === wsId)) {
        return { ok: false, reason: 'invalid_target' };
      }
      await orca.host.call('workspace.open', { workspaceId: wsId });
      return { ok: true };
    }));
    reg(orca.panels.handle('linearIssues.launchAgent', async (input) => {
      if (input?.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
      const issue = findIssueInSnapshot(latestSnapshot, input?.issueId);
      if (!issue) return { ok: false, reason: 'issue_not_found' };
      const agent = ALLOWED_AGENTS.includes(input?.agent) ? input.agent : settings.defaultAgent;
      const wsId = typeof input?.workspaceId === 'string' && input.workspaceId
        ? input.workspaceId
        : issue.matchedWorkspaces?.[0]?.workspaceId;
      if (!wsId) return { ok: false, reason: 'missing_workspace' };
      const res = await orca.host.call('agent.launch', { workspaceId: wsId, agent, prompt: buildAgentPrompt(issue) });
      return { ok: true, terminalId: res?.terminalId || null };
    }));
    reg(orca.panels.handle('linearIssues.createWorkspaceAndLaunch', async (input) => {
      if (input?.panelEpoch !== contextEpoch) return { ok: false, reason: 'stale_context' };
      const snap = latestSnapshot;
      const issue = findIssueInSnapshot(snap, input?.issueId);
      if (!snap || !issue) return { ok: false, reason: 'issue_not_found' };
      if (issue.isCurrentWorkspace) return { ok: false, reason: 'already_in_current_workspace' };
      if (!snap.workspaceInferenceComplete) return { ok: false, reason: 'inference_incomplete' };
      const activeProj = snap.activeOrcaProject;
      if (!activeProj || activeProj.kind !== 'git' || !activeProj.projectId) return { ok: false, reason: 'non_git_project' };

      const launchAgent = input?.launchAgent !== false;
      const agent = launchAgent ? (ALLOWED_AGENTS.includes(input?.agent) ? input.agent : settings.defaultAgent) : undefined;
      const params = { projectId: activeProj.projectId, name: issue.suggestedBranchName, open: true };
      if (activeProj.hostId) params.hostId = activeProj.hostId;
      if (agent) { params.agent = agent; params.prompt = buildAgentPrompt(issue); }
      if (input?.setup === 'skip') params.setup = 'skip';

      try {
        const res = await orca.host.call('workspace.create', params);
        trigger({ mode: 'cached', epoch: contextEpoch });
        return { ok: true, workspaceId: res?.workspaceId || null, terminalId: res?.terminalId || null };
      } catch (err) {
        const msg = String(err?.message || err || '');
        if (msg.toLowerCase().includes('setup script needs a decision')) {
          return { ok: false, needsSetupDecision: true, message: msg };
        }
        try {
          const wsRes = await orca.host.call('workspace.list', { includeStatus: true });
          const found = (wsRes?.workspaces || []).find(
            (w) => w.projectId === activeProj.projectId &&
              (msg.includes(w.id) || w.branch === issue.suggestedBranchName || w.name === issue.suggestedBranchName),
          );
          if (found) {
            trigger({ mode: 'cached', epoch: contextEpoch });
            return { ok: false, workspaceCreated: true, workspaceId: found.id, message: msg };
          }
        } catch { /* fall through */ }
        return { ok: false, reason: 'create_failed', message: msg };
      }
    }));
    reg(orca.panels.handle('linearIssues.saveApiKey', async (input) => {
      if ((await checkSecretsProtection()) !== 'os-keyring') {
        return { ok: false, reason: 'keyring_unavailable', message: 'OS keyring unavailable.' };
      }
      const normalized = normalizePersonalApiKey(input?.apiKey);
      if (!normalized) return { ok: false, reason: 'invalid_api_key_format' };
      await orca.secrets.set(KEYRING_SLOT_NAME, normalized);
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(orca.panels.handle('linearIssues.clearApiKey', async () => {
      try { await orca.secrets.delete(KEYRING_SLOT_NAME); } catch { /* ignore */ }
      const ep = bumpEpoch({ clearCliCache: true });
      trigger({ mode: 'force', epoch: ep });
      return { ok: true, contextEpoch: ep };
    }));
    reg(orca.panels.handle('linearIssues.testApiKey', async (input) => {
      const normalized = normalizePersonalApiKey(input?.apiKey);
      if (!normalized) return { ok: false, validFormat: false, diagnosticCode: 'invalid_api_key' };
      const { err, stdout } = await runProbeImpl(probeBin, ['test-key'], { apiKey: normalized }, undefined);
      if (err) return { ok: false, validFormat: true, diagnosticCode: 'subprocess_failed' };
      try { return JSON.parse(stdout); } catch { return { ok: false, validFormat: true, diagnosticCode: 'malformed_response' }; }
    }));
  }

  async function start() {
    disposed = false;
    try { settings = normalizeSettings(await orca.settings.get()); } catch { settings = normalizeSettings(null); }
    if (disposed) return;
    await checkSecretsProtection();
    if (disposed) return;
    registerHandlers();
    resetTimer();
    trigger({ mode: 'normal', epoch: contextEpoch });
  }

  function deactivate() {
    disposed = true;
    queued = null;
    activeFlightEpoch = null;
    inMemoryCliCache = null;
    latestSnapshot = null;
    lastFailureCode = null;
    if (timer !== null) { clearIntervalImpl(timer); timer = null; }
    if (activeAbort !== null) { activeAbort.abort(); activeAbort = null; }
    while (disposables.length > 0) {
      try { disposables.pop()?.dispose(); } catch { /* ignore */ }
    }
  }

  return { start, trigger, deactivate };
}

let activeController = null;

export default async function activate(orca) {
  if (activeController !== null) deactivate();
  activeController = createLinearIssuesController(orca);
  await activeController.start();
}

export function deactivate() {
  if (activeController !== null) {
    activeController.deactivate();
    activeController = null;
  }
}
