import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { buildIndex } from './build-index.mjs';
import { ROOT, isExecutedDirectly, normalizeLicenseText, readEntries, validateMeta } from './lib/entries.mjs';
import { readCatalog, validateCatalogCollection, validateLlmsBudget } from './lib/catalog.mjs';
import { runCli } from './query.mjs';
import { validateAll, validateDeliveryFiles, validateEntry } from './validate.mjs';

let fails = 0;
function check(name, ok, got) {
  if (!ok) fails++;
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${got !== undefined ? `  ->  ${got}` : ''}`);
}

function makeRoot() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'mochan-ui-atlas-negative-'));
}

function makeEntry(root, name, metaOverrides = {}, { demoHtml = '<!doctype html><script src="../src/x.js"></script>', files = {} } = {}) {
  const dir = path.join(root, 'entries', name);
  fs.mkdirSync(path.join(dir, 'src'), { recursive: true });
  fs.mkdirSync(path.join(dir, 'demo'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'src', 'x.js'), 'export {};\n');
  fs.writeFileSync(path.join(dir, 'demo', 'index.html'), demoHtml);
  fs.writeFileSync(path.join(dir, 'README.md'), `# ${name}\n`);
  const meta = {
    name,
    title: 'X',
    kind: 'button',
    framework: 'vanilla',
    status: 'candidate',
    license: 'MIT',
    summary: 'x',
    use_when: [],
    avoid_when: [],
    ...metaOverrides,
  };
  fs.writeFileSync(path.join(dir, 'meta.json'), JSON.stringify(meta));
  for (const [rel, content] of Object.entries(files)) {
    if (content === null) {
      fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
      continue;
    }
    fs.mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
    fs.writeFileSync(path.join(dir, rel), content);
  }
  return { dirName: name, dir, metaFile: path.join(dir, 'meta.json'), meta, parseError: null };
}

function makeSource(overrides = {}) {
  return {
    id: 'demo-lib',
    name: 'Demo Lib',
    url: 'https://github.com/example/demo-lib',
    scope: 'frontend-runtime',
    domain: 'motion',
    slot: 'ui-transition',
    kinds: ['transition'],
    frameworks: ['react'],
    styling: 'agnostic',
    install_mode: 'npm',
    install_hint: 'npm i demo-lib',
    license: 'MIT',
    pricing: 'oss',
    status: 'verified',
    maintenance: 'active',
    summary: 'A concise factual summary.',
    triggers: ['过渡动画', 'ui transition', 'spring'],
    use_when: ['standard UI transitions'],
    avoid_when: ['3D scenes'],
    discovered_from: { url: 'https://example.com/post', date: '2026-11-28' },
    promoted_entries: [],
    ...overrides,
  };
}

function writeCatalog(root, fileName, items) {
  const dir = path.join(root, 'catalog');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, fileName), JSON.stringify(items, null, 2));
}

const silent = { log: () => {}, warn: () => {}, error: () => {} };

// Fixture git commands must never inherit repository/config pointers from the caller (hooks, CI wrappers).
function isolatedGitEnv() {
  const env = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.toUpperCase().startsWith('GIT_')) env[key] = value;
  }
  env.GIT_CONFIG_NOSYSTEM = '1';
  env.GIT_CONFIG_GLOBAL = os.devNull;
  env.GIT_TERMINAL_PROMPT = '0';
  return env;
}

function runGit(cwd, args) {
  const run = spawnSync('git', ['-c', `core.hooksPath=${os.devNull}`, ...args], { cwd, env: isolatedGitEnv(), encoding: 'utf8' });
  if (run.status !== 0) throw new Error(`git ${args.join(' ')} failed: ${(run.stderr || run.stdout).trim()}`);
  return run.stdout;
}

function hasGit() {
  const probe = spawnSync('git', ['--version'], { encoding: 'utf8', env: isolatedGitEnv() });
  return !probe.error && probe.status === 0;
}

// Returns the delivered files declared for one entry by meta.json distribution and by the named registry item.
function deliveredFilesFor(root, name) {
  const entryDir = path.join(root, 'entries', name);
  const meta = JSON.parse(fs.readFileSync(path.join(entryDir, 'meta.json'), 'utf8'));
  const registry = JSON.parse(fs.readFileSync(path.join(root, 'registry.json'), 'utf8'));
  const item = registry.items.find((candidate) => candidate.name === name);
  return {
    meta,
    item,
    delivered: [
      ...(meta.distribution?.files || []).map((file) => ({ origin: 'meta.json', baseDir: entryDir, file })),
      ...(item?.files || []).map((file) => ({ origin: 'registry.json', baseDir: root, file })),
    ],
  };
}

// validateMeta rejects invalid shapes
{
  const base = { dirName: 'x', meta: { name: 'x', title: 't', kind: 'k', framework: 'f', status: 'candidate', license: 'MIT', summary: 's', use_when: [], avoid_when: [] }, parseError: null };
  check('validateMeta: accepts a valid meta', validateMeta({ ...base, meta: { ...base.meta } }).length === 0, validateMeta(base));
  check('validateMeta: rejects unknown status', validateMeta({ ...base, meta: { ...base.meta, status: 'production' } }).length > 0);
  check('validateMeta: rejects name mismatch', validateMeta({ ...base, dirName: 'other', meta: { ...base.meta } }).length > 0);
  check('validateMeta: rejects screenshots name with traversal', validateMeta({ ...base, meta: { ...base.meta, screenshots: [{ name: '../../etc/passwd' }] } }).length > 0);
  check('validateMeta: rejects screenshots name with slash', validateMeta({ ...base, meta: { ...base.meta, screenshots: [{ name: 'a/b' }] } }).length > 0);
  check('validateMeta: accepts a clean screenshots name', validateMeta({ ...base, meta: { ...base.meta, screenshots: [{ name: 'impact-frame' }] } }).length === 0);
  check('validateMeta: reports parse failure as missing meta', validateMeta({ dirName: 'x', meta: null, parseError: 'Unexpected token' }).length > 0);
}

// validateEntry approved/core gate
{
  const root = makeRoot();
  const unverified = {
    browser: { chromium: 'unverified', firefox: 'unverified', safari: 'unverified', mobile: 'unverified' },
    accessibility: { keyboard: 'unverified', focus_visible: 'unverified', screen_reader: 'unverified', form_support: 'unverified' },
  };
  const approvedEntry = makeEntry(root, 'fake-approved', { status: 'approved', ...unverified }, { files: { 'previews/rest.png': 'png' } });
  const gateResult = validateEntry(approvedEntry);
  check('approved gate: unverified approved entry produces errors', gateResult.errors.length >= 6, gateResult.errors.length);
  check('approved gate: chromium error present', gateResult.errors.some((error) => error.includes('chromium')), gateResult.errors.join(' | '));
  check('approved gate: accessibility errors present', gateResult.errors.some((error) => error.includes('focus_visible')) && gateResult.errors.some((error) => error.includes('screen_reader')));
  const candidateResult = validateEntry(makeEntry(root, 'fine-candidate', { status: 'candidate', ...unverified }));
  check('approved gate: candidate with same fields produces no gate errors', candidateResult.errors.length === 0, candidateResult.errors.join(' | '));

  const fullyVerified = {
    browser: { chromium: 'verified', firefox: 'documented', safari: 'documented', mobile: 'documented' },
    accessibility: { keyboard: 'verified', focus_visible: 'verified', screen_reader: 'documented', form_support: 'verified' },
  };
  const cleanResult = validateEntry(makeEntry(root, 'true-approved', { status: 'approved', ...fullyVerified }, { files: { 'previews/rest.png': 'png' } }));
  check('approved gate: fully verified approved entry passes', cleanResult.errors.length === 0, cleanResult.errors.join(' | '));
  fs.rmSync(root, { recursive: true, force: true });
}

// validateEntry survives non-directory previews/src
{
  const root = makeRoot();
  const entry = makeEntry(root, 'broken-layout');
  fs.rmSync(path.join(entry.dir, 'previews'), { recursive: true, force: true });
  fs.writeFileSync(path.join(entry.dir, 'previews'), 'i am a file, not a directory');
  let result;
  try {
    result = validateEntry(entry);
  } catch (error) {
    result = { crashed: error.message, errors: [] };
  }
  check('validateEntry: previews as regular file does not crash validation', !result.crashed, result.crashed);
  fs.rmSync(root, { recursive: true, force: true });
}

// checkLocalReferences coverage
{
  const root = makeRoot();
  const missingImport = makeEntry(root, 'missing-inline-import', {}, { demoHtml: '<!doctype html><script type="module">import \'../src/missing.js\';</script>' });
  const importResult = validateEntry(missingImport);
  check('references: missing inline module import is an error', importResult.errors.some((error) => error.includes('missing.js')), importResult.errors.join(' | '));
  const presentImport = makeEntry(root, 'present-inline-import');
  const presentResult = validateEntry(presentImport);
  check('references: existing inline module import passes', presentResult.errors.length === 0, presentResult.errors.join(' | '));
  const missingImg = makeEntry(root, 'missing-img', {}, { demoHtml: '<!doctype html><img src="../assets/gone.png">' });
  check('references: missing img src is an error', validateEntry(missingImg).errors.some((error) => error.includes('gone.png')));
  const missingCssUrl = makeEntry(root, 'missing-css-url', {}, { demoHtml: '<!doctype html><style>body{background:url("../assets/gone.png")}</style>' });
  check('references: missing css url() is an error', validateEntry(missingCssUrl).errors.some((error) => error.includes('gone.png')));
  const dataUri = makeEntry(root, 'data-uri', {}, { demoHtml: '<!doctype html><style>body{background:url("data:image/png;base64,aaaa")}</style><img src="data:image/png;base64,aaaa">' });
  check('references: data URIs are not treated as files', validateEntry(dataUri).errors.length === 0, validateEntry(dataUri).errors.join(' | '));
  fs.rmSync(root, { recursive: true, force: true });
}

// catalog schema & anti-bloat hard gates
{
  const root = makeRoot();
  makeEntry(root, 'shared-id');
  writeCatalog(root, 'motion.json', [
    makeSource({ id: 'shared-id', status: 'verified' }),
  ]);
  const dupWithEntry = validateCatalogCollection(readCatalog(root), readEntries(root));
  check('catalog gate: rejects id colliding with entries/', dupWithEntry.some((e) => e.includes('duplicate id')), dupWithEntry.join(' | '));

  writeCatalog(root, 'motion.json', [
    makeSource({ id: 'lib-a', status: 'preferred', slot: 'ui-transition' }),
    makeSource({ id: 'lib-b', status: 'preferred', slot: 'ui-transition' }),
  ]);
  const doublePreferred = validateCatalogCollection(readCatalog(root), []);
  check('catalog gate: rejects two preferred items in same (scope, domain, slot)', doublePreferred.some((e) => e.includes('max 1 preferred')), doublePreferred.join(' | '));

  writeCatalog(root, 'motion.json', [
    makeSource({ id: 'stale-pref', status: 'preferred', maintenance: 'stale' }),
    makeSource({ id: 'archived-pref', status: 'preferred', maintenance: 'archived', slot: 'other-slot' }),
  ]);
  const stalePreferred = validateCatalogCollection(readCatalog(root), []);
  check('catalog gate: rejects maintenance=stale marked preferred', stalePreferred.some((e) => e.includes('maintenance=stale')), stalePreferred.join(' | '));
  check('catalog gate: rejects maintenance=archived marked preferred', stalePreferred.some((e) => e.includes('maintenance=archived')), stalePreferred.join(' | '));

  writeCatalog(root, 'motion.json', [
    makeSource({ id: 'bad-fields', url: 'ftp://invalid.example', triggers: ['only-one'], use_when: [], avoid_when: [], install_note: 123 }),
  ]);
  const badFields = validateCatalogCollection(readCatalog(root), []);
  check('catalog gate: rejects invalid URL', badFields.some((e) => e.includes('url')));
  check('catalog gate: rejects < 3 triggers', badFields.some((e) => e.includes('triggers')));
  check('catalog gate: rejects empty use_when & avoid_when', badFields.some((e) => e.includes('use_when')) && badFields.some((e) => e.includes('avoid_when')));
  check('catalog gate: rejects non-string install_note', badFields.some((e) => e.includes('install_note')));

  writeCatalog(root, 'motion.json', [
    makeSource({ id: 'dup-cat' }),
    makeSource({ id: 'dup-cat', slot: 'other-slot' }),
  ]);
  const dupCatalog = validateCatalogCollection(readCatalog(root), []);
  check('catalog gate: rejects duplicate id within catalog/', dupCatalog.some((e) => e.includes('duplicate id')));

  const overBudget = Array.from({ length: 81 }, (_, i) => `line ${i + 1}`).join('\n') + '\n';
  check('llms gate: rejects llms.txt over 80 lines', validateLlmsBudget(overBudget).length > 0);
  check('llms gate: accepts llms.txt at exactly 80 lines', validateLlmsBudget(Array.from({ length: 80 }, (_, i) => `line ${i + 1}`).join('\n') + '\n').length === 0);

  // validateAll catches an oversized llms.txt on disk
  writeCatalog(root, 'motion.json', [makeSource({ id: 'clean-lib' })]);
  fs.writeFileSync(path.join(root, 'llms.txt'), overBudget);
  const allErrors = validateAll(root, silent);
  check('validateAll: rejects oversized llms.txt on disk', allErrors > 0, allErrors);

  // buildIndex refuses to write when catalog generates >80-line llms.txt
  const manyPreferred = Array.from({ length: 65 }, (_, i) => makeSource({
    id: `pref-lib-${i}`,
    slot: `slot-${i}`,
    status: 'preferred',
  }));
  writeCatalog(root, 'motion.json', manyPreferred);
  const bloatedBuild = buildIndex(root, silent);
  check('buildIndex: fails when generated llms.txt exceeds 80 lines', bloatedBuild.errors.some((e) => e.includes('80-line')), bloatedBuild.errors.join(' | '));

  fs.rmSync(root, { recursive: true, force: true });
}

// buildIndex positive, stale detection and validation failure paths
{
  const root = makeRoot();
  makeEntry(root, 'fixture');
  const first = buildIndex(root, silent);
  check('buildIndex: valid fixture builds without errors', first.errors.length === 0);
  check('buildIndex: writes index.json', fs.existsSync(path.join(root, 'index.json')));
  const cleanCheck = buildIndex(root, { ...silent, check: true });
  check('buildIndex: --check is clean right after a build', cleanCheck.stale === 0, cleanCheck.stale);

  const metaFile = path.join(root, 'entries', 'fixture', 'meta.json');
  const meta = JSON.parse(fs.readFileSync(metaFile, 'utf8'));
  meta.summary = 'changed without rebuild';
  fs.writeFileSync(metaFile, JSON.stringify(meta));
  const staleCheck = buildIndex(root, { ...silent, check: true });
  check('buildIndex: --check detects drift after meta edit', staleCheck.stale > 0, staleCheck.stale);

  makeEntry(root, 'broken-entry', { status: 'not-a-status' });
  const failed = buildIndex(root, silent);
  check('buildIndex: invalid meta produces validation errors', failed.errors.length > 0);
  fs.rmSync(root, { recursive: true, force: true });
}

// M1: generated artifacts stay LF in a core.autocrlf=true clean checkout (.gitattributes)
{
  const repoRoot = path.resolve(ROOT, '..', '..');
  const generated = ['index.json', 'registry.json', 'llms.txt'];

  if (!hasGit()) {
    // No git binary: fall back to asserting that .gitattributes pins every generated artifact to LF.
    const rules = fs.readFileSync(path.join(repoRoot, '.gitattributes'), 'utf8')
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith('#'));
    const unpinned = generated.filter((name) => !rules.includes(`ui-atlas/resources/${name} text eol=lf`));
    check('M1: .gitattributes pins generated artifacts to LF (git unavailable, static check)', unpinned.length === 0, unpinned.join(', '));
  } else {
    const parentDir = makeRoot();
    try {
      const origin = path.join(parentDir, 'origin');
      fs.mkdirSync(origin);
      const originResources = path.join(origin, 'ui-atlas', 'resources');
      fs.mkdirSync(path.dirname(originResources), { recursive: true });
      fs.cpSync(ROOT, originResources, { recursive: true });
      fs.copyFileSync(path.join(repoRoot, '.gitattributes'), path.join(origin, '.gitattributes'));
      runGit(origin, ['init', '--quiet']);
      runGit(origin, ['config', 'core.autocrlf', 'true']);
      runGit(origin, ['config', 'user.name', 'ui-atlas tests']);
      runGit(origin, ['config', 'user.email', 'ui-atlas@example.invalid']);
      runGit(origin, ['add', '--all']);
      runGit(origin, ['-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', 'autocrlf fixture']);

      const checkout = path.join(parentDir, 'checkout');
      runGit(origin, ['-c', 'core.autocrlf=true', 'clone', '--quiet', origin, checkout]);
      const resources = path.join(checkout, 'ui-atlas', 'resources');
      const crlfFiles = generated.filter((name) => fs.readFileSync(path.join(resources, name), 'utf8').includes('\r\n'));
      check('M1: autocrlf clean checkout keeps generated artifacts LF', crlfFiles.length === 0, crlfFiles.join(', '));

      const runCheck = () => spawnSync(process.execPath, [path.join(resources, 'tools', 'build-index.mjs'), '--check'], { cwd: resources, encoding: 'utf8' });
      const clean = runCheck();
      check('M1: build-index --check exits 0 on an autocrlf clean checkout', clean.status === 0 && clean.stdout.includes('ok llms.txt'), `status=${clean.status} ${clean.stdout.trim().split('\n').join(' | ')}`);

      fs.appendFileSync(path.join(resources, 'llms.txt'), '\n');
      const tampered = runCheck();
      check('M1: build-index --check still reports stale after a generated artifact is tampered with', tampered.status !== 0 && tampered.stdout.includes('stale llms.txt'), `status=${tampered.status} ${tampered.stdout.trim().split('\n').join(' | ')}`);
    } finally {
      fs.rmSync(parentDir, { recursive: true, force: true });
    }
  }
}

// D: inherited GIT_* variables cannot redirect fixture git commands into an outer repository
{
  if (!hasGit()) {
    console.log('skip  D: git is not available');
  } else {
    const outer = makeRoot();
    try {
      fs.writeFileSync(path.join(outer, 'keep.txt'), 'outer\n');
      runGit(outer, ['init', '--quiet']);
      runGit(outer, ['config', 'user.name', 'outer']);
      runGit(outer, ['config', 'user.email', 'outer@example.invalid']);
      runGit(outer, ['add', '--all']);
      runGit(outer, ['-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', 'outer']);
      const snapshot = () => JSON.stringify({
        head: runGit(outer, ['rev-parse', 'HEAD']),
        index: runGit(outer, ['ls-files', '--stage']),
        status: runGit(outer, ['status', '--porcelain']),
        config: runGit(outer, ['config', '--list', '--local']),
      });
      const before = snapshot();

      const poisoned = {
        GIT_DIR: path.join(outer, '.git'),
        GIT_WORK_TREE: outer,
        GIT_INDEX_FILE: path.join(outer, '.git', 'index'),
      };
      const saved = {};
      for (const [key, value] of Object.entries(poisoned)) {
        saved[key] = process.env[key];
        process.env[key] = value;
      }
      const fixture = makeRoot();
      try {
        fs.writeFileSync(path.join(fixture, 'fixture.txt'), 'fixture\n');
        runGit(fixture, ['init', '--quiet']);
        runGit(fixture, ['config', 'user.name', 'fixture']);
        runGit(fixture, ['config', 'user.email', 'fixture@example.invalid']);
        runGit(fixture, ['add', '--all']);
        runGit(fixture, ['-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', 'fixture']);
      } finally {
        fs.rmSync(fixture, { recursive: true, force: true });
        for (const [key, value] of Object.entries(saved)) {
          if (value === undefined) delete process.env[key];
          else process.env[key] = value;
        }
      }

      const after = snapshot();
      check('D: fixture git flow leaves an inherited outer repository untouched', before === after, before === after ? undefined : `before=${before} after=${after}`);
    } finally {
      fs.rmSync(outer, { recursive: true, force: true });
    }
  }
}

// M2: standalone-delivered files carry the upstream license notice
{
  const { meta, item, delivered } = deliveredFilesFor(ROOT, 'sakuga-button');
  const licenseNotice = normalizeLicenseText(fs.readFileSync(path.join(ROOT, 'entries', 'sakuga-button', 'LICENSE.upstream'), 'utf8'));
  const metaErrors = validateDeliveryFiles({ entryName: meta.name, baseDir: path.join(ROOT, 'entries', meta.name), label: 'meta.json distribution', files: meta.distribution?.files || [], licenseNotice });
  const registryErrors = validateDeliveryFiles({ entryName: meta.name, baseDir: ROOT, label: 'registry.json files', files: item?.files || [], licenseNotice });
  check('M2: registry.json contains the sakuga-button item', !!item);
  check('M2: meta.json distribution delivered file embeds the upstream MIT notice', delivered.some(({ origin }) => origin === 'meta.json') && metaErrors.length === 0, metaErrors.join(' | '));
  check('M2: registry.json delivered file embeds the upstream MIT notice', delivered.some(({ origin }) => origin === 'registry.json') && registryErrors.length === 0, registryErrors.join(' | '));
}

// M2 negative: deleting the embedded notice from the delivered file fails validation (LF and CRLF sources)
{
  const root = makeRoot();
  try {
    const entryDir = path.join(ROOT, 'entries', 'sakuga-button');
    const meta = JSON.parse(fs.readFileSync(path.join(entryDir, 'meta.json'), 'utf8'));
    const license = fs.readFileSync(path.join(entryDir, 'LICENSE.upstream'), 'utf8');
    const buttonLf = fs.readFileSync(path.join(entryDir, 'src', 'button.js'), 'utf8').replace(/\r\n/g, '\n');
    for (const [label, source] of [['LF', buttonLf], ['CRLF', buttonLf.replace(/\n/g, '\r\n')]]) {
      const withoutNotice = source.replace(/^\/\*[\s\S]*?\*\/\r?\n/, '');
      check(`M2 negative (${label}): fixture actually removed the embedded notice`, withoutNotice !== source && !normalizeLicenseText(withoutNotice).includes(normalizeLicenseText(license)));
      const stripped = makeEntry(root, 'sakuga-button', meta, { files: { 'LICENSE.upstream': license, 'src/button.js': withoutNotice } });
      const strippedResult = validateEntry(stripped);
      check(`M2 negative (${label}): validateEntry rejects a delivered file without the upstream notice`, strippedResult.errors.some((error) => error.includes('license notice')), strippedResult.errors.join(' | '));
    }
    const embedded = makeEntry(root, 'sakuga-button', meta, { files: { 'LICENSE.upstream': license, 'src/button.js': buttonLf } });
    const embeddedResult = validateEntry(embedded);
    check('M2: validateEntry accepts a delivered file with the upstream notice', embeddedResult.errors.length === 0, embeddedResult.errors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// B: delivery checks target the named entry instead of every registry item
{
  const root = makeRoot();
  try {
    const entryDir = path.join(ROOT, 'entries', 'sakuga-button');
    const meta = JSON.parse(fs.readFileSync(path.join(entryDir, 'meta.json'), 'utf8'));
    const license = fs.readFileSync(path.join(entryDir, 'LICENSE.upstream'), 'utf8');
    const button = fs.readFileSync(path.join(entryDir, 'src', 'button.js'), 'utf8');
    makeEntry(root, 'original-widget', {
      distribution: { registry_type: 'registry:file', files: [{ path: 'src/x.js', type: 'registry:file', target: '~/original-widget/x.js' }] },
    }, { files: { 'src/x.js': '// (c) 2026 Original Author\nexport {};\n' } });
    makeEntry(root, 'sakuga-button', meta, { files: { 'LICENSE.upstream': license, 'src/button.js': button } });

    const build = buildIndex(root, silent);
    check('B: build with mixed original + sakuga entries has no errors', build.errors.length === 0, build.errors.join(' | '));
    check('B: validateAll passes for the mixed entries', validateAll(root, silent) === 0);

    const { meta: sakugaMeta, item, delivered } = deliveredFilesFor(root, 'sakuga-button');
    const licenseNotice = normalizeLicenseText(license);
    const deliveryErrors = [
      ...validateDeliveryFiles({ entryName: 'sakuga-button', baseDir: path.join(root, 'entries', 'sakuga-button'), label: 'meta.json distribution', files: sakugaMeta.distribution?.files || [], licenseNotice }),
      ...validateDeliveryFiles({ entryName: 'sakuga-button', baseDir: root, label: 'registry.json files', files: item?.files || [], licenseNotice }),
    ];
    check('B: sakuga delivery check ignores the unrelated original registry item', !!item && delivered.length >= 2 && deliveryErrors.length === 0, deliveryErrors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// C1: grouped delivery may bundle the license next to binary assets
{
  const root = makeRoot();
  try {
    const license = fs.readFileSync(path.join(ROOT, 'entries', 'sakuga-button', 'LICENSE.upstream'), 'utf8');
    const png = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52]);
    const upstream = { repo: 'https://example.com/assets', commit: 'b'.repeat(40) };
    const distribution = (files) => ({ registry_type: 'registry:file', files });

    const grouped = makeEntry(root, 'grouped-asset', {
      upstream,
      license_file: 'LICENSE.upstream',
      distribution: distribution([
        { path: 'src/asset.png', type: 'registry:file', target: '~/asset.png' },
        { path: 'LICENSE.upstream', type: 'registry:file', target: '~/LICENSE' },
      ]),
    }, { files: { 'LICENSE.upstream': license, 'src/asset.png': png } });
    check('C1: grouped delivery with a bundled license accepts binary assets', validateEntry(grouped).errors.length === 0, validateEntry(grouped).errors.join(' | '));

    const binaryOnly = makeEntry(root, 'binary-without-license', {
      upstream,
      license_file: 'LICENSE.upstream',
      distribution: distribution([{ path: 'src/asset.png', type: 'registry:file', target: '~/asset.png' }]),
    }, { files: { 'LICENSE.upstream': license, 'src/asset.png': png } });
    check('C1: grouped binary delivery without a bundled license fails', validateEntry(binaryOnly).errors.some((error) => error.includes('binary')), validateEntry(binaryOnly).errors.join(' | '));

    const embeddedLicense = `/*\n${license.split('\n').map((line) => ` * ${line}`).join('\n')}\n */\nexport {};\n`;
    const single = makeEntry(root, 'single-source', {
      upstream,
      license_file: 'LICENSE.upstream',
      distribution: distribution([{ path: 'src/lib.js', type: 'registry:file', target: '~/lib.js' }]),
    }, { files: { 'LICENSE.upstream': license, 'src/lib.js': embeddedLicense } });
    check('C1: single-file delivery with an embedded license passes', validateEntry(single).errors.length === 0, validateEntry(single).errors.join(' | '));

    const singleStripped = makeEntry(root, 'single-source-stripped', {
      upstream,
      license_file: 'LICENSE.upstream',
      distribution: distribution([{ path: 'src/lib.js', type: 'registry:file', target: '~/lib.js' }]),
    }, { files: { 'LICENSE.upstream': license, 'src/lib.js': 'export {};\n' } });
    check('C1: single-file delivery without the license fails', validateEntry(singleStripped).errors.some((error) => error.includes('license notice')), validateEntry(singleStripped).errors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// C2: a whitespace-only upstream license is rejected instead of matching everything
{
  const root = makeRoot();
  try {
    const entry = makeEntry(root, 'blank-license', {
      upstream: { repo: 'https://example.com/x', commit: 'c'.repeat(40) },
      license_file: 'LICENSE.upstream',
      distribution: { registry_type: 'registry:file', files: [{ path: 'src/x.js', type: 'registry:file', target: '~/x.js' }] },
    }, { files: { 'LICENSE.upstream': ' \n\t\n', 'src/x.js': 'export {};\n' } });
    check('C2: whitespace-only upstream license is rejected', validateEntry(entry).errors.some((error) => error.includes('is empty')), validateEntry(entry).errors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// E: malformed distribution entries are diagnosed instead of throwing
{
  const root = makeRoot();
  try {
    const license = fs.readFileSync(path.join(ROOT, 'entries', 'sakuga-button', 'LICENSE.upstream'), 'utf8');
    const upstream = { repo: 'https://example.com/x', commit: 'd'.repeat(40) };
    const missingPath = makeEntry(root, 'missing-path', {
      upstream,
      license_file: 'LICENSE.upstream',
      distribution: { registry_type: 'registry:file', files: [{ target: '~/x.js' }] },
    }, { files: { 'LICENSE.upstream': license } });
    let missingPathResult;
    let missingPathCrash;
    try {
      missingPathResult = validateEntry(missingPath);
    } catch (error) {
      missingPathCrash = error.message;
    }
    check('E: distribution item without path does not throw', !missingPathCrash, missingPathCrash);
    check('E: distribution item without path is reported', missingPathResult?.errors.some((error) => error.includes('non-empty path')), missingPathResult?.errors.join(' | '));

    const directoryPath = makeEntry(root, 'directory-path', {
      upstream,
      license_file: 'LICENSE.upstream',
      distribution: { registry_type: 'registry:file', files: [{ path: 'src', type: 'registry:file', target: '~/src' }] },
    }, { files: { 'LICENSE.upstream': license } });
    let directoryResult;
    let directoryCrash;
    try {
      directoryResult = validateEntry(directoryPath);
    } catch (error) {
      directoryCrash = error.message;
    }
    check('E: distribution path pointing at a directory does not throw', !directoryCrash, directoryCrash);
    check('E: distribution path pointing at a directory is reported', directoryResult?.errors.some((error) => error.includes('not a regular file')), directoryResult?.errors.join(' | '));

    const healthy = makeEntry(root, 'healthy-entry');
    check('E: a healthy entry still validates cleanly', validateEntry(healthy).errors.length === 0, validateEntry(healthy).errors.join(' | '));
    let allErrors;
    let allCrash;
    try {
      allErrors = validateAll(root, silent);
    } catch (error) {
      allCrash = error.message;
    }
    check('E: validateAll completes with malformed entries present', !allCrash && allErrors > 0, allCrash || allErrors);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// N1: absolute delivery paths are rejected before resolution
{
  const root = makeRoot();
  try {
    const entry = makeEntry(root, 'absolute-delivery', {
      distribution: { registry_type: 'registry:file', files: [{ path: 'src/x.js', type: 'registry:file', target: '~/x.js' }] },
    });
    check('N1: relative delivery path passes', !validateEntry(entry).errors.some((error) => error.includes('must be a relative path')), validateEntry(entry).errors.join(' | '));
    entry.meta.distribution.files[0].path = path.join(entry.dir, 'src', 'x.js');
    check('N1: absolute delivery path is rejected', validateEntry(entry).errors.some((error) => error.includes('must be a relative path')), validateEntry(entry).errors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// N2: delivery files are not read unless an upstream license has to be checked
{
  const root = makeRoot();
  try {
    const png = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52]);
    const entry = makeEntry(root, 'no-license-check', {
      distribution: {
        registry_type: 'registry:file',
        files: [
          { path: 'src/a.png', type: 'registry:file', target: '~/a.png' },
          { path: 'src/b.png', type: 'registry:file', target: '~/b.png' },
        ],
      },
    }, { files: { 'src/a.png': png, 'src/b.png': png } });

    const reads = [];
    const originalReadFileSync = fs.readFileSync;
    fs.readFileSync = function patchedReadFileSync(file, ...args) {
      reads.push(String(file));
      return originalReadFileSync.call(this, file, ...args);
    };
    let result;
    try {
      result = validateEntry(entry);
    } finally {
      fs.readFileSync = originalReadFileSync;
    }
    check('N2: entry without an upstream license check passes', result.errors.length === 0, result.errors.join(' | '));
    check('N2: delivery files are not read when no license check is needed', !reads.some((file) => /[ab]\.png$/.test(file)), reads.join(', '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// N3: only complete .. path segments count as traversal
{
  const root = makeRoot();
  try {
    const entry = makeEntry(root, 'dotdot-name', {
      distribution: { registry_type: 'registry:file', files: [{ path: '..icons.svg', type: 'registry:file', target: '~/..icons.svg' }] },
    }, { files: { '..icons.svg': '<svg/>' } });
    check('N3: a root file named ..icons.svg passes', !validateEntry(entry).errors.some((error) => error.includes('escapes')), validateEntry(entry).errors.join(' | '));
    entry.meta.distribution.files[0].path = '../outside.js';
    check('N3: ../outside.js is rejected', validateEntry(entry).errors.some((error) => error.includes('escapes')), validateEntry(entry).errors.join(' | '));
    entry.meta.distribution.files[0].path = 'src/../../outside.js';
    check('N3: src/../../outside.js is rejected', validateEntry(entry).errors.some((error) => error.includes('escapes')), validateEntry(entry).errors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// N4: trailing separators are rejected before normalization
{
  const root = makeRoot();
  try {
    const entry = makeEntry(root, 'trailing-separator', {
      distribution: { registry_type: 'registry:file', files: [{ path: 'src/x.js/', type: 'registry:file', target: '~/x.js' }] },
    });
    check('N4: a trailing separator is rejected', validateEntry(entry).errors.some((error) => error.includes('must not end with a path separator')), validateEntry(entry).errors.join(' | '));
    entry.meta.distribution.files[0].path = 'src/x.js';
    check('N4: the same path without a trailing separator passes', !validateEntry(entry).errors.some((error) => error.includes('must not end with a path separator')), validateEntry(entry).errors.join(' | '));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// buildIndex warns when a configured preview png is missing
{
  const root = makeRoot();
  makeEntry(root, 'fixture', { screenshots: [{ name: 'rest' }, { name: 'impact' }] }, { files: { 'previews/rest.png': 'png' } });
  const warnings = [];
  const result = buildIndex(root, { ...silent, warn: (message) => warnings.push(message) });
  check('buildIndex: missing configured preview produces a warning', warnings.some((message) => message.includes('impact')), warnings.join(' | '));
  const index = JSON.parse(fs.readFileSync(path.join(root, 'index.json'), 'utf8'));
  check('buildIndex: missing preview is excluded but existing one kept', index.entries[0].previews.length === 1 && index.entries[0].previews[0].name === 'rest', JSON.stringify(index.entries[0].previews));
  check('buildIndex: missing preview does not fail the build', result.errors.length === 0);
  fs.rmSync(root, { recursive: true, force: true });
}

// CLI negative cases
{
  let errOut = '';
  const badCmd = runCli(['unknown-cmd'], { stdout: () => {}, stderr: (m) => { errOut += m; } });
  check('ui-atlas: rejects unknown subcommand', badCmd !== 0 && errOut.includes('unknown command'), errOut);

  errOut = '';
  const missingShow = runCli(['show', 'does-not-exist-xyz'], { stdout: () => {}, stderr: (m) => { errOut += m; } });
  check('ui-atlas: show returns non-zero for missing id', missingShow !== 0 && errOut.includes('Not found'), errOut);

  errOut = '';
  const badLimit = runCli(['find', '--limit', '0'], { stdout: () => {}, stderr: (m) => { errOut += m; } });
  check('ui-atlas: find rejects --limit 0', badLimit !== 0 && errOut.includes('invalid --limit'), errOut);

  // Deterministic code-unit tie-breaking (charlie-lib before hotel-lib regardless of locale)
  {
    const tieRoot = makeRoot();
    writeCatalog(tieRoot, 'motion.json', [
      makeSource({ id: 'hotel-lib', name: 'Hotel', triggers: ['same-tie', 't2', 't3'] }),
      makeSource({ id: 'charlie-lib', name: 'Charlie', triggers: ['same-tie', 't2', 't3'] }),
    ]);
    buildIndex(tieRoot, silent);
    let out = '';
    const code = runCli(['find', 'same-tie', '--json'], { root: tieRoot, stdout: (m) => { out += m; }, stderr: () => {} });
    const ids = code === 0 ? JSON.parse(out).results.map((r) => r.id).join(',') : '';
    check('ui-atlas: equal-score tie-break uses code-unit order (charlie-lib < hotel-lib)', ids === 'charlie-lib,hotel-lib', ids);
    fs.rmSync(tieRoot, { recursive: true, force: true });
  }
}

// serve CLI rejects a non-numeric port
{
  const run = spawnSync(process.execPath, [path.join(ROOT, 'tools', 'serve.mjs'), '--port', 'abc'], { encoding: 'utf8' });
  check('serve: --port abc exits non-zero with a usage error', run.status !== 0 && run.stderr.includes('invalid port'), `status=${run.status} stderr=${run.stderr.trim()}`);
}

// readEntries surfaces parse errors instead of throwing
{
  const root = makeRoot();
  const entry = makeEntry(root, 'broken-json');
  fs.writeFileSync(entry.metaFile, '{ "name": "broken-json", ');
  const entries = readEntries(root);
  check('readEntries: invalid JSON lands in parseError', entries[0]?.parseError?.length > 0 && entries[0].meta === null, entries[0]?.parseError);
  fs.rmSync(root, { recursive: true, force: true });
}

// A-07: isExecutedDirectly unit checks & symlink CLI execution for all 5 entrypoint scripts
{
  const tmpDir = makeRoot();
  try {
    const queryFile = path.join(ROOT, 'tools', 'query.mjs');
    const serveFile = path.join(ROOT, 'tools', 'serve.mjs');
    const queryUrl = pathToFileURL(queryFile).href;
    const missingFile = path.join(tmpDir, 'nonexistent.mjs');

    check('A-07: isExecutedDirectly rejects missing/non-string argv1', isExecutedDirectly(import.meta.url) && !isExecutedDirectly(import.meta.url, undefined) && !isExecutedDirectly(queryUrl, '') && !isExecutedDirectly(queryUrl, null) && !isExecutedDirectly(queryUrl, 123));
    check('A-07: isExecutedDirectly rejects invalid metaUrl', !isExecutedDirectly('https://example.com/a.mjs', queryFile) && !isExecutedDirectly('not-a-url', queryFile));
    check('A-07: isExecutedDirectly matches real path and rejects other file', isExecutedDirectly(queryUrl, queryFile) && !isExecutedDirectly(queryUrl, serveFile));
    check('A-07: isExecutedDirectly falls back to path.resolve for nonexistent same path', isExecutedDirectly(pathToFileURL(missingFile).href, missingFile));

    let symlinksSupported = true;
    const linkDir = path.join(tmpDir, 'resources-link');
    try {
      fs.symlinkSync(ROOT, linkDir, 'dir');
    } catch (error) {
      if (process.platform === 'win32' && error?.code === 'EPERM') {
        symlinksSupported = false;
        console.log('skip  A-07: symlink creation requires elevated privileges on Windows');
      } else {
        throw error;
      }
    }

    if (symlinksSupported) {
      const symlinkFile = (target, name) => { const p = path.join(tmpDir, name); fs.symlinkSync(target, p, 'file'); return p; };
      const runNode = (args, opts = {}) => spawnSync(process.execPath, args, { encoding: 'utf8', ...opts });
      const queryLink = symlinkFile(queryFile, 'query-link.mjs');
      const queryChain = symlinkFile(queryLink, 'query-chain.mjs');
      const serveLink = symlinkFile(serveFile, 'serve-link.mjs');
      const danglingLink = symlinkFile(missingFile, 'dangling-link.mjs');
      check('A-07: isExecutedDirectly resolves file, chained, and dir symlinks', isExecutedDirectly(queryUrl, queryLink) && isExecutedDirectly(queryUrl, queryChain) && isExecutedDirectly(queryUrl, path.join(linkDir, 'tools', 'query.mjs')));
      check('A-07: isExecutedDirectly rejects symlink to other file or dangling symlink', !isExecutedDirectly(queryUrl, serveLink) && !isExecutedDirectly(queryUrl, danglingLink));

      // 1. build-index.mjs
      const buildChain = symlinkFile(symlinkFile(path.join(ROOT, 'tools', 'build-index.mjs'), 'build-index-link.mjs'), 'build-index-chain.mjs');
      const b1 = runNode([buildChain, '--check']);
      const b2 = runNode([path.join(linkDir, 'tools', 'build-index.mjs'), '--check']);
      check('A-07: build-index.mjs runs via chained file & dir symlinks', b1.status === 0 && b1.stdout.includes('ok llms.txt') && b2.status === 0 && b2.stdout.includes('ok llms.txt'), `file=${b1.status} dir=${b2.status}`);
      const isoBuild = path.join(tmpDir, 'iso-build');
      fs.cpSync(ROOT, isoBuild, { recursive: true });
      fs.appendFileSync(path.join(isoBuild, 'llms.txt'), '\n');
      const bStale = runNode([symlinkFile(path.join(isoBuild, 'tools', 'build-index.mjs'), 'iso-build-link.mjs'), '--check']);
      check('A-07: build-index.mjs via symlink fails non-zero when stale', bStale.status !== 0 && bStale.stdout.includes('stale llms.txt'), `status=${bStale.status} stdout=${bStale.stdout.trim()}`);

      // 2. validate.mjs
      const v1 = runNode([symlinkFile(path.join(ROOT, 'tools', 'validate.mjs'), 'validate-link.mjs')]);
      const v2 = runNode([path.join(linkDir, 'tools', 'validate.mjs')]);
      check('A-07: validate.mjs runs via file & dir symlinks', v1.status === 0 && v1.stdout.includes('0 errors') && v2.status === 0 && v2.stdout.includes('0 errors'), `file=${v1.status} dir=${v2.status}`);
      const isoVal = path.join(tmpDir, 'iso-validate');
      fs.cpSync(ROOT, isoVal, { recursive: true });
      makeEntry(isoVal, 'bad-symlink-entry', { status: 'not-a-status' });
      const vBad = runNode([symlinkFile(path.join(isoVal, 'tools', 'validate.mjs'), 'iso-validate-link.mjs')]);
      check('A-07: validate.mjs via symlink fails non-zero on invalid entry', vBad.status !== 0 && vBad.stderr.includes('ERROR'), `status=${vBad.status} stderr=${vBad.stderr.trim()}`);

      // 3. query.mjs
      const parseStatus = (run) => { try { return JSON.parse(run.stdout); } catch { return null; } };
      const q1 = runNode([queryLink, 'status', '--json']);
      const q2 = runNode([path.join(linkDir, 'tools', 'query.mjs'), 'unknown-cmd']);
      const q3 = runNode(['--preserve-symlinks', '--preserve-symlinks-main', path.join(linkDir, 'tools', 'query.mjs'), 'status', '--json']);
      check('A-07: query.mjs runs status --json via file symlink', q1.status === 0 && typeof parseStatus(q1)?.catalog?.total === 'number', `status=${q1.status} stdout=${q1.stdout.trim().slice(0, 80)}`);
      check('A-07: query.mjs via dir symlink rejects unknown command', q2.status !== 0 && q2.stderr.includes('unknown command'), `status=${q2.status} stderr=${q2.stderr.trim()}`);
      check('A-07: query.mjs runs via dir symlink with --preserve-symlinks-main', q3.status === 0 && typeof parseStatus(q3)?.catalog?.total === 'number', `status=${q3.status} stdout=${q3.stdout.trim().slice(0, 80)}`);

      // 4. serve.mjs
      const s1 = runNode([serveLink, '--port', 'abc']);
      const s2 = runNode([path.join(linkDir, 'tools', 'serve.mjs'), '--port', 'abc']);
      check('A-07: serve.mjs runs via file & dir symlinks', s1.status !== 0 && s1.stderr.includes('invalid port') && s2.status !== 0 && s2.stderr.includes('invalid port'), `file=${s1.status} dir=${s2.status}`);

      // 5. gen-parity-fixtures.mjs (isolated copy so repo fixtures stay untouched)
      const isoSkill = path.join(tmpDir, 'iso-ui-atlas');
      const isoResources = path.join(isoSkill, 'resources');
      fs.mkdirSync(path.join(isoResources, 'tools', 'lib'), { recursive: true });
      for (const rel of ['index.json', 'llms.txt', 'tools/gen-parity-fixtures.mjs', 'tools/query.mjs', 'tools/lib/entries.mjs', 'tools/lib/catalog.mjs']) {
        fs.copyFileSync(path.join(ROOT, rel), path.join(isoResources, rel));
      }
      const expectedCases = path.join(isoSkill, 'rust', 'tests', 'fixtures', 'expected', 'cases.json');
      const g1 = runNode([symlinkFile(path.join(isoResources, 'tools', 'gen-parity-fixtures.mjs'), 'gen-parity-link.mjs')], { cwd: isoResources });
      check('A-07: gen-parity-fixtures.mjs runs via file symlink', g1.status === 0 && g1.stdout.includes('Generated') && fs.existsSync(expectedCases), `status=${g1.status} stdout=${g1.stdout.trim()} stderr=${g1.stderr.trim()}`);
      const isoLinkDir = path.join(tmpDir, 'iso-resources-link');
      fs.symlinkSync(isoResources, isoLinkDir, 'dir');
      for (const [label, extraFlags] of [['dir symlink', []], ['--preserve-symlinks', ['--preserve-symlinks', '--preserve-symlinks-main']]]) {
        fs.rmSync(path.join(isoSkill, 'rust'), { recursive: true, force: true });
        const g = runNode([...extraFlags, path.join(isoLinkDir, 'tools', 'gen-parity-fixtures.mjs')], { cwd: isoResources });
        check(`A-07: gen-parity-fixtures.mjs runs via ${label} without escaping skill root`, g.status === 0 && g.stdout.includes('Generated') && fs.existsSync(expectedCases) && !fs.existsSync(path.join(tmpDir, 'rust')), `status=${g.status} stdout=${g.stdout.trim()} stderr=${g.stderr.trim()}`);
      }
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

console.log(`\n${fails} failures`);
if (fails) process.exitCode = 1;
