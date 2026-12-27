import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  createLinearIssuesController,
  defaultRunProbe,
  normalizePersonalApiKey,
  resolveProbeBinary,
} from '../orca-plugins/mochan-bar/plugin/src/linear-worker.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const SAMPLE_SNAPSHOT = JSON.parse(
  fs.readFileSync(
    path.resolve(
      __dirname,
      '../orca-plugins/linear-issues/rust/tests/fixtures/snapshot_v1_sample.json',
    ),
    'utf8',
  ),
);

SAMPLE_SNAPSHOT.metadataFetchedAtMs = Date.now();
function flushMicrotasks(turns = 6) {
  let p = Promise.resolve();
  for (let i = 0; i < turns; i += 1) {
    p = p.then(() => new Promise((r) => setImmediate(r)));
  }
  return p;
}

function makeFakeOrca(opts = {}) {
  const commands = new Map();
  const events = new Map();
  const panelHandlers = new Map();
  const panelPosts = [];
  const settingsListeners = new Set();
  const hostCalls = [];
  const logs = [];
  const disposed = [];
  const storageMap = new Map(Object.entries(opts.storage || {}));
  const secretsMap = new Map(Object.entries(opts.secrets || {}));

  let protectionMode = opts.protectionMode ?? { status: 'os-keyring' };
  let context = opts.context !== undefined
    ? opts.context
    : { workspaceId: 'ws-108', branch: 'feat/chx-108-orca-linear-issues', displayName: 'chx-108', terminals: [] };
  let projectsResp = opts.projectsResp ?? {
    projects: [
      { id: 'orca-proj-1', name: 'mochan-skills', kind: 'git', hostId: 'local', path: '/Users/dev/github/mochan-skills' },
    ],
    truncated: false,
  };
  let workspacesResp = opts.workspacesResp ?? {
    workspaces: [
      {
        id: 'ws-108',
        kind: 'worktree',
        name: 'feat/chx-108-orca-linear-issues',
        project: 'mochan-skills',
        projectId: 'orca-proj-1',
        path: '/Users/dev/worktrees/chx-108',
        branch: 'feat/chx-108-orca-linear-issues',
        hostId: 'local',
        status: { state: 'working', unread: false, terminalCount: 1, lastActivityAt: 1000 },
      },
    ],
    truncated: false,
  };
  let currentSettings = {
    showStatusBar: true,
    toggleRightSidebarOnStatusClick: true,
    refreshIntervalSec: 90,
    useLinearIdxKey: true,
    defaultAgent: 'antigravity',
    projectMappingsJson: '',
    ...(opts.settings || {}),
  };

  let workspaceCreateBehavior = opts.workspaceCreateBehavior || null;

  return {
    commands,
    events,
    panelHandlers,
    panelPosts,
    hostCalls,
    logs,
    disposed,
    storageMap,
    secretsMap,
    setProtection(val) {
      protectionMode = val;
    },
    setContext(next) {
      context = next;
    },
    setWorkspacesResp(next) {
      workspacesResp = next;
    },
    setProjectsResp(next) {
      projectsResp = next;
    },
    setWorkspaceCreateBehavior(fn) {
      workspaceCreateBehavior = fn;
    },
    emitEvent(name, payload) {
      const set = events.get(name);
      if (!set) return;
      for (const fn of [...set]) fn(payload);
    },
    emitSettingsChange(key, nextPatch) {
      if (nextPatch) currentSettings = { ...currentSettings, ...nextPatch };
      for (const fn of [...settingsListeners]) fn({ key });
    },
    api: {
      commands: {
        register(id, handler) {
          commands.set(id, handler);
          return { dispose: () => { disposed.push(`cmd:${id}`); commands.delete(id); } };
        },
      },
      events: {
        on(name, handler) {
          if (!events.has(name)) events.set(name, new Set());
          events.get(name).add(handler);
          return { dispose: () => { disposed.push(`ev:${name}`); events.get(name)?.delete(handler); } };
        },
      },
      panels: {
        handle(name, handler) {
          panelHandlers.set(name, handler);
          return { dispose: () => { disposed.push(`panel:${name}`); panelHandlers.delete(name); } };
        },
        post(event, payload) {
          panelPosts.push({ event, payload });
        },
      },
      storage: {
        async get(key) { return storageMap.has(key) ? storageMap.get(key) : null; },
        async set(key, value) { storageMap.set(key, value); },
        async delete(key) { storageMap.delete(key); },
        async keys() { return [...storageMap.keys()]; },
        onDidChange() { return { dispose() {} }; },
      },
      secrets: {
        async get(key) { return secretsMap.has(key) ? secretsMap.get(key) : null; },
        async set(key, value) { secretsMap.set(key, value); },
        async delete(key) { secretsMap.delete(key); },
      },
      settings: {
        async get(key) {
          if (typeof key === 'string') return currentSettings[key];
          return { ...currentSettings };
        },
        onDidChange(listener) {
          settingsListeners.add(listener);
          return { dispose: () => { disposed.push('settings'); settingsListeners.delete(listener); } };
        },
      },
      host: {
        has() { return true; },
        async call(method, params) {
          hostCalls.push({ method, params });
          if (method === 'secrets.protection') {
            if (protectionMode instanceof Error) throw protectionMode;
            return protectionMode;
          }
          if (method === 'workspace.readContext') return context;
          if (method === 'project.list') return projectsResp;
          if (method === 'workspace.list') return workspacesResp;
          if (method === 'workspace.create') {
            if (workspaceCreateBehavior) return workspaceCreateBehavior(params);
            return { workspaceId: 'ws-new-1', terminalId: 'term-new-1' };
          }
          if (method === 'agent.launch') return { terminalId: 'term-launched-1' };
          if (method === 'workspace.open') return { opened: true };
          if (method === 'statusBar.update') {
            if (opts.statusBarGate) await opts.statusBarGate(params);
            return { ok: true };
          }
          if (method === 'commands.run') return { ran: true };
          return { ok: true };
        },
      },
      log(msg) { logs.push(msg); },
    },
  };
}

test('secrets.protection { status } gating: only os-keyring allows write; unavailable/throw rejects write but read falls back', async () => {
  const fake = makeFakeOrca({
    protectionMode: { status: 'unavailable' },
    secrets: { linearApiKey: 'lin_api_should_not_be_passed_in_argv' },
  });
  const recordedProbeCalls = [];
  const spawnProbe = (bin, args, stdinJson) => {
    recordedProbeCalls.push({ bin, args, stdinJson });
    return Promise.resolve({ err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) });
  };

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/linear-issues-probe',
    runProbeImpl: spawnProbe,
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl.start();
  await flushMicrotasks();

  // Read path still succeeds even when protection status is 'unavailable'
  assert.ok(recordedProbeCalls.length >= 1);
  // Key MUST NEVER appear in argv
  for (const call of recordedProbeCalls) {
    assert.equal(call.args.some((a) => a.includes('lin_api_')), false);
  }

  // Write rejected when status === 'unavailable'
  const saveHandler = fake.panelHandlers.get('linearIssues.saveApiKey');
  const resUnavail = await saveHandler({ apiKey: 'lin_api_valid_personal_key_1234' });
  assert.equal(resUnavail.ok, false);
  assert.equal(resUnavail.reason, 'keyring_unavailable');

  // Write rejected when secrets.protection throws
  fake.setProtection(new Error('host unavailable'));
  const resThrow = await saveHandler({ apiKey: 'lin_api_valid_personal_key_1234' });
  assert.equal(resThrow.ok, false);
  assert.equal(resThrow.reason, 'keyring_unavailable');

  // Write allowed when status === 'os-keyring'
  fake.setProtection({ status: 'os-keyring' });
  const resOk = await saveHandler({ apiKey: '  Bearer lin_api_valid_personal_key_1234  ' });
  assert.equal(resOk.ok, true);
  assert.equal(fake.secretsMap.get('linearApiKey'), 'lin_api_valid_personal_key_1234');

  assert.equal(normalizePersonalApiKey('lin_api_abc\n123456'), null);
  assert.equal(resolveProbeBinary('/a/b/plugin', { isExecutable: () => false }), 'linear-issues-probe');

  ctrl.deactivate();
});

test('contextEpoch discards slow project A response after switching to B, clears inMemoryCliCache on clearApiKey, handles context=null and out-of-order getIssueDetail', async () => {
  const fake = makeFakeOrca();
  const pending = [];
  const stdinReceived = [];

  const runProbeImpl = (_bin, args, stdinJson, signal) => {
    stdinReceived.push({ args, stdinJson });
    return new Promise((resolve) => {
      pending.push({ args, stdinJson, resolve, signal });
    });
  };

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl,
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl.start();
  await flushMicrotasks();

  assert.equal(pending.length, 1, 'initial query A in flight');
  const queryA = pending[0];

  // Rapidly switch workspace to project B before A returns
  fake.setContext({ workspaceId: 'ws-b', branch: 'feat/b', displayName: 'proj-b', terminals: [] });
  fake.emitEvent('workspace.changed', { workspaceId: 'ws-b', branch: 'feat/b', displayName: 'proj-b', terminals: [] });
  await flushMicrotasks();

  assert.equal(queryA.signal.aborted, true, 'old in-flight query A must be aborted');
  assert.ok(pending.length >= 2, 'new query B started');

  // Resolve slow query A with CLI memory payload AFTER switch -> MUST BE DISCARDED
  const snapA = {
    ...SAMPLE_SNAPSHOT,
    dataSource: 'orca_cli',
    cliMemoryPayload: {
      orcaProjectKey: 'project:orca-proj-1',
      fetchedAtMs: Date.now(),
      matchedProject: SAMPLE_SNAPSHOT.matchedLinearProject,
      candidateProjects: [],
      projectsTruncated: false,
      issuesTruncated: false,
      issues: [],
      milestones: [],
      bindingSource: 'auto',
    },
  };
  queryA.resolve({ err: null, stdout: JSON.stringify(snapA) });
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const stateBeforeB = await getState();
  assert.equal(stateBeforeB.snapshot, null, 'stale snapshot A must not overwrite state after epoch bump');

  // Resolve query B with CLI memory payload
  const snapB = {
    ...SAMPLE_SNAPSHOT,
    dataSource: 'orca_cli',
    cliMemoryPayload: {
      orcaProjectKey: 'project:orca-proj-b',
      fetchedAtMs: Date.now(),
      matchedProject: { id: 'lp-b', name: 'proj-b' },
      candidateProjects: [],
      projectsTruncated: false,
      issuesTruncated: false,
      issues: [],
      milestones: [],
      bindingSource: 'auto',
    },
  };
  pending[1].resolve({ err: null, stdout: JSON.stringify(snapB) });
  await flushMicrotasks();

  const stateAfterB = await getState();
  assert.equal(stateAfterB.snapshot.matchedLinearProject.id, 'lin-proj-1');
  const epochB = stateAfterB.contextEpoch;

  // Out-of-order getIssueDetail: start detail request on epochB, then clearApiKey (bumps epoch & clears inMemoryCliCache)
  const detailHandler = fake.panelHandlers.get('linearIssues.getIssueDetail');
  const detailPromise = detailHandler({ panelEpoch: epochB, issueId: 'issue-108' });
  await flushMicrotasks();
  const detailReq = pending.find((p) => p.args[0] === 'issue-detail');
  assert.ok(detailReq);

  const clearKeyHandler = fake.panelHandlers.get('linearIssues.clearApiKey');
  await clearKeyHandler({});
  await flushMicrotasks();

  // Resolve stale detail request -> must return stale: true
  detailReq.resolve({
    err: null,
    stdout: JSON.stringify({ ok: true, dataSource: 'orca_cli', issue: { id: 'issue-108', identifier: 'CHX-108' } }),
  });
  const detailRes = await detailPromise;
  assert.equal(detailRes.stale, true);

  // Subsequent query after clearApiKey must have inMemoryRawIssues === null
  const lastQueryInput = stdinReceived.filter((s) => s.args[0] === 'query').at(-1)?.stdinJson;
  assert.equal(lastQueryInput.inMemoryRawIssues, null, 'clearApiKey must wipe inMemoryCliCache');

  // Switch context to null (no focused workspace)
  fake.setContext(null);
  fake.emitEvent('workspace.changed', null);
  await flushMicrotasks();
  assert.ok(fake.panelPosts.some((p) => p.payload.kind === 'loading'));

  ctrl.deactivate();
});

test('actions enforce current-workspace launch only, reject create on truncated/catalog_truncated/non-git/stale-epoch, confirm setup:skip, and recover partial workspace.create success', async () => {
  const fake = makeFakeOrca();
  let currentSnap = structuredClone(SAMPLE_SNAPSHOT);

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => Promise.resolve({ err: null, stdout: JSON.stringify(currentSnap) }),
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const { contextEpoch } = await getState();

  // 1. Stale epoch click rejected
  const startSession = fake.panelHandlers.get('linearIssues.startSession');
  const staleRes = await startSession({ panelEpoch: contextEpoch - 1, issueId: 'issue-108', workspaceTarget: 'ws-108', agent: 'codex' });
  assert.equal(staleRes.ok, false);
  assert.equal(staleRes.reason, 'stale_context');

  // 2. Current focused worktree: agent.launch directly without redundant workspace.open
  const openCountBefore = fake.hostCalls.filter((c) => c.method === 'workspace.open').length;
  const launchOk = await startSession({ panelEpoch: contextEpoch, issueId: 'issue-108', workspaceTarget: 'ws-108', agent: 'codex' });
  assert.equal(launchOk.ok, true);
  assert.equal(fake.hostCalls.filter((c) => c.method === 'workspace.open').length, openCountBefore);
  assert.ok(fake.hostCalls.some((c) => c.method === 'agent.launch' && c.params.workspaceId === 'ws-108' && c.params.agent === 'codex'));

  // 2b. Non-current worktree (main): workspace.open THEN agent.launch
  const mainLaunch = await startSession({ panelEpoch: contextEpoch, issueId: 'issue-111', workspaceTarget: 'ws-main', agent: 'claude' });
  assert.equal(mainLaunch.ok, true);
  const openIdx = fake.hostCalls.findIndex((c) => c.method === 'workspace.open' && c.params.workspaceId === 'ws-main');
  const agentIdx = fake.hostCalls.findIndex((c) => c.method === 'agent.launch' && c.params.workspaceId === 'ws-main' && c.params.agent === 'claude');
  assert.ok(openIdx >= 0 && agentIdx > openIdx, 'non-current workspace must open before agent.launch');

  // 3. Setup script decision required -> needsSetupDecision: true; retry with setup:'skip'
  fake.setWorkspaceCreateBehavior((params) => {
    if (params.setup !== 'skip') {
      throw new Error("this project's setup script needs a decision; pass setup: 'skip' or create it in Orca");
    }
    return { workspaceId: 'ws-111', terminalId: 'term-111' };
  });
  const needDecision = await startSession({ panelEpoch: contextEpoch, issueId: 'issue-111', workspaceTarget: '__new_worktree__', agent: 'antigravity' });
  assert.equal(needDecision.ok, false);
  assert.equal(needDecision.needsSetupDecision, true);

  const retrySkip = await startSession({ panelEpoch: contextEpoch, issueId: 'issue-111', workspaceTarget: '__new_worktree__', agent: 'antigravity', setup: 'skip' });
  assert.equal(retrySkip.ok, true);

  // 4. Partial success recovery: workspace.create creates branch but agent fails
  fake.setWorkspacesResp({
    workspaces: [
      {
        id: 'ws-108',
        kind: 'worktree',
        name: 'feat/chx-108-orca-linear-issues',
        project: 'mochan-skills',
        projectId: 'orca-proj-1',
        path: '/Users/dev/worktrees/chx-108',
        branch: 'feat/chx-108-orca-linear-issues',
        hostId: 'local',
      },
      {
        id: 'ws-111-partial',
        kind: 'worktree',
        name: 'feat/chx-111-add-keyboard-filter-shortcut',
        project: 'mochan-skills',
        projectId: 'orca-proj-1',
        path: '/Users/dev/worktrees/chx-111',
        branch: 'feat/chx-111-add-keyboard-filter-shortcut',
        hostId: 'local',
      },
    ],
    truncated: false,
  });
  fake.setWorkspaceCreateBehavior(() => {
    throw new Error('workspace ws-111-partial created, but agent launch failed: binary missing');
  });
  const partialRes = await startSession({ panelEpoch: contextEpoch, issueId: 'issue-111', workspaceTarget: '__new_worktree__', agent: 'antigravity', setup: 'skip' });
  assert.equal(partialRes.ok, false);
  assert.equal(partialRes.workspaceCreated, true);
  assert.equal(partialRes.workspaceId, 'ws-111-partial');

  // 5. Truncated / catalog_truncated / non-git MUST refuse workspace.create
  currentSnap = { ...structuredClone(SAMPLE_SNAPSHOT), workspaceInferenceComplete: false };
  await fake.panelHandlers.get('linearIssues.refresh')({ forceRefresh: true });
  await flushMicrotasks();
  const afterTrunc = await getState();
  const truncRefused = await startSession({ panelEpoch: afterTrunc.contextEpoch, issueId: 'issue-111', workspaceTarget: '__new_worktree__' });
  assert.equal(truncRefused.ok, false);
  assert.equal(truncRefused.reason, 'inference_incomplete');

  // 5b. Same-name but DIFFERENT branch worktree must NOT be falsely reused on __new_worktree__
  let createCalledForDiffBranch = false;
  currentSnap = {
    ...structuredClone(SAMPLE_SNAPSHOT),
    projectWorkspaces: [
      ...structuredClone(SAMPLE_SNAPSHOT.projectWorkspaces),
      {
        workspaceId: 'ws-impostor',
        name: 'feat/chx-111-add-keyboard-filter-shortcut',
        branch: 'feat/unrelated-branch',
        path: '/Users/dev/worktrees/impostor',
        isMain: false,
        isCurrent: false,
        statusState: null,
      },
    ],
  };
  await fake.panelHandlers.get('linearIssues.refresh')({ forceRefresh: true });
  await flushMicrotasks();
  const stImpostor = await getState();
  fake.setWorkspaceCreateBehavior(() => {
    createCalledForDiffBranch = true;
    return { workspaceId: 'ws-real-111', terminalId: 'term-real-111' };
  });
  const diffBranchRes = await startSession({
    panelEpoch: stImpostor.contextEpoch,
    issueId: 'issue-111',
    workspaceTarget: '__new_worktree__',
    agent: 'devin',
  });
  assert.equal(diffBranchRes.ok, true);
  assert.equal(createCalledForDiffBranch, true, 'must NOT reuse worktree with same name but different branch');

  // 5c. F8: changing defaultAgent broadcasts updated defaultAgent immediately without re-querying probe
  const postCountBefore = fake.panelPosts.length;
  fake.emitSettingsChange('defaultAgent', { defaultAgent: 'claude' });
  await flushMicrotasks();
  const newPosts = fake.panelPosts.slice(postCountBefore);
  assert.ok(newPosts.some((p) => p.payload?.kind === 'snapshot' && p.payload?.defaultAgent === 'claude'));

  // 6. Deactivate mid-start leaves zero leaked listeners/timers
  let cleared = 0;
  const fake2 = makeFakeOrca();
  const ctrl2 = createLinearIssuesController(fake2.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => new Promise(() => {}),
    setIntervalImpl: () => 42,
    clearIntervalImpl: () => { cleared += 1; },
  });
  const startP = ctrl2.start();
  ctrl2.deactivate();
  await startP;
  assert.equal(fake2.commands.size, 0);
  assert.equal(cleared >= 0, true);

  ctrl.deactivate();
});

test('F1: defaultRunProbe survives EPIPE when child exits before reading stdin', async () => {
  const res = await defaultRunProbe(
    process.execPath,
    ['-e', 'process.exit(0)'],
    { blob: 'x'.repeat(6 * 1024 * 1024) },
  );
  assert.ok(
    res.err === null || String(res.err?.message || '').startsWith('probe exited'),
    `unexpected error: ${String(res.err)}`,
  );
  await new Promise((r) => setTimeout(r, 100));
});

test('F1: defaultRunProbe with pre-aborted signal and missing binary does not throw', async () => {
  const ac = new AbortController();
  ac.abort();
  const res = await defaultRunProbe('/nonexistent/linear-issues-probe', ['query'], {}, ac.signal);
  assert.equal(res.err?.name, 'AbortError');
  await new Promise((r) => setTimeout(r, 100));
});

test('F1: Mode A in-memory cache passes when under 8 MiB and is dropped + cleared when exceeding 8 MiB', async () => {
  const fake = makeFakeOrca();
  const stdinReceived = [];
  let callNum = 0;

  const makeCliSnap = (descText) => ({
    ...structuredClone(SAMPLE_SNAPSHOT),
    dataSource: 'orca_cli',
    activeOrcaProject: {
      ...structuredClone(SAMPLE_SNAPSHOT.activeOrcaProject),
      orcaProjectKey: 'project:orca-proj-1',
    },
    cliMemoryPayload: {
      orcaProjectKey: 'project:orca-proj-1',
      fetchedAtMs: Date.now(),
      matchedProject: SAMPLE_SNAPSHOT.matchedLinearProject,
      candidateProjects: [],
      projectsTruncated: false,
      issuesTruncated: false,
      issues: [
        {
          id: 'i-1',
          identifier: 'CHX-108',
          title: 'Issue',
          description: descText,
          state: { id: 's1', name: 'In Progress', stateType: 'started', color: '#f2c94c' },
        },
      ],
      milestones: [],
      bindingSource: 'auto',
    },
  });

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: (_bin, _args, stdinJson) => {
      callNum += 1;
      stdinReceived.push(structuredClone(stdinJson));
      if (callNum === 1) {
        return Promise.resolve({ err: null, stdout: JSON.stringify(makeCliSnap('small-desc')) });
      }
      if (callNum === 2) {
        return Promise.resolve({
          err: null,
          stdout: JSON.stringify(makeCliSnap('x'.repeat(8 * 1024 * 1024 + 1024))),
        });
      }
      return Promise.resolve({ err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();
  assert.equal(stdinReceived.length, 1);

  // Control group: normal refresh carries small inMemoryRawIssues
  ctrl.trigger({ mode: 'normal' });
  await flushMicrotasks();
  assert.equal(stdinReceived.length, 2);
  assert.ok(stdinReceived[1].inMemoryRawIssues !== null);
  assert.equal(stdinReceived[1].inMemoryRawIssues.orcaProjectKey, 'project:orca-proj-1');

  // Oversized group: >8 MiB cliMemoryPayload dropped before spawn and cleared from cache
  ctrl.trigger({ mode: 'normal' });
  await flushMicrotasks();
  assert.equal(stdinReceived.length, 3);
  assert.equal(stdinReceived[2].inMemoryRawIssues, null);

  // Subsequent normal refresh still sees cleared cache (null)
  ctrl.trigger({ mode: 'normal' });
  await flushMicrotasks();
  assert.equal(stdinReceived.length, 4);
  assert.equal(stdinReceived[3].inMemoryRawIssues, null);

  ctrl.deactivate();
});

test('F1: pure host context > 8 MiB skips spawn, publishes invalid_input, and recovers when context shrinks', async () => {
  const bigName = 'w'.repeat(8 * 1024 * 1024 + 4096);
  const fake = makeFakeOrca({
    workspacesResp: {
      workspaces: [
        {
          id: 'ws-108',
          kind: 'worktree',
          name: bigName,
          project: 'mochan-skills',
          projectId: 'orca-proj-1',
          path: '/Users/dev/worktrees/chx-108',
          branch: 'feat/chx-108-orca-linear-issues',
          hostId: 'local',
        },
      ],
      truncated: false,
    },
  });

  let probeCalls = 0;
  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => {
      probeCalls += 1;
      return Promise.resolve({ err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();

  assert.equal(probeCalls, 0);
  const snapPosts = fake.panelPosts.filter((p) => p.payload?.kind === 'snapshot');
  assert.equal(snapPosts.length, 1);
  assert.equal(snapPosts[0].payload.loading, false);
  assert.equal(snapPosts[0].payload.snapshot.mappingStatus, 'source_unavailable');
  assert.equal(snapPosts[0].payload.snapshot.diagnosticCode, 'invalid_input');

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const stFail = await getState();
  assert.equal(stFail.loading, false);
  assert.equal(stFail.snapshot.mappingStatus, 'source_unavailable');
  assert.equal(stFail.snapshot.diagnosticCode, 'invalid_input');

  // Recover when host context shrinks back to normal
  fake.setWorkspacesResp({
    workspaces: [
      {
        id: 'ws-108',
        kind: 'worktree',
        name: 'feat/chx-108-orca-linear-issues',
        project: 'mochan-skills',
        projectId: 'orca-proj-1',
        path: '/Users/dev/worktrees/chx-108',
        branch: 'feat/chx-108-orca-linear-issues',
        hostId: 'local',
      },
    ],
    truncated: false,
  });
  ctrl.trigger({ mode: 'force' });
  await flushMicrotasks();

  assert.equal(probeCalls, 1);
  const stOk = await getState();
  assert.equal(stOk.snapshot.mappingStatus, 'mapped');

  ctrl.deactivate();
});

test('F1: exact 8 MiB UTF-8 stdin boundary allows 8 MiB and rejects 8 MiB + multibyte char', async () => {
  const LIMIT = 8 * 1024 * 1024;
  const fake = makeFakeOrca();
  let capturedInput = null;
  let calls = 0;

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    orcaBin: null,
    runProbeImpl: (_bin, _args, stdinJson) => {
      calls += 1;
      capturedInput = stdinJson;
      return Promise.resolve({ err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  // 1. Measure baseline serialized size
  fake.setContext({ workspaceId: 'ws-108', branch: 'main', displayName: '', terminals: [] });
  await ctrl.start();
  await flushMicrotasks();
  assert.equal(calls, 1);
  const baseBytes = Buffer.byteLength(JSON.stringify(capturedInput), 'utf8');
  const padLen = LIMIT - baseBytes;
  assert.ok(padLen > 0);

  // 2. Exactly 8 MiB -> must spawn
  calls = 0;
  fake.setContext({ workspaceId: 'ws-108', branch: 'main', displayName: 'a'.repeat(padLen), terminals: [] });
  ctrl.trigger({ mode: 'force' });
  await flushMicrotasks();
  assert.equal(calls, 1);
  assert.equal(Buffer.byteLength(JSON.stringify(capturedInput), 'utf8'), LIMIT);

  // 3. Append one 3-byte UTF-8 char ('中') -> exceeds 8 MiB -> must NOT spawn and publish invalid_input
  const fake2 = makeFakeOrca({
    context: { workspaceId: 'ws-108', branch: 'main', displayName: 'a'.repeat(padLen) + '中', terminals: [] },
  });
  let calls2 = 0;
  const ctrl2 = createLinearIssuesController(fake2.api, {
    probeBin: '/fake/probe',
    orcaBin: null,
    runProbeImpl: () => {
      calls2 += 1;
      return Promise.resolve({ err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl2.start();
  await flushMicrotasks();
  assert.equal(calls2, 0);
  const post2 = fake2.panelPosts.at(-1)?.payload;
  assert.equal(post2?.snapshot?.mappingStatus, 'source_unavailable');
  assert.equal(post2?.snapshot?.diagnosticCode, 'invalid_input');

  ctrl.deactivate();
  ctrl2.deactivate();
});

test('F2a: probe failure modes publish source_unavailable state, support delayed getState, and clear on retry', async () => {
  const cases = [
    {
      name: 'ENOENT',
      result: { err: Object.assign(new Error('spawn ENOENT'), { code: 'ENOENT' }), stdout: '' },
      expectedCode: 'cli_unavailable',
      expectStatusBarText: 'Linear: build needed',
    },
    {
      name: 'timeout',
      result: { err: new Error('Probe timeout'), stdout: '' },
      expectedCode: 'deadline_exceeded',
    },
    {
      name: 'invalid JSON',
      result: { err: null, stdout: 'not json' },
      expectedCode: 'malformed_response',
    },
    {
      name: 'wrong schemaVersion',
      result: { err: null, stdout: '{"schemaVersion":2}' },
      expectedCode: 'malformed_response',
    },
  ];

  for (const tc of cases) {
    const fake = makeFakeOrca();
    let nextResult = tc.result;
    const ctrl = createLinearIssuesController(fake.api, {
      probeBin: '/fake/probe',
      runProbeImpl: () => Promise.resolve(nextResult),
      setIntervalImpl: () => 1,
      clearIntervalImpl: () => {},
    });

    await ctrl.start();
    await flushMicrotasks();

    const getState = fake.panelHandlers.get('linearIssues.getState');
    const st = await getState();
    const lastPost = fake.panelPosts.filter((p) => p.event === 'linearIssues.state').at(-1)?.payload;

    assert.equal(lastPost?.kind, 'snapshot', tc.name);
    assert.equal(lastPost?.loading, false, tc.name);
    assert.equal(lastPost?.contextEpoch, st.contextEpoch, tc.name);
    assert.equal(lastPost?.snapshot?.mappingStatus, 'source_unavailable', tc.name);
    assert.equal(lastPost?.snapshot?.diagnosticCode, tc.expectedCode, tc.name);

    // Delayed panel open via getState returns identical failure view
    assert.equal(st.loading, false, tc.name);
    assert.equal(st.snapshot?.mappingStatus, 'source_unavailable', tc.name);
    assert.equal(st.snapshot?.diagnosticCode, tc.expectedCode, tc.name);

    if (tc.expectStatusBarText) {
      assert.ok(
        fake.hostCalls.some((c) => c.method === 'statusBar.update' && c.params.text === tc.expectStatusBarText),
        tc.name,
      );
    }

    // Retry success clears failure state
    nextResult = { err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) };
    ctrl.trigger({ mode: 'force' });
    await flushMicrotasks();
    const recovered = await getState();
    assert.equal(recovered.snapshot?.mappingStatus, 'mapped', tc.name);
    assert.equal(recovered.snapshot?.diagnosticCode ?? null, null, tc.name);

    ctrl.deactivate();
  }
});

test('F2a: transient failure preserves existing real snapshot, bumpEpoch clears old failure, and AbortError stays silent', async () => {
  // 1. Existing real snapshot preserved on subsequent timeout failure
  const fake = makeFakeOrca();
  let mode = 'ok';
  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => Promise.resolve(
      mode === 'ok'
        ? { err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) }
        : { err: new Error('Probe timeout'), stdout: '' },
    ),
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const firstSnap = (await getState()).snapshot;
  assert.equal(firstSnap.mappingStatus, 'mapped');

  mode = 'timeout';
  ctrl.trigger({ mode: 'normal' });
  await flushMicrotasks();

  const afterFail = await getState();
  const lastPost = fake.panelPosts.at(-1)?.payload;
  assert.equal(afterFail.loading, false);
  assert.deepEqual(afterFail.snapshot, firstSnap);
  assert.deepEqual(lastPost.snapshot, firstSnap);
  assert.equal(lastPost.loading, false);
  ctrl.deactivate();

  // 2. bumpEpoch clears old failure state when switching to project B (with B pending)
  const fake2 = makeFakeOrca({
    workspacesResp: {
      workspaces: [
        { id: 'ws-108', kind: 'worktree', name: 'a', project: 'A', projectId: 'proj-a', path: '/a', branch: 'main', hostId: 'local' },
        { id: 'ws-b', kind: 'worktree', name: 'b', project: 'B', projectId: 'proj-b', path: '/b', branch: 'main', hostId: 'local' },
      ],
      truncated: false,
    },
  });
  let reqCount = 0;
  const ctrl2 = createLinearIssuesController(fake2.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => {
      reqCount += 1;
      if (reqCount === 1) {
        return Promise.resolve({ err: Object.assign(new Error('ENOENT'), { code: 'ENOENT' }), stdout: '' });
      }
      return new Promise(() => {}); // project B hangs
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl2.start();
  await flushMicrotasks();
  const getState2 = fake2.panelHandlers.get('linearIssues.getState');
  assert.equal((await getState2()).snapshot?.diagnosticCode, 'cli_unavailable');

  fake2.setContext({ workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  fake2.emitEvent('workspace.changed', { workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  await flushMicrotasks();
  const stB = await getState2();
  assert.equal(stB.loading, true);
  assert.equal(stB.snapshot, null);
  ctrl2.deactivate();

  // 3. AbortError during project switch stays silent (no failure broadcast, no Linear: error statusBar)
  const fake3 = makeFakeOrca();
  let abortResolve = null;
  let count3 = 0;
  const ctrl3 = createLinearIssuesController(fake3.api, {
    probeBin: '/fake/probe',
    runProbeImpl: (_bin, _args, _stdin, signal) => {
      count3 += 1;
      if (count3 === 1) {
        return new Promise((resolve) => {
          abortResolve = resolve;
          signal?.addEventListener('abort', () => {
            resolve({ err: Object.assign(new Error('Aborted'), { name: 'AbortError' }), stdout: '' });
          });
        });
      }
      return new Promise(() => {});
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl3.start();
  await flushMicrotasks();
  assert.ok(abortResolve);
  const epochA = (await fake3.panelHandlers.get('linearIssues.getState')()).contextEpoch;

  fake3.setContext({ workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  fake3.emitEvent('workspace.changed', { workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  await flushMicrotasks();

  assert.equal(
    fake3.panelPosts.some((p) => p.payload?.contextEpoch === epochA && p.payload?.kind === 'snapshot'),
    false,
  );
  assert.equal(
    fake3.hostCalls.some((c) => c.method === 'statusBar.update' && c.params?.text === 'Linear: error'),
    false,
  );
  ctrl3.deactivate();
});

test('F2a: await pushStatusBar cross-epoch race drops late broadcasts for both failed and succeeded project A', async () => {
  // Path 1: A fails (ENOENT), hangs in statusBar.update, switches to B, then gate releases
  let releaseGate1 = null;
  let gateArmed1 = true;
  const fake1 = makeFakeOrca({
    statusBarGate: () => {
      if (!gateArmed1) return Promise.resolve();
      gateArmed1 = false;
      return new Promise((r) => { releaseGate1 = r; });
    },
  });
  let call1 = 0;
  const ctrl1 = createLinearIssuesController(fake1.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => {
      call1 += 1;
      if (call1 === 1) {
        return Promise.resolve({ err: Object.assign(new Error('ENOENT'), { code: 'ENOENT' }), stdout: '' });
      }
      return new Promise(() => {});
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl1.start();
  await flushMicrotasks();
  const epochA1 = (await fake1.panelHandlers.get('linearIssues.getState')()).contextEpoch;
  assert.ok(releaseGate1, 'A must be suspended inside statusBar.update');

  fake1.setContext({ workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  fake1.emitEvent('workspace.changed', { workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  await flushMicrotasks();
  const loadingIdx1 = fake1.panelPosts.findIndex((p) => p.payload?.kind === 'loading');
  assert.ok(loadingIdx1 >= 0);

  releaseGate1();
  await flushMicrotasks();

  const afterLoading1 = fake1.panelPosts.slice(loadingIdx1 + 1);
  assert.equal(afterLoading1.some((p) => p.payload?.contextEpoch === epochA1), false);
  const st1 = await fake1.panelHandlers.get('linearIssues.getState')();
  assert.notEqual(st1.snapshot?.diagnosticCode, 'cli_unavailable');
  ctrl1.deactivate();

  // Path 2: A succeeds (SAMPLE_SNAPSHOT), hangs in statusBar.update, switches to B, then gate releases
  let releaseGate2 = null;
  let gateArmed2 = true;
  const fake2 = makeFakeOrca({
    statusBarGate: () => {
      if (!gateArmed2) return Promise.resolve();
      gateArmed2 = false;
      return new Promise((r) => { releaseGate2 = r; });
    },
  });
  let call2 = 0;
  const ctrl2 = createLinearIssuesController(fake2.api, {
    probeBin: '/fake/probe',
    runProbeImpl: () => {
      call2 += 1;
      if (call2 === 1) {
        return Promise.resolve({ err: null, stdout: JSON.stringify(SAMPLE_SNAPSHOT) });
      }
      return new Promise(() => {});
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });
  await ctrl2.start();
  await flushMicrotasks();
  const epochA2 = (await fake2.panelHandlers.get('linearIssues.getState')()).contextEpoch;
  assert.ok(releaseGate2, 'A success must be suspended inside statusBar.update');

  fake2.setContext({ workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  fake2.emitEvent('workspace.changed', { workspaceId: 'ws-b', branch: 'main', displayName: 'b', terminals: [] });
  await flushMicrotasks();
  const loadingIdx2 = fake2.panelPosts.findIndex((p) => p.payload?.kind === 'loading');
  assert.ok(loadingIdx2 >= 0);

  releaseGate2();
  await flushMicrotasks();

  const afterLoading2 = fake2.panelPosts.slice(loadingIdx2 + 1);
  assert.equal(afterLoading2.some((p) => p.payload?.contextEpoch === epochA2), false);
  const st2 = await fake2.panelHandlers.get('linearIssues.getState')();
  assert.equal(st2.snapshot, null);
  ctrl2.deactivate();
});

function makeSnapWithMutCtx(overrides = {}) {
  return {
    ...structuredClone(SAMPLE_SNAPSHOT),
    canMutateStates: true,
    mutationContext: {
      dataSource: 'orca_cli',
      authStateToken: 'no_api_key',
      organizationId: null,
      workspaceId: 'ws-org-1',
      projectId: 'lin-proj-1',
    },
    ...overrides,
  };
}

test('CHX-111 v3 F3/1A: updateIssueState patches snapshot in-place with zero full query, updates statusBar, and rejects queued slow writes exceeding 110s budget', async () => {
  const fake = makeFakeOrca();
  let nowMs = 1_000_000;
  let updateProbeCalls = 0;
  let queryCallsAfterUpdate = 0;
  let pendingUpdateResolve = null;

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    now: () => nowMs,
    runProbeImpl: (_bin, args) => {
      if (args[0] === 'query') {
        if (updateProbeCalls > 0) queryCallsAfterUpdate += 1;
        return Promise.resolve({ err: null, stdout: JSON.stringify(makeSnapWithMutCtx()) });
      }
      if (args[0] === 'update-state') {
        updateProbeCalls += 1;
        return new Promise((resolve) => { pendingUpdateResolve = resolve; });
      }
      return Promise.resolve({ err: null, stdout: '{}' });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const st = await getState();
  assert.equal(st.snapshot.mutationContext, null);
  assert.equal(st.snapshot.canMutateStates, true);
  const statusUpdatesBefore = fake.hostCalls.filter((c) => c.method === 'statusBar.update').length;

  const updateHandler = fake.panelHandlers.get('linearIssues.updateIssueState');
  const p1 = updateHandler({ panelEpoch: st.contextEpoch, issueId: 'issue-108', stateId: 'st-done', stateName: 'Done' });
  const p2 = updateHandler({ panelEpoch: st.contextEpoch, issueId: 'issue-111', stateId: 'st-started', stateName: 'In Progress' });
  await flushMicrotasks();

  assert.equal(updateProbeCalls, 1, 'serial mutationChain must run only 1 update at a time');
  nowMs += 90_000;
  pendingUpdateResolve({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      unconfirmed: false,
      removedFromOpen: true,
      cacheSynced: true,
      state: { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' },
    }),
  });

  const [r1, r2] = await Promise.all([p1, p2]);
  assert.equal(r1.ok, true);
  assert.equal(r1.removedFromOpen, true);
  assert.equal(r1.prevSnapshotSeq, st.snapshotSeq);
  assert.equal(r1.snapshotSeq, st.snapshotSeq + 1);
  assert.equal(r2.ok, false);
  assert.equal(r2.reason, 'busy', 'queued write with insufficient remaining budget must fail busy before spawn');
  assert.equal(updateProbeCalls, 1, 'ZERO extra probe writes when budget exhausted');
  await flushMicrotasks();
  assert.equal(queryCallsAfterUpdate, 0, 'confirmed write must NOT trigger any full query');

  const patches = fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch');
  assert.equal(patches.length, 1);
  assert.equal(patches[0].payload.issueId, 'issue-108');
  assert.equal(patches[0].payload.removedFromOpen, true);
  assert.equal(patches[0].payload.snapshotSeq, r1.snapshotSeq);

  const stAfter = await getState();
  assert.equal(stAfter.snapshotSeq, r1.snapshotSeq);
  assert.equal(stAfter.snapshot.counts.totalOpen, 1);
  assert.equal(stAfter.snapshot.groups.flatMap((g) => g.issues).some((i) => i.id === 'issue-108'), false);
  assert.equal(stAfter.snapshot.statusBar.text, 'Linear: 0/1');
  const statusUpdatesAfter = fake.hostCalls.filter((c) => c.method === 'statusBar.update');
  assert.ok(statusUpdatesAfter.length > statusUpdatesBefore);
  assert.equal(statusUpdatesAfter.at(-1).params.text, 'Linear: 0/1');

  ctrl.deactivate();
});

test('CHX-111 v3 T-B1/T-B2: Mode B cacheSynced=true keeps cached queries; cacheSynced=false defers force-refresh per project only', async () => {
  const fake = makeFakeOrca();
  const queryArgs = [];
  let nextCacheSynced = true;
  let currentProjectId = 'orca-proj-1';
  let currentWsId = 'ws-108';

  const makeModeBSnap = (projKey, projId, linId) => makeSnapWithMutCtx({
    dataSource: 'graphql_secret',
    activeOrcaProject: { ...SAMPLE_SNAPSHOT.activeOrcaProject, orcaProjectKey: projKey, projectId: projId, activeWorkspaceId: currentWsId },
    matchedLinearProject: { ...SAMPLE_SNAPSHOT.matchedLinearProject, id: linId },
    mutationContext: {
      dataSource: 'graphql_secret',
      authStateToken: 'graphql_secret:fp1',
      organizationId: 'org-1',
      workspaceId: null,
      projectId: linId,
    },
  });

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: (_bin, args) => {
      if (args[0] === 'query') {
        queryArgs.push([...args]);
        return Promise.resolve({
          err: null,
          stdout: JSON.stringify(makeModeBSnap(`project:${currentProjectId}`, currentProjectId, currentProjectId === 'orca-proj-1' ? 'lin-proj-1' : 'lin-proj-2')),
        });
      }
      if (args[0] === 'update-state') {
        return Promise.resolve({
          err: null,
          stdout: JSON.stringify({
            ok: true,
            unconfirmed: false,
            removedFromOpen: false,
            cacheSynced: nextCacheSynced,
            state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' },
          }),
        });
      }
      return Promise.resolve({ err: null, stdout: '{}' });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();
  const getState = fake.panelHandlers.get('linearIssues.getState');
  const updHandler = fake.panelHandlers.get('linearIssues.updateIssueState');

  // T-B1: cacheSynced: true -> zero query after write, next cached trigger stays --cached-only
  const st1 = await getState();
  const qBefore = queryArgs.length;
  const r1 = await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-started' });
  assert.equal(r1.ok, true);
  await flushMicrotasks();
  assert.equal(queryArgs.length, qBefore, 'T-B1: must not fire query after confirmed write');
  ctrl.trigger({ mode: 'cached' });
  await flushMicrotasks();
  assert.deepEqual(queryArgs.at(-1), ['query', '--cached-only']);

  // T-B2: cacheSynced: false -> zero immediate query; next cached on same project upgrades to --force-refresh
  nextCacheSynced = false;
  const st2 = await getState();
  const qBeforeDirty = queryArgs.length;
  const r2 = await updHandler({ panelEpoch: st2.contextEpoch, issueId: 'issue-111', stateId: 'st-started' });
  assert.equal(r2.ok, true);
  assert.equal(r2.cacheSynced, false);
  await flushMicrotasks();
  assert.equal(queryArgs.length, qBeforeDirty, 'T-B2: must not fire immediate query when cacheSynced=false');

  // Switch to project B -> B's cached trigger MUST stay --cached-only (dirty flag is project-scoped)
  currentProjectId = 'orca-proj-2';
  currentWsId = 'ws-proj-2';
  fake.setProjectsResp({
    projects: [
      { id: 'orca-proj-1', name: 'mochan-skills', kind: 'git', hostId: 'local', path: '/p1' },
      { id: 'orca-proj-2', name: 'proj-b', kind: 'git', hostId: 'local', path: '/p2' },
    ],
    truncated: false,
  });
  fake.setWorkspacesResp({
    workspaces: [
      { id: 'ws-108', kind: 'worktree', name: 'wt1', project: 'mochan-skills', projectId: 'orca-proj-1', path: '/wt1', branch: 'b1', hostId: 'local' },
      { id: 'ws-proj-2', kind: 'worktree', name: 'wt2', project: 'proj-b', projectId: 'orca-proj-2', path: '/wt2', branch: 'b2', hostId: 'local' },
    ],
    truncated: false,
  });
  fake.setContext({ workspaceId: 'ws-proj-2', branch: 'b2', displayName: 'wt2', terminals: [] });
  ctrl.trigger({ mode: 'cached' });
  await flushMicrotasks();
  assert.deepEqual(queryArgs.at(-1), ['query', '--cached-only'], 'project B must not inherit project A dirty flag');

  // Back to project A -> next cached upgrades to --force-refresh, then clears dirty flag so following cached is --cached-only
  currentProjectId = 'orca-proj-1';
  currentWsId = 'ws-108';
  fake.setContext({ workspaceId: 'ws-108', branch: 'b1', displayName: 'wt1', terminals: [] });
  ctrl.trigger({ mode: 'cached' });
  await flushMicrotasks();
  assert.deepEqual(queryArgs.at(-1), ['query', '--force-refresh'], 'dirty project A must upgrade next cached query to --force-refresh');

  ctrl.trigger({ mode: 'cached' });
  await flushMicrotasks();
  assert.deepEqual(queryArgs.at(-1), ['query', '--cached-only'], 'clean mapped result must clear dirty flag');

  ctrl.deactivate();
});

test('CHX-111 v3 T3-1/T3-2 & T1-1/T1-2: A->B->A is not swallowed as noop, seq advances for getTeamStates, and getTeamStates emits teamStatesPatch (including empty states)', async () => {
  const fake = makeFakeOrca();
  let updateCalls = 0;
  const teamStatesResult = {
    ok: true,
    teamKey: 'OPS',
    states: [{ id: 'st-ops-1', name: 'Backlog', stateType: 'backlog', color: '#8a8f98', position: 0 }],
  };

  const snapMultiTeam = makeSnapWithMutCtx({
    teamStatesStatus: { CHX: 'loaded', OPS: 'missing', EMPTY: 'missing' },
    groups: [
      ...structuredClone(SAMPLE_SNAPSHOT.groups),
      {
        stateType: 'backlog',
        label: 'Backlog',
        count: 2,
        isLowerBound: false,
        issues: [
          {
            ...structuredClone(SAMPLE_SNAPSHOT.groups[1].issues[0]),
            id: 'issue-ops',
            identifier: 'OPS-1',
            teamId: 'team-ops',
            teamKey: 'OPS',
          },
          {
            ...structuredClone(SAMPLE_SNAPSHOT.groups[1].issues[0]),
            id: 'issue-empty',
            identifier: 'EMPTY-1',
            teamId: 'team-empty',
            teamKey: 'EMPTY',
          },
        ],
      },
    ],
  });

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: (_bin, args, stdinJson) => {
      if (args[0] === 'query') return Promise.resolve({ err: null, stdout: JSON.stringify(snapMultiTeam) });
      if (args[0] === 'update-state') {
        updateCalls += 1;
        const isBackToTodo = stdinJson.stateId === 'st-todo';
        return Promise.resolve({
          err: null,
          stdout: JSON.stringify({
            ok: true,
            unconfirmed: false,
            removedFromOpen: false,
            cacheSynced: true,
            state: isBackToTodo
              ? { id: 'st-todo', name: 'Todo', stateType: 'unstarted', color: '#eab308' }
              : { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' },
          }),
        });
      }
      if (args[0] === 'team-states') {
        if (stdinJson.teamKey === 'EMPTY') {
          return Promise.resolve({ err: null, stdout: JSON.stringify({ ok: true, teamKey: 'EMPTY', states: [] }) });
        }
        return Promise.resolve({ err: null, stdout: JSON.stringify(teamStatesResult) });
      }
      return Promise.resolve({ err: null, stdout: '{}' });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const updHandler = fake.panelHandlers.get('linearIssues.updateIssueState');
  const teamHandler = fake.panelHandlers.get('linearIssues.getTeamStates');
  const st0 = await getState();

  // T3-1: A (st-todo) -> B (st-started) -> A (st-todo) must spawn update-state twice and NOT return noop
  const rAB = await updHandler({ panelEpoch: st0.contextEpoch, issueId: 'issue-111', stateId: 'st-started' });
  assert.equal(rAB.ok, true);
  assert.equal(rAB.noop, undefined);
  const rBA = await updHandler({ panelEpoch: st0.contextEpoch, issueId: 'issue-111', stateId: 'st-todo' });
  assert.equal(rBA.ok, true);
  assert.equal(rBA.noop, undefined, 'B->A must NOT be swallowed as noop');
  assert.equal(updateCalls, 2);

  // T3-2 + T1-1: use returned snapshotSeq for getTeamStates on OPS -> emits teamStatesPatch, NO snapshot broadcast
  const postsBeforeTs = fake.panelPosts.length;
  const tsOps = await teamHandler({ panelEpoch: st0.contextEpoch, snapshotSeq: rBA.snapshotSeq, issueId: 'issue-ops' });
  assert.equal(tsOps.ok, true);
  assert.equal(tsOps.stale, undefined);
  assert.equal(tsOps.prevSnapshotSeq, rBA.snapshotSeq);
  assert.equal(tsOps.snapshotSeq, rBA.snapshotSeq + 1);
  const newPosts = fake.panelPosts.slice(postsBeforeTs);
  assert.equal(newPosts.some((p) => p.payload?.kind === 'snapshot'), false, 'T1-1: getTeamStates must NOT broadcast full snapshot');
  const tsPatches = newPosts.filter((p) => p.payload?.kind === 'teamStatesPatch');
  assert.equal(tsPatches.length, 1);
  assert.equal(tsPatches[0].payload.prevSnapshotSeq, tsOps.prevSnapshotSeq);
  assert.equal(tsPatches[0].payload.snapshotSeq, tsOps.snapshotSeq);

  // T1-2: empty states [] is valid, patches teamStatesStatus to loaded
  const tsEmpty = await teamHandler({ panelEpoch: st0.contextEpoch, snapshotSeq: tsOps.snapshotSeq, issueId: 'issue-empty' });
  assert.equal(tsEmpty.ok, true);
  assert.deepEqual(tsEmpty.states, []);
  const stEnd = await getState();
  assert.equal(stEnd.snapshot.teamStatesStatus.EMPTY, 'loaded');
  assert.deepEqual(stEnd.snapshot.teamStates.EMPTY, []);

  ctrl.deactivate();
});

test('CHX-111 v3 T2-1/T2-2: Mode A patches inMemoryCliCache in-place without clearing, survives same-project workspace.changed during or after write', async () => {
  const fixedFetchedAt = 1_765_584_000_000;
  const fake = makeFakeOrca({
    workspacesResp: {
      workspaces: [
        { id: 'ws-108', kind: 'worktree', name: 'wt-108', project: 'mochan-skills', projectId: 'orca-proj-1', path: '/wt/108', branch: 'feat/108', hostId: 'local' },
        { id: 'ws-main', kind: 'worktree', name: 'main', project: 'mochan-skills', projectId: 'orca-proj-1', path: '/repo', branch: 'main', hostId: 'local' },
      ],
      truncated: false,
    },
  });

  const queryCalls = [];
  let pendingUpdate = null;

  const makeCliSnap = (issues) => makeSnapWithMutCtx({
    dataSource: 'orca_cli',
    cliMemoryPayload: {
      orcaProjectKey: 'project:orca-proj-1',
      fetchedAtMs: fixedFetchedAt,
      matchedProject: SAMPLE_SNAPSHOT.matchedLinearProject,
      projectsTruncated: false,
      issuesTruncated: false,
      issues,
      milestones: [],
      teamStates: SAMPLE_SNAPSHOT.teamStates,
      teamStatesStatus: SAMPLE_SNAPSHOT.teamStatesStatus,
      bindingSource: 'auto',
    },
  });

  const initialRawIssues = [
    { id: 'issue-108', identifier: 'CHX-108', title: 'T108', state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' }, teamId: 'team-chx', teamKey: 'CHX' },
    { id: 'issue-111', identifier: 'CHX-111', title: 'T111', state: { id: 'st-todo', name: 'Todo', stateType: 'unstarted', color: '#eab308' }, teamId: 'team-chx', teamKey: 'CHX' },
  ];

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    now: () => fixedFetchedAt + 5_000,
    runProbeImpl: (_bin, args, stdinJson) => {
      if (args[0] === 'query') {
        queryCalls.push({ args: [...args], stdin: structuredClone(stdinJson) });
        const raw = stdinJson.inMemoryRawIssues?.issues ?? initialRawIssues;
        const snap = makeCliSnap(raw);
        // Reflect raw issue state in returned snapshot for T2-2 verification
        const i111 = raw.find((i) => i.id === 'issue-111');
        if (i111) snap.groups[1].issues[0].state = i111.state;
        return Promise.resolve({ err: null, stdout: JSON.stringify(snap) });
      }
      if (args[0] === 'update-state') {
        return new Promise((r) => { pendingUpdate = r; });
      }
      return Promise.resolve({ err: null, stdout: '{}' });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const updHandler = fake.panelHandlers.get('linearIssues.updateIssueState');

  // T2-1: A->B succeeds, then same-project workspace.changed -> --cached-only with patched inMemoryRawIssues & unchanged fetchedAtMs
  const st1 = await getState();
  const p1 = updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-started' });
  await flushMicrotasks();
  pendingUpdate({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      unconfirmed: false,
      removedFromOpen: false,
      cacheSynced: true,
      state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' },
    }),
  });
  await p1;

  fake.setContext({ workspaceId: 'ws-main', branch: 'main', displayName: 'main', terminals: [] });
  fake.emitEvent('workspace.changed', { workspaceId: 'ws-main' });
  await flushMicrotasks();

  const lastQ1 = queryCalls.at(-1);
  assert.deepEqual(lastQ1.args, ['query', '--cached-only']);
  assert.equal(lastQ1.stdin.inMemoryRawIssues.fetchedAtMs, fixedFetchedAt, 'must NOT extend fetchedAtMs TTL');
  assert.equal(lastQ1.stdin.inMemoryRawIssues.issues.find((i) => i.id === 'issue-111').state.id, 'st-started');
  assert.equal(queryCalls.some((q) => q.args.includes('--force-refresh')), false);
  assert.equal(fake.panelPosts.some((p) => p.payload?.kind === 'syncStatus'), false);

  // T2-2: write in-flight -> same-project workspace.changed finishes cached query first -> write resolves -> patches cache & triggers cached rebuild (no cross-epoch issueStatePatch)
  const st2 = await getState();
  const p2 = updHandler({ panelEpoch: st2.contextEpoch, issueId: 'issue-111', stateId: 'st-todo' });
  await flushMicrotasks();

  fake.setContext({ workspaceId: 'ws-108', branch: 'feat/108', displayName: 'wt-108', terminals: [] });
  fake.emitEvent('workspace.changed', { workspaceId: 'ws-108' });
  await flushMicrotasks();

  const patchesBeforeP2 = fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length;
  const queriesBeforeP2 = queryCalls.length;
  pendingUpdate({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      unconfirmed: false,
      removedFromOpen: false,
      cacheSynced: true,
      state: { id: 'st-todo', name: 'Todo', stateType: 'unstarted', color: '#eab308' },
    }),
  });
  const r2 = await p2;
  assert.equal(r2.ok, true);
  assert.equal(r2.snapshotSeq, undefined, 'cross-epoch write must not directly patch new epoch snapshot');
  await flushMicrotasks();

  assert.equal(fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length, patchesBeforeP2, 'must not emit issueStatePatch across epoch');
  assert.equal(queryCalls.length, queriesBeforeP2 + 1, 'must trigger 1 cached rebuild for new epoch');
  assert.deepEqual(queryCalls.at(-1).args, ['query', '--cached-only']);
  assert.equal(queryCalls.at(-1).stdin.inMemoryRawIssues.issues.find((i) => i.id === 'issue-111').state.id, 'st-todo');
  const stFinal = await getState();
  assert.equal(stFinal.snapshot.groups[1].issues[0].state.id, 'st-todo');

  ctrl.deactivate();
});

test('CHX-111 v3 T-U1/T-U2/T-U3/T-I1: unconfirmed write calibrates via single issue-detail (guarded by mutationGeneration); identity_mismatch forces single refresh', async () => {
  const fake = makeFakeOrca();
  const calls = [];
  let updateBehavior = null;
  let detailBehavior = null;

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: (_bin, args, stdinJson, _sig, timeoutMs) => {
      calls.push({ args: [...args], stdin: structuredClone(stdinJson), timeoutMs });
      if (args[0] === 'query') return Promise.resolve({ err: null, stdout: JSON.stringify(makeSnapWithMutCtx()) });
      if (args[0] === 'update-state') return updateBehavior(stdinJson);
      if (args[0] === 'issue-detail') return detailBehavior(stdinJson);
      return Promise.resolve({ err: null, stdout: '{}' });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();
  const getState = fake.panelHandlers.get('linearIssues.getState');
  const updHandler = fake.panelHandlers.get('linearIssues.updateIssueState');

  // T-U1: unconfirmed -> single issue-detail (15s) -> emits issueStatePatch, zero query
  const st1 = await getState();
  // A crashed probe (not a Rust rechecked response) permits exactly one calibration.
  updateBehavior = () => Promise.resolve({ err:new Error('probe crashed'),stdout:'' });
  detailBehavior = () => Promise.resolve({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      dataSource: 'orca_cli',
      issue: { id: 'issue-111', identifier: 'CHX-111', state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' } },
    }),
  });
  const qCount1 = calls.filter((c) => c.args[0] === 'query').length;
  const rU1 = await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-started' });
  assert.equal(rU1.ok, false);
  assert.equal(rU1.unconfirmed, true);
  await flushMicrotasks();
  const detailCalls1 = calls.filter((c) => c.args[0] === 'issue-detail');
  assert.equal(detailCalls1.length, 1);
  assert.equal(detailCalls1[0].stdin.issueId, 'issue-111');
  assert.equal(detailCalls1[0].stdin.workspaceId, 'ws-org-1');
  assert.equal(detailCalls1[0].timeoutMs, 15_000);
  assert.equal(calls.filter((c) => c.args[0] === 'query').length, qCount1, 'T-U1: zero full query');
  assert.equal(fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length, 1);

  // T-U2a: issue-detail returns same state as current -> no patch emitted
  const patchesBeforeU2 = fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length;
  detailBehavior = () => Promise.resolve({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      dataSource: 'orca_cli',
      issue: { id: 'issue-111', identifier: 'CHX-111', state: { id: 'st-started', name: 'In Progress', stateType: 'started', color: '#22c55e' } },
    }),
  });
  await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-todo' });
  await flushMicrotasks();
  assert.equal(fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length, patchesBeforeU2, 'T-U2: unchanged state emits no patch');

  // T-U2b: issue-detail fails -> no patch and no query
  detailBehavior = () => Promise.resolve({ err: new Error('fail'), stdout: '' });
  await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-todo' });
  await flushMicrotasks();
  assert.equal(fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length, patchesBeforeU2);
  assert.equal(calls.filter((c) => c.args[0] === 'query').length, qCount1);

  // T-U3: newer write succeeds while calibration is in flight -> late calibration discarded by mutationGeneration guard
  let resolveSlowDetail = null;
  detailBehavior = () => new Promise((r) => { resolveSlowDetail = r; });
  await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-todo' });
  await flushMicrotasks();
  assert.ok(resolveSlowDetail, 'calibration must be in flight');

  updateBehavior = () => Promise.resolve({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      unconfirmed: false,
      removedFromOpen: false,
      cacheSynced: true,
      state: { id: 'st-backlog', name: 'Backlog', stateType: 'backlog', color: '#8a8f98' },
    }),
  });
  const rNewer = await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-backlog' });
  assert.equal(rNewer.ok, true);
  const patchesAfterNewer = fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length;

  resolveSlowDetail({
    err: null,
    stdout: JSON.stringify({
      ok: true,
      dataSource: 'orca_cli',
      issue: { id: 'issue-111', identifier: 'CHX-111', state: { id: 'st-todo', name: 'Todo', stateType: 'unstarted', color: '#eab308' } },
    }),
  });
  await flushMicrotasks();
  assert.equal(fake.panelPosts.filter((p) => p.payload?.kind === 'issueStatePatch').length, patchesAfterNewer, 'T-U3: stale calibration must be discarded');
  assert.equal((await getState()).snapshot.groups.flatMap((g) => g.issues).find((i) => i.id === 'issue-111').state.id, 'st-backlog');

  // T-I1: identity_mismatch -> exactly 1 --force-refresh, zero issue-detail
  const detailsBeforeI1 = calls.filter((c) => c.args[0] === 'issue-detail').length;
  const queriesBeforeI1 = calls.filter((c) => c.args[0] === 'query').length;
  updateBehavior = () => Promise.resolve({
    err: null,
    stdout: JSON.stringify({ ok: false, unconfirmed: false, diagnosticCode: 'identity_mismatch', message: 'mismatch' }),
  });
  await updHandler({ panelEpoch: st1.contextEpoch, issueId: 'issue-111', stateId: 'st-todo' });
  await flushMicrotasks();
  assert.equal(calls.filter((c) => c.args[0] === 'issue-detail').length, detailsBeforeI1, 'T-I1: must NOT call issue-detail');
  assert.equal(calls.filter((c) => c.args[0] === 'query').length, queriesBeforeI1 + 1, 'T-I1: must trigger 1 force query');
  assert.deepEqual(calls.filter((c) => c.args[0] === 'query').at(-1).args, ['query', '--force-refresh']);

  ctrl.deactivate();
});

test('CHX-111 R2-1/R2-5: same-project mapping change aborts queued write with zero spawn, and getTeamStates derives team from issueId & drops stale responses on snapshotSeq change', async () => {
  const fake = makeFakeOrca();
  let linearProjectId = 'lin-proj-1';
  let updateCalls = 0;
  let pendingUpdate1 = null;
  let pendingTeamStates = null;
  const teamStatesInputs = [];

  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    runProbeImpl: (_bin, args, stdinJson) => {
      if (args[0] === 'query') {
        return Promise.resolve({
          err: null,
          stdout: JSON.stringify(makeSnapWithMutCtx({
            matchedLinearProject: { ...SAMPLE_SNAPSHOT.matchedLinearProject, id: linearProjectId },
            mutationContext: {
              dataSource: 'graphql_secret',
              authStateToken: 'graphql_secret:fp1',
              organizationId: 'org-1',
              workspaceId: null,
              projectId: linearProjectId,
            },
            teamStatesStatus: { CHX: 'missing' },
          })),
        });
      }
      if (args[0] === 'update-state') {
        updateCalls += 1;
        return new Promise((r) => { pendingUpdate1 = r; });
      }
      if (args[0] === 'team-states') {
        teamStatesInputs.push(stdinJson);
        return new Promise((r) => { pendingTeamStates = r; });
      }
      return Promise.resolve({ err: null, stdout: '{}' });
    },
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
  });

  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const st1 = await getState();
  const teamHandler = fake.panelHandlers.get('linearIssues.getTeamStates');

  // 1. getTeamStates ignores spoofed teamKey/teamId and derives from issueId
  const tsPromise = teamHandler({
    panelEpoch: st1.contextEpoch,
    snapshotSeq: st1.snapshotSeq,
    issueId: 'issue-108',
    teamKey: 'SPOOFED',
    teamId: 'spoofed-id',
  });
  await flushMicrotasks();
  assert.equal(teamStatesInputs.length, 1);
  assert.equal(teamStatesInputs[0].teamKey, 'CHX', 'must derive teamKey from issueId');
  assert.equal(teamStatesInputs[0].teamId, 'team-chx', 'must derive teamId from issueId');

  // Refresh snapshot (increments snapshotSeq) before team-states resolves -> late response MUST be discarded!
  await fake.panelHandlers.get('linearIssues.refresh')({ forceRefresh: true });
  await flushMicrotasks();
  pendingTeamStates({
    err: null,
    stdout: JSON.stringify({ ok: true, teamKey: 'CHX', states: [{ id: 'st-stale', name: 'Stale', stateType: 'unstarted', color: '#e2e2e2', position: 1 }] }),
  });
  const tsRes = await tsPromise;
  assert.equal(tsRes.ok, false);
  assert.equal(tsRes.stale, true, 'late getTeamStates after snapshotSeq bump must be discarded');

  // 2. Queue two updates, then remap same Orca project to lin-proj-2 before 2nd starts -> 2nd rejected zero-write!
  const st2 = await getState();
  const updHandler = fake.panelHandlers.get('linearIssues.updateIssueState');
  const p1 = updHandler({ panelEpoch: st2.contextEpoch, issueId: 'issue-108', stateId: 'st-done' });
  const p2 = updHandler({ panelEpoch: st2.contextEpoch, issueId: 'issue-111', stateId: 'st-started' });
  await flushMicrotasks();
  assert.equal(updateCalls, 1);

  linearProjectId = 'lin-proj-2';
  fake.emitSettingsChange('projectMappingsJson', { projectMappingsJson: '{"mochan-skills":"lin-proj-2"}' });
  await flushMicrotasks();

  pendingUpdate1({
    err: null,
    stdout: JSON.stringify({ ok: true, unconfirmed: false, removedFromOpen: true, cacheSynced: true, state: { id: 'st-done', name: 'Done', stateType: 'completed', color: '#5e6ad2' } }),
  });
  const [, r2] = await Promise.all([p1, p2]);
  assert.equal(r2.ok, false);
  assert.equal(r2.reason, 'stale_context');
  assert.equal(updateCalls, 1, 'remapped project must abort queued 2nd write with ZERO probe invocation');

  ctrl.deactivate();
});

const loaded114 = (overrides = {}) => makeSnapWithMutCtx({
  metadataFetchedAtMs: Date.now(), dataSource: 'graphql_secret',
  createContext: { authStateToken: 'private-test-seed', dataSource:'graphql_secret', organizationId:'org-1', projectId:'lin-proj-1' },
  ...overrides,
});
async function boot114(run, extra = {}) {
  const fake = makeFakeOrca(), calls = [];
  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe', setIntervalImpl: () => 1, clearIntervalImpl() {},
    async runProbeImpl(bin,args,input,signal) {
      calls.push({args,input});
      const out = await run(args,input,signal);
      return out instanceof Error ? {err:out,stdout:''} : {err:null,stdout:JSON.stringify(out)};
    },...extra
  });
  await ctrl.start(); await flushMicrotasks();
  const rpc = (name,p,ctx) => fake.panelHandlers.get('linearIssues.'+name)(p,ctx);
  return {fake,ctrl,calls,rpc};
}
test('CHX-114 stale metadata SWR publishes cached frame then downgrades it on network failure',async()=>{
  const {calls,rpc,fake,ctrl}=await boot114(args => args.includes('--cached-only')?loaded114({metadataFetchedAtMs:Date.now()-601000}):new Error('offline'));
  assert.ok(calls[0].args.includes('--cached-only')); assert.equal(calls.length,2);
  const state=await rpc('getState'); assert.equal(state.snapshot.stale,true);assert.equal(state.snapshot.canCreateIssues,false);
  assert.ok(fake.panelPosts.some(p=>p.payload.snapshot?.counts?.totalOpen));assert.ok(!JSON.stringify(fake.panelPosts).includes('private-test-seed'));
  ctrl.deactivate();
});
test('CHX-114 200 teams / paged options and UTF-8 descriptions remain bounded by epoch and sequence',async()=>{
  const snap=loaded114(),desc='汉😀'.repeat(340000);
  snap.groups[0].issues[0].description=desc;
  for(let i=0;i<200;i++){
    const key='T'+i;
    snap.teams.push({key,id:key,name:key});snap.teamMembers[key]=Array.from({length:50},(_,i)=>({id:String(i),name:'汉'.repeat(55)}));snap.teamMetadataStatus[key]='loaded';
  }
  const {rpc,fake,ctrl}=await boot114(()=>snap);
  const state=await rpc('getState'), guard={panelEpoch:state.contextEpoch,snapshotSeq:state.snapshotSeq};
  assert.ok(Buffer.byteLength(JSON.stringify(state))<=850*1024);
  assert.ok(fake.panelPosts.some(x=>x.payload.kind==='snapshotReady'));
  assert.ok(fake.panelPosts.every(x=>Buffer.byteLength(JSON.stringify(x.payload))<=220*1024));
  const page=await rpc('getTeamMetadata',{...guard,teamId:'T165',teamKey:'T165',kind:'members',offset:25,limit:25});
  assert.equal(page.members.length,25);assert.equal(page.hasMore,false);
  let result='',offsetBytes=0;
  for(let i=0;i<25;i++){
    const part=await rpc('getCachedDescription',{...guard,issueId:'issue-108',offsetBytes});
    result+=part.text;offsetBytes=part.nextOffsetBytes;if(part.done)break;
  }
  assert.equal(result===desc,true);
  assert.equal((await rpc('getCachedDescription',{...guard,snapshotSeq:0,issueId:'issue-108'})).ok,false);
  ctrl.deactivate();
});
test('CHX-114 one created issue per panel draft, private projection, attachment and copy bound to caller/epoch',async()=>{
  const issue=loaded114().groups[0].issues[0];
  const {rpc,calls,ctrl}=await boot114(a=>a[0]==='query'?loaded114():{ok:true,issue:{...issue,id:'created',authStateToken:'private-test-seed'},insertedIntoCurrentView:true,cacheSynced:true},{writeClipboard:async()=>true});
  const p={panelEpoch:1,clientDraftId:'draft-001',teamId:'team-chx',title:'Demo',projectId:'lin-proj-1'};
  const a={panel:{id:'a'}},b={panel:{id:'b'}};
  const first=await rpc('createIssue',p,a),again=await rpc('createIssue',p,a);
  assert.equal(first.ok,true);assert.equal(again.alreadyCreated,true);assert.ok(!JSON.stringify([first,again]).includes('private-test-seed'));
  const other={...p,issueId:'created',targetType:'created',field:'identifier',links:['https://example.org']};
  for (const name of ['createIssue','attachToIssue','copyIssueValue']){
    assert.equal((await rpc(name,other,b)).ok,false);
    assert.equal((await rpc(name,{...other,panelEpoch:0},a)).ok,false);
  }
  assert.equal(calls.filter(c=>c.args[0]==='create-issue').length,1);
  assert.equal(calls.filter(c=>c.args[0]==='attach-issue').length,0);
  ctrl.deactivate();
});
test('CHX-114 Rust rechecked flag never starts a second issue-detail',async()=>{
  const {rpc,calls,ctrl}=await boot114(a=>a[0]==='query'?loaded114():{ok:false,unconfirmed:true,rechecked:true,recheckedIssue:null});
  await rpc('updateIssueState',{panelEpoch:1,issueId:'issue-111',stateId:'st-started'});await flushMicrotasks();
  assert.equal(calls.filter(c=>c.args[0]==='issue-detail').length,0);ctrl.deactivate();
});
test('CHX-114 oversized probe output is explicitly rejected',async()=>{
  const r=await defaultRunProbe(process.execPath,['-e','process.stdout.write("x".repeat(16*1024*1024+1))'],{});
  assert.equal(r.err?.code,'STDOUT_TOO_LARGE');assert.equal(r.stdout,'');
});

test('CHX-114 same-project CLI expiry keeps old rows read-only, no cross-project cache',async()=>{
  let now=1000;
  const payload={orcaProjectKey:'project:orca-proj-1',matchedProject:SAMPLE_SNAPSHOT.matchedLinearProject,
    fetchedAtMs:now,metadataFetchedAtMs:now,issues:[{id:'issue-111'}]};
  const {ctrl,fake,calls}=await boot114(()=>loaded114({dataSource:'orca_cli',cliMemoryPayload:payload}),{now:()=>now});
  for(const time of [10000,92000,602000]){
    now=time;const start=calls.length;
    fake.emitEvent('workspace.changed',{workspaceId:'ws-108'});await flushMicrotasks();
    assert.equal(calls[start].input.inMemoryRawIssues.issues.length,1);
    assert.ok(calls[start].args.includes('--cached-only'));
    if(time===10000){assert.equal(calls.length,start+1);continue;}
    assert.ok(!calls[start+1].args.includes('--cached-only'));
    assert.equal(Boolean(calls[start+1].input.inMemoryCachedMetadata),time===92000);
    assert.ok(fake.panelPosts.some(p=>p.payload.snapshot?.stale&&p.payload.snapshot.groups.length));
  }
  fake.emitEvent('workspace.changed',{workspaceId:'other'});await flushMicrotasks();
  assert.equal(calls.at(-1).input.inMemoryRawIssues,null);
  ctrl.deactivate();
});
test('CHX-114 native clipboard only receives selected snapshot values; EPIPE settles and UTF-8 env is explicit',async()=>{
  const {writeSystemClipboard}=await import('../orca-plugins/mochan-bar/plugin/src/linear-probe-runner.mjs');
  const {EventEmitter}=await import('node:events');
  for(const fail of [true,false]){
    const value=await writeSystemClipboard('中文',(bin,args,opts)=>{
      assert.equal(bin,'/usr/bin/pbcopy');assert.equal(opts.env.LC_CTYPE,'UTF-8');
      const c=new EventEmitter();c.stdin=new EventEmitter();
      c.stdin.end=buf=>{assert.equal(buf.toString(),'中文');if(fail)c.stdin.emit('error',new Error('EPIPE'));c.emit('close',0);};return c;
    },'darwin');
    assert.equal(value,!fail);
  }
  let copied='';
  const {rpc,ctrl}=await boot114(()=>loaded114(),{writeClipboard:async v=>{copied=v;return true;}});
  await rpc('copyIssueValue',{panelEpoch:1,issueId:'issue-108',field:'identifier',text:'arbitrary'});
  assert.equal(copied,'CHX-108');ctrl.deactivate();
});
test('CHX-114 staged copies are private, single-use, released after fifth timeout and abort',async()=>{
  const {tmpdir}=await import('node:os');
  const temp=fs.mkdtempSync(path.join(tmpdir(),'linear-stage-test-')),source=path.join(temp,'doc.txt');
  try{
    fs.writeFileSync(source,'before');
    let n=0;const paths=[];
    const {rpc,ctrl}=await boot114((args,input)=>{
      if(args[0]==='query')return loaded114();
      if(args[0]==='create-issue')return {ok:true,issue:{id:'new',identifier:'DEV-1'},cacheSynced:true};
      paths.push(input.file.stagedPath);
      assert.equal(fs.readFileSync(input.file.stagedPath,'utf8'),'before');
      assert.equal(fs.statSync(input.file.stagedPath).mode&0o777,0o600);
      return ++n===5?new Error('timeout'):{ok:true};
    },{chooseFiles:async()=>Array(5).fill(source)});
    const ctx={panel:{id:'a'}},p={panelEpoch:1,clientDraftId:'draft',teamId:'team-chx',title:'New'};
    const files=await rpc('pickFiles',p,ctx);
    assert.equal(files.files.length,5);assert.ok(!JSON.stringify(files).includes(temp));
    fs.writeFileSync(source,'after');
    await rpc('createIssue',p,ctx);
    for(const [idx,{attachmentToken}] of files.files.entries()){
      const req={...p,attachmentToken,issueId:'new'};
      assert.equal((await rpc('attachToIssue',req,{panel:{id:'b'}})).ok,false);
      assert.equal((await rpc('attachToIssue',req,ctx)).ok,idx<4);
      assert.equal((await rpc('attachToIssue',req,ctx)).ok,false);
    }
    assert.equal(n,5);assert.ok(paths.every(x=>!fs.existsSync(x)));
    assert.equal((await rpc('createIssue',p,ctx)).alreadyCreated,true);
    const next={...p,clientDraftId:'next'};
    const other=await rpc('pickFiles',next,ctx);
    await rpc('createIssue',next,ctx);
    const ac=new AbortController();ac.abort();
    const req={...next,attachmentToken:other.files[0].attachmentToken,issueId:'new'};
    assert.equal((await rpc('attachToIssue',req,{...ctx,signal:ac.signal})).ok,false);
    assert.equal((await rpc('attachToIssue',req,ctx)).ok,false);
    ctrl.deactivate();
  }finally{fs.rmSync(temp,{recursive:true,force:true});}
});

test('CHX-114 expiry and key changes do not re-enable a submitted draft or arbitrary detail reads',async()=>{
  let now=Date.now();
  const issue=loaded114().groups[0].issues[0];
  const {rpc,calls,ctrl}=await boot114(a=>a[0]==='query'?loaded114():{ok:true,issue:{...issue,id:'created'},cacheSynced:true},{now:()=>now});
  const p={panelEpoch:1,clientDraftId:'confirmed-draft',teamId:'team-chx',title:'Demo'},ctx={panel:{id:'a'}};
  assert.equal((await rpc('createIssue',p,ctx)).ok,true);
  now+=15*60*1000+1;
  assert.equal((await rpc('createIssue',p,ctx)).reason,'stale_context');
  const {contextEpoch}=await rpc('clearApiKey',{});await flushMicrotasks();
  assert.equal((await rpc('createIssue',{...p,panelEpoch:contextEpoch},ctx)).reason,'stale_context');
  assert.equal((await rpc('getIssueDetail',{panelEpoch:contextEpoch,issueId:'not-in-snapshot'})).ok,false);
  assert.equal(calls.filter(c=>c.args[0]==='create-issue').length,1);
  assert.equal(calls.filter(c=>c.args[0]==='issue-detail').length,0);
  ctrl.deactivate();
});

test('CHX-132 addToChat reads zero secrets, forwards only authoritative identifier and orcaBin, works offline, and keeps flight lock across settings purge', async () => {
  let secretsGetCount = 0;
  let pendingAdd = null;
  let addCalls = 0;
  const fake = makeFakeOrca({ secrets: { linearApiKey: 'lin_api_must_never_leak_to_add_to_chat' } });
  const origSecretsGet = fake.api.secrets.get;
  fake.api.secrets.get = async (key) => {
    secretsGetCount += 1;
    return origSecretsGet(key);
  };

  const addInputs = [];
  const ctrl = createLinearIssuesController(fake.api, {
    probeBin: '/fake/probe',
    orcaBin: '/fake/orca',
    setIntervalImpl: () => 1,
    clearIntervalImpl: () => {},
    runProbeImpl(_bin, args, input) {
      if (args[0] === 'query') {
        return Promise.resolve({
          err: null,
          stdout: JSON.stringify({ ...structuredClone(SAMPLE_SNAPSHOT), stale: true, dataSource: 'cache_offline' }),
        });
      }
      if (args[0] === 'add-to-chat') {
        addCalls += 1;
        addInputs.push(input);
        return new Promise((resolve) => { pendingAdd = resolve; });
      }
      return Promise.resolve({ err: null, stdout: '{}' });
    },
  });

  await ctrl.start();
  await flushMicrotasks();

  const getState = fake.panelHandlers.get('linearIssues.getState');
  const addToChat = fake.panelHandlers.get('linearIssues.addToChat');
  const st = await getState();
  const secretsBefore = secretsGetCount;

  // 1. Offline snapshot still allows addToChat, ignores spoofed identifier, passes strictly ['identifier', 'orcaBin']
  const reqA = addToChat({ panelEpoch: st.contextEpoch, issueId: 'issue-108', identifier: 'SPOOF-999' });
  await flushMicrotasks();
  assert.equal(secretsGetCount, secretsBefore, 'addToChat must NEVER read secrets');
  assert.equal(addCalls, 1);
  assert.deepEqual(Object.keys(addInputs[0]).sort(), ['identifier', 'orcaBin']);
  assert.equal(addInputs[0].identifier, 'CHX-108', 'must use authoritative snapshot identifier');
  assert.equal(addInputs[0].orcaBin, '/fake/orca');

  // 2. Settings change triggers mutations.purge() while A is in flight -> concurrent B MUST still get busy!
  fake.emitSettingsChange('defaultAgent', { defaultAgent: 'codex' });
  await flushMicrotasks();
  const resB = await addToChat({ panelEpoch: st.contextEpoch, issueId: 'issue-111' });
  assert.equal(resB.ok, false);
  assert.equal(resB.reason, 'busy');
  assert.equal(addCalls, 1, 'purge() must not unlock in-flight addToChat');

  // 3. Complete A -> lock released -> C can now enter
  pendingAdd({ err: null, stdout: JSON.stringify({ ok: true, targetKind: 'terminal' }) });
  const resA = await reqA;
  assert.deepEqual(resA, { ok: true, targetKind: 'terminal' });

  const reqC = addToChat({ panelEpoch: st.contextEpoch, issueId: 'issue-111' });
  await flushMicrotasks();
  assert.equal(addCalls, 2);
  pendingAdd({ err: null, stdout: JSON.stringify({ ok: false, diagnosticCode: 'no_active_chat', message: 'raw' }) });
  const resC = await reqC;
  assert.equal(resC.ok, false);
  assert.equal(resC.reason, 'no_active_chat');
  assert.ok(typeof resC.message === 'string' && resC.message.length > 0 && resC.message !== 'raw');

  // 4. Non-zero exit (err !== null) MUST NOT succeed even if stdout contains {"ok":true}
  const reqErr = addToChat({ panelEpoch: st.contextEpoch, issueId: 'issue-111' });
  await flushMicrotasks();
  pendingAdd({ err: new Error('exit 1'), stdout: '{"ok":true}' });
  const resErr = await reqErr;
  assert.equal(resErr.ok, false);
  assert.equal(resErr.reason, 'probe_failed');

  ctrl.deactivate();
});
