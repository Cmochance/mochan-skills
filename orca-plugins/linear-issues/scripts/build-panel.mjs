// Generate the installed single-file panel. No HTML parser or external asset pipeline.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Script } from 'node:vm';

const base = new URL('../', import.meta.url);
const read = name => fs.readFileSync(new URL('panel-src/'+name, base),'utf8').trim();
const output = fileURLToPath(new URL('../mochan-bar/plugin/panel/linear-issues/index.html',base));
const head = `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>Linear Issues</title>
<style>`;
const body = `</style>
</head>
<body>
  <div class="header">
    <div class="search-row">
      <input id="inp-search" class="search" type="text" placeholder="Filter ID, Title, State..." aria-label="Filter Linear issues" />
      <button id="btn-key" class="icon-btn" type="button" aria-label="Configure Linear Personal API Key" data-tooltip="Configure Linear API Key · Source: Unavailable"><svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M2.586 17.414A2 2 0 0 0 2 18.828V21a1 1 0 0 0 1 1h3a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h1a1 1 0 0 0 1-1v-1a1 1 0 0 1 1-1h.172a2 2 0 0 0 1.414-.586l.814-.814a6.5 6.5 0 1 0-4-4z"/><circle cx="16.5" cy="7.5" r=".5" fill="currentColor"/></svg></button>
      <button id="btn-refresh" class="icon-btn" type="button" aria-label="Refresh Linear issues" data-tooltip="Refresh Linear issues from remote"><svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/></svg></button>
    </div>
  </div>
  <div class="copy-fallback" id="copy-fallback">
    <span>Copy:</span><input id="copy-fallback-input" type="text" readonly aria-label="Fallback copy text" /><button id="copy-fallback-close" class="sm" type="button" aria-label="Close copy bar" data-tooltip="Close manual copy bar">×</button>
  </div>
  <div id="toast-bar" class="main" style="padding-bottom:0;display:none;"></div>
  <div id="app" class="main"></div>
  <div class="modal-backdrop" id="key-modal">
    <div class="modal">
      <div class="row-between"><strong>Linear Personal API Key</strong><button id="btn-key-close" class="sm" type="button" aria-label="Close API Key dialog" data-tooltip="Close API Key dialog">×</button></div>
      <div id="key-status-note" class="meta"></div>
      <input id="inp-api-key" type="password" placeholder="lin_api_..." autocomplete="off" aria-label="Linear Personal API Key" />
      <div id="key-test-result" class="meta"></div>
      <div class="row">
        <button id="btn-key-test" class="sm" type="button" data-tooltip="Test connection with entered Personal API Key">Test</button>
        <button id="btn-key-save" class="sm primary" type="button" data-tooltip="Save Personal API Key securely to OS keyring">Save to Keyring</button>
        <button id="btn-key-clear" class="sm" type="button" data-tooltip="Remove saved Personal API Key from OS keyring">Clear</button>
      </div>
    </div>
  </div>
  <div class="modal-backdrop" id="create-modal">
    <div class="modal composer" role="dialog" aria-modal="true" aria-labelledby="create-heading">
      <div class="row-between"><strong id="create-heading">Create Issue</strong>
        <button type="button" id="draft-close" data-tooltip="Close draft (Esc)" aria-label="Close draft">×</button></div>
      <form id="create-form" autocomplete="off">
        <fieldset id="draft-fields">
          <label>Title<input class="title-input" id="draft-title" required maxlength="255" placeholder="What needs doing?" /></label>
          <label>Description<textarea id="draft-description" rows="5" placeholder="Add a Markdown description…"></textarea></label>
          <div id="draft-options" class="create-options"></div>
          <label>Due Date<input id="draft-date" type="date" /></label>
          <label>Links<textarea id="draft-links" rows="2" placeholder="One http(s) URL per line"></textarea></label>
          <div class="meta">Attachments</div><div id="draft-files"></div>
          <button type="button" id="draft-pick" data-tooltip="Choose up to five files, 20 MiB each">+ Add File</button>
        </fieldset>
        <div role="status" aria-live="polite" class="draft-info" id="draft-info"></div>
        <div class="composer-actions">
          <button type="button" id="draft-copy" data-tooltip="Copy newly created issue identifier" hidden>Copy ID</button>
          <button type="submit" class="primary" id="draft-submit" data-tooltip="Create issue (⌘ Enter)">Create Issue ⌘↵</button>
        </div>
      </form>
    </div>
  </div>
  <div id="dd-portal" class="dd-portal" role="listbox" tabindex="-1"></div>
  <div id="ui-tooltip" class="ui-tooltip" role="tooltip"></div>
<script id="linear-issues-panel-script">`;
const source = ['pure.js','create-modal.js','main.js'].map(read).join('\n');
const css = read('styles.css');
if (/<\/script/i.test(source) || /<\/style/i.test(css)) throw Error('Unsafe closing tag');
// Join adjacent complete statements, preserving ASI and comments. Sources are maintained separately.
const lines = [];
for (const line of source.split('\n')) {
  const prev = lines.at(-1);
  if (line.trim() && prev?.endsWith(';') && !prev.includes('//') && prev.length+line.length<280 && !line.includes('`')) {
    lines[lines.length-1] += ' '+line.trimStart();
  } else lines.push(line);
}
const js = '(function () {\n'+lines.join('\n')+'\n})();';
new Script(js);
const html=[head,css,body,js,'</script>','</body>','</html>',''].join('\n');
if (/<select\b|<script[^>]+src=|<link[^>]+href=/i.test(html) || html.split('\n').length>=760) {
  throw Error('Unsafe or oversized generated HTML: '+html.split('\n').length+' lines');
}
if (process.argv[2]==='--write') {
  fs.mkdirSync(path.dirname(output), { recursive: true });
  fs.writeFileSync(output,html);
} else if (process.argv[2]!=='--check' || !fs.existsSync(output) || fs.readFileSync(output,'utf8')!==html) {
  throw Error('Panel is out of date. Run build-panel.mjs --write');
}
