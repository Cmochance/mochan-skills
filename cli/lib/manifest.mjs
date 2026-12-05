import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

export const DEFAULT_PKG_ROOT = path.resolve(__dirname, '../..');
export const SUPPORTED_TARGETS = Object.freeze(['agy', 'claude', 'codex', 'cursor']);
export const VALID_KINDS = Object.freeze(['plugin', 'cli-skill', 'script-skill', 'doc-skill']);
export const VALID_BIN_KINDS = Object.freeze(['cli', 'hook']);

const SAFE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]*$/;
const SAFE_PKG_RE = /^(?:@[a-z0-9-~][a-z0-9-._~]*\/)?[a-z0-9-~][a-z0-9-._~]*$/;

export function isSafeId(value) {
  return typeof value === 'string' && SAFE_ID_RE.test(value) && value !== '.' && value !== '..';
}

export function isSafeRelativePath(value) {
  if (typeof value !== 'string' || value.length === 0) return false;
  if (value.includes('\0') || value.includes('\\')) return false;
  if (value.startsWith('/') || /^[A-Za-z]:/.test(value)) return false;
  const parts = value.split('/');
  return parts.every((seg) => seg.length > 0 && seg !== '.' && seg !== '..');
}

export function validateManifestData(data) {
  const errors = [];
  if (!data || typeof data !== 'object' || Array.isArray(data)) {
    return ['manifest root must be a JSON object'];
  }
  if (data.schemaVersion !== 1) {
    errors.push(`unsupported schemaVersion: ${String(data.schemaVersion)} (expected 1)`);
  }
  if (typeof data.packageName !== 'string' || !SAFE_PKG_RE.test(data.packageName)) {
    errors.push(`invalid packageName: ${String(data.packageName)}`);
  }

  const platformKeys = new Set();
  if (!data.platforms || typeof data.platforms !== 'object' || Array.isArray(data.platforms)) {
    errors.push('platforms must be an object');
  } else {
    for (const [key, meta] of Object.entries(data.platforms)) {
      if (!isSafeId(key)) {
        errors.push(`invalid platform key: ${key}`);
        continue;
      }
      platformKeys.add(key);
      if (!meta || typeof meta !== 'object' || Array.isArray(meta)) {
        errors.push(`platform '${key}' metadata must be an object`);
        continue;
      }
      if (!SAFE_PKG_RE.test(String(meta.packageName || ''))) {
        errors.push(`platform '${key}' has invalid packageName: ${String(meta.packageName)}`);
      }
      if (!['darwin', 'linux', 'win32'].includes(meta.os)) {
        errors.push(`platform '${key}' has invalid os: ${String(meta.os)}`);
      }
      if (!['arm64', 'x64'].includes(meta.cpu)) {
        errors.push(`platform '${key}' has invalid cpu: ${String(meta.cpu)}`);
      }
      if (meta.libc !== undefined && !['glibc', 'musl'].includes(meta.libc)) {
        errors.push(`platform '${key}' has invalid libc: ${String(meta.libc)}`);
      }
      if (typeof meta.rustTarget !== 'string' || !meta.rustTarget) {
        errors.push(`platform '${key}' missing rustTarget`);
      }
      if (meta.exeExt !== '' && meta.exeExt !== '.exe') {
        errors.push(`platform '${key}' has invalid exeExt: ${String(meta.exeExt)}`);
      }
    }
  }

  const binaryMap = new Map();
  if (!data.binaries || typeof data.binaries !== 'object' || Array.isArray(data.binaries)) {
    errors.push('binaries must be an object');
  } else {
    for (const [name, meta] of Object.entries(data.binaries)) {
      if (!isSafeId(name)) {
        errors.push(`invalid binary name: ${name}`);
        continue;
      }
      binaryMap.set(name, meta);
      if (!meta || typeof meta !== 'object' || Array.isArray(meta)) {
        errors.push(`binary '${name}' must be an object`);
        continue;
      }
      if (!isSafeId(String(meta.module || ''))) {
        errors.push(`binary '${name}' has invalid module: ${String(meta.module)}`);
      }
      if (!isSafeRelativePath(meta.manifestPath)) {
        errors.push(`binary '${name}' has unsafe manifestPath: ${String(meta.manifestPath)}`);
      }
      if (!VALID_BIN_KINDS.includes(meta.kind)) {
        errors.push(`binary '${name}' has invalid kind: ${String(meta.kind)}`);
      }
      if (typeof meta.globalBin !== 'boolean') {
        errors.push(`binary '${name}' missing boolean globalBin`);
      }
      if (!Array.isArray(meta.platforms) || meta.platforms.length === 0) {
        errors.push(`binary '${name}' must declare at least one platform`);
      } else {
        for (const p of meta.platforms) {
          if (!platformKeys.has(p)) {
            errors.push(`binary '${name}' references unknown platform '${p}'`);
          }
        }
      }
    }
  }

  const moduleIds = new Set();
  const skillNames = new Set();
  const referencedBins = new Set();
  if (!Array.isArray(data.modules) || data.modules.length === 0) {
    errors.push('modules must be a non-empty array');
  } else {
    for (const mod of data.modules) {
      if (!mod || typeof mod !== 'object' || Array.isArray(mod)) {
        errors.push('module entry must be an object');
        continue;
      }
      const id = String(mod.id || '');
      if (!isSafeId(id)) {
        errors.push(`invalid module id: ${id}`);
        continue;
      }
      if (moduleIds.has(id)) {
        errors.push(`duplicate module id: ${id}`);
      }
      moduleIds.add(id);

      if (!VALID_KINDS.includes(mod.kind)) {
        errors.push(`module '${id}' has invalid kind: ${String(mod.kind)}`);
      }
      if (!isSafeRelativePath(mod.sourceDir)) {
        errors.push(`module '${id}' has unsafe sourceDir: ${String(mod.sourceDir)}`);
      }
      if (!Array.isArray(mod.include) || mod.include.length === 0) {
        errors.push(`module '${id}' must declare non-empty include list`);
      } else {
        for (const inc of mod.include) {
          if (!isSafeRelativePath(inc)) {
            errors.push(`module '${id}' has unsafe include path: ${String(inc)}`);
          }
        }
      }

      if (mod.kind === 'plugin') {
        if (mod.skillName !== null && mod.skillName !== undefined) {
          errors.push(`plugin '${id}' must have skillName: null`);
        }
      } else {
        if (!isSafeId(mod.skillName)) {
          errors.push(`skill module '${id}' has invalid skillName: ${String(mod.skillName)}`);
        } else if (skillNames.has(mod.skillName)) {
          errors.push(`duplicate skillName '${mod.skillName}' on module '${id}'`);
        } else {
          skillNames.add(mod.skillName);
        }
      }

      if (!Array.isArray(mod.targets) || mod.targets.length === 0) {
        errors.push(`module '${id}' must declare non-empty targets`);
      } else {
        for (const t of mod.targets) {
          if (!SUPPORTED_TARGETS.includes(t)) {
            errors.push(`module '${id}' references unsupported target '${t}'`);
          }
        }
      }

      if (!Array.isArray(mod.platforms) || mod.platforms.length === 0) {
        errors.push(`module '${id}' must declare non-empty platforms`);
      } else {
        for (const p of mod.platforms) {
          if (!platformKeys.has(p)) {
            errors.push(`module '${id}' references unknown platform '${p}'`);
          }
        }
      }

      if (!Array.isArray(mod.binaries)) {
        errors.push(`module '${id}' binaries must be an array`);
      } else {
        for (const binName of mod.binaries) {
          const bmeta = binaryMap.get(binName);
          if (!bmeta) {
            errors.push(`module '${id}' references unknown binary '${binName}'`);
            continue;
          }
          referencedBins.add(binName);
          if (bmeta.module !== id) {
            errors.push(`binary '${binName}' declares module '${bmeta.module}' but is listed under '${id}'`);
          }
          for (const p of mod.platforms || []) {
            if (!Array.isArray(bmeta.platforms) || !bmeta.platforms.includes(p)) {
              errors.push(`module '${id}' claims platform '${p}' but binary '${binName}' does not`);
            }
          }
        }
      }

      if (mod.agents !== undefined) {
        if (!Array.isArray(mod.agents)) {
          errors.push(`module '${id}' agents must be an array`);
        } else {
          for (const ag of mod.agents) {
            if (!isSafeRelativePath(ag)) {
              errors.push(`module '${id}' has unsafe agent path: ${String(ag)}`);
            }
          }
        }
      }

      if (mod.scriptBins !== undefined) {
        if (!Array.isArray(mod.scriptBins)) {
          errors.push(`module '${id}' scriptBins must be an array`);
        } else {
          for (const sb of mod.scriptBins) {
            if (!sb || !isSafeId(String(sb.name || ''))) {
              errors.push(`module '${id}' has invalid scriptBin name`);
            }
            if (!isSafeRelativePath(sb?.entry)) {
              errors.push(`module '${id}' has unsafe scriptBin entry: ${String(sb?.entry)}`);
            }
            if (!['sh', 'python3', 'node'].includes(sb?.runtime)) {
              errors.push(`module '${id}' has invalid scriptBin runtime: ${String(sb?.runtime)}`);
            }
          }
        }
      }
    }
  }

  for (const binName of binaryMap.keys()) {
    if (!referencedBins.has(binName)) {
      errors.push(`orphan binary '${binName}' is not referenced by any module`);
    }
  }

  if (!data.profiles || typeof data.profiles !== 'object' || Array.isArray(data.profiles)) {
    errors.push('profiles must be an object');
  } else {
    for (const [profileName, ids] of Object.entries(data.profiles)) {
      if (!isSafeId(profileName)) {
        errors.push(`invalid profile name: ${profileName}`);
      }
      if (!Array.isArray(ids) || ids.length === 0) {
        errors.push(`profile '${profileName}' must be a non-empty array`);
        continue;
      }
      const seen = new Set();
      for (const id of ids) {
        if (!moduleIds.has(id)) {
          errors.push(`profile '${profileName}' references unknown module '${id}'`);
        }
        if (seen.has(id)) {
          errors.push(`profile '${profileName}' contains duplicate module '${id}'`);
        }
        seen.add(id);
      }
    }
  }

  return errors;
}

export function loadManifest(pkgRoot = DEFAULT_PKG_ROOT) {
  const manifestPath = path.join(pkgRoot, 'manifests', 'modules.json');
  const raw = fs.readFileSync(manifestPath, 'utf8');
  const data = JSON.parse(raw);
  const errors = validateManifestData(data);
  if (errors.length > 0) {
    throw new Error(`Invalid manifests/modules.json:\n  - ${errors.join('\n  - ')}`);
  }
  return data;
}

export function loadPackageMeta(pkgRoot = DEFAULT_PKG_ROOT) {
  const pkgPath = path.join(pkgRoot, 'package.json');
  return JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
}

export function getModuleMap(manifest) {
  const map = new Map();
  for (const mod of manifest.modules) {
    map.set(mod.id, mod);
  }
  return map;
}
