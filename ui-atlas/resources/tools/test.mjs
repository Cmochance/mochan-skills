import fs from 'node:fs';
import path from 'node:path';
import { CDP, collectPageErrors, sleep, startChrome, waitForEvent } from './lib/cdp.mjs';
import { ROOT, readEntries } from './lib/entries.mjs';
import { readCatalog } from './lib/catalog.mjs';
import { startStaticServer } from './serve.mjs';

const all = readEntries(ROOT);
const entries = all.filter((entry) => (
  entry.meta
  && entry.meta.status !== 'inbox'
  && fs.existsSync(path.join(entry.dir, 'demo', 'index.html'))
));
const entryCatalog = all.filter((entry) => entry.meta);
const externalCatalog = readCatalog(ROOT).sources.map((r) => r.item).filter(Boolean);
const runtimeSources = externalCatalog.filter((s) => s.scope === 'frontend-runtime');
const pipelineSources = externalCatalog.filter((s) => s.scope === 'asset-pipeline');

if (!entries.length) console.log('no runnable entries; testing gallery only');
const unregistered = all.filter((entry) => !entry.meta && !entry.parseError);
if (unregistered.length) console.log(`skipping entries without meta.json: ${unregistered.map((entry) => entry.dirName).join(', ')}`);

function horizontalScanExpression() {
  return `(() => {
    const offenders = [];
    if (!document.body) return 'no document.body';
    for (const el of document.body.querySelectorAll('*')) {
      const r = el.getBoundingClientRect();
      if (!r.width && !r.height) continue;
      if (r.right > innerWidth + 1 || r.left < -1) {
        const cls = typeof el.className === 'string' && el.className.trim() ? '.' + el.className.trim().split(' ').filter(Boolean).join('.') : '';
        offenders.push(el.tagName.toLowerCase() + cls + ' right=' + Math.round(r.right) + ' left=' + Math.round(r.left) + ' vw=' + innerWidth);
      }
      if (offenders.length >= 5) break;
    }
    return offenders.join('; ');
  })()`;
}

let fails = 0;
function check(name, ok, got) {
  if (!ok) fails++;
  console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}${got !== undefined ? `  ->  ${got}` : ''}`);
}

const server = await startStaticServer({ port: 0 });
let chrome;
try {
  chrome = await startChrome();
  const cdp = await CDP.connect(chrome.wsUrl);
  try {
    await cdp.send('Runtime.enable');
    await cdp.send('Page.enable');
    await cdp.send('Log.enable');
    await cdp.send('Network.enable');
    const probe = collectPageErrors(cdp);

    for (const entry of all.filter((item) => item.parseError)) {
      check(`${entry.dirName}: meta.json parses`, false, entry.parseError);
    }

    for (const entry of entries) {
      const meta = entry.meta;
      const width = meta.smoke?.width ?? 390;
      const height = meta.smoke?.height ?? 800;
      console.log(`\n${entry.dirName}`);
      probe.reset();
      await cdp.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 2, mobile: true });
      await cdp.send('Emulation.setTouchEmulationEnabled', { enabled: true });
      const url = `http://127.0.0.1:${server.port}/entries/${entry.dirName}/demo/`;

      let pageLoaded = true;
      const loaded = waitForEvent(cdp, 'Page.loadEventFired', { timeout: 10000 });
      await cdp.send('Page.navigate', { url });
      try {
        await loaded;
      } catch (error) {
        pageLoaded = false;
        check(`${entry.dirName}: page fires load event`, false, error.message);
      }

      if (pageLoaded) {
        await sleep(meta.smoke?.settle_ms ?? 1200);

        const doc = probe.documents().at(-1);
        if (doc) check(`${entry.dirName}: demo page loads with HTTP < 400`, doc.status < 400, `${doc.status} ${doc.url}`);

        const assertions = [
          ...(meta.customElement ? [{ name: `${meta.customElement} is defined`, expression: `!!customElements.get(${JSON.stringify(meta.customElement)})` }] : []),
          ...(meta.smoke?.skip_horizontal ? [] : [{ name: 'no horizontal overflow', expression: horizontalScanExpression(), expected: '' }]),
          ...(meta.smoke?.assertions || []),
        ];

        for (const assertion of assertions) {
          try {
            const value = await cdp.evaluate(assertion.expression);
            const ok = 'expected' in assertion ? value === assertion.expected : !!value;
            check(`${entry.dirName}: ${assertion.name}`, ok, value);
          } catch (error) {
            check(`${entry.dirName}: ${assertion.name}`, false, error.message);
          }
        }

        if (entry.dirName === 'sakuga-button') {
          const runTrustedSubmitClick = async (preventOnHost) => {
            const rectJson = await cdp.evaluate(`(() => {
              document.getElementById('__sakuga-trusted-form')?.remove();
              const form = document.createElement('form');
              form.id = '__sakuga-trusted-form';
              form.style.cssText = 'position:fixed;left:16px;top:16px;z-index:2147483647;margin:0;padding:0;';
              const btn = document.createElement('sakuga-button');
              btn.setAttribute('type', 'submit');
              btn.textContent = 'Go';
              form.append(btn);
              document.body.append(form);
              window.__sakugaTrustedSubmits = 0;
              form.addEventListener('submit', (e) => { e.preventDefault(); window.__sakugaTrustedSubmits++; });
              if (${preventOnHost ? 'true' : 'false'}) {
                btn.addEventListener('click', (e) => e.preventDefault());
              }
              const r = btn.shadowRoot.querySelector('button').getBoundingClientRect();
              return JSON.stringify({ x: r.left + r.width / 2, y: r.top + r.height / 2 });
            })()`);
            const { x, y } = JSON.parse(rectJson);
            await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y });
            await cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x, y, button: 'left', clickCount: 1 });
            await cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x, y, button: 'left', clickCount: 1 });
            await sleep(50);
            const submits = await cdp.evaluate(`(() => {
              const count = window.__sakugaTrustedSubmits;
              document.getElementById('__sakuga-trusted-form')?.remove();
              return count;
            })()`);
            return submits;
          };

          const cancelledSubmits = await runTrustedSubmitClick(true);
          check('sakuga-button: trusted click with host preventDefault cancels form submit', cancelledSubmits === 0, cancelledSubmits);

          const normalSubmits = await runTrustedSubmitClick(false);
          check('sakuga-button: trusted submit click submits form exactly once', normalSubmits === 1, normalSubmits);
        }

        const errors = probe.errors();
        check(`${entry.dirName}: no runtime errors`, errors.length === 0, errors.join(' | ') || undefined);
      }
      probe.reset();
    }

    console.log('\ngallery');
    probe.reset();
    await cdp.send('Emulation.setDeviceMetricsOverride', { width: 1280, height: 900, deviceScaleFactor: 1, mobile: false });
    const galleryLoaded = waitForEvent(cdp, 'Page.loadEventFired', { timeout: 10000 });
    await cdp.send('Page.navigate', { url: `http://127.0.0.1:${server.port}/gallery/` });
    let galleryReady = true;
    try {
      await galleryLoaded;
    } catch (error) {
      galleryReady = false;
      check('gallery: page fires load event', false, error.message);
    }
    if (galleryReady) {
      await sleep(900);
      try {
        const defaultEntryCount = await cdp.evaluate("document.querySelectorAll('.card-entry').length");
        const defaultSourceCount = await cdp.evaluate("document.querySelectorAll('.card-source').length");
        check('gallery: renders every local entry', defaultEntryCount === entryCatalog.length, defaultEntryCount);
        check('gallery: renders frontend-runtime catalog sources (hides asset-pipeline by default)', defaultSourceCount === runtimeSources.length, defaultSourceCount);

        const entriesOnlyCount = await cdp.evaluate(`(() => {
          document.querySelector('.tab[data-layer="entries"]').click();
          return document.querySelectorAll('.card').length;
        })()`);
        check('gallery: entries tab shows only local entries', entriesOnlyCount === entryCatalog.length, entriesOnlyCount);

        const catalogOnlyCount = await cdp.evaluate(`(() => {
          document.querySelector('.tab[data-layer="catalog"]').click();
          return document.querySelectorAll('.card').length;
        })()`);
        check('gallery: catalog tab shows frontend-runtime sources', catalogOnlyCount === runtimeSources.length, catalogOnlyCount);

        if (pipelineSources.length) {
          const withPipelineCount = await cdp.evaluate(`(() => {
            const cb = document.querySelector('#include-pipeline');
            cb.checked = true;
            cb.dispatchEvent(new Event('change', { bubbles: true }));
            return document.querySelectorAll('.card-source').length;
          })()`);
          check('gallery: include-pipeline toggle reveals asset-pipeline items', withPipelineCount === externalCatalog.length, withPipelineCount);

          await cdp.evaluate(`(() => {
            const cb = document.querySelector('#include-pipeline');
            cb.checked = false;
            cb.dispatchEvent(new Event('change', { bubbles: true }));
            document.querySelector('.tab[data-layer="all"]').click();
            return true;
          })()`);
        }

        const nonsense = await cdp.evaluate(`(() => {
          const input = document.querySelector('#search');
          input.value = 'zz-no-such-entry-zz';
          input.dispatchEvent(new Event('input', { bubbles: true }));
          return document.querySelectorAll('.card').length;
        })()`);
        check('gallery: search excludes non-matching items', nonsense === 0, nonsense);

        const zhHit = await cdp.evaluate(`(() => {
          const input = document.querySelector('#search');
          input.value = '数字滚动';
          input.dispatchEvent(new Event('input', { bubbles: true }));
          return [...document.querySelectorAll('.card')].map((el) => el.dataset.id).join(',');
        })()`);
        check('gallery: bilingual trigger search finds ola', zhHit.includes('ola'), zhHit);

        await cdp.evaluate(`(() => {
          const input = document.querySelector('#search');
          input.value = '';
          input.dispatchEvent(new Event('input', { bubbles: true }));
          return true;
        })()`);

        const copyCheck = await cdp.evaluate(`(() => {
          const getInfo = (id) => {
            const card = document.querySelector('.card-source[data-id="' + id + '"]');
            const btn = card?.querySelector('button[data-label="复制安装命令"]');
            const note = card?.querySelector('.install-note');
            return { copy: btn?.dataset.copy || '', note: note?.textContent || '' };
          };
          return JSON.stringify({
            liquidGlass: getInfo('liquid-glass-ui'),
            konva: getInfo('konva'),
          });
        })()`);
        const parsedCopy = JSON.parse(copyCheck);
        check(
          'gallery: liquid-glass-ui copies pure install command and displays install_note',
          parsedCopy.liquidGlass.copy === 'npx shadcn@latest add https://liquidglass.onemorethink.dev/r/liquid-glass.json'
            && parsedCopy.liquidGlass.note.includes('React 19'),
          parsedCopy.liquidGlass.copy,
        );
        check(
          'gallery: konva copies pure install command and displays install_note',
          parsedCopy.konva.copy === 'npm i konva'
            && parsedCopy.konva.note.includes('react-konva'),
          parsedCopy.konva.copy,
        );
      } catch (error) {
        check('gallery: interactive render checks', false, error.message);
      }
      const galleryErrors = probe.errors();
      check('gallery: no runtime errors', galleryErrors.length === 0, galleryErrors.join(' | ') || undefined);
    }
  } finally {
    cdp.close();
  }
} finally {
  await chrome?.close();
  await server.close();
}

console.log(`\n${entries.length} runnable entries, ${fails} failures`);
if (fails) process.exitCode = 1;
