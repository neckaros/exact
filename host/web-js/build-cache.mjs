// Content-addressed build caches and resident `exact-web-js compile-serve`
// client shared by `host/web-js/build.mjs` (`web-build`) and the JS dev loop.
// Every cache is bounded, written atomically, tolerates corrupt entries by
// treating them as misses, and is bypassed completely when `EXACT_NO_CACHE=1`.

import { spawn } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import {
  cpSync, existsSync, lstatSync, mkdirSync, readdirSync, readFileSync,
  readlinkSync, realpathSync, renameSync, rmSync, statSync, symlinkSync, writeFileSync,
} from 'node:fs';
import { basename, dirname, relative, resolve, sep } from 'node:path';
import { appSourceFiles } from '../../scripts/app-imports.mjs';
import { applySiteBase, HOST_WEB_GLUE, localImports, writeFalse } from './glue.mjs';

const SCHEMA_VERSION = 1;
const LIMITS = {
  writers: 512,
  'page-style': 32,
  'host-modules': 64,
  grants: 128,
  typecheck: 32,
  plans: 48,
};
const MAX_MEM = 256;

const sharedMem = {
  compilerHash: new Map(),
  staticText: new Map(),
  fileSha: new Map(),
  hostImports: new Map(),
};

function memGet(map, key) {
  if (!map.has(key)) return undefined;
  const val = map.get(key);
  map.delete(key);
  map.set(key, val);
  return val;
}

function memSet(map, key, val) {
  map.delete(key);
  map.set(key, val);
  if (map.size > MAX_MEM) {
    const first = map.keys().next().value;
    if (first !== undefined) map.delete(first);
  }
}

export function cacheDisabled(env = process.env) {
  const flag = env?.EXACT_NO_CACHE;
  return flag !== undefined && flag !== '' && flag !== '0';
}

export function cacheRoot(root, env = process.env) {
  if (cacheDisabled(env)) return null;
  if (env?.EXACT_WEB_CACHE_DIR) return resolve(env.EXACT_WEB_CACHE_DIR);
  const target = env?.CARGO_TARGET_DIR ? resolve(env.CARGO_TARGET_DIR) : resolve(root, 'target');
  return resolve(target, 'web-js-cache');
}

const sha = (...parts) => {
  const h = createHash('sha256');
  for (const p of parts) {
    if (p == null) continue;
    h.update(typeof p === 'string' || Buffer.isBuffer(p) || p instanceof Uint8Array ? p : String(p));
    h.update('\0');
  }
  return h.digest('hex');
};

function fileSha(path, useStatCache = false) {
  try {
    const st = statSync(path);
    if (!st.isFile()) return null;
    if (useStatCache && Date.now() - st.mtimeMs >= 2000) {
      const stamp = `${st.size}:${st.mtimeMs}:${st.ctimeMs}:${st.ino}`;
      const hit = memGet(sharedMem.fileSha, path);
      if (hit && hit.stamp === stamp) return hit.digest;
      const digest = createHash('sha256').update(readFileSync(path)).digest('hex');
      memSet(sharedMem.fileSha, path, { stamp, digest });
      return digest;
    }
    return createHash('sha256').update(readFileSync(path)).digest('hex');
  } catch { return null; }
}

function readJsonSafe(path) {
  try { return JSON.parse(readFileSync(path, 'utf8')); }
  catch { return null; }
}

function writeAtomic(path, content) {
  const dir = dirname(path);
  const tmp = `${path}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`;
  try {
    mkdirSync(dir, { recursive: true });
    writeFileSync(tmp, content);
    renameSync(tmp, path);
  } catch {
    rmSync(tmp, { force: true });
  }
}

function pruneBucket(dir, maxEntries) {
  try {
    const names = readdirSync(dir).filter(n => !n.endsWith('.tmp'));
    if (names.length <= maxEntries) return;
    const dated = names.map(name => {
      const full = resolve(dir, name);
      try { return { full, mtime: statSync(full).mtimeMs }; }
      catch { return { full, mtime: 0 }; }
    }).sort((a, b) => a.mtime - b.mtime);
    const drop = dated.length - Math.floor(maxEntries * 0.8);
    for (let i = 0; i < drop; i++) rmSync(dated[i].full, { recursive: true, force: true });
  } catch { /* best-effort pruning */ }
}

/** Stable content digest of an executable/file, cached in memory by (path, size, mtimeMs). */
export function compilerFingerprint(compiler) {
  if (!compiler?.cmd) return 'none';
  if (compiler.pre?.length) {
    return sha('pre', compiler.cmd, JSON.stringify(compiler.pre));
  }
  try {
    const real = realpathSync.native(compiler.cmd);
    const st = statSync(real);
    const tag = `${real}:${st.size}:${st.mtimeMs}`;
    let digest = memGet(sharedMem.compilerHash, tag);
    if (!digest) {
      digest = createHash('sha256').update(readFileSync(real)).digest('hex');
      memSet(sharedMem.compilerHash, tag, digest);
    }
    return digest;
  } catch {
    return sha('raw', compiler.cmd);
  }
}

function hashPaths(paths, useStatCache = false) {
  const h = createHash('sha256');
  for (const p of paths) {
    h.update(p);
    h.update('\0');
    const d = useStatCache ? fileSha(p, true) : null;
    if (d !== null) {
      h.update(d);
    } else {
      try { h.update(readFileSync(p)); } catch { h.update('<missing>'); }
    }
    h.update('\0');
  }
  return h.digest('hex');
}

function toolDigestWriters(root) {
  return hashPaths([
    resolve(root, 'host/web-js/writers.mjs'),
    resolve(root, 'js/bake/src/__exact_portable.mjs'),
  ], true);
}

function toolDigestPageStyle(root) {
  return hashPaths([resolve(root, 'host/web-js/page-style.mjs')], true);
}

function collectHostImports(root, entryRel) {
  const cacheKey = `${root}\0${entryRel}`;
  const cached = memGet(sharedMem.hostImports, cacheKey);
  if (cached) {
    const now = Date.now();
    let fresh = true;
    for (const [full, prevStamp] of cached.stamps) {
      try {
        const st = statSync(full);
        if (!st.isFile() || now - st.mtimeMs < 2000 || `${st.size}:${st.mtimeMs}:${st.ctimeMs}:${st.ino}` !== prevStamp) {
          fresh = false;
          break;
        }
      } catch {
        fresh = false;
        break;
      }
    }
    if (fresh) return cached.files;
  }
  const pending = [entryRel];
  const seen = new Set();
  const parser = new Bun.Transpiler({ loader: 'js' });
  while (pending.length) {
    const file = pending.pop();
    if (seen.has(file)) continue;
    seen.add(file);
    const full = resolve(root, file);
    let src;
    try { src = readFileSync(full, 'utf8'); } catch { continue; }
    for (const req of parser.scanImports(src)) {
      if (req.path.startsWith('.')) {
        pending.push(relative(root, resolve(dirname(full), req.path)));
      }
    }
  }
  const files = [...seen].sort();
  const stamps = [];
  let cacheable = true;
  const now = Date.now();
  for (const rel of files) {
    const full = resolve(root, rel);
    try {
      const st = statSync(full);
      if (!st.isFile() || now - st.mtimeMs < 2000) { cacheable = false; break; }
      stamps.push([full, `${st.size}:${st.mtimeMs}:${st.ctimeMs}:${st.ino}`]);
    } catch { cacheable = false; break; }
  }
  if (cacheable) memSet(sharedMem.hostImports, cacheKey, { files, stamps });
  return files;
}

function listTreeFiles(dir, base = dir, out = []) {
  let entries;
  try { entries = readdirSync(dir, { withFileTypes: true }); } catch { return out; }
  entries.sort((a, b) => a.name.localeCompare(b.name));
  for (const entry of entries) {
    const full = resolve(dir, entry.name);
    const rel = relative(base, full).split(sep).join('/');
    if (entry.isSymbolicLink()) {
      try { out.push([rel, 'link', readlinkSync(full)]); } catch { /* skip */ }
    } else if (entry.isDirectory()) {
      listTreeFiles(full, base, out);
    } else if (entry.isFile()) {
      try {
        const st = statSync(full);
        out.push([rel, 'file', st.size, createHash('sha256').update(readFileSync(full)).digest('hex')]);
      } catch { /* skip */ }
    }
  }
  return out;
}

function hashDirectoryFiles(dir) {
  return sha(JSON.stringify(listTreeFiles(dir)));
}

function verifyPackageInputs(pkgInputs) {
  for (const item of pkgInputs ?? []) {
    if (item.kind === 'link') {
      try {
        const st = lstatSync(item.path);
        const link = st.isSymbolicLink() ? readlinkSync(item.path) : null;
        if (link !== item.target) return false;
      } catch {
        if (item.target !== null) return false;
      }
    } else if (item.kind === 'dir') {
      if (hashDirectoryFiles(item.path) !== item.digest) return false;
    } else if (item.kind === 'file') {
      if (fileSha(item.path) !== item.digest) return false;
    } else if (item.kind === 'absent') {
      if (existsSync(item.path)) return false;
    }
  }
  return true;
}

function snapshotPathStat(path, knownSha = null) {
  try {
    const ls = lstatSync(path);
    const link = ls.isSymbolicLink() ? readlinkSync(path) : null;
    if (ls.isFile() || (ls.isSymbolicLink() && statSync(path).isFile())) {
      return { exists: true, kind: 'file', link, sha256: knownSha ?? fileSha(path, true) };
    }
    return { exists: true, kind: 'other', link, sha256: null };
  } catch {
    return { exists: false, kind: 'missing', link: null, sha256: null };
  }
}

function verifyPathSnap(path, expected) {
  const actual = snapshotPathStat(path);
  return actual.exists === expected.exists
    && actual.kind === expected.kind
    && actual.link === expected.link
    && actual.sha256 === expected.sha256;
}

function snapshotStringsDir(appDir) {
  const dir = resolve(appDir, 'strings');
  let entries;
  try { entries = readdirSync(dir, { withFileTypes: true }); }
  catch { return null; }
  const files = entries
    .filter(e => e.name.endsWith('.json'))
    .map(e => e.name)
    .sort()
    .map(name => [name, fileSha(resolve(dir, name))]);
  return files;
}

function copyTree(from, to) {
  mkdirSync(to, { recursive: true });
  cpSync(from, to, { recursive: true, force: true });
}

/** Read a repo host file as UTF-8, cached in memory by `(path, mtimeMs, size)`. */
export function readHostText(path, useCache = true) {
  if (!useCache) return readFileSync(path, 'utf8');
  try {
    const st = statSync(path);
    const hit = memGet(sharedMem.staticText, path);
    if (hit && hit.mtimeMs === st.mtimeMs && hit.size === st.size) return hit.text;
    const text = readFileSync(path, 'utf8');
    memSet(sharedMem.staticText, path, { mtimeMs: st.mtimeMs, size: st.size, text });
    return text;
  } catch {
    return readFileSync(path, 'utf8');
  }
}

// Generated `.gen` JS files that external callers or tests inspect on disk.
const PINNED_GEN_FILES = new Set([
  'rt.js', 'main.js', 'draw.js', 'ts-data.js', 'focus.js', 'page-checkpoint.js',
  'language-assets.js', 'admission-data.js', 'grant-admission.js',
  'ts-fetch-refused.js', 'navigation.js', 'grant-network.js',
  'gpu-glue.js', 'gpu-modules.js',
]);

/** In-memory staging layer for `.gen/*.js` host modules so `build.mjs` avoids
 * ~160 synchronous `writeFileSync` calls per build while exposing identical
 * module IDs (`resolve(gen, name)`) to Rolldown, `writers`, and `cutSheet`. */
export function createVirtualGen(root, here, gen, useCache = true) {
  const realGen = realpathSync.native(gen);
  const files = new Map();
  const dirMatches = new Map([[gen, true], [realGen, true]]);
  const readSrc = p => readHostText(p, useCache);

  const isGenDir = dir => {
    const cached = dirMatches.get(dir);
    if (cached !== undefined) return cached;
    let same = false;
    try { same = realpathSync.native(dir) === realGen; } catch { /* non-existent or virtual */ }
    dirMatches.set(dir, same);
    return same;
  };

  const nameOfId = id => {
    if (typeof id !== 'string') return null;
    const dir = dirname(id);
    if (dir === id || !isGenDir(dir)) return null;
    const rest = basename(id);
    return rest && !rest.includes('/') && !rest.includes('\\') ? rest : null;
  };

  return {
    files,
    write(name, code) { files.set(name, code); },
    read(name) {
      if (files.has(name)) return files.get(name);
      return readFileSync(resolve(gen, name), 'utf8');
    },
    append(name, extra) {
      files.set(name, (files.has(name) ? files.get(name) : readFileSync(resolve(gen, name), 'utf8')) + extra);
    },
    stageJs(from, to = from) {
      files.set(to, localImports(readSrc(resolve(here, from))));
    },
    stageCopy(absPath, to) {
      files.set(to, readSrc(absPath));
    },
    stageHostGlue(unused = []) {
      for (const f of HOST_WEB_GLUE) files.set(f, readSrc(resolve(root, 'host/web', f)));
      files.set('input-glue.js', writeFalse(files.get('input-glue.js'), 'host/web/input-glue.js', ['WASM_HOST', ...unused]));
      if (unused.includes('ROVING')) {
        files.set('menu-rows.js', writeFalse(files.get('menu-rows.js'), 'host/web/menu-rows.js', ['ROVING']));
      }
    },
    bindConstants(bindings) {
      for (const [file, name, value] of bindings) {
        if (!value) continue;
        const source = this.read(file);
        const declaration = `const ${name} = null;`;
        if (!source.includes(declaration)) throw new Error(`${file}: missing runtime constant ${name}`);
        files.set(file, source.replace(declaration, () => `const ${name} = ${JSON.stringify(value)};`));
      }
    },
    applySiteBase(siteBase, runtime) {
      applySiteBase(gen, here, siteBase, runtime, this);
    },
    /** Transform all staged `.js` files (in-memory and on-disk) with `fn(name, code)`. */
    transformAll(fn) {
      const diskNames = readdirSync(gen).filter(f => f.endsWith('.js'));
      const seen = new Set();
      for (const [name, code] of files) {
        if (!name.endsWith('.js')) continue;
        seen.add(name);
        const next = fn(name, code);
        if (next !== code) files.set(name, next);
      }
      for (const name of diskNames) {
        if (seen.has(name)) continue;
        const p = resolve(gen, name);
        const code = readFileSync(p, 'utf8');
        const next = fn(name, code);
        if (next !== code) writeFileSync(p, next);
      }
    },
    /** Write only pinned files needed by external tools/tests and lazyModules. */
    flushPinned() {
      for (const name of PINNED_GEN_FILES) {
        if (files.has(name)) writeFileSync(resolve(gen, name), files.get(name));
      }
    },
    readById(id) {
      const name = nameOfId(id);
      if (name !== null && files.has(name)) return files.get(name);
      return readFileSync(id, 'utf8');
    },
    plugin() {
      const esc = s => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      const loadIdRe = new RegExp(`^(?:${[...new Set([gen, realGen])].map(p => esc(p).replace(/\\\\/g, '[\\\\/]')).join('|')})[\\\\/][^\\\\/]+$`);
      return {
        name: 'exact-virtual-gen',
        resolveId(source, importer) {
          const abs = nameOfId(source);
          if (abs !== null && files.has(abs)) return resolve(realGen, abs);
          if (importer && nameOfId(importer) !== null && source.startsWith('./') && !source.slice(2).includes('/')) {
            const name = source.slice(2);
            if (files.has(name)) return resolve(realGen, name);
          }
          return null;
        },
        load: {
          filter: { id: loadIdRe },
          handler(id) {
            const name = nameOfId(id);
            if (name !== null && files.has(name)) return { code: files.get(name), moduleSideEffects: true };
            return null;
          },
        },
      };
    },
  };
}

/** Create a build cache handle bound to `root` and `env`. */
export function createBuildCache(root, env = process.env) {
  const base = cacheRoot(root, env);
  const disabled = base === null;
  const mem = {
    writers: new Map(),
    pageStyle: new Map(),
    hostModules: new Map(),
    grants: new Map(),
  };
  const pruned = new Set();
  const maybePrune = (name, dir) => {
    if (pruned.has(name)) return;
    pruned.add(name);
    pruneBucket(dir, LIMITS[name]);
  };
  let writersTool = null;
  let pageStyleTool = null;
  let tsTool = null;

  const bucket = name => resolve(base, name);

  return {
    disabled,
    base,

    /** Per-file cache callback for `writers(plan, files, { fileCache })`. */
    writerFile(file, code, compute) {
      if (disabled) return compute();
      writersTool ??= toolDigestWriters(root);
      // Key by basename + exact source text: `relative(gen, id)` can vary across
      // temp output directories or `/tmp` vs `/private/tmp` symlinks while the
      // module's AST analysis depends solely on its source code.
      const key = sha(SCHEMA_VERSION, 'writer', writersTool, basename(file), code);
      const hitMem = memGet(mem.writers, key);
      if (hitMem) return hitMem;
      const dir = bucket('writers');
      const path = resolve(dir, `${key}.json`);
      const disk = readJsonSafe(path);
      if (disk && disk.v === SCHEMA_VERSION && Array.isArray(disk.tags) && Array.isArray(disk.strings)
        && Array.isArray(disk.properties) && Array.isArray(disk.built) && disk.open) {
        const value = { tags: disk.tags, strings: disk.strings, properties: disk.properties, built: disk.built, open: disk.open };
        memSet(mem.writers, key, value);
        return value;
      }
      const computed = compute();
      memSet(mem.writers, key, computed);
      writeAtomic(path, JSON.stringify({ v: SCHEMA_VERSION, ...computed }));
      maybePrune('writers', dir);
      return computed;
    },

    /** Cache `page-style.mjs` `analyze(base)` for the static host shell CSS. */
    analyzeBaseCss(baseCss, compute) {
      if (disabled) return compute();
      pageStyleTool ??= toolDigestPageStyle(root);
      const key = sha(SCHEMA_VERSION, 'page-style', pageStyleTool, baseCss);
      const hitMem = memGet(mem.pageStyle, key);
      if (hitMem) return hitMem;
      const dir = bucket('page-style');
      const path = resolve(dir, `${key}.json`);
      const disk = readJsonSafe(path);
      if (disk && disk.v === SCHEMA_VERSION && Array.isArray(disk.rules)) {
        memSet(mem.pageStyle, key, disk.rules);
        return disk.rules;
      }
      const rules = compute();
      memSet(mem.pageStyle, key, rules);
      writeAtomic(path, JSON.stringify({ v: SCHEMA_VERSION, rules }));
      maybePrune('page-style', dir);
      return rules;
    },

    /** Cache `bundleHostModule(root, name, options)` output by source graph + options. */
    async bundleHostModule(name, options, compute) {
      if (disabled) return compute();
      const sources = [
        ...collectHostImports(root, `host/web/${name}`).map(rel => resolve(root, rel)),
        resolve(root, 'host/web-js/glue.mjs'),
        resolve(root, 'host/web-js/agent-gate.mjs'),
      ];
      const key = sha(SCHEMA_VERSION, 'host-mod', name, JSON.stringify(options), hashPaths(sources, true));
      const hitMem = memGet(mem.hostModules, key);
      if (hitMem !== undefined) return hitMem;
      const dir = bucket('host-modules');
      const path = resolve(dir, `${key}.json`);
      const disk = readJsonSafe(path);
      if (disk && disk.v === SCHEMA_VERSION && typeof disk.code === 'string'
        && disk.code.length > 0 && disk.sha256 === sha(disk.code)) {
        memSet(mem.hostModules, key, disk.code);
        return disk.code;
      }
      const code = await compute();
      memSet(mem.hostModules, key, code);
      writeAtomic(path, JSON.stringify({ v: SCHEMA_VERSION, sha256: sha(code), code }));
      maybePrune('host-modules', dir);
      return code;
    },

    /** Cache `normalize-grants` JSON by compiler binary identity + grant spec. */
    normalizeGrants(compiler, spec, compute) {
      if (disabled) return compute();
      const fp = compilerFingerprint(compiler);
      const key = sha(SCHEMA_VERSION, 'grants', fp, spec);
      const hitMem = memGet(mem.grants, key);
      if (hitMem) return hitMem;
      const dir = bucket('grants');
      const path = resolve(dir, `${key}.json`);
      const disk = readJsonSafe(path);
      if (disk && disk.v === SCHEMA_VERSION && disk.set && typeof disk.set === 'object') {
        memSet(mem.grants, key, disk.set);
        return disk.set;
      }
      const set = compute();
      if (!set?.error) {
        memSet(mem.grants, key, set);
        writeAtomic(path, JSON.stringify({ v: SCHEMA_VERSION, set }));
        maybePrune('grants', dir);
      }
      return set;
    },

    /** Compute the content key for `typecheck()` inputs. */
    typecheckKey({ appDir, manifest, tsMounts, output, fixture, declarations, answerType, checking, production, runtimeAppId, target, appTypes, devReload, libraries }) {
      if (disabled) return null;
      if (!tsTool) {
        const bakeDir = resolve(root, 'js/bake/src');
        const bakeFiles = readdirSync(bakeDir).filter(f => /\.[cm]?js$/.test(f)).sort().map(f => resolve(bakeDir, f));
        tsTool = hashPaths([
          ...bakeFiles,
          resolve(root, 'host/web-js/stream-names.mjs'),
          resolve(root, 'host/web-js/module.mjs'),
          resolve(root, 'scripts/app-imports.mjs'),
          resolve(dirname(libraries), 'package.json'),
        ]);
      }
      const realApp = realpathSync.native(appDir);
      const files = appSourceFiles(appDir, { manifest, mounts: tsMounts, output });
      if (fixture) files.set(fixture, resolve(realApp, fixture));
      const sortedFiles = [...files.entries()].sort(([a], [b]) => a.localeCompare(b));
      const h = createHash('sha256');
      h.update(JSON.stringify({
        v: SCHEMA_VERSION, tsTool, appDir: realApp, checking, production,
        runtimeAppId, target, appTypes, devReload, fixture: fixture ?? null,
        tsMounts,
        envBackend: env?.EXACT_BACKEND_ORIGIN ?? null,
        envProv: env?.EXACT_BACKEND_PROVENANCE ?? null,
        envTrust: env?.EXACT_UPDATE_TRUST ?? null,
        envPort: env?.PORT ?? null,
      }));
      h.update('\0');
      h.update(declarations);
      h.update('\0');
      h.update(answerType ?? '');
      h.update('\0');
      for (const extra of ['app.json', 'package.json', 'tsconfig.json', '.env', '.env.local', '.exact/backend-origin']) {
        h.update(extra);
        h.update('\0');
        h.update(fileSha(resolve(realApp, extra)) ?? '<missing>');
        h.update('\0');
      }
      for (const [rel, full] of sortedFiles) {
        h.update(rel);
        h.update('\0');
        h.update(fileSha(full) ?? '<missing>');
        h.update('\0');
      }
      return h.digest('hex');
    },

    /** Try to restore a verified `typecheck()` capture. Returns `stageDir` pointing
     * directly at the immutable cached stage when `copyFull` is false (avoiding
     * copying hundreds of staged TS/declaration files on every build). */
    restoreTypecheck(key, { tsStage, gen, devReload, appDir, copyFull = false, checkOnly = false }) {
      if (disabled || !key) return null;
      const entryDir = resolve(bucket('typecheck'), key);
      const meta = readJsonSafe(resolve(entryDir, '_meta.json'));
      if (!meta || meta.v !== SCHEMA_VERSION || !meta.facts || !Array.isArray(meta.warnings)) return null;
      const cachedStage = resolve(entryDir, 'stage');
      if (!existsSync(cachedStage) || !Array.isArray(meta.stageCheck)) return null;
      for (const [rel, expectedSize, expectedHash] of meta.stageCheck) {
        const full = resolve(cachedStage, rel);
        try {
          const st = statSync(full);
          if (!st.isFile() || st.size !== expectedSize) return null;
          if (expectedHash && fileSha(full) !== expectedHash) return null;
        } catch { return null; }
      }
      for (const [k, expectedVal] of Object.entries(meta.envValues ?? {})) {
        const cur = env?.[k] === undefined ? null : String(env[k]);
        if (cur !== expectedVal) return null;
      }
      if (!verifyPackageInputs(meta.packageInputs)) return null;
      let resolvedStage;
      try {
        if (copyFull) {
          rmSync(tsStage, { recursive: true, force: true });
          copyTree(cachedStage, tsStage);
          resolvedStage = tsStage;
        } else {
          resolvedStage = realpathSync.native(cachedStage);
          mkdirSync(tsStage, { recursive: true });
          for (const metaFile of ['__exact_env.json', '__exact_inputs.json', '__exact_packages.json', '__exact_backend.json']) {
            const src = resolve(resolvedStage, metaFile);
            if (existsSync(src)) writeFileSync(resolve(tsStage, metaFile), readFileSync(src));
          }
          const cachedModules = resolve(resolvedStage, 'node_modules');
          if (existsSync(cachedModules)) {
            symlinkSync(cachedModules, resolve(tsStage, 'node_modules'), process.platform === 'win32' ? 'junction' : 'dir');
          }
          if (checkOnly) {
            const appTs = resolve(resolvedStage, 'app.ts');
            if (existsSync(appTs)) writeFileSync(resolve(tsStage, 'app.ts'), readFileSync(appTs));
          }
        }
        // Keep appDir/.exact/typescript-inputs.json consistent when non-private.
        if (meta.typescriptInputs !== undefined && meta.typescriptInputs !== null) {
          const inputsFile = resolve(appDir, '.exact/typescript-inputs.json');
          if (!existsSync(inputsFile) || readFileSync(inputsFile, 'utf8') !== meta.typescriptInputs) {
            mkdirSync(dirname(inputsFile), { recursive: true });
            writeFileSync(inputsFile, meta.typescriptInputs);
          }
        }
        if (devReload && (meta.devTrees?.length || meta.devShallow?.length)) {
          const listed = resolve(gen, 'dev-sources.json');
          const sources = existsSync(listed) ? readJsonSafe(listed) ?? {} : {};
          sources.trees = [...new Set([...(sources.trees ?? []), ...(meta.devTrees ?? [])])];
          sources.shallow = [...(sources.shallow ?? []), ...(meta.devShallow ?? [])];
          writeFileSync(listed, JSON.stringify(sources));
        }
      } catch {
        rmSync(tsStage, { recursive: true, force: true });
        return null;
      }
      if (meta.backendWarning) console.warn(`warning: ${meta.backendWarning}`);
      return { facts: meta.facts, typed: Promise.resolve(null), warnings: meta.warnings, stageDir: resolvedStage };
    },

    /** Save a verified `typecheck()` capture into the content-addressed cache. */
    saveTypecheck(key, { tsStage, appDir, facts, warnings, backendWarning, devTrees, devShallow }) {
      if (disabled || !key) return;
      const dir = bucket('typecheck');
      const entryDir = resolve(dir, key);
      const tmpDir = `${entryDir}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`;
      try {
        // Record every external package tree and install link consulted by configure/bundle.
        const packageInputs = [];
        const seenDirs = new Set();
        const seenLinks = new Set();
        const addDir = d => {
          if (!d || seenDirs.has(d)) return;
          seenDirs.add(d);
          packageInputs.push({ kind: 'dir', path: d, digest: hashDirectoryFiles(d) });
        };
        const addLink = p => {
          if (!p || seenLinks.has(p)) return;
          seenLinks.add(p);
          let target = null;
          try { const st = lstatSync(p); target = st.isSymbolicLink() ? readlinkSync(p) : null; } catch { target = null; }
          packageInputs.push({ kind: 'link', path: p, target });
        };
        const decls = readJsonSafe(resolve(tsStage, '__exact_declarations.json'));
        for (const [, installed, pkgDir] of decls?.packages ?? []) {
          addDir(pkgDir);
          addLink(installed);
        }
        const pkgs = readJsonSafe(resolve(tsStage, '__exact_packages.json'));
        for (const [, pkgDir, installedList] of pkgs?.packages ?? []) {
          addDir(pkgDir);
          for (const inst of installedList ?? []) addLink(inst);
        }
        // Record absent paths outside the temp stage (e.g. a node_modules package
        // that did not exist during capture) so creating one invalidates the hit.
        const inputsRec = readJsonSafe(resolve(tsStage, '__exact_inputs.json'));
        const seenAbsent = new Set();
        const genDir = dirname(tsStage);
        for (const entry of inputsRec?.reads ?? []) {
          if (entry?.kind !== 'absent' || typeof entry.path !== 'string') continue;
          if (entry.path.startsWith(genDir) || seenAbsent.has(entry.path)) continue;
          seenAbsent.add(entry.path);
          packageInputs.push({ kind: 'absent', path: entry.path });
        }
        // Record env vars referenced by __exact_env.json plus any declared settings.
        const envValues = {};
        const envMeta = readJsonSafe(resolve(tsStage, '__exact_env.json'));
        const envList = Array.isArray(envMeta) ? envMeta
          : Array.isArray(envMeta?.settings) ? envMeta.settings
          : envMeta && typeof envMeta === 'object' ? Object.keys(envMeta) : [];
        for (const entry of envList) {
          const name = typeof entry === 'string' ? entry : entry?.name;
          if (typeof name === 'string') envValues[name] = env?.[name] === undefined ? null : String(env[name]);
        }
        for (const k of Object.keys(env ?? {})) {
          if (k.startsWith('EXACT_PUBLIC_') || k.startsWith('VITE_') || k === 'NODE_ENV') {
            envValues[k] = String(env[k]);
          }
        }
        const inputsFile = resolve(appDir, '.exact/typescript-inputs.json');
        const typescriptInputs = existsSync(inputsFile) ? readFileSync(inputsFile, 'utf8') : null;
        mkdirSync(tmpDir, { recursive: true });
        const stageDst = resolve(tmpDir, 'stage');
        copyTree(tsStage, stageDst);
        const stageCheck = [];
        const walkCheck = (d, rel = '') => {
          for (const e of readdirSync(d, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
            const full = resolve(d, e.name), r = rel ? `${rel}/${e.name}` : e.name;
            if (e.isDirectory()) walkCheck(full, r);
            else if (e.isFile()) {
              const st = statSync(full);
              const critical = r === 'app.ts' || r.startsWith('__exact_');
              stageCheck.push([r, st.size, critical ? fileSha(full) : null]);
            }
          }
        };
        walkCheck(stageDst);
        writeFileSync(resolve(tmpDir, '_meta.json'), JSON.stringify({
          v: SCHEMA_VERSION,
          facts,
          warnings,
          backendWarning: backendWarning ?? null,
          devTrees: devTrees ?? [],
          devShallow: devShallow ?? [],
          packageInputs,
          envValues,
          typescriptInputs,
          stageCheck,
        }));
        mkdirSync(dir, { recursive: true });
        if (existsSync(entryDir)) rmSync(tmpDir, { recursive: true, force: true });
        else renameSync(tmpDir, entryDir);
        pruneBucket(dir, LIMITS.typecheck);
      } catch {
        rmSync(tmpDir, { recursive: true, force: true });
      }
    },

    /** Compute the lookup key for a Contract `compilePlan` invocation. */
    planKey({ compiler, manifest, source, appDir, frame, writeTypes, production, devReload, checkOnly, webTarget, gpuSurfaces, undrawn, answers }) {
      if (disabled || source.endsWith('.plan')) return null;
      if (manifest?.watch?.source) return null;
      const realSource = existsSync(source) ? realpathSync.native(source) : resolve(source);
      const realApp = existsSync(appDir) ? realpathSync.native(appDir) : resolve(appDir);
      return sha(
        SCHEMA_VERSION,
        'plan',
        compilerFingerprint(compiler),
        realSource,
        fileSha(realSource) ?? '<missing>',
        realApp,
        fileSha(resolve(realApp, 'app.json')) ?? '<missing>',
        frame ? resolve(frame) : '',
        frame ? (fileSha(frame) ?? '<missing>') : '',
        answers ? (fileSha(answers) ?? '<missing>') : '',
        String(Boolean(writeTypes)),
        String(Boolean(production)),
        String(Boolean(devReload)),
        String(Boolean(checkOnly)),
        String(Boolean(webTarget)),
        (gpuSurfaces ?? []).join(','),
        (undrawn ?? []).join(','),
        env?.EXACT_WARNINGS_WHOLE !== undefined ? '1' : '0',
        env?.EXACT_JS_NO_LOWER !== undefined ? '1' : '0',
      );
    },

    /** Restore a verified `exact-web-js` output directory into `gen`. */
    restorePlan(key, gen) {
      if (disabled || !key) return null;
      const entryDir = resolve(bucket('plans'), key);
      const meta = readJsonSafe(resolve(entryDir, '_meta.json'));
      if (!meta || meta.v !== SCHEMA_VERSION || !Array.isArray(meta.deps) || !Array.isArray(meta.outputs)) return null;
      const filesDir = resolve(entryDir, 'files');
      if (!existsSync(filesDir)) return null;
      for (const [rel, expectedSha] of meta.outputs) {
        if (fileSha(resolve(filesDir, rel)) !== expectedSha) return null;
      }
      for (const [depPath, expected] of meta.deps) {
        if (!verifyPathSnap(depPath, expected)) return null;
      }
      if (JSON.stringify(snapshotStringsDir(meta.appDir)) !== JSON.stringify(meta.strings)) return null;
      try {
        copyTree(filesDir, gen);
      } catch { return null; }
      return {
        stdout: (meta.stdout ?? '').replaceAll('__EXACT_GEN_DIR__', gen),
        stderr: meta.stderr ?? '',
      };
    },

    /** Save a verified `exact-web-js` output directory + complete dependency manifest. */
    savePlan(key, { gen, appDir, manifest, stdout, stderr }) {
      if (disabled || !key) return;
      const dir = bucket('plans');
      const entryDir = resolve(dir, key);
      const tmpDir = `${entryDir}.${process.pid}.${randomBytes(4).toString('hex')}.tmp`;
      try {
        const realApp = realpathSync.native(appDir);
        const depSet = new Set();
        const knownDigests = new Map();
        const addPath = p => { if (typeof p === 'string' && p.length > 0) depSet.add(p); };
        const planSources = readJsonSafe(resolve(gen, 'plan-sources.json'));
        if (Array.isArray(planSources)) {
          for (const entry of planSources) {
            if (Array.isArray(entry) && typeof entry[0] === 'string') {
              addPath(entry[0]);
              if (typeof entry[1] === 'string') knownDigests.set(entry[0], entry[1]);
            }
          }
        } else {
          const map = readJsonSafe(resolve(gen, 'app.plan.map.json'));
          if (!map) return; // Require source map so every Contract/design source is tracked.
          for (const s of map.sources ?? []) {
            addPath(s.file);
            if (typeof s.sha256 === 'string') knownDigests.set(s.file, s.sha256);
          }
        }
        const lookups = readJsonSafe(resolve(gen, 'contract-lookups.json'));
        for (const p of lookups ?? []) addPath(p);
        const devSources = readJsonSafe(resolve(gen, 'dev-sources.json'));
        for (const p of devSources?.sources ?? []) addPath(p);
        // Manifest-level files that affect compilation even when absent.
        addPath(resolve(realApp, 'app.json'));
        addPath(resolve(realApp, 'app.forma'));
        if (typeof manifest?.forma === 'string') addPath(resolve(realApp, manifest.forma));
        addPath(resolve(realApp, 'app.ts'));
        addPath(resolve(realApp, 'data/Cargo.toml'));
        addPath(resolve(realApp, '.exact/surfaces.json'));
        // Snapshot every tracked path (and its symlink status / absence), reusing
        // compiler-verified digests for source files already read during this compile.
        const deps = [...depSet].sort().map(p => [p, snapshotPathStat(p, knownDigests.get(p) ?? null)]);
        const strings = snapshotStringsDir(realApp);
        // Copy & hash outputs produced by exact-web-js in one pass (avoiding a
        // redundant full-tree read after copying).
        const filesDir = resolve(tmpDir, 'files');
        mkdirSync(filesDir, { recursive: true });
        const outputs = [];
        const copyAndHash = (srcDir, dstDir, rel = '') => {
          const entries = readdirSync(srcDir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
          for (const e of entries) {
            if (!rel && (e.name === 'typescript' || e.name === 'rust-module')) continue;
            const src = resolve(srcDir, e.name), dst = resolve(dstDir, e.name);
            const r = rel ? `${rel}/${e.name}` : e.name;
            if (e.isDirectory()) {
              mkdirSync(dst, { recursive: true });
              copyAndHash(src, dst, r);
            } else if (e.isFile()) {
              const bytes = readFileSync(src);
              writeFileSync(dst, bytes);
              outputs.push([r, createHash('sha256').update(bytes).digest('hex')]);
            }
          }
        };
        copyAndHash(gen, filesDir);
        writeFileSync(resolve(tmpDir, '_meta.json'), JSON.stringify({
          v: SCHEMA_VERSION,
          appDir: realApp,
          deps,
          strings,
          outputs,
          stdout: (stdout ?? '').replaceAll(gen, '__EXACT_GEN_DIR__'),
          stderr: stderr ?? '',
        }));
        mkdirSync(dir, { recursive: true });
        if (existsSync(entryDir)) rmSync(tmpDir, { recursive: true, force: true });
        else renameSync(tmpDir, entryDir);
        pruneBucket(dir, LIMITS.plans);
      } catch {
        rmSync(tmpDir, { recursive: true, force: true });
      }
    },
  };
}

/** Resident `exact-web-js compile-serve` client used by the warm build worker
 * to keep linked capabilities and the Rust per-file AST parse cache alive
 * across edits. Automatically respawns if the compiler binary changes or exits. */
export function createCompileServer(root) {
  let child = null;
  let activeKey = null;
  let buf = '';
  let nextId = 1;
  const pending = new Map();

  const rejectAll = reason => {
    for (const [, { reject }] of pending) reject(new Error(reason));
    pending.clear();
  };

  const stop = () => {
    const old = child;
    child = null;
    activeKey = null;
    buf = '';
    rejectAll('compile-serve stopped');
    if (old && old.exitCode === null && old.signalCode === null) {
      try { old.stdin.end(); } catch { /* ignore */ }
      try { old.kill('SIGTERM'); } catch { /* ignore */ }
    }
  };

  const ensure = (compiler, env) => {
    // Only native binary invocations (no `cargo run` wrapper) run resident.
    if (!compiler || compiler.pre?.length) return false;
    const key = `${compilerFingerprint(compiler)}:${cacheDisabled(env) ? 'nocache' : 'cache'}`;
    if (child && child.exitCode === null && child.signalCode === null && activeKey === key) return true;
    stop();
    const spawned = spawn(compiler.cmd, ['compile-serve'], {
      cwd: root,
      env: { ...compiler.env, ...(cacheDisabled(env) ? { EXACT_NO_CACHE: '1' } : {}) },
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    child = spawned;
    activeKey = key;
    buf = '';
    spawned.stdout.on('data', chunk => {
      if (child !== spawned) return;
      buf += chunk.toString('utf8');
      for (;;) {
        const nl = buf.indexOf('\n');
        if (nl < 0) break;
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        if (!line.trim()) continue;
        let msg;
        try { msg = JSON.parse(line); } catch { continue; }
        const entry = pending.get(msg.id);
        if (entry) {
          pending.delete(msg.id);
          entry.resolve(msg);
        }
      }
    });
    spawned.on('exit', code => {
      if (child === spawned) {
        child = null;
        activeKey = null;
        rejectAll(`compile-serve exited ${code}`);
      }
    });
    spawned.on('error', err => {
      if (child === spawned) {
        child = null;
        activeKey = null;
        rejectAll(`compile-serve error: ${err.message}`);
      }
    });
    return true;
  };

  const ask = (compiler, env, req) => {
    if (!ensure(compiler, env)) return null;
    const id = nextId++;
    return new Promise((resolveDone, rejectDone) => {
      pending.set(id, { resolve: resolveDone, reject: rejectDone });
      try {
        child.stdin.write(JSON.stringify({ id, ...req }) + '\n');
      } catch (err) {
        pending.delete(id);
        stop();
        rejectDone(err);
      }
    });
  };

  return {
    stop,
    async compile(compiler, env, args, { gpuSurfaces = '', unregisteredSurfaces = '' } = {}) {
      const promise = ask(compiler, env, {
        op: 'compile',
        args,
        gpuSurfaces,
        unregisteredSurfaces,
        warningsWhole: env?.EXACT_WARNINGS_WHOLE !== undefined,
      });
      if (!promise) return null;
      return promise;
    },
    async normalizeGrants(compiler, env, spec) {
      const promise = ask(compiler, env, { op: 'normalize-grants', spec });
      if (!promise) return null;
      const reply = await promise;
      return reply?.result ?? null;
    },
  };
}
