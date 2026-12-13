import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {spawn} from 'node:child_process';
import {fileURLToPath} from 'node:url';

export function approvedOrigin(raw) {
  try {
    const url = new URL(raw);
    if (url.protocol !== 'https:' || url.username || url.password || url.search || url.hash ||
        !url.hostname.includes('.') || !/^[a-z0-9.-]+$/i.test(url.hostname) ||
        /^\d+(\.\d+){3}$/.test(url.hostname) || /\.(local|internal|localhost)$/i.test(url.hostname)) return null;
    return url.origin;
  } catch { return null; }
}

export function paths(settings = {}, home = os.homedir(), env = process.env) {
  const base = path.join(home, 'Library');
  const data = path.isAbsolute(env.ORCA_USER_DATA_PATH || '') ? env.ORCA_USER_DATA_PATH : path.join(base, 'Application Support/orca');
  const contents = '/Applications/Orca.app/Contents';
  const db = typeof settings.profileDbPath === 'string' ? settings.profileDbPath.trim() : '';
  return {
    stateDir: path.join(data, 'plugins-data/update-advisor/private'),
    profilesDir: path.join(data, 'profiles'),
    profileDbPath: path.isAbsolute(db) ? db : '',
    pendingPath: path.join(base, 'Caches/orca-updater/pending/update-info.json'),
    localBuildPath: path.join(contents, 'Resources/orca-local-build.json'),
    infoPlistPath: path.join(contents, 'Info.plist'),
  };
}

export function signalFiles(p) {
  const files = [p.localBuildPath, p.infoPlistPath, p.pendingPath, path.dirname(p.pendingPath)];
  if (p.profileDbPath) return [...files, p.profileDbPath];
  files.push(path.join(p.profilesDir, 'local-default/profile-state.db'), path.join(p.profilesDir, '.profile-roster'));
  try {
    for (const ent of fs.readdirSync(p.profilesDir, {withFileTypes: true})) {
      if (ent.isDirectory()) files.push(path.join(p.profilesDir, ent.name, 'profile-state.db'));
    }
  } catch { /* profiles may not exist yet */ }
  return files;
}

// Watch parents, not replaceable DB/WAL inodes. An absent path is followed
// from its nearest existing ancestor. Rearm only in response to local events.
export function watchSignals(files, notify, {watch = fs.watch, exists = fs.existsSync, delay = 350} = {}) {
  const handles = [];
  let stopped = false, timer;
  function clear() { while (handles.length) handles.pop().close(); }
  function enqueue() {
    if (stopped) return;
    clearTimeout(timer);
    timer = setTimeout(() => { if (!stopped) { arm(); notify(); } }, delay);
    timer.unref?.();
  }
  function arm() {
    clear();
    const byDir = new Map();
    for (const file of typeof files === 'function' ? files() : files) {
      let dir = path.dirname(file), leaf = path.basename(file);
      while (!exists(dir) && path.dirname(dir) !== dir) {
        leaf = path.basename(dir);
        dir = path.dirname(dir);
      }
      const names = byDir.get(dir) || new Set();
      names.add(leaf);
      if (leaf.endsWith('.db')) names.add(leaf + '-wal');
      byDir.set(dir, names);
    }
    for (const [dir, names] of byDir) {
      try {
        const handle = watch(dir, (event, name) => {
          if (name == null || names.has(String(name)) || (event === 'rename' && path.basename(dir) === 'profiles')) enqueue();
        });
        handle.on?.('error', enqueue);
        handle.unref?.();
        handles.push(handle);
      } catch { /* optional source: other watchers still work */ }
    }
  }
  arm();
  return () => { stopped = true; clearTimeout(timer); clear(); };
}

export function probeBinary() {
  const file = 'update-advisor-probe';
  return [fileURLToPath(new URL('../../bin/' + file, import.meta.url)), path.join(os.homedir(), '.local/bin', file)]
    .find(p => { try { fs.accessSync(p, fs.constants.X_OK); return fs.statSync(p).isFile(); } catch { return false; } });
}

export function runProbe(command, input, signal) {
  const file = probeBinary();
  if (!file) return Promise.resolve({ok:false,error:'probe_missing'});
  return new Promise(resolve => {
    const env = {};
    for (const key of ['HOME','PATH','LANG','TMPDIR','XDG_CONFIG_HOME','XDG_DATA_HOME','XDG_CACHE_HOME']) {
      if (process.env[key]) env[key] = process.env[key];
    }
    const child = spawn(file, [command], {env, stdio: ['pipe','pipe','ignore'], windowsHide: true, signal, timeout: 78000, killSignal:'SIGTERM'});
    const fail = () => resolve({ok:false,error:'probe_failed'});
    let out = '';
    child.on('error',fail);
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', chunk => {
      out += chunk;
      if (out.length > 524288) { child.kill(); fail(); }
    });
    child.stdin.on('error', fail);
    child.on('close', () => { try { resolve(JSON.parse(out)); } catch { fail(); } });
    child.stdin.end(JSON.stringify(input));
  });
}
