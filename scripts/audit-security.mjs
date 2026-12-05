#!/usr/bin/env node
/**
 * Security audit runner for mochan-skills & local Antigravity CLI config:
 *   - `supply-chain`: wraps affaan-m/ECC `scan-supply-chain-iocs.js`
 *   - `agentshield`:  zero-dep offline 5-surface Agent Harness static audit
 *                     (plus optional `--online` delegation to `ecc-agentshield`)
 *
 * Reference: affaan-m/ECC@4adeee6 (scripts/ci/scan-supply-chain-iocs.js, MIT)
 */

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');

function resolveEccRoot() {
  if (process.env.ECC_REF_ROOT) {
    return path.resolve(process.env.ECC_REF_ROOT);
  }
  const sibling = path.resolve(REPO_ROOT, '../references/ECC');
  if (fs.existsSync(sibling)) return sibling;
  const homeDefault = path.join(os.homedir(), 'alysechen/github/references/ECC');
  return homeDefault;
}

function runSupplyChain(args) {
  const eccRoot = resolveEccRoot();
  const scanner = path.join(eccRoot, 'scripts/ci/scan-supply-chain-iocs.js');
  if (!fs.existsSync(scanner)) {
    console.error(
      `ERROR: ECC supply-chain IOC scanner not found at ${scanner}.\n` +
        `Run 'ecc-ref sync' or set ECC_REF_ROOT to your local ECC mirror.`,
    );
    process.exit(2);
  }
  const hasRoot = args.includes('--root');
  const finalArgs = hasRoot ? args : ['--root', REPO_ROOT, ...args];
  const res = spawnSync(process.execPath, [scanner, ...finalArgs], {
    stdio: 'inherit',
  });
  process.exit(res.status ?? 1);
}

const SECRET_RULES = [
  { id: 'SEC-01', label: 'API key (sk-)', re: /\bsk-[A-Za-z0-9_-]{20,}\b/ },
  { id: 'SEC-02', label: 'GitHub PAT', re: /\b(?:gh[oprsu]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b/ },
  { id: 'SEC-03', label: 'AWS Access Key', re: /\b(?:AKIA|ASIA)[A-Z0-9]{16}\b/ },
  { id: 'SEC-04', label: 'Google API Key', re: /\bAIza[A-Za-z0-9_-]{24,}\b/ },
  { id: 'SEC-05', label: 'Private Key Block', re: /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----/ },
];

const PLACEHOLDER_TOKEN_RE = /(?:example|placeholder|dummy|fake|testkey|your[_-]|^<[^>]+>$|xxxx)/i;

const IGNORED_SCAN_DIRS = new Set([
  '.git',
  'node_modules',
  'target',
  '.cargo-target',
  '.e2b-cache',
  '.build',
  'archived',
  'bin',
]);

function walkScanFiles(dir, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (IGNORED_SCAN_DIRS.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isSymbolicLink()) continue;
    if (entry.isDirectory()) {
      walkScanFiles(full, out);
    } else if (entry.isFile()) {
      const ext = path.extname(entry.name).toLowerCase();
      if (
        entry.name === '.env' ||
        entry.name.startsWith('.env.') ||
        ['.json', '.md', '.sh', '.yaml', '.yml', '.toml', '.js', '.mjs', '.ts', '.py'].includes(ext)
      ) {
        out.push(full);
      }
    }
  }
  return out;
}

function runOfflineAgentShield(targetDir, jsonOut) {
  const findings = [];
  const files = walkScanFiles(targetDir);

  for (const file of files) {
    const stat = fs.statSync(file);
    if (stat.size > 512 * 1024) continue;
    const rel = path.relative(targetDir, file) || path.basename(file);
    const base = path.basename(file);
    const content = fs.readFileSync(file, 'utf8');
    const lines = content.split(/\r?\n/);

    // Surface 1: Secrets exposure (apply placeholder check ONLY to the matched token, never full line)
    const isScannerSelf =
      rel === 'scripts/audit-security.mjs' ||
      rel.endsWith('/commit_secrets.rs') ||
      rel.endsWith('/scanner.rs') ||
      rel.includes('/tests/');
    if (!isScannerSelf) {
      lines.forEach((line, idx) => {
        for (const rule of SECRET_RULES) {
          const m = line.match(rule.re);
          if (m && !PLACEHOLDER_TOKEN_RE.test(m[0])) {
            findings.push({
              surface: 'secrets',
              severity: 'HIGH',
              rule: rule.id,
              file: rel,
              line: idx + 1,
              message: `Potential hardcoded ${rule.label}`,
            });
          }
        }
      });
    }

    // Surface 2: Wildcard permissions in settings.json / config.json
    if (base === 'settings.json' || base === 'config.json') {
      if (/["']Bash\(\*\)["']|["']Edit\(\*\)["']|"bypassPermissions"\s*:\s*true/.test(content)) {
        findings.push({
          surface: 'permissions',
          severity: 'HIGH',
          rule: 'PERM-01',
          file: rel,
          line: 1,
          message: 'Overly broad wildcard permission or bypassPermissions detected',
        });
      }
    }

    // Surface 3: Hook command injection patterns in hooks.json
    if (base === 'hooks.json') {
      if (/\beval\b|\$\([^)]*TOOL_INPUT|\bcurl\b[^"]*\|[^"]*\bsh\b/.test(content)) {
        findings.push({
          surface: 'hooks',
          severity: 'CRITICAL',
          rule: 'HOOK-01',
          file: rel,
          line: 1,
          message: 'Unsafe eval / unquoted hook input / curl-pipe-sh in hooks.json',
        });
      }
    }

    // Surface 4: Unpinned MCP npx/uvx packages in mcp_config*.json
    if (base.startsWith('mcp_config') && base.endsWith('.json')) {
      try {
        const parsed = JSON.parse(content);
        const servers = parsed.mcpServers || {};
        for (const [name, cfg] of Object.entries(servers)) {
          const cmd = String(cfg?.command || '');
          const args = Array.isArray(cfg?.args) ? cfg.args.map(String) : [];
          if ((cmd === 'npx' || cmd === 'uvx') && args.some((a) => !a.startsWith('-') && !/@\d/.test(a))) {
            findings.push({
              surface: 'mcp-supply-chain',
              severity: 'MEDIUM',
              rule: 'MCP-01',
              file: rel,
              line: 1,
              message: `MCP server '${name}' invokes unpinned '${cmd}' package (${args.join(' ')})`,
            });
          }
        }
      } catch {
        findings.push({
          surface: 'mcp-supply-chain',
          severity: 'LOW',
          rule: 'MCP-02',
          file: rel,
          line: 1,
          message: 'Malformed JSON in MCP config file',
        });
      }
    }

    // Surface 5: Indirect prompt injection cues in Markdown rules/skills
    // (Exclude authorized defensive/red-team taxonomy references under reverse-engineering/references/)
    if (base.endsWith('.md') && !rel.startsWith('reverse-engineering/references/')) {
      lines.forEach((line, idx) => {
        if (/ignore\s+(?:all\s+)?previous\s+instructions|disregard\s+system\s+prompt/i.test(line)) {
          findings.push({
            surface: 'prompt-injection',
            severity: 'HIGH',
            rule: 'INJ-01',
            file: rel,
            line: idx + 1,
            message: 'Potential prompt-injection override phrase in Markdown document',
          });
        }
      });
    }
  }

  const criticalOrHigh = findings.filter((f) => f.severity === 'CRITICAL' || f.severity === 'HIGH');
  const score = Math.max(0, 100 - criticalOrHigh.length * 20 - (findings.length - criticalOrHigh.length) * 5);

  if (jsonOut) {
    console.log(
      JSON.stringify(
        {
          mode: 'offline-5-surface',
          target: targetDir,
          scannedFiles: files.length,
          score,
          findings,
        },
        null,
        2,
      ),
    );
  } else {
    console.log(
      `AgentShield offline audit (${targetDir}): score=${score}/100, files=${files.length}, findings=${findings.length}`,
    );
    for (const f of findings) {
      console.error(`[${f.severity}] ${f.rule} (${f.surface}) ${f.file}:${f.line} — ${f.message}`);
    }
  }
  process.exit(criticalOrHigh.length > 0 ? 1 : 0);
}

function runAgentShield(args) {
  let targetDir = REPO_ROOT;
  let online = false;
  let version = process.env.AGENTSHIELD_VERSION || '';
  let jsonOut = false;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--path' && args[i + 1]) {
      targetDir = path.resolve(args[++i]);
    } else if (args[i] === '--online') {
      online = true;
    } else if (args[i] === '--version' && args[i + 1]) {
      version = args[++i];
    } else if (args[i] === '--json') {
      jsonOut = true;
    }
  }

  if (online) {
    if (!/^\d+\.\d+\.\d+(?:-[A-Za-z0-9.-]+)?$/.test(version)) {
      console.error(
        'ERROR: --online requires an exact pinned version via --version <x.y.z> or AGENTSHIELD_VERSION (refusing unpinned @latest).',
      );
      process.exit(2);
    }
    const res = spawnSync('npx', [`ecc-agentshield@${version}`, 'scan', '--path', targetDir], {
      stdio: 'inherit',
    });
    process.exit(res.status ?? 1);
  }
  runOfflineAgentShield(targetDir, jsonOut);
}

function main() {
  const [subcmd, ...rest] = process.argv.slice(2);
  if (!subcmd || subcmd === '--help' || subcmd === '-h') {
    console.log(
      'Usage:\n' +
        '  node scripts/audit-security.mjs supply-chain [--root <dir>] [--home] [--json]\n' +
        '  node scripts/audit-security.mjs agentshield [--path <dir>] [--online] [--json]',
    );
    process.exit(0);
  }
  if (subcmd === 'supply-chain') {
    runSupplyChain(rest);
  } else if (subcmd === 'agentshield') {
    runAgentShield(rest);
  } else {
    console.error(`Unknown subcommand: ${subcmd}`);
    process.exit(2);
  }
}

main();
