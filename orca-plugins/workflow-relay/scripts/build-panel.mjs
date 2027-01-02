// Generate the installed single-file Workflow Relay panel. Zero external asset pipeline.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Script } from 'node:vm';

const base = new URL('../', import.meta.url);
const read = (name) => fs.readFileSync(new URL(`panel-src/${name}`, base), 'utf8').trim();
const output = fileURLToPath(
  new URL('../mochan-bar/plugin/panel/workflow-relay/index.html', base),
);

const head = `<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>Workflow Relay</title>
<style>`;

const body = `</style>
</head>
<body>
  <div class="header">
    <span id="status-dot" class="status-dot" aria-hidden="true"></span>
    <button id="btn-instance" class="dd-btn" type="button" role="combobox" aria-haspopup="listbox" aria-expanded="false" aria-label="选择工作流实例"><span id="lbl-instance" class="dd-lbl">跟随当前主窗口（自动）</span><svg class="dd-chev" aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"/></svg></button>
    <button id="btn-refresh" class="icon-btn" type="button" aria-label="刷新工作流状态"><svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/></svg></button>
  </div>
  <div id="notice-bar" class="notice-bar" role="status" aria-live="polite"></div>
  <div id="app" class="main"></div>
  <div id="dd-portal" class="dd-portal" role="listbox" tabindex="-1"></div>
<script id="workflow-relay-panel-script">`;

const source = ['pure.js', 'main.js'].map(read).join('\n');
const css = read('styles.css');
if (/<\/script/i.test(source) || /<\/style/i.test(css)) {
  throw new Error('Unsafe closing tag in panel source');
}

const lines = [];
for (const line of source.split('\n')) {
  const prev = lines.at(-1);
  if (
    line.trim() &&
    prev?.endsWith(';') &&
    !prev.includes('//') &&
    prev.length + line.length < 280 &&
    !line.includes('`')
  ) {
    lines[lines.length - 1] += ` ${line.trimStart()}`;
  } else {
    lines.push(line);
  }
}

const js = `(function () {\n${lines.join('\n')}\n})();`;
new Script(js);

const html = [head, css, body, js, '</script>', '</body>', '</html>', ''].join('\n');
const lineCount = html.split('\n').length;
if (
  /<select\b|<a\b[^>]*href=|<script[^>]+src=|<link[^>]+href=/i.test(html) ||
  lineCount >= 700
) {
  throw new Error(`Unsafe or oversized generated HTML (${lineCount} lines)`);
}

if (process.argv[2] === '--write') {
  fs.mkdirSync(path.dirname(output), { recursive: true });
  fs.writeFileSync(output, html);
} else if (
  process.argv[2] !== '--check' ||
  !fs.existsSync(output) ||
  fs.readFileSync(output, 'utf8') !== html
) {
  throw new Error('Workflow Relay panel is out of date. Run build-panel.mjs --write');
}
