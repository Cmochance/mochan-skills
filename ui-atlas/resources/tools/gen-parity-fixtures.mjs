#!/usr/bin/env node
/**
 * Generates frozen atlas fixtures and Node query.mjs expected outputs for Rust
 * parity integration tests under `ui-atlas/rust/tests/fixtures/`.
 *
 * Zero external dependencies.
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { runCli } from './query.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const RESOURCES_ROOT = path.resolve(__dirname, '..');
const FIXTURES_ROOT = path.resolve(RESOURCES_ROOT, '..', 'rust', 'tests', 'fixtures');
const ATLAS_DIR = path.join(FIXTURES_ROOT, 'atlas');
const EXPECTED_DIR = path.join(FIXTURES_ROOT, 'expected');

export const PARITY_CASES = [
  { name: 'status_text', argv: ['status'] },
  { name: 'status_json', argv: ['status', '--json'] },
  { name: 'find_number_scroll', argv: ['find', '数字滚动'] },
  { name: 'find_ui_transition', argv: ['find', 'UI 过渡动画'] },
  { name: 'find_domain_motion_react', argv: ['find', '--domain', 'motion', '--framework', 'react'] },
  { name: 'find_domain_graphics_slot', argv: ['find', '--domain', 'graphics', '--slot', 'interactive-2d-canvas'] },
  { name: 'find_blender_hidden', argv: ['find', 'blender'] },
  { name: 'find_blender_include_pipeline', argv: ['find', 'blender', '--include-pipeline'] },
  { name: 'find_scope_pipeline_tiebreak', argv: ['find', '--scope', 'asset-pipeline'] },
  { name: 'find_domain_motion_preferred_tiebreak', argv: ['find', '--domain', 'motion', '--status', 'preferred'] },
  { name: 'find_layer_entries', argv: ['find', '--layer', 'entries'] },
  { name: 'find_status_preferred_json', argv: ['find', '--status', 'preferred', '--json'] },
  { name: 'find_liquid_glass_limit_1', argv: ['find', '液态玻璃', '--limit', '1'] },
  { name: 'find_fullwidth_separators', argv: ['find', '弹簧动效，手势动画、布局过渡'] },
  { name: 'find_ws_feff', argv: ['find', 'react\uFEFFmotion'] },
  { name: 'find_ws_0085', argv: ['find', 'react\u0085motion'] },
  { name: 'find_ws_3000', argv: ['find', 'react\u3000motion'] },
  { name: 'find_limit_float_int', argv: ['find', '--limit', '1.0'] },
  { name: 'find_limit_exp', argv: ['find', '--limit', '1e1'] },
  { name: 'find_limit_hex', argv: ['find', '--limit', '0x2'] },
  { name: 'show_motion_text', argv: ['show', 'motion'] },
  { name: 'show_motion_json', argv: ['show', 'motion', '--json'] },
  { name: 'show_liquid_glass_text', argv: ['show', 'liquid-glass-ui'] },
  { name: 'show_konva_text', argv: ['show', 'konva'] },
  { name: 'show_sakuga_button_text', argv: ['show', 'sakuga-button'] },
  { name: 'show_sakuga_button_json', argv: ['show', 'sakuga-button', '--json'] },
  { name: 'neg_unknown_command', argv: ['unknown-cmd'] },
  { name: 'neg_show_missing_id', argv: ['show', 'does-not-exist-xyz'] },
  { name: 'neg_find_limit_zero', argv: ['find', '--limit', '0'] },
  { name: 'neg_find_limit_abc', argv: ['find', '--limit', 'abc'] },
  { name: 'neg_find_limit_inf', argv: ['find', '--limit', '1e400'] },
  { name: 'neg_find_limit_empty', argv: ['find', '--limit', ''] },
];

export function captureNodeCase(argv, root) {
  const stdoutLines = [];
  const stderrLines = [];
  const exitCode = runCli(argv, {
    root,
    stdout: (msg) => stdoutLines.push(String(msg)),
    stderr: (msg) => stderrLines.push(String(msg)),
  });
  return {
    exitCode,
    stdout: stdoutLines.length ? `${stdoutLines.join('\n')}\n` : '',
    stderr: stderrLines.length ? `${stderrLines.join('\n')}\n` : '',
  };
}

function main() {
  fs.mkdirSync(ATLAS_DIR, { recursive: true });
  fs.mkdirSync(EXPECTED_DIR, { recursive: true });

  for (const file of ['index.json', 'llms.txt']) {
    fs.copyFileSync(path.join(RESOURCES_ROOT, file), path.join(ATLAS_DIR, file));
  }

  // Clean stale expected files before writing fresh ones
  for (const entry of fs.readdirSync(EXPECTED_DIR)) {
    fs.rmSync(path.join(EXPECTED_DIR, entry), { force: true });
  }

  const manifest = [];
  for (const tc of PARITY_CASES) {
    const out = captureNodeCase(tc.argv, ATLAS_DIR);
    fs.writeFileSync(path.join(EXPECTED_DIR, `${tc.name}.stdout`), out.stdout, 'utf8');
    fs.writeFileSync(path.join(EXPECTED_DIR, `${tc.name}.stderr`), out.stderr, 'utf8');
    manifest.push({
      name: tc.name,
      argv: tc.argv,
      exitCode: out.exitCode,
    });
  }

  fs.writeFileSync(
    path.join(EXPECTED_DIR, 'cases.json'),
    `${JSON.stringify(manifest, null, 2)}\n`,
    'utf8',
  );

  console.log(`Generated ${manifest.length} parity fixture case(s) into ${path.relative(process.cwd(), FIXTURES_ROOT)}`);
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main();
}
