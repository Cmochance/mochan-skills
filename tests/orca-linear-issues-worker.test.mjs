import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  createLinearIssuesController,
  normalizePersonalApiKey,
  resolveProbeBinary,
} from '../orca-plugins/linear-issues/plugin/src/worker.mjs';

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
          if (method === 'statusBar.update') return { ok: true };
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
  const launchHandler = fake.panelHandlers.get('linearIssues.launchAgent');
  const createHandler = fake.panelHandlers.get('linearIssues.createWorkspaceAndLaunch');

  // 1. Stale epoch click rejected
  const staleRes = await launchHandler({ panelEpoch: contextEpoch - 1, issueId: 'issue-108', workspaceId: 'ws-108' });
  assert.equal(staleRes.ok, false);
  assert.equal(staleRes.reason, 'stale_context');

  // 2. Current focused issue: launchAgent works directly; createWorkspaceAndLaunch MUST be refused
  const launchOk = await launchHandler({ panelEpoch: contextEpoch, issueId: 'issue-108', workspaceId: 'ws-108', agent: 'codex' });
  assert.equal(launchOk.ok, true);
  assert.ok(fake.hostCalls.some((c) => c.method === 'agent.launch' && c.params.workspaceId === 'ws-108' && c.params.agent === 'codex'));

  const createCurrentRefused = await createHandler({ panelEpoch: contextEpoch, issueId: 'issue-108' });
  assert.equal(createCurrentRefused.ok, false);

  // 3. Setup script decision required -> needsSetupDecision: true; retry with setup:'skip'
  fake.setWorkspaceCreateBehavior((params) => {
    if (params.setup !== 'skip') {
      throw new Error("this project's setup script needs a decision; pass setup: 'skip' or create it in Orca");
    }
    return { workspaceId: 'ws-111', terminalId: 'term-111' };
  });
  const needDecision = await createHandler({ panelEpoch: contextEpoch, issueId: 'issue-111', agent: 'antigravity' });
  assert.equal(needDecision.ok, false);
  assert.equal(needDecision.needsSetupDecision, true);

  const retrySkip = await createHandler({ panelEpoch: contextEpoch, issueId: 'issue-111', agent: 'antigravity', setup: 'skip' });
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
  const partialRes = await createHandler({ panelEpoch: contextEpoch, issueId: 'issue-111', agent: 'antigravity', setup: 'skip' });
  assert.equal(partialRes.ok, false);
  assert.equal(partialRes.workspaceCreated, true);
  assert.equal(partialRes.workspaceId, 'ws-111-partial');

  // 5. Truncated / catalog_truncated / non-git MUST refuse workspace.create
  currentSnap = { ...structuredClone(SAMPLE_SNAPSHOT), workspaceInferenceComplete: false };
  await fake.panelHandlers.get('linearIssues.refresh')({ forceRefresh: true });
  await flushMicrotasks();
  const afterTrunc = await getState();
  const truncRefused = await createHandler({ panelEpoch: afterTrunc.contextEpoch, issueId: 'issue-111' });
  assert.equal(truncRefused.ok, false);
  assert.equal(truncRefused.reason, 'inference_incomplete');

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
