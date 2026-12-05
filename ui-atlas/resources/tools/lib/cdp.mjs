import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export function findChrome() {
  if (process.env.CHROME && fs.existsSync(process.env.CHROME)) return process.env.CHROME;
  const candidates = [
    '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
    '/Applications/Chromium.app/Contents/MacOS/Chromium',
    '/usr/bin/google-chrome',
    '/usr/bin/chromium',
    '/usr/bin/chromium-browser',
  ];
  const found = candidates.find((candidate) => fs.existsSync(candidate));
  if (!found) throw new Error('Chrome or Chromium not found; set CHROME=/path/to/chrome');
  return found;
}

const liveChildren = new Set();
let cleanupHooksInstalled = false;

function installCleanupHooks() {
  if (cleanupHooksInstalled) return;
  cleanupHooksInstalled = true;
  const killAll = () => {
    for (const child of liveChildren) {
      try { child.kill('SIGKILL'); } catch {}
    }
  };
  process.on('exit', killAll);
  for (const [signal, code] of [['SIGINT', 130], ['SIGTERM', 143]]) {
    process.on(signal, () => {
      killAll();
      process.exit(code);
    });
  }
}

export async function startChrome() {
  const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'mochan-ui-atlas-chrome-'));
  const child = spawn(findChrome(), [
    '--headless=new',
    '--remote-debugging-port=0',
    `--user-data-dir=${profile}`,
    '--no-first-run',
    '--hide-scrollbars',
    '--force-color-profile=srgb',
    'about:blank',
  ], { stdio: ['ignore', 'ignore', 'pipe'] });

  installCleanupHooks();
  liveChildren.add(child);

  let stderrTail = '';
  child.stderr.on('data', (chunk) => {
    stderrTail = (stderrTail + chunk.toString()).slice(-8192);
  });

  let settled = false;
  let exitInfo = null;
  child.once('exit', (code, signal) => {
    settled = true;
    exitInfo = `chrome exited early (code ${code}, signal ${signal})`;
  });
  child.once('error', (error) => {
    settled = true;
    exitInfo = `chrome failed to start: ${error.message}`;
  });

  const cleanupProfile = () => {
    try { fs.rmSync(profile, { recursive: true, force: true }); } catch {}
  };

  // Chrome picks a free port itself and writes it to DevToolsActivePort inside our own
  // user-data-dir, so the endpoint we connect to is always this exact instance.
  const portFile = path.join(profile, 'DevToolsActivePort');
  let port = null;
  for (let i = 0; i < 80 && !settled; i++) {
    try {
      const firstLine = fs.readFileSync(portFile, 'utf8').split('\n')[0];
      if (firstLine && Number(firstLine) > 0) {
        port = Number(firstLine);
        break;
      }
    } catch {}
    await sleep(150);
  }

  if (!port) {
    try { child.kill('SIGKILL'); } catch {}
    liveChildren.delete(child);
    cleanupProfile();
    const detail = exitInfo || 'endpoint did not become ready within 12s';
    const stderr = stderrTail.trim();
    throw new Error(`Chrome DevTools endpoint unavailable: ${detail}${stderr ? `\nchrome stderr:\n${stderr}` : ''}`);
  }

  let page = null;
  for (let i = 0; i < 20 && !settled; i++) {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/json`, { signal: AbortSignal.timeout(3000) });
      const targets = await response.json();
      page = Array.isArray(targets) ? targets.find((target) => target.type === 'page') : null;
      if (page) break;
    } catch {}
    await sleep(150);
  }

  if (!page) {
    try { child.kill('SIGKILL'); } catch {}
    liveChildren.delete(child);
    cleanupProfile();
    const detail = exitInfo || 'no page target appeared on the DevTools endpoint';
    const stderr = stderrTail.trim();
    throw new Error(`Chrome DevTools endpoint unavailable: ${detail}${stderr ? `\nchrome stderr:\n${stderr}` : ''}`);
  }

  let closed = false;
  return {
    child,
    port,
    profile,
    wsUrl: page.webSocketDebuggerUrl,
    async close() {
      if (closed) return;
      closed = true;
      liveChildren.delete(child);
      if (!settled) {
        try { child.kill(); } catch {}
        const exited = await new Promise((resolve) => {
          const timer = setTimeout(() => resolve(false), 2000);
          timer.unref?.();
          child.once('exit', () => {
            clearTimeout(timer);
            resolve(true);
          });
        });
        if (!exited) {
          try { child.kill('SIGKILL'); } catch {}
          await new Promise((resolve) => {
            const timer = setTimeout(resolve, 500);
            timer.unref?.();
            child.once('exit', () => {
              clearTimeout(timer);
              resolve();
            });
          });
        }
      }
      cleanupProfile();
    },
  };
}

export function waitForEvent(cdp, method, { timeout = 8000, filter } = {}) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cdp.offEvent(listener);
      reject(new Error(`timed out after ${timeout}ms waiting for ${method}`));
    }, timeout);
    timer.unref?.();
    const listener = (message) => {
      if (message.method !== method) return;
      if (filter && !filter(message)) return;
      clearTimeout(timer);
      cdp.offEvent(listener);
      resolve(message);
    };
    cdp.onEvent(listener);
  });
}

export function collectPageErrors(cdp) {
  const errors = [];
  const documents = [];
  cdp.onEvent((message) => {
    if (message.method === 'Runtime.exceptionThrown') {
      errors.push(message.params.exceptionDetails.exception?.description || message.params.exceptionDetails.text || 'runtime exception');
    }
    if (message.method === 'Runtime.consoleAPICalled' && message.params.type === 'error') {
      errors.push(message.params.args.map((arg) => arg.value ?? arg.description).join(' '));
    }
    if (message.method === 'Log.entryAdded' && message.params.entry.level === 'error') {
      const entry = message.params.entry;
      errors.push(`${entry.text}${entry.url ? ` (${entry.url})` : ''}`);
    }
    if (message.method === 'Network.responseReceived' && message.params.type === 'Document') {
      documents.push({ url: message.params.response.url, status: message.params.response.status });
    }
  });
  return {
    reset() {
      errors.length = 0;
      documents.length = 0;
    },
    errors: () => errors.filter((message) => !message.includes('favicon')),
    documents: () => [...documents],
  };
}

export class CDP {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.id = 0;
    this.pending = new Map();
    this.listeners = [];
    this.closed = false;
    this.ws.addEventListener('message', (event) => {
      let message;
      try {
        message = JSON.parse(event.data);
      } catch {
        return;
      }
      if (message.id && this.pending.has(message.id)) {
        const entry = this.pending.get(message.id);
        this.pending.delete(message.id);
        clearTimeout(entry.timer);
        if (message.error) entry.reject(new Error(`${entry.method}: ${message.error.message}`));
        else entry.resolve(message.result);
        return;
      }
      for (const listener of this.listeners) listener(message);
    });
    const failPending = () => {
      if (this.closed) return;
      this.closed = true;
      for (const entry of this.pending.values()) {
        clearTimeout(entry.timer);
        entry.reject(new Error(`${entry.method}: websocket closed before a response arrived`));
      }
      this.pending.clear();
    };
    this.ws.addEventListener('close', failPending);
    this.ws.addEventListener('error', failPending);
  }

  static async connect(wsUrl, { timeout = 10000 } = {}) {
    const cdp = new CDP(wsUrl);
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`CDP connect timed out after ${timeout}ms`)), timeout);
      timer.unref?.();
      cdp.ws.addEventListener('open', () => {
        clearTimeout(timer);
        resolve();
      }, { once: true });
      cdp.ws.addEventListener('error', () => {
        clearTimeout(timer);
        reject(new Error('CDP websocket errored during connect'));
      }, { once: true });
      cdp.ws.addEventListener('close', () => {
        clearTimeout(timer);
        reject(new Error('CDP websocket closed during connect'));
      }, { once: true });
    });
    return cdp;
  }

  onEvent(listener) {
    this.listeners.push(listener);
  }

  offEvent(listener) {
    const index = this.listeners.indexOf(listener);
    if (index >= 0) this.listeners.splice(index, 1);
  }

  send(method, params = {}, { timeout = 30000 } = {}) {
    if (this.closed) return Promise.reject(new Error(`${method}: websocket is closed`));
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.pending.delete(id)) reject(new Error(`${method}: timed out after ${timeout}ms`));
      }, timeout);
      timer.unref?.();
      this.pending.set(id, { resolve, reject, timer, method });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async evaluate(expression, options) {
    const result = await this.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true }, options);
    if (result.exceptionDetails) {
      throw new Error(result.exceptionDetails.exception?.description || result.exceptionDetails.text || 'evaluation failed');
    }
    return result.result.value;
  }

  close() {
    try { this.ws.close(); } catch {}
  }
}
