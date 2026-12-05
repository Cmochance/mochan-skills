import fs from 'node:fs';
import path from 'node:path';
import { CDP, collectPageErrors, sleep, startChrome, waitForEvent } from './lib/cdp.mjs';
import { ROOT, readEntries } from './lib/entries.mjs';
import { startStaticServer } from './serve.mjs';

const only = process.argv[2];
const all = readEntries(ROOT);

const parseFailures = all.filter((entry) => entry.parseError);
if (parseFailures.length) {
  for (const entry of parseFailures) console.error(`ERROR ${entry.dirName}: meta.json parse failed: ${entry.parseError}`);
  process.exitCode = 1;
} else {
  await main();
}

async function main() {
  const entries = all.filter((entry) => (
    entry.meta && (!only || entry.dirName === only) && Array.isArray(entry.meta.screenshots) && entry.meta.screenshots.length
  ));

  if (!entries.length) {
    console.log(only ? `no screenshot config for ${only}` : 'no screenshot configs');
    return;
  }

  const server = await startStaticServer({ port: 0 });
  let chrome;
  let failures = 0;
  try {
    chrome = await startChrome();
    const cdp = await CDP.connect(chrome.wsUrl);
    try {
      await cdp.send('Runtime.enable');
      await cdp.send('Page.enable');
      await cdp.send('Log.enable');
      await cdp.send('Network.enable');
      const probe = collectPageErrors(cdp);

      for (const entry of entries) {
        const outDir = path.join(entry.dir, 'previews');
        fs.mkdirSync(outDir, { recursive: true });
        for (const shot of entry.meta.screenshots) {
          if (!/^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(shot.name || '')) throw new Error(`${entry.dirName}: invalid screenshot name ${shot.name}`);
          const label = `${entry.dirName}/${shot.name}`;
          try {
            await shoot(cdp, probe, server, entry, shot, outDir);
          } catch (error) {
            failures++;
            console.error(`FAIL ${label}: ${error.message}`);
          }
        }
      }
    } finally {
      cdp.close();
    }
  } finally {
    await chrome?.close();
    await server.close();
  }
  if (failures) {
    console.error(`${failures} screenshot(s) failed`);
    process.exitCode = 1;
  }
}

async function shoot(cdp, probe, server, entry, shot, outDir) {
  const width = shot.width ?? 800;
  const height = shot.height ?? 500;
  const label = `${entry.dirName}/${shot.name}`;
  probe.reset();
  await cdp.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: shot.scale ?? 1, mobile: !!shot.mobile });
  const url = `http://127.0.0.1:${server.port}/entries/${entry.dirName}/demo/${shot.query || ''}`;
  const loaded = waitForEvent(cdp, 'Page.loadEventFired', { timeout: 10000 });
  await cdp.send('Page.navigate', { url });
  await loaded;
  await sleep(shot.settle_ms ?? 800);
  if (shot.script) await cdp.evaluate(shot.script);
  await sleep(shot.wait_ms ?? 200);

  const doc = probe.documents().at(-1);
  if (doc && doc.status >= 400) throw new Error(`${label}: demo page returned HTTP ${doc.status}, not writing preview`);
  const errors = probe.errors();
  if (errors.length) throw new Error(`${label}: page errors, not writing preview: ${errors.join(' | ')}`);

  const { data } = await cdp.send('Page.captureScreenshot', { format: 'png' });
  const out = path.join(outDir, `${shot.name}.png`);
  fs.writeFileSync(out, Buffer.from(data, 'base64'));
  console.log(`wrote ${path.relative(ROOT, out)}`);
}
