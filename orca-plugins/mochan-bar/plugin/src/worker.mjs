/**
 * Unified Orca Desktop trusted-worker entry for `mochan-bar`.
 * Combines Quota Bar, Linear Issues, headless Host Bridge, and Workflow Relay
 * into a single worker with isolated per-module settings projection, rollback on
 * partial activation failure, and idempotent error-isolated teardown.
 */

import { createQuotaBarController } from './quota-worker.mjs';
import { createLinearIssuesController } from './linear-worker.mjs';
import { createBridgeController } from './bridge-worker.mjs';
import { createWorkflowRelayController } from './workflow-worker.mjs';

export const QUOTA_SETTINGS_MAP = Object.freeze({
  displayMode: 'displayMode',
  refreshIntervalSec: 'refreshIntervalSec',
  showAntigravity: 'showAntigravity',
  showAntigravityModelTag: 'showAntigravityModelTag',
  showCodex: 'showCodex',
  showOpenCode: 'showOpenCode',
  showE2b: 'showE2b',
  showSession: 'showSession',
  warningRemainingPct: 'warningRemainingPct',
  dangerRemainingPct: 'dangerRemainingPct',
});

export const LINEAR_SETTINGS_MAP = Object.freeze({
  showStatusBar: 'linearShowStatusBar',
  toggleRightSidebarOnStatusClick: 'linearToggleRightSidebarOnStatusClick',
  refreshIntervalSec: 'linearRefreshIntervalSec',
  useLinearIdxKey: 'linearUseLinearIdxKey',
  defaultAgent: 'linearDefaultAgent',
  projectMappingsJson: 'linearProjectMappingsJson',
});

export const BRIDGE_SETTINGS_MAP = Object.freeze({
  enabled: 'bridgeEnabled',
  allowMutatingRpc: 'bridgeAllowMutatingRpc',
});

export const WORKFLOW_SETTINGS_MAP = Object.freeze({
  showStatusBar: 'workflowShowStatusBar',
  toggleRightSidebarOnStatusClick: 'workflowToggleRightSidebarOnStatusClick',
});

/**
 * Wrap an Orca worker API so `settings` projects only the keys belonging to one
 * sub-module. Underlying `settings.get` errors propagate verbatim so fail-closed
 * consumers (e.g. Host Bridge) keep their `readFailed: true` safety lock.
 *
 * @param {Record<string, any>} orca
 * @param {Record<string, string>} keyMap localKey -> mergedManifestKey
 */
export function createScopedOrca(orca, keyMap) {
  const entries = Object.entries(keyMap);
  const mergedToLocal = new Map(entries.map(([localKey, mergedKey]) => [mergedKey, localKey]));
  const baseSettings = orca.settings;

  const scopedSettings = {
    async get(localKey) {
      if (localKey !== undefined) {
        if (!Object.hasOwn(keyMap, localKey)) return undefined;
        return baseSettings.get(keyMap[localKey]);
      }
      const raw = await baseSettings.get();
      if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
        return {};
      }
      const projected = {};
      for (const [local, merged] of entries) {
        if (Object.hasOwn(raw, merged)) {
          projected[local] = raw[merged];
        }
      }
      return projected;
    },
    set(localKey, value) {
      if (!Object.hasOwn(keyMap, localKey)) {
        throw new Error(`Unknown scoped setting key: ${String(localKey)}`);
      }
      return baseSettings.set(keyMap[localKey], value);
    },
    onDidChange(cb) {
      return baseSettings.onDidChange((change) => {
        const mergedKey = typeof change?.key === 'string' ? change.key : null;
        const localKey = mergedKey ? mergedToLocal.get(mergedKey) : undefined;
        if (!localKey) return;
        cb({ ...change, key: localKey });
      });
    },
  };

  return {
    ...orca,
    settings: scopedSettings,
  };
}

export function createOrcaBarController(orca, deps = {}) {
  const createQuota = deps.createQuota ?? createQuotaBarController;
  const createLinear = deps.createLinear ?? createLinearIssuesController;
  const createBridge = deps.createBridge ?? createBridgeController;
  const createWorkflow = deps.createWorkflow ?? createWorkflowRelayController;

  const quota = createQuota(createScopedOrca(orca, QUOTA_SETTINGS_MAP), deps.quotaDeps);
  const linear = createLinear(createScopedOrca(orca, LINEAR_SETTINGS_MAP), deps.linearDeps);
  const bridge = createBridge(createScopedOrca(orca, BRIDGE_SETTINGS_MAP), deps.bridgeDeps);
  const workflow = createWorkflow(createScopedOrca(orca, WORKFLOW_SETTINGS_MAP), deps.workflowDeps);

  const ordered = [quota, linear, bridge, workflow];
  const started = [];
  let deactivated = false;

  async function deactivateList(list) {
    while (list.length > 0) {
      const ctrl = list.pop();
      try {
        await ctrl?.deactivate?.();
      } catch {
        // Isolate teardown failures so all remaining sub-modules still clean up.
      }
    }
  }

  async function start() {
    deactivated = false;
    for (const ctrl of ordered) {
      try {
        await ctrl.start();
        started.push(ctrl);
      } catch (err) {
        await deactivateList(started);
        throw err;
      }
    }
  }

  async function deactivate() {
    if (deactivated) return;
    deactivated = true;
    await deactivateList(started);
  }

  return {
    start,
    deactivate,
    controllers: { quota, linear, bridge, workflow },
  };
}

/** @type {ReturnType<typeof createOrcaBarController> | null} */
let activeController = null;

export default async function activate(orca) {
  if (activeController !== null) {
    await deactivate();
  }
  const ctrl = createOrcaBarController(orca);
  activeController = ctrl;
  try {
    await ctrl.start();
  } catch (err) {
    if (activeController === ctrl) activeController = null;
    throw err;
  }
}

export async function deactivate() {
  if (activeController !== null) {
    const prev = activeController;
    activeController = null;
    await prev.deactivate();
  }
}
