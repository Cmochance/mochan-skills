import fs from 'node:fs';
import path from 'node:path';
import { ROOT, stableJson } from './lib/entries.mjs';

const [name, kind = 'misc', framework = 'web-component'] = process.argv.slice(2);
if (!name || !/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(name)) {
  console.error('usage: node tools/new-entry.mjs <entry-name> [kind] [framework]');
  process.exit(1);
}

const dir = path.join(ROOT, 'entries', name);
if (fs.existsSync(dir)) {
  console.error(`entry already exists: ${name}`);
  process.exit(1);
}

fs.mkdirSync(path.join(dir, 'src'), { recursive: true });
fs.mkdirSync(path.join(dir, 'demo'), { recursive: true });
fs.mkdirSync(path.join(dir, 'previews'), { recursive: true });

const title = name.split('-').map((part) => part[0].toUpperCase() + part.slice(1)).join(' ');
fs.writeFileSync(path.join(dir, 'meta.json'), stableJson({
  name,
  title,
  kind,
  framework,
  status: 'inbox',
  license: 'TODO',
  summary: 'TODO: one-sentence description.',
  source: null,
  upstream: null,
  install: {
    command: null,
    manual: 'TODO: explain how to copy or load this control.',
  },
  customElement: null,
  dependencies: [],
  bundle: {},
  style: {
    themeable: 'unknown',
    tokens: 'unknown',
    motion_level: 'unknown',
    reduced_motion: 'unknown',
  },
  accessibility: {
    keyboard: 'unverified',
    focus_visible: 'unverified',
    screen_reader: 'unverified',
    form_support: 'unverified',
  },
  browser: {
    chromium: 'unverified',
    firefox: 'unverified',
    safari: 'unverified',
    mobile: 'unverified',
  },
  use_when: ['TODO'],
  avoid_when: ['TODO'],
  distribution: {
    registry_type: 'registry:file',
    files: [],
  },
  screenshots: [],
  smoke: {
    assertions: [],
  },
  notes: [],
}));

fs.writeFileSync(path.join(dir, 'README.md'), `# ${title}\n\nTODO: describe the control, its states, usage, accessibility behavior, limits and adaptation notes.\n`);
fs.writeFileSync(path.join(dir, 'demo', 'index.html'), `<!doctype html>\n<meta charset="utf-8">\n<title>${title}</title>\n<p>TODO: build a runnable demo for ${name}.</p>\n`);
fs.writeFileSync(path.join(dir, 'src', '.gitkeep'), '');
console.log(`created entries/${name}`);
