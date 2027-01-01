/**
 * Self-healing topology directory watcher set for `workflow-worker.mjs`.
 * Tracks `(dev, ino)` per watched directory so late creation (e.g. `history/`)
 * and delete+recreate with identical path names automatically close stale handles
 * and re-attach on the new inode without losing events.
 */

import { resolveActiveProfileDir } from './workflow-probe-runner.mjs';

const ORCA_DB_FILTER = /^(orchestration\.db|profile-state\.db|orca-profile-index\.json)/;
const PROFILE_DB_FILTER = /^profile-state\.db/;

function safeStatDir(fsImpl, dirPath) {
  if (!fsImpl?.statSync) return { known: false, exists: true, dev: null, ino: null };
  try {
    const st = fsImpl.statSync(dirPath);
    if (st && typeof st.isDirectory === 'function' && !st.isDirectory()) {
      return { known: true, exists: false, dev: null, ino: null };
    }
    return {
      known: true,
      exists: true,
      dev: typeof st?.dev === 'number' ? st.dev : null,
      ino: typeof st?.ino === 'number' ? st.ino : null,
    };
  } catch {
    return { known: true, exists: false, dev: null, ino: null };
  }
}

export function createTopologyWatcherSet({
  watchPaths,
  platform,
  fsImpl,
  hasExplicitFs = false,
  watchImpl,
  onChange,
}) {
  /** @type {Map<string, { watcher: any, dev: number | null, ino: number | null }>} */
  const active = new Map();
  let currentProfileDir = null;
  let closed = false;

  function drop(targetPath) {
    const entry = active.get(targetPath);
    if (!entry) return;
    active.delete(targetPath);
    try {
      entry.watcher?.close?.();
    } catch {
      /* ignore */
    }
  }

  function syncTarget(targetPath, { recursive = false, filter = null } = {}) {
    if (closed || !targetPath) return;
    const st = hasExplicitFs ? safeStatDir(fsImpl, targetPath) : safeStatDir(fsImpl, targetPath);
    const existing = active.get(targetPath);

    if (hasExplicitFs && st.known && !st.exists) {
      if (existing) drop(targetPath);
      return;
    }

    if (existing) {
      const inodeChanged =
        st.exists &&
        existing.ino !== null &&
        st.ino !== null &&
        (existing.dev !== st.dev || existing.ino !== st.ino);
      const becamePresent = st.exists && existing.ino === null && st.ino !== null;
      if (!inodeChanged && !becamePresent) return;
      drop(targetPath);
    }

    try {
      const opts = recursive ? { persistent: false, recursive: true } : { persistent: false };
      const watcher = watchImpl(targetPath, opts, (eventType, fname) => {
        if (closed) return;
        if (eventType === 'rename') {
          const check = safeStatDir(fsImpl, targetPath);
          const cur = active.get(targetPath);
          if (
            cur &&
            cur.ino !== null &&
            (!check.exists || check.dev !== cur.dev || check.ino !== cur.ino)
          ) {
            drop(targetPath);
            if (check.exists) syncTarget(targetPath, { recursive, filter });
          }
        }
        if (filter && fname && !filter.test(String(fname))) return;
        onChange();
      });
      watcher?.unref?.();
      watcher?.on?.('error', () => drop(targetPath));
      active.set(targetPath, { watcher, dev: st.dev, ino: st.ino });
    } catch {
      /* directory not yet created or watch unavailable */
    }
  }

  function reconcile() {
    if (closed) return;
    const useRecursive = platform === 'darwin' || platform === 'win32';
    syncTarget(watchPaths.orcaDataDir, { filter: ORCA_DB_FILTER });
    syncTarget(watchPaths.relayStateDir);
    syncTarget(watchPaths.relaysDir);
    syncTarget(watchPaths.historyDir);
    syncTarget(watchPaths.stagingRoot, { recursive: useRecursive });

    const nextProfile = resolveActiveProfileDir(watchPaths.orcaDataDir, fsImpl, platform);
    if (currentProfileDir && currentProfileDir !== nextProfile) {
      drop(currentProfileDir);
    }
    currentProfileDir = nextProfile;
    if (currentProfileDir) {
      syncTarget(currentProfileDir, { filter: PROFILE_DB_FILTER });
    }
  }

  function closeAll() {
    closed = true;
    for (const key of [...active.keys()]) {
      drop(key);
    }
    currentProfileDir = null;
  }

  return { reconcile, closeAll };
}
