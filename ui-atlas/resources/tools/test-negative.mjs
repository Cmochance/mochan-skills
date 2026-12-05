import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { buildIndex } from './build-index.mjs';
import { ROOT, normalizeLicenseText, readEntries, validateMeta } from './lib/entries.mjs';
import { readCatalog, validateCatalogCollection, validateLlmsBudget } from './lib/catalog.mjs';
import { runCli } from './query.mjs';
import { validateAll, validateEntry } from './validate.mjs';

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
  const gitProbe = spawnSync('git', ['--version'], { encoding: 'utf8' });

  if (gitProbe.error || gitProbe.status !== 0) {
    // No git binary: fall back to asserting that .gitattributes pins every generated artifact to LF.
    const rules = fs.readFileSync(path.join(repoRoot, '.gitattributes'), 'utf8')
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith('#'));
    const unpinned = generated.filter((name) => !rules.includes(`ui-atlas/resources/${name} text eol=lf`));
    check('M1: .gitattributes pins generated artifacts to LF (git unavailable, static check)', unpinned.length === 0, unpinned.join(', '));
  } else {
    const origin = makeRoot();
    const originResources = path.join(origin, 'ui-atlas', 'resources');
    fs.mkdirSync(path.dirname(originResources), { recursive: true });
    fs.cpSync(ROOT, originResources, { recursive: true });
    fs.copyFileSync(path.join(repoRoot, '.gitattributes'), path.join(origin, '.gitattributes'));
    const git = (...args) => {
      const run = spawnSync('git', args, { cwd: origin, encoding: 'utf8' });
      if (run.status !== 0) throw new Error(`git ${args.join(' ')} failed: ${(run.stderr || run.stdout).trim()}`);
      return run.stdout;
    };
    git('init', '--quiet');
    git('config', 'core.autocrlf', 'true');
    git('config', 'user.name', 'ui-atlas tests');
    git('config', 'user.email', 'ui-atlas@example.invalid');
    git('add', '--all');
    git('-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', 'autocrlf fixture');

    const checkout = path.join(makeRoot(), 'checkout');
    git('-c', 'core.autocrlf=true', 'clone', '--quiet', origin, checkout);
    // realpath: on macOS the temp dir lives under the /var -> /private/var symlink, and build-index.mjs only
    // runs its main() when argv[1] matches import.meta.url.
    const resources = fs.realpathSync(path.join(checkout, 'ui-atlas', 'resources'));
    const crlfFiles = generated.filter((name) => fs.readFileSync(path.join(resources, name), 'utf8').includes('\r\n'));
    check('M1: autocrlf clean checkout keeps generated artifacts LF', crlfFiles.length === 0, crlfFiles.join(', '));

    const runCheck = () => spawnSync(process.execPath, [path.join(resources, 'tools', 'build-index.mjs'), '--check'], { cwd: resources, encoding: 'utf8' });
    const clean = runCheck();
    check('M1: build-index --check exits 0 on an autocrlf clean checkout', clean.status === 0, `status=${clean.status} ${clean.stdout.trim().split('\n').join(' | ')}`);

    fs.appendFileSync(path.join(resources, 'llms.txt'), '\n');
    const tampered = runCheck();
    check('M1: build-index --check still reports stale after a generated artifact is tampered with', tampered.status !== 0 && tampered.stdout.includes('stale llms.txt'), `status=${tampered.status} ${tampered.stdout.trim().split('\n').join(' | ')}`);

    fs.rmSync(origin, { recursive: true, force: true });
    fs.rmSync(path.dirname(checkout), { recursive: true, force: true });
  }
}

// M2: standalone-delivered files carry the upstream license notice
{
  const entryDir = path.join(ROOT, 'entries', 'sakuga-button');
  const meta = JSON.parse(fs.readFileSync(path.join(entryDir, 'meta.json'), 'utf8'));
  const registry = JSON.parse(fs.readFileSync(path.join(ROOT, 'registry.json'), 'utf8'));
  const licenseNotice = normalizeLicenseText(fs.readFileSync(path.join(entryDir, 'LICENSE.upstream'), 'utf8'));
  const delivered = [
    ...(meta.distribution?.files || []).map((file) => ({ origin: 'meta.json', file: path.join(entryDir, file.path) })),
    ...registry.items.flatMap((item) => item.files.map((file) => ({ origin: 'registry.json', file: path.join(ROOT, file.path) }))),
  ];
  const missingNotice = delivered.filter(({ file }) => !normalizeLicenseText(fs.readFileSync(file, 'utf8')).includes(licenseNotice));
  check(
    'M2: meta.json distribution and registry.json delivered files embed the upstream MIT notice',
    delivered.length >= 2 && missingNotice.length === 0,
    missingNotice.map(({ origin, file }) => `${origin}:${path.relative(ROOT, file)}`).join(', '),
  );
}

// M2 negative: deleting the embedded notice from the delivered file fails validation
{
  const root = makeRoot();
  const entryDir = path.join(ROOT, 'entries', 'sakuga-button');
  const meta = JSON.parse(fs.readFileSync(path.join(entryDir, 'meta.json'), 'utf8'));
  const license = fs.readFileSync(path.join(entryDir, 'LICENSE.upstream'), 'utf8');
  const button = fs.readFileSync(path.join(entryDir, 'src', 'button.js'), 'utf8');
  const withoutNotice = button.replace(/^\/\*[\s\S]*?\*\/\n/, '');
  check('M2 negative: fixture actually removed the embedded notice', withoutNotice !== button && !normalizeLicenseText(withoutNotice).includes(normalizeLicenseText(license)));

  const stripped = makeEntry(root, 'sakuga-button', meta, { files: { 'LICENSE.upstream': license, 'src/button.js': withoutNotice } });
  const strippedResult = validateEntry(stripped);
  check('M2 negative: validateEntry rejects a delivered file without the upstream notice', strippedResult.errors.some((error) => error.includes('license notice')), strippedResult.errors.join(' | '));

  const embedded = makeEntry(root, 'sakuga-button', meta, { files: { 'LICENSE.upstream': license, 'src/button.js': button } });
  const embeddedResult = validateEntry(embedded);
  check('M2: validateEntry accepts a delivered file with the upstream notice', embeddedResult.errors.length === 0, embeddedResult.errors.join(' | '));
  fs.rmSync(root, { recursive: true, force: true });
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

console.log(`\n${fails} failures`);
if (fails) process.exitCode = 1;
