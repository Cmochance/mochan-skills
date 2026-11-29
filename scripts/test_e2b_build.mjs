#!/usr/bin/env node
/**
 * Zero-cost local unit tests for scripts/e2b-build.mjs and Makefile worktree guard.
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { parseCargoTomlBinName, parseTemplateListOutput } from './e2b-build.mjs';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');
const BUILDER = path.join(REPO_ROOT, 'scripts', 'e2b-build.mjs');

function runBuilder(args) {
  return spawnSync('node', [BUILDER, ...args], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
  });
}

test('rejects invalid numeric flags and path traversal inputs (F21)', () => {
  const badCases = [
    ['build', '--skill', 'tri-orchestrator', '--timeout', 'abc', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--timeout', '30', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--timeout', '99999', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--simulate-est-gb', '8.5GB', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--simulate-est-gb', '-1', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--cpu', 'abc', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--cpu', '-1', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--mem', '128', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--bin', '../../outside', '--dry-run'],
    ['build', '--skill', '../outside', '--dry-run'],
    ['build', '--skill', 'tri-orchestrator', '--mode', 'cross-macos', '--dry-run'],
    ['templates', '--tiers', '', '--dry-run'],
  ];
  for (const args of badCases) {
    const res = runBuilder(args);
    assert.notEqual(res.status, 0, `expected failure for ${args.join(' ')}, got stdout=${res.stdout}`);
  }
});

test('selects tiers, check-all mode, and triggers 10GB fallback gate', () => {
  const checkAll = runBuilder(['build', '--skill', 'tri-orchestrator', '--mode', 'check-all', '--dry-run']);
  assert.equal(checkAll.status, 0, checkAll.stderr);
  assert.match(checkAll.stderr, /mode=check-all/);
  assert.match(checkAll.stderr, /tier=m|tier=s/);

  const fallback = runBuilder([
    'build',
    '--skill',
    'tri-orchestrator',
    '--mode',
    'test',
    '--simulate-est-gb',
    '8.0',
    '--dry-run',
  ]);
  assert.equal(fallback.status, 0, fallback.stderr);
  assert.match(fallback.stderr, /10GB DISK GATE TRIGGERED/);
});

test('parseCargoTomlBinName respects sections, comments, and single quotes (F27)', () => {
  assert.equal(
    parseCargoTomlBinName(`
[package]
# name = "commented-out"
crate_name = "wrong"
name = 'pkg-single'
`),
    'pkg-single',
  );
  assert.equal(
    parseCargoTomlBinName(`
[package]
name = "pkg-name"
[[bin]]
# name = "ignored"
name = "actual-bin" # inline comment
`),
    'actual-bin',
  );
  assert.equal(
    parseCargoTomlBinName(`
[workspace]
members = ["a", "b"]
`),
    null,
  );
});

test('parseTemplateListOutput matches project/name exactly without substring false positives (F25)', () => {
  const sample = `
ACCESS    TEMPLATE ID            TEMPLATE NAME                   VCPUS
Private   2z066rogt5t8i46zf7wh   mochans-project/mochan-rust-l   8
Private   11111111111111111111   mochans-project/mochan-rust-small 2
`;
  assert.deepEqual(parseTemplateListOutput(sample), ['mochan-rust-l']);
});

test('Makefile assert_main_repo refuses linked worktree even with inherited GIT_DIR (F28)', () => {
  const gitCommon = spawnSync(
    'git',
    ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-common-dir'],
    { encoding: 'utf8' },
  ).stdout.trim();
  const gitDir = spawnSync(
    'git',
    ['-C', REPO_ROOT, 'rev-parse', '--path-format=absolute', '--git-dir'],
    { encoding: 'utf8' },
  ).stdout.trim();

  if (gitDir !== gitCommon) {
    const res = spawnSync('make', ['-C', REPO_ROOT, 'install-readonly-guard'], {
      encoding: 'utf8',
      env: { ...process.env, GIT_DIR: gitCommon },
    });
    assert.notEqual(res.status, 0, 'install must fail inside linked worktree even with GIT_DIR');
  }
});
