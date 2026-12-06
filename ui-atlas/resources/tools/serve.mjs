import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { ROOT } from './lib/entries.mjs';

const types = new Map(Object.entries({
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.txt': 'text/plain; charset=utf-8',
  '.md': 'text/markdown; charset=utf-8',
  '.png': 'image/png',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.svg': 'image/svg+xml',
  '.ico': 'image/x-icon',
}));

export function createStaticServer(root = ROOT) {
  const resolvedRoot = path.resolve(root);
  return http.createServer((req, res) => {
    try {
      const url = new URL(req.url || '/', 'http://127.0.0.1');
      let pathname = decodeURIComponent(url.pathname);
      if (pathname.endsWith('/')) pathname += 'index.html';
      const relative = path.normalize(pathname).replace(/^([/\\])+/, '');
      const file = path.resolve(resolvedRoot, relative);
      if (file !== resolvedRoot && !file.startsWith(resolvedRoot + path.sep)) {
        res.writeHead(403).end('Forbidden');
        return;
      }
      if (!fs.existsSync(file) || !fs.statSync(file).isFile()) {
        res.writeHead(404).end('Not found');
        return;
      }
      const stream = fs.createReadStream(file);
      stream.on('open', () => {
        res.writeHead(200, {
          'content-type': types.get(path.extname(file)) || 'application/octet-stream',
          'cache-control': 'no-store',
        });
        stream.pipe(res);
      });
      stream.on('error', () => {
        if (!res.headersSent) res.writeHead(500).end('read error');
        else res.destroy();
      });
      res.on('close', () => {
        if (!stream.destroyed) stream.destroy();
      });
    } catch (error) {
      res.writeHead(500).end(String(error?.message || error));
    }
  });
}

export async function startStaticServer({ port = 0, root = ROOT } = {}) {
  const server = createStaticServer(root);
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, '127.0.0.1', resolve);
  });
  return {
    server,
    port: server.address().port,
    close: () => new Promise((resolve) => server.close(resolve)),
  };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const argIndex = process.argv.indexOf('--port');
  const rawPort = argIndex >= 0 ? process.argv[argIndex + 1] : (process.env.PORT || '8017');
  const port = Number(rawPort);
  if (!Number.isInteger(port) || port < 0 || port > 65535) {
    console.error(`invalid port ${JSON.stringify(rawPort)}; usage: node tools/serve.mjs [--port <0-65535>]`);
    process.exitCode = 1;
  } else {
    const server = createStaticServer();
    server.listen(port, '127.0.0.1', () => {
      console.log(`Mochan UI Atlas gallery: http://127.0.0.1:${server.address().port}/gallery/`);
    });
  }
}
