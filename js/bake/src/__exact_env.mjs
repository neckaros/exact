// The settings an app reads at build (LLP 1153 D4): `import.meta.env.NAME` in a top-level const of an app-local module, each name
// declared in app.json's `env`, its value from the environment, then the selected variant's `env` (LLP 1030.008 D6),
// then `.env.local`, then `.env` beside app.json, else the const's `??` default. The value is inlined into the
// captured copy, so every host runs the same module; a name
// marked `"launch": true` keeps the build's value as the one a launch's replaces (LLP 1153.002). The
// native bake writes this file into its stage beside `__exact_config.mjs`, which imports it
// (js/bake/src/resident.rs `ENV`); the web build and the scripts import it from here.
import fs, { existsSync, mkdirSync, readFileSync, readdirSync, realpathSync, renameSync, statSync, writeFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import nodePath, { basename, dirname, extname, isAbsolute, join, normalize, relative, resolve, sep } from 'node:path';
import { parseEnv } from 'node:util';
import { dlopen, FFIType } from 'bun:ffi';
import { createRequire } from 'node:module';

/** The files a value is read from after the environment, in order. */
export const ENV_FILES = ['.env.local', '.env'];
const NAME = /^[A-Z][A-Z0-9_]*$/;

// Shared by the settings scan and the bundles. Matches TypeScript's `bundler` extensionless order
// (explicit `.json` still resolves); Rolldown adds the import kind and `default` conditions.
export const moduleResolution = {
  mainFields: ['browser', 'module', 'main'], aliasFields: [['browser']], conditionNames: ['browser'],
  extensions: ['.ts', '.tsx', '.js', '.jsx'],
  extensionAlias: {'.js':['.js','.ts','.tsx'], '.jsx':['.jsx','.tsx'], '.mjs':['.mjs','.mts'], '.cjs':['.cjs','.cts']},
};

// An entry of app.json's `env`: a name, or `{ "name": "API_BASE_URL", "launch": true }`, a name a launch may give
// (LLP 1153.002 D1). `"launch": false`, or an object with only its name, is the bare name.
const entryName = entry => entry !== null && typeof entry === 'object' && !Array.isArray(entry) && typeof entry.name === 'string'
  && Object.keys(entry).every(key => key === 'name' || key === 'launch') && ['boolean', 'undefined'].includes(typeof entry.launch) ? entry.name : entry;
/** app.json as a JSON import in production. Keep other manifests byte-for-byte for source diagnostics. */
export function productionManifest(source) {
  const manifest = JSON.parse(source);
  if (!Object.hasOwn(manifest, 'development')) return source;
  // Keep the authored section readable in both trusts. The production checker and runtime see the same empty map.
  manifest.development = Object.hasOwn(manifest.development, 'packages') ? { packages: {} } : {};
  return JSON.stringify(manifest);
}
/** Normalize a path for containment checks: on Windows, normalize separators,
 * strip `\\?\` / `\\?\UNC\` verbatim prefixes, uppercase ASCII drive letters,
 * and drop a trailing separator except at a root. */
export function normalizePath(file, { path = nodePath, windows = path.sep === '\\' } = {}) {
  if (typeof file !== 'string' || !file) return file;
  let value = file;
  if (windows) {
    value = value.replace(/\//g, '\\');
    if (/^\\\\\?\\UNC\\/i.test(value)) value = '\\\\' + value.slice(8);
    else if (/^\\\\\?\\[A-Za-z]:\\/.test(value)) value = value.slice(4);
  }
  value = path.normalize(value);
  if (windows && /^[a-z]:/.test(value)) value = value[0].toUpperCase() + value.slice(1);
  const root = path.parse(value).root;
  return value !== root ? value.replace(/[\\/]+$/, '') : value;
}

/** Resolve the longest existing ancestor with `realpathSync.native` (expanding
 * Windows 8.3 short paths, junctions, drive case and `\\?\` prefixes, and
 * POSIX symlinks) and re-attach any missing tail segments. Relative, virtual
 * (`\0`) and non-native paths stay normalized without touching disk. */
export function canonicalPath(file, opts = {}) {
  const path = opts.path ?? nodePath, windows = opts.windows ?? path.sep === '\\', cache = opts.cache;
  if (typeof file !== 'string' || !file || file.startsWith('\0') || !path.isAbsolute(file)) return file;
  const cleaned = normalizePath(file, { path, windows });
  if (path !== nodePath) return cleaned;
  const hit = cache?.get(cleaned);
  if (typeof hit === 'string') return hit;
  const tail = [];
  for (let at = cleaned;;) {
    const cached = cache?.get(at);
    if (typeof cached === 'string') {
      const resolved = tail.length ? normalizePath(path.join(cached, ...tail.reverse()), { path, windows }) : cached;
      cache?.set(cleaned, resolved);
      return resolved;
    }
    if (cached !== null) {
      try {
        const real = normalizePath(realpathSync.native(at), { path, windows });
        cache?.set(at, real);
        const resolved = tail.length ? normalizePath(path.join(real, ...tail.reverse()), { path, windows }) : real;
        cache?.set(cleaned, resolved);
        return resolved;
      } catch { cache?.set(at, null); }
    }
    const parent = path.dirname(at);
    if (parent === at) return cleaned;
    tail.push(path.basename(at));
    at = parent;
  }
}

/** Relative path from `dir` to `file` when `file` is `dir` or beneath it (`''`
 * when equal), else `null`. Both inputs are normalized (`normalizePath`), and
 * Windows comparisons ignore case as `path.win32.relative` does. */
export function relativeWithin(dir, file, opts = {}) {
  const path = opts.path ?? nodePath, windows = opts.windows ?? path.sep === '\\';
  if (typeof dir !== 'string' || typeof file !== 'string' || !dir || !file) return null;
  const base = normalizePath(dir, { path, windows }), target = normalizePath(file, { path, windows });
  if (!path.isAbsolute(base) || !path.isAbsolute(target)) return null;
  const rel = path.relative(base, target);
  if (rel === '') return '';
  if (path.isAbsolute(rel) || rel === '..' || rel.startsWith('..' + path.sep)) return null;
  return rel;
}

/** Whether `file` is `dir` or beneath it (`relativeWithin`). */
export const withinPath = (dir, file, opts) => relativeWithin(dir, file, opts) !== null;

const pathKey = (file, opts = {}) => {
  const path = opts.path ?? nodePath, windows = opts.windows ?? path.sep === '\\';
  const normalized = normalizePath(file, { path, windows });
  return windows ? normalized.toLowerCase() : normalized;
};

/** Web package code can import the authored manifest or the resolved manifest a game keeps beside its shells. */
export function productionManifestImports(app) {
  const files = new Set([resolve(app), canonicalPath(app)].flatMap(dir => ['app.json', '.shells/app.json'].map(file => canonicalPath(resolve(dir, file)))));
  return id => files.has(canonicalPath(id)) ? productionManifest(readFileSync(id, 'utf8')) : null;
}
const manifestOf = app => {
  let manifest = {};
  try { manifest = JSON.parse(readFileSync(resolve(app, existsSync(resolve(app, '.shells/app.json')) ? '.shells/app.json' : 'app.json'), 'utf8')); } catch { /* no manifest: none declared */ }
  return manifest;
};

// The `env` of the variant selected for the app in `app` (scripts/variants.mjs `selectedVariant`; this module stays
// self-contained, since the native bake copies it alone), with its name, or null.
const variantEnv = (app, env) => {
  if (!env.EXACT_VARIANT || !env.EXACT_VARIANT_APP || pathKey(canonicalPath(env.EXACT_VARIANT_APP)) !== pathKey(canonicalPath(app))) return null;
  return { name: env.EXACT_VARIANT, values: manifestOf(app).variants?.[env.EXACT_VARIANT]?.env ?? {} };
};

const manifestEnv = app => { const manifest = manifestOf(app); return Array.isArray(manifest?.env) ? manifest.env : []; };

/** The names app.json's `env` declares in the app directory `app` (none without one); an entry of no shape it takes
 * is kept as written, for `inlineSettings` to refuse. */
export function declaredSettings(app) {
  return settingNames(manifestEnv(app));
}
/** The names of `env`, a manifest's list. */
export const settingNames = env => [...new Set((env ?? []).map(entryName))];
/** The names of `env`, a manifest's list, that a launch may give (`"launch": true`, LLP 1153.002 D1). */
export const launchNames = env => new Set((env ?? []).filter(entry => entry?.launch === true && typeof entryName(entry) === 'string').map(entryName));

// A file's assignments in Node's dotenv grammar (`util.parseEnv`: `NAME=value`, `#` comments, quoted values, taken as
// written, with no `$` expansion; https://nodejs.org/api/util.html#utilparseenvcontent). An absent file assigns none.
const assignments = (app, file) => { const path = resolve(app, file); return existsSync(path) ? parseEnv(readFileSync(path, 'utf8')) : {}; };

// Bun loads `.env` files from its working directory into `process.env` before a script's first line runs
// (https://bun.sh/docs/runtime/env): `.env.local` (except when NODE_ENV is `test`), then `.env.<NODE_ENV, else
// development>`, then `.env`, never over a variable already set. Every process a script starts inherits them as its
// own environment, and `--no-env-file` on a child cannot take them out. The environment a process was started with is
// still there to read, untouched by that loading: the C library's (getenv(3); on Linux /proc/self/environ, proc(5)),
// and on Windows the process's environment block (GetEnvironmentVariableW, which a script's own assignment to
// `process.env` does reach, so only names in Bun's files are asked of it). So the first exact2 script of a command
// (scripts/app.mjs and the app's launcher call `noteBunLoaded`) notes in EXACT_BUN_LOADED each name Bun loaded, one set
// in `process.env` but not in the environment it was given, and every process below inherits the note: those names'
// values are Bun's, never the environment's, whatever the files say later (a dev loop builds long after it started).
// A variable the command was given is the environment's whether or not a file holds the same value. On any other
// system nothing is noted, and a value Bun loaded counts as the environment's.
const bunLoaded = (dir, env) => {
  const mode = env.NODE_ENV || 'development';
  return Object.assign({}, ...['.env', `.env.${mode}`, ...mode === 'test' ? [] : ['.env.local']].map(file => assignments(dir, file)));
};
// Whether the environment this process was started with holds a name; null where it cannot be read.
let startedWith;
const given = () => {
  if (startedWith !== undefined) return startedWith;
  startedWith = null;
  try {
    if (process.platform === 'linux') {
      const names = new Set(readFileSync('/proc/self/environ', 'latin1').split('\0').map(pair => pair.slice(0, pair.indexOf('='))));
      startedWith = name => names.has(name);
    } else if (process.platform === 'darwin') {
      const { symbols } = dlopen('/usr/lib/libSystem.B.dylib', { getenv: { args: [FFIType.cstring], returns: FFIType.cstring } });
      startedWith = name => symbols.getenv(Buffer.from(`${name}\0`)) !== null;
    } else if (process.platform === 'win32') {
      // With no buffer, the length a value needs: 0 for a name the block lacks, and for one whose value is empty, which
      // only the last error tells apart (ERROR_ENVVAR_NOT_FOUND, 203); a success leaves the last error as it was.
      const { symbols } = dlopen('kernel32.dll', {
        GetEnvironmentVariableW: { args: [FFIType.ptr, FFIType.ptr, FFIType.u32], returns: FFIType.u32 },
        GetLastError: { args: [], returns: FFIType.u32 }, SetLastError: { args: [FFIType.u32], returns: FFIType.void },
      });
      startedWith = name => { symbols.SetLastError(0); return symbols.GetEnvironmentVariableW(Buffer.from(`${name}\0`, 'utf16le'), null, 0) > 0 || symbols.GetLastError() !== 203; };
    }
  } catch { /* unreadable: nothing is noted */ }
  return startedWith;
};
// The names Bun loaded into this process from its working directory's `.env` files.
const loadedHere = () => {
  const candidates = Object.keys(bunLoaded(process.cwd(), process.env)).filter(name => process.env[name] !== undefined);
  const has = candidates.length ? given() : null;
  return has ? candidates.filter(name => !has(name)) : [];
};
// The names whose values in `env` are Bun's: those noted above, and, in `process.env`, those this process loaded.
const bunNames = (env, windows = process.platform === 'win32') => new Set([...(childValue(env, 'EXACT_BUN_LOADED', windows) ?? '').split(',').filter(Boolean), ...env === process.env ? loadedHere() : []]);

// Both lists leave the shell value for other readers, including backend and package configuration.
function settingEnvironment(env, windows) {
  const fold = windows ? name => name.toUpperCase() : name => name;
  const ignored = new Set([...bunNames(env, windows), ...(childValue(env, 'EXACT_LAUNCH_OMIT', windows) ?? '').split(',')].map(fold));
  return name => ignored.has(fold(name)) ? undefined : childValue(env, name, windows);
}

/** Adds to EXACT_BUN_LOADED, which every process this one starts inherits, the names Bun loaded into this process from
 * `.env` files. Each exact2 script calls it before it starts a process (scripts/app.mjs on import), so the first
 * one's note reaches every process below it. */
export function noteBunLoaded() {
  process.env.EXACT_BUN_LOADED = [...bunNames(process.env)].sort().join(',');
}

/** Each of `names` with its value and source (`environment`, `variants.<name>`, `.env.local` or `.env`), or null
 * where none sets it. */
export function settingValues(app, names, env = process.env, { windows = process.platform === 'win32' } = {}) {
  const files = ENV_FILES.map(file => [file, assignments(app, file)]);
  const shell = settingEnvironment(env, windows), variant = variantEnv(app, env);
  return Object.fromEntries(names.map(name => {
    const value = shell(name);
    if (value !== undefined) return [name, { value, source: 'environment' }];
    if (variant && Object.hasOwn(variant.values, name)) return [name, { value: variant.values[name], source: `variants.${variant.name}` }];
    for (const [file, values] of files) {
      if (!windows && !Object.hasOwn(values, name)) continue;
      const value = childValue(values, name, windows);
      if (value !== undefined) return [name, { value, source: file }];
    }
    return [name, null];
  }));
}

const valueDigest = (value) => createHash('sha256').update(String(value)).digest('hex');

/** Redact a setting record entry to `{ sha256, length, source, launch? }` so receipts and logs never carry raw values (LLP 1153 D4.5, #2723). */
export function redactSetting(entry) {
  if (!entry || typeof entry !== 'object') return entry;
  const sha256 = typeof entry.sha256 === 'string' ? entry.sha256 : typeof entry.value === 'string' ? valueDigest(entry.value) : undefined;
  const length = typeof entry.length === 'number' ? entry.length : typeof entry.value === 'string' ? Buffer.byteLength(entry.value, 'utf8') : undefined;
  return { ...(sha256 !== undefined ? { sha256 } : {}), ...(length !== undefined ? { length } : {}), source: entry.source, ...(entry.launch ? { launch: true } : {}) };
}

/** Redact every entry in a setting record (`redactSetting`). */
export const redactSettings = (record) => Object.fromEntries(Object.entries(record ?? {}).map(([name, entry]) => [name, redactSetting(entry)]));

const settingDigest = (entry) => entry == null ? null : typeof entry.sha256 === 'string' ? entry.sha256 : typeof entry.value === 'string' ? valueDigest(entry.value) : null;

/** The web build's input digest entries for the app `app` (its directory and manifest): each declared name, keyed
 * `import.meta.env.NAME`, with its redacted digest and source (`redactSetting`) as JSON, or
 * null where it would refuse. Defaults come from the build's recorded modules without running them. */
export function settingInputs(app, env = process.env, { modules = new Map(), resolveImport } = {}) {
  const names = settingNames(app.manifest?.env);
  let record = {};
  try {
    if (names.length) {
      const parse = createRequire(import.meta.url)('rolldown/utils').parseSync;
      record = inlineSettings(modules.get('app.ts') ?? '', app.dir, parse, env, {modules,resolveImport}).record;
    }
  } catch { /* A refused graph has no inlined values. */ }
  return Object.fromEntries(names.map(name => [`import.meta.env.${name}`, record[name] ? JSON.stringify(redactSetting(record[name])) : null]));
}

const capturedStageMaps = new Map();
/** Drop the cached stage package-origin record for `path`. */
export function invalidatePackageOriginCache(path) {
  if (path === undefined) { capturedStageMaps.clear(); return; }
  capturedStageMaps.delete(pathKey(canonicalPath(path)));
}
function readCapturedMap(path, parse, opts = {}) {
  const key = pathKey(canonicalPath(path, opts), opts);
  let stat;
  try { stat = statSync(path, { bigint: true }); }
  catch { capturedStageMaps.delete(key); return null; }
  const cached = capturedStageMaps.get(key);
  if (cached && cached.mtimeNs === stat.mtimeNs && cached.ctimeNs === stat.ctimeNs && cached.size === stat.size && cached.ino === stat.ino) {
    return cached.value;
  }
  try {
    const value = parse(JSON.parse(fs.readFileSync(path, 'utf8')));
    if (capturedStageMaps.size >= 64) capturedStageMaps.delete(capturedStageMaps.keys().next().value);
    capturedStageMaps.set(key, { mtimeNs: stat.mtimeNs, ctimeNs: stat.ctimeNs, size: stat.size, ino: stat.ino, value });
    return value;
  } catch {
    capturedStageMaps.delete(key);
    return null;
  }
}

/** The source of a captured package file or a probe beneath it, including checker-only declarations. */
export function packageOrigin(stage, file, opts = {}) {
  const pathMod = opts.path ?? nodePath, windows = opts.windows ?? pathMod.sep === '\\';
  const normOpts = { path: pathMod, windows, cache: opts.cache };
  const stageDir = normalizePath(stage, normOpts), baseStage = canonicalPath(stageDir, normOpts), target = canonicalPath(file, normOpts);
  const validRoots = pairs => pairs.every(([at, from]) => typeof at === 'string' && typeof from === 'string')
    ? pairs.map(([at, from]) => [canonicalPath(at, normOpts), normalizePath(from, normOpts)]).sort((a, b) => b[0].length - a[0].length) : null;
  for (const [name, rootsOf] of [
    ['__exact_declarations.json', record => validRoots(record.packages.map(([at, from]) => [pathMod.resolve(baseStage, at), from]))],
    ['__exact_packages.json', record => validRoots(record.packages.map(([key, from]) => [pathMod.resolve(baseStage, 'node_modules/.packages', key), from]))],
  ]) {
    const roots = readCapturedMap(pathMod.resolve(stageDir, name), rootsOf, normOpts);
    if (!roots) continue;
    for (const [at, from] of roots) {
      const rel = relativeWithin(at, target, normOpts);
      if (rel !== null) return normalizePath(pathMod.resolve(from, rel), normOpts);
    }
  }
  const rel = relativeWithin(baseStage, target, normOpts);
  if (rel && rel.split(pathMod.sep).includes('node_modules')) {
    const app = readCapturedMap(pathMod.resolve(stageDir, '__exact_paths.json'), record => typeof record.app === 'string' ? normalizePath(record.app, normOpts) : null, normOpts);
    if (app) return normalizePath(pathMod.resolve(app, rel), normOpts);
  }
  return target;
}

/** The names a resolution of `source` from `importer` would have chosen, wherever it searched: the specifier with
 * each extension and extension alias of the bundle's `moduleResolution`, as a directory (`package.json`, `index.*`),
 * a bare name in each `node_modules` up the chain, and a package's main fields. Each is recorded present, with its
 * digest, or absent, so a file that would now win makes the build stale and an unrelated one does not. */
export function resolutionCandidates(source, importer, target, packageJsonPath, {base, paths = {}, path: pathMod = nodePath, windows = pathMod.sep === '\\'} = {}) {
  const normOpts = { path: pathMod, windows }, norm = p => normalizePath(p, normOpts);
  const {extensions, extensionAlias, mainFields} = moduleResolution, names = new Set();
  const candidate = path => {
    path = norm(path);
    names.add(path);
    const ext = pathMod.extname(path);
    for (const alias of extensionAlias[ext] ?? []) names.add(path.slice(0, -ext.length) + alias);
    for (const extension of extensions) names.add(path + extension);
    names.add(norm(pathMod.resolve(path, 'package.json')));
    for (const extension of extensions) names.add(norm(pathMod.resolve(path, 'index' + extension)));
  };
  const from = pathMod.dirname(norm(importer));
  if (source.startsWith('.') || pathMod.isAbsolute(source)) {
    candidate(pathMod.resolve(from, source));
  } else if (!source.startsWith('\0') && !source.startsWith('node:')) {
    // The checker may stop at a declaration in an earlier alias target while the bundle falls back to another.
    const alias = Object.keys(paths).find(key => key === source) ?? Object.keys(paths).filter(key => {
      const star = key.indexOf('*');
      return star >= 0 && source.length >= key.length - 1 && source.startsWith(key.slice(0,star)) && source.endsWith(key.slice(star+1));
    }).sort((a,b) => b.indexOf('*') - a.indexOf('*') || b.length - a.length)[0];
    if (alias) {
      const star = alias.indexOf('*'), matched = star < 0 ? '' : source.slice(star,source.length-(alias.length-star-1));
      for (const value of paths[alias]) candidate(pathMod.resolve(norm(base),value.replace('*',matched)));
    }
    const name = source.split('/').slice(0, source.startsWith('@') ? 2 : 1).join('/');
    for (let at = from;; at = pathMod.dirname(at)) {
      const modules = pathMod.resolve(at, 'node_modules');
      names.add(norm(pathMod.resolve(modules, name)));
      names.add(norm(pathMod.resolve(modules, name, 'package.json')));
      if (source !== name) candidate(pathMod.resolve(modules, source));
      if (at === pathMod.dirname(at)) break;
    }
  }
  if (target && pathMod.isAbsolute(target)) names.add(norm(target));
  if (packageJsonPath) {
    // Rolldown reports the selected entry, but a missing earlier main field can win after a file is added.
    const pkgPath = norm(packageJsonPath);
    const manifest = JSON.parse(readFileSync(pkgPath, 'utf8'));
    names.add(pkgPath);
    for (const field of mainFields) if (typeof manifest[field] === 'string') candidate(pathMod.resolve(pathMod.dirname(pkgPath), manifest[field]));
  }
  return [...names];
}

/** Use Rolldown's dependency order after TypeScript erasure, independent of concurrent resolver calls. */
export function orderImportEdges(edges, modules) {
  const positions = new Map([...modules].map(([file, imports]) =>
    [file, new Map([...new Set(imports)].map((id, index) => [id, index]))]));
  return edges.sort(([a,x,k,p],[b,y,l,q]) => a.localeCompare(b)
    || (positions.get(a)?.get(p) ?? Infinity) - (positions.get(b)?.get(q) ?? Infinity)
    || x.localeCompare(y) || k.localeCompare(l));
}

/** Record build inputs, mapping the captured layout back to its sources. */
export function recordSourceInputs(stage, field, files, edges, opts = {}) {
  const pathMod = opts.path ?? nodePath, windows = opts.windows ?? pathMod.sep === '\\';
  const normOpts = { path: pathMod, windows, cache: opts.cache ?? new Map() };
  stage = canonicalPath(stage, normOpts);
  const pathsFile = pathMod.resolve(stage, '__exact_paths.json');
  const {app: rawApp, mounts = [], privateInputs = false} = existsSync(pathsFile) ? JSON.parse(readFileSync(pathsFile, 'utf8')) : {app: stage};
  const app = normalizePath(rawApp, normOpts);
  const roots = [...mounts.map(([name, path]) => [canonicalPath(pathMod.resolve(stage, name), normOpts), normalizePath(path, normOpts)]), [stage, app]];
  const reads = new Map(), declarations = new Map();
  if (field === 'types' || field === 'resolution') {
    try {
      const raw = JSON.parse(readFileSync(pathMod.resolve(stage, '__exact_declarations.json'), 'utf8')).digests ?? {};
      for (const [key, digest] of Object.entries(raw)) declarations.set(pathKey(key, normOpts), digest);
    } catch { /* no staged declarations */ }
  }
  const paths = files.map(input => {
    const [rawPath, rawOriginal] = Array.isArray(input) ? input : [input, null];
    if (!rawPath) return null;
    const path = canonicalPath(rawPath, normOpts), original = rawOriginal ? normalizePath(rawOriginal, normOpts) : null;
    const keep = (file, from) => {
      if (!from) return null;
      from = normalizePath(from, normOpts);
      // Declaration capture deliberately omits implementation sources. Such a checker probe is absent only
      // in the stage; the source's presence and bytes are still resolution inputs.
      let captured; try { captured = statSync(path); } catch { /* absent, or under a file (ENOTDIR) */ }
      const entry = inputEntry(from, captured?.isFile() ? path : from, declarations.get(pathKey(from, normOpts)));
      reads.set(pathKey(from, normOpts), entry);
      // Absent names and directories are freshness entries (`reads`) only; the lists name files read.
      return entry.kind === 'file' ? [file, from] : null;
    };
    const rel = relativeWithin(stage, path, normOpts);
    if (rel === null) return field !== 'modules' ? keep(path, original ?? path) : null;
    const file = rel.split(pathMod.sep).join('/');
    if (file.startsWith('__exact_') || file === 'app.contract.d.ts') return null;
    if (file.split('/').includes('node_modules')) return field === 'types' || field === 'resolution' ? keep(file, original ?? packageOrigin(stage, path, normOpts)) : null;
    if (field === 'modules' && /\.d\.[cm]?ts$/.test(file)) return null;
    let mapped = null;
    for (const [at, from] of roots) {
      const sub = relativeWithin(at, path, normOpts);
      if (sub !== null) { mapped = pathMod.resolve(from, sub); break; }
    }
    return keep(file, mapped);
  }).filter(Boolean).sort(([a],[b]) => a.localeCompare(b));
  const path = pathMod.resolve(stage, '__exact_inputs.json');
  let record = {};
  try { record = JSON.parse(readFileSync(path, 'utf8')); } catch { /* first phase */ }
  record[field] = field === 'resolution' ? [...new Map([...(record[field] ?? []), ...paths])] : paths;
  if (edges) record.edges = edges;
  record.reads = [...new Map([...reads, ...(record.reads ?? []).map(entry => [pathKey(entry.path, normOpts), entry])]).values()].sort((a, b) => a.path.localeCompare(b.path));
  writeFileSync(path, JSON.stringify(record));
  if (pathKey(canonicalPath(app, normOpts), normOpts) !== pathKey(stage, normOpts) && !privateInputs) writeSourceInputs(app, record);
}

/** The same discovery record for web, Cargo and Apple builds, including a reused bake. */
export function writeSourceInputs(app, inputs) {
  if (!inputs) return;
  const dir = resolve(app, '.exact'), path = resolve(dir, 'typescript-inputs.json'), bytes = JSON.stringify(inputs);
  mkdirSync(dir, {recursive:true});
  if (existsSync(path) && readFileSync(path,'utf8') === bytes) return;
  const pending = `${path}.${process.pid}.tmp`;
  writeFileSync(pending, bytes);
  renameSync(pending, path);
}
const bytesDigest = bytes => createHash('sha256').update(bytes).digest('hex');
// A directory's presence only: the names inside it that a resolution would choose are entries of their own.
const inputEntry = (path, captured = path, hash) => {
  try {
    return statSync(captured).isDirectory() ? {kind:'directory',path} : {kind:'file',path,digest:hash ?? bytesDigest(readFileSync(captured))};
  } catch { return {kind:'absent',path}; }
};
export const sourceInputChanges = inputs => (inputs?.reads ?? []).filter(entry => {
  const now = inputEntry(entry.path);
  return now.kind !== entry.kind || now.digest !== entry.digest;
}).map(entry => entry.path);

/** TypeScript's resolver reports successful and failed file probes separately from its loaded source list. */
export function checkerOutput(stdout, opts = {}) {
  const pathMod = opts.path ?? nodePath, windows = opts.windows ?? pathMod.sep === '\\';
  const normOpts = { path: pathMod, windows }, norm = p => normalizePath(p, normOpts);
  const lines = String(stdout ?? '').split(/\r?\n/);
  const source = line => pathMod.isAbsolute(line) && /\.[cm]?[jt]sx?$/.test(line);
  // TypeScript spells Windows paths with `/`; the capture uses native paths.
  const files = lines.filter(source).map(norm);
  const probes = lines.flatMap(line => Array.from(line.matchAll(/(?:File |file |Directory |directory |at )'([^']+)'/g), match => match[1]));
  const resolution = new Set(probes.filter(pathMod.isAbsolute).map(norm));
  for (const line of lines) {
    const imported = /Resolving (?:module|type reference directive) '([^']+)'(?: from |, containing file )'([^']+)'/.exec(line);
    if (imported) for (const path of resolutionCandidates(imported[1], norm(imported[2]), undefined, undefined, normOpts)) resolution.add(path);
  }
  const diagnostics = (lines.some(line => /error TS\d+:/.test(line)) ? lines.filter(line => /error TS\d+:|^\s+\S/.test(line)) : lines.filter(line => !source(line))).join('\n');
  return {files,resolution:[...resolution],diagnostics};
}

/** The app-local code already in a producer's stage. Package code is captured separately by `capturedSources`. */
export function settingSources(stage) {
  stage = canonicalPath(stage);
  const files = new Map();
  const walk = dir => {
    for (const entry of readdirSync(dir, {withFileTypes:true})) {
      if (entry.name === 'node_modules' || dir === stage && entry.name.startsWith('__exact_')) continue;
      const path = resolve(dir, entry.name), file = relative(stage, path).split(sep).join('/');
      if (entry.isDirectory()) walk(path);
      else if (entry.isFile() && /\.(?:[cm]?[jt]sx?|json)$/.test(file) && file !== 'app.js') files.set(file, readFileSync(path, 'utf8'));
    }
  };
  walk(stage);
  return files;
}

const WRAPPERS = ['TSNonNullExpression', 'ParenthesizedExpression', 'ChainExpression', 'TSAsExpression', 'TSSatisfiesExpression', 'TSTypeAssertion'];
const bare = node => { while (node && WRAPPERS.includes(node.type)) node = node.expression; return node; };
const key = node => { const p = bare(node.property); return !node.computed ? p?.name ?? null : p?.type === 'Literal' && typeof p.value === 'string' ? p.value : null; };
const metaEnv = node => node?.type === 'MemberExpression' && key(node) === 'env' && bare(node.object)?.type === 'MetaProperty' && bare(node.object).meta?.name === 'import';
const literal = node => node?.type === 'Literal' && typeof node.value === 'string' ? node.value
  : node?.type === 'TemplateLiteral' && !node.expressions.length ? node.quasis[0].value.cooked : null;
// Every `import.meta.env` in `ast`, and a position's `line:col` in `code`.
const metaEnvs = (ast) => {
  const found = [];
  const walk = node => {
    if (!node || typeof node !== 'object') return;
    if (Array.isArray(node)) { node.forEach(walk); return; }
    if (metaEnv(node)) found.push(node);
    for (const k in node) if (k !== 'parent') walk(node[k]);
  };
  walk(ast);
  return found;
};
const lineColumn = code => offset => { const lines = code.slice(0, offset).split(/\r\n?|\n|\u2028|\u2029/); return `${lines.length}:${lines.at(-1).length + 1}`; };
const READ = 'import.meta.env is read only in a top-level const of an app-local module: const API = import.meta.env.API_BASE_URL, with ?? \'a default\' or without, then API where it is used';

/** The expression a read of `name`, which a launch may give (LLP 1153.002 D2), becomes in a native build's module: the
 * launch's value, which the stage's `__exact_launch.ts` asked for before any module's code ran (`typescript.mjs`
 * `launchModule`), else `value`, the build's. Each reading file imports it as `local` on a line of its own after its last, so no
 * line moves. */
const launchRead = (local, name, value) => `(${local}[${JSON.stringify(name)}] ?? ${JSON.stringify(value)})`;
const named = node => node?.name ?? node?.value;
const bound = (pattern, names = []) => {
  if (pattern?.type === 'Identifier') names.push(pattern.name);
  else if (pattern?.type === 'ObjectPattern') for (const p of pattern.properties) bound(p.type === 'RestElement' ? p.argument : p.value, names);
  else if (pattern?.type === 'ArrayPattern') for (const p of pattern.elements) bound(p, names);
  else if (pattern?.type === 'AssignmentPattern') bound(pattern.left, names);
  else if (pattern?.type === 'RestElement') bound(pattern.argument, names);
  return names;
};
// Index a module's value declarations, imports, explicit exports and star re-exports for ECMA-262 ResolveExport.
const moduleExports = body => {
  const vars = new Map(), imports = new Map(), exported = new Map(), stars = [];
  for (const statement of body) {
    const s = ['ExportNamedDeclaration', 'ExportDefaultDeclaration'].includes(statement.type) ? statement.declaration ?? statement : statement;
    if (s.type === 'VariableDeclaration' && statement.exportKind !== 'type') for (const d of s.declarations) {
      if (d.id.type !== 'Identifier') {
        if (statement.type === 'ExportNamedDeclaration') for (const name of bound(d.id)) exported.set(name, { local: name });
        continue;
      }
      vars.set(d.id.name, d.init);
      if (statement.type === 'ExportNamedDeclaration') exported.set(d.id.name, { local: d.id.name });
    }
    if (statement.type === 'ImportDeclaration' && statement.importKind !== 'type') for (const x of statement.specifiers) {
      if (x.importKind !== 'type') imports.set(x.local.name, { source: statement.source.value, imported: x.type === 'ImportDefaultSpecifier' ? 'default' : named(x.imported), namespace: x.type === 'ImportNamespaceSpecifier' });
    }
    if (statement.type === 'ExportNamedDeclaration' && statement.exportKind !== 'type') {
      if (s.id?.name) exported.set(s.id.name, { local: s.id.name });
      for (const x of statement.specifiers ?? []) if (x.exportKind !== 'type') exported.set(named(x.exported), statement.source
        ? { source: statement.source.value, imported: named(x.local) } : { local: named(x.local) });
    }
    if (statement.type === 'ExportDefaultDeclaration') exported.set('default', { node: s });
    if (statement.type === 'ExportAllDeclaration' && statement.exportKind !== 'type') {
      if (statement.exported) exported.set(named(statement.exported), { namespace: true });
      else stars.push(statement.source.value);
    }
  }
  return { vars, imports, exported, stars };
};
// Follow the grant's bindings through app-local imports without evaluating module code (LLP 1153.002 D3),
// resolving exports by ECMA-262 ResolveExport as `__exact_facts.mjs` `resolveExport` does.
const constsRead = (modules, resolveImport) => {
  const seen = new Map(), cache = new Map(), ambiguous = Symbol();
  const info = file => {
    if (!file || !modules.has(file)) return null;
    if (!cache.has(file)) cache.set(file, moduleExports(modules.get(file).body));
    return cache.get(file);
  };
  const resolveLocal = (file, local, resolveSet) => {
    const m = info(file);
    if (!m) return undefined;
    const imp = m.imports.get(local);
    if (!imp) return { file, local };
    if (imp.namespace) return undefined;
    return resolveExport(resolveImport(file, imp.source), imp.imported, resolveSet);
  };
  const resolveExport = (file, name, resolveSet = new Set()) => {
    const m = info(file);
    if (!m) return undefined;
    const id = `${file}\0${name}`;
    if (resolveSet.has(id)) return undefined;
    resolveSet.add(id);
    const entry = m.exported.get(name);
    if (entry?.namespace) return undefined;
    if (entry && 'local' in entry) return resolveLocal(file, entry.local, resolveSet);
    if (entry && 'source' in entry) return resolveExport(resolveImport(file, entry.source), entry.imported, resolveSet);
    if (entry?.node) return { file, node: entry.node };
    if (name === 'default') return undefined;
    let found;
    for (const source of m.stars) {
      const next = resolveExport(resolveImport(file, source), name, resolveSet);
      if (next === ambiguous) return ambiguous;
      if (!next) continue;
      if (found && (found.file !== next.file || (found.local ? found.local !== next.local : found.node !== next.node))) return ambiguous;
      found = next;
    }
    return found;
  };
  const exported = (file, name) => {
    const target = resolveExport(file, name);
    if (!target || target === ambiguous) return;
    if (target.local) binding(target.file, target.local);
    else walk(target.file, target.node);
  };
  const binding = (file, name) => {
    const m = info(file);
    if (!m || seen.get(file)?.has(name)) return;
    if (!seen.has(file)) seen.set(file, new Set());
    seen.get(file).add(name);
    if (m.vars.has(name)) walk(file, m.vars.get(name));
    const imp = m.imports.get(name);
    if (imp && !imp.namespace) exported(resolveImport(file, imp.source), imp.imported);
  };
  const walk = (file, node) => {
    if (!node || typeof node !== 'object') return;
    if (Array.isArray(node)) { node.forEach(n => walk(file, n)); return; }
    if (node.type === 'Identifier') { binding(file, node.name); return; }
    // A namespace import reads the selected export, rather than unrelated exports in that file.
    if (node.type === 'MemberExpression' && bare(node.object)?.type === 'Identifier' && key(node) !== null) {
      const imp = info(file)?.imports.get(bare(node.object).name);
      if (imp?.namespace) { exported(resolveImport(file, imp.source), key(node)); return; }
    }
    for (const k in node) if (k !== 'parent' && !(k === 'property' && node.type === 'MemberExpression' && !node.computed) && !(k === 'key' && node.type === 'Property' && !node.computed)) walk(file, node[k]);
  };
  const target = resolveExport('app.ts', 'grants');
  if (!target || target === ambiguous) return null;
  if (target.local) binding(target.file, target.local);
  else walk(target.file, target.node);
  const init = target.local ? info(target.file)?.vars.get(target.local) : target.node;
  return { seen, init };
};

/** Rewrite top-level setting consts in app.ts's transitive app-local imports and return app.ts's code
 * and each setting's value and source. The manifest declares every name, all reads share its default, and a
 * declared name must be read in this graph. A launch-marked name reads the launch's value before the build's
 * (LLP 1153.002); grants may not depend on it, including through imports. With `launches: false`, the web inlines
 * the build's value and still records `launch: true`. `parse` is Rolldown's parser. */
export function inlineSettings(code, app, parse, env = process.env, { launches = true, modules = new Map([['app.ts', code]]), resolveImport = () => null, syntaxError = false } = {}) {
  const entries = manifestEnv(app), declared = settingNames(entries), launch = launchNames(entries);
  const preloads = manifestOf(app).preload ?? {};
  const refusals = declared.filter(name => typeof name !== 'string' || !NAME.test(name)).map(name => typeof name === 'object' && name !== null
    ? `app.json's "env": ${JSON.stringify(name)} is not a setting: write its name, or { "name": "API_BASE_URL", "launch": true } for one a launch may give`
    : `app.json's "env": ${JSON.stringify(name)} is not a setting's name (import.meta.env names are [A-Z][A-Z0-9_]*)`);
  for (const name of launch) if (name.startsWith('EXACT_')) refusals.push(`app.json's "env": ${name} is marked "launch": true, and a name that begins with EXACT_ is the host's: rename the setting`);
  for (const name of declared) if (!launch.has(name) && (name === 'EXACT_BUN_LOADED' || name === 'EXACT_LAUNCH_OMIT')) refusals.push(`app.json's "env": ${name} is reserved for the build's internal setting list: rename the setting`);
  for (const name of launch) if (entries.some(entry => entry === name || entryName(entry) === name && entry.launch !== true)) refusals.push(`app.json's "env" names ${name} twice, once marked "launch": true: name it once`);
  const reads = [], parsed = new Map();
  for (const [file, source] of modules) {
    if (file.endsWith('.json') || /\.d\.[cm]?ts$/.test(file)) continue;
    const result = parse(file, source), allowed = new Set(), at = lineColumn(source);
    // The type check says what does not parse.
    if (result.errors?.length) { syntaxError = true; continue; }
    parsed.set(file, { body: result.program.body });
    for (const statement of result.program.body) {
      const s = statement.type === 'ExportNamedDeclaration' ? statement.declaration : statement;
      if (s?.type !== 'VariableDeclaration' || s.kind !== 'const') continue;
      for (const d of s.declarations) {
        const init = bare(d.init), fallback = init?.type === 'LogicalExpression' && init.operator === '??' ? bare(init.right) : null;
        const read = fallback ? bare(init.left) : init;
        if (d.id.type !== 'Identifier' || read?.type !== 'MemberExpression' || !metaEnv(bare(read.object)) || key(read) === null) continue;
        allowed.add(bare(read.object).start);
        const wrappers = [];
        for (let node = d.init; node !== init; node = node.expression) wrappers.push(node);
        const typed = wrappers.some(node => ['TSAsExpression', 'TSSatisfiesExpression', 'TSTypeAssertion'].includes(node.type));
        reads.push({ file, name: key(read), id: d.id.name, node: init, wrappers, widen: !d.id.typeAnnotation && !typed, fallback, at: at(read.start) });
      }
    }
    for (const node of metaEnvs(result.program)) if (!allowed.has(node.start)) refusals.push(`${file}:${at(node.start)}: ${READ}`);
  }
  // Grants are the build's (LLP 1153.002 D3): over a marked name's const they would hold the build's value, which a
  // launch replaces. Keyed grants select by `const origin`.
  const dependencies = constsRead(parsed, resolveImport);
  for (const read of reads) {
    if (!launch.has(read.name) || !dependencies || !(dependencies.seen.get(read.file)?.has(read.id) || read.file === 'app.ts' && read.id === 'origin' && bare(dependencies.init)?.type === 'ObjectExpression')) continue;
    refusals.push(`${read.file}:${read.at}: grants read ${read.id}, and import.meta.env.${read.name} is one a launch may give ("launch": true in app.json), while grants are fixed at build: grant what a launch may name (net.fetch https:, net.fetch http:, or each origin it may give) without ${read.id}`);
  }
  // Read twice, a name takes the one default: else the record would say one value and the module hold two.
  const said = (fallback) => (fallback ? JSON.stringify(literal(fallback)) : 'no default'), first = new Map();
  for (const read of reads) {
    const seen = first.get(read.name);
    if (!seen) first.set(read.name, read);
    else if (said(seen.fallback) !== said(read.fallback)) refusals.push(`${read.file}:${read.at}: import.meta.env.${read.name} is read again with ${said(read.fallback)}, and at ${seen.file}:${seen.at} with ${said(seen.fallback)}: read it once, or give every read the same default`);
  }
  for (const { file, name, at } of reads) if (!declared.includes(name)) refusals.push(`${file}:${at}: import.meta.env.${name} is not declared: add "${name}" to app.json's "env" (every declared value is public: it ships in the module on every host)`);
  for (const name of declared) if (!syntaxError && NAME.test(name) && !reads.some(r => r.name === name)) refusals.push(`import.meta.env.${name}: app.json's "env" declares it, and app.ts and its app-local imports read it nowhere: read it as const X = import.meta.env.${name}, or remove it from "env"`);
  const values = settingValues(app, declared.filter(name => reads.some(r => r.name === name)), env), record = {};
  for (const [file, source] of modules) {
    const edits = [];
    // This file's name for the launch's values: one its text never spells, so it neither shadows nor is shadowed.
    let local = '__exact_launch';
    while (source.includes(local)) local += '_';
    for (const { name, node, wrappers, widen, fallback, at } of reads.filter(read => read.file === file)) {
      if (!declared.includes(name)) continue;
      const given = fallback ? literal(fallback) : null;
      if (fallback && given === null) { refusals.push(`${file}:${at}: import.meta.env.${name}'s default after ?? must be a string literal`); continue; }
      const setting = values[name] ?? (fallback ? { value: given, source: 'default' } : null);
      if (!setting) { if (!refusals.some(r => r.startsWith(`import.meta.env.${name} has no value`))) refusals.push(`import.meta.env.${name} has no value: set it in the environment, in .env.local or in .env beside app.json (read in that order), or write a default: import.meta.env.${name} ?? '…'`); continue; }
      record[name] ??= launch.has(name) ? { ...setting, launch: true } : setting;
      // Widen only inferred reads: authored types check the selected literal themselves.
      const selected = JSON.stringify(setting.value);
      const value = !widen ? selected : /\.[cm]?tsx?$/.test(file) ? `(${selected} as string)` : `/** @type {string} */ (${selected})`;
      const launched = launches && launch.has(name);
      edits.push([node.start, node.end, launched ? launchRead(local, name, setting.value) : value]);
      // A launch may give any string: remove literal checks, keeping the other wrappers around the read.
      if (launched) for (const wrapper of wrappers) {
        if (wrapper.type !== 'TSSatisfiesExpression' && wrapper.typeAnnotation?.typeName?.name !== 'const') continue;
        edits.push([wrapper.start, wrapper.expression.start, ''], [wrapper.expression.end, wrapper.end, '']);
      }
    }
    code = source;
    for (const [start, end, value] of edits.sort((a, b) => b[0] - a[0])) code = code.slice(0, start) + value + code.slice(end);
    if (launches && reads.some(read => read.file === file && launch.has(read.name))) {
      const path = './' + relative(dirname(file), '__exact_launch').split(sep).join('/');
      code += `\nimport { launched as ${local} } from '${path}';\n`;
    }
    modules.set(file, code);
  }
  for (const [preload, field, name] of preloadSettings(preloads)) {
    if (!declared.includes(name)) refusals.push(`preload.${preload}.${field}: setting ${name} is not declared in app.json's env`);
    else if (!syntaxError && typeof record[name]?.value !== 'string') refusals.push(`preload.${preload}.${field}: setting ${name} has no build value or ?? default`);
  }
  if (refusals.length) throw new Error(refusals.join('\n'));
  return { code: modules.get('app.ts'), record, reads: reads.map(({file,name}) => ({file,name})) };
}

function* preloadSettings(preloads) {
  for (const [preload, entry] of Object.entries(preloads)) {
    const fields = [['url', entry.url], ['body', entry.body], ...Object.entries(entry.headers ?? {}).map(([key, value]) => [`headers.${key}`, value])];
    for (const [field, text] of fields) if (typeof text === 'string') for (const reference of text.matchAll(/{{|{env:([^{}]*)}/g)) {
      if (reference[1] !== undefined) yield [preload, field, reference[1]];
    }
  }
}

/** A backend selection rewrites a code literal, not the setting the preload reads (LLP 1162.000 D2). */
export function checkPreloadBackend(app, record, previous, selection) {
  if (!selection || !previous || previous === selection.origin) return;
  const refusals = [];
  for (const [preload, field, name] of preloadSettings(manifestOf(app).preload ?? {})) {
    const value = record[name]?.value;
    let url; try { url = new URL(value); } catch { continue; }
    if (url.origin === previous && url.pathname === '/' && !url.search && !url.hash)
      refusals.push(`preload.${preload}.${field}: setting ${name} is ${value}, but ${selection.source} selects ${selection.origin} by rewriting app.ts's origin literal; the preload cannot use that setting with this selection`);
  }
  if (refusals.length) throw new Error(refusals.join('\n'));
}

/** Each `import.meta.env` in the captured module `file`, the app's or a package's, as `{ start, end, why }`: once
 * `inlineSettings` has run, app-local modules have none left, so any is a read where none is allowed. `where(':line:col')` names
 * the place, as the capture names it (`path:line:col`, or `name@version (path:line:col)` in a package). */
export function envReads(file, code, parse, where, inPackage = false) {
  if (!/\bimport\b/.test(code) || /\.d\.[cm]?ts$/.test(file) || !/\.[cm]?[jt]sx?$/.test(file)) return [];
  const lang = /\.[cm]?tsx?$/.test(file) ? (file.endsWith('x') ? 'tsx' : 'ts') : 'js', at = lineColumn(code);
  return metaEnvs(parse(code, { lang })).map(node => ({ start: node.start, end: node.end, why: inPackage
    ? `${where(`:${at(node.start)}`)} reads import.meta.env, which only app-local modules may: an app-local module reads the setting (const API = import.meta.env.API_BASE_URL) and passes it in`
    : `${where(`:${at(node.start)}`)}: ${READ}` }));
}
export const strayReads = (...args) => envReads(...args).map(read => read.why);

/** Each setting of `record` (name to the value and source a build inlined) whose value its sources give otherwise
 * now, as `{ name, built, now }` (a setting, or null where none is set). With `app`, the app's directory beside the
 * build, each is read again from `env` and the app's files; without it (a build copied away from them) only `env` can
 * change one, and a name it leaves unset keeps the build's value. `launch` is the environment the app is started with
 * where a launch gives a marked name's value (Apple, Linux, Windows; LLP 1153.002 D2): a value it gives one, empty or
 * not and however it came there (what Bun loaded from `.env` too), is the launch's (an empty one reads the build's),
 * not a source of the build, and the name is not counted. With `windows`, the app is a Windows process, which reads a
 * name in `launch` without regard to case (`childValue`). */
export function settingChanges(record, env = process.env, app = null, { launch = null, windows = process.platform === 'win32' } = {}) {
  const read = app ? settingValues(app, Object.keys(record), env, { windows }) : null;
  const shell = app ? null : settingEnvironment(env, windows);
  return Object.entries(record).flatMap(([name, was]) => {
    if (launch && was?.launch && childValue(launch, name, windows) !== undefined) return [];
    const built = redactSetting(was), value = shell?.(name);
    const now = read ? (read[name] ? redactSetting(read[name]) : (was?.source === 'default' ? built : null))
      : value !== undefined ? redactSetting({ value, source: 'environment' }) : built;
    return settingDigest(now) === settingDigest(built) ? [] : [{ name, built, now }];
  });
}

/** `env`'s value for `name` in a process started with it. Windows reads a name without regard to case, and of
 * entries that differ only in case the child gets the first in sort order, which is the one Node's `child_process`
 * passes (https://nodejs.org/api/child_process.html#child_processspawncommand-args-options, `options.env`). */
export function childValue(env, name, windows) {
  if (!windows) return env[name];
  const upper = name.toUpperCase();
  const key = Object.keys(env).filter(key => key.toUpperCase() === upper).sort()[0];
  return key === undefined ? undefined : env[key];
}

/** `settingChanges` for the build in `dist`, from what its `.exact-build.json` says it inlined (`env`). */
export function changedSettings(dist, env = process.env, app = null) {
  let built = {};
  try { built = JSON.parse(readFileSync(resolve(dist, '.exact-build.json'), 'utf8')).env ?? {}; } catch { /* no record: none inlined */ }
  return settingChanges(built, env, app);
}

/** What the bake in `baked` inlined (its receipt's `env`), as a native build's record keeps it beside the app's
 * directory `app`, together with its module and checker inputs. */
export function bakedSettings(baked, app) {
  let record = {};
  try { record = JSON.parse(readFileSync(resolve(baked, 'app.module.json'), 'utf8')); } catch { /* no TypeScript module */ }
  let typescriptSources;
  try { typescriptSources = JSON.parse(readFileSync(resolve(baked,'app.sources.json'),'utf8')); } catch { /* no TypeScript module */ }
  writeSourceInputs(app, typescriptSources);
  return { ...(record.env ? {settings:{dir:app,env:redactSettings(record.env)}} : {}), ...(typescriptSources ? {typescriptSources} : {}) };
}

const COMPAT_NEEDLE = Buffer.from('{"id":"');
const COMPAT_HEADER = /^\{"id":"[0-9a-f]{32}","inputs":$/;

/** Extract baked `compat.json` records embedded in executable or library bytes. */
export function scanEmbeddedCompat(bytes) {
  const buf = Buffer.isBuffer(bytes) ? bytes : Buffer.from(bytes, 'utf8');
  const identities = [];
  let cursor = 0;
  while (cursor < buf.length) {
    const at = buf.indexOf(COMPAT_NEEDLE, cursor);
    if (at === -1 || at + 50 > buf.length) break;
    cursor = at + COMPAT_NEEDLE.length;
    if (!COMPAT_HEADER.test(buf.toString('latin1', at, at + 50))) continue;
    let depth = 0, quoted = false, escaped = false;
    for (let i = at; i < buf.length; i++) {
      const b = buf[i];
      if (b === 0) break;
      if (quoted) {
        if (escaped) escaped = false;
        else if (b === 0x5c) escaped = true;
        else if (b === 0x22) quoted = false;
      } else if (b === 0x22) quoted = true;
      else if (b === 0x7b || b === 0x5b) depth++;
      else if (b === 0x7d || b === 0x5d) {
        if (--depth === 0) {
          try { identities.push(JSON.parse(buf.toString('utf8', at, i + 1))); } catch { /* malformed means no identity */ }
          cursor = i + 1;
          break;
        }
      }
    }
  }
  return identities;
}

/** Validate that embedded compatibility records agree on one compatibility id and optional `appId`. */
export function singleEmbeddedCompat(records, appId) {
  if (!records.length) return { present: false, compat: null };
  const id = records[0]?.id;
  if (records.some(m => !m?.inputs || m.id !== id || (appId && m.inputs.app !== appId))) {
    return { present: true, compat: null };
  }
  return { present: true, compat: records[0] };
}

// A native build's settings (a Linux or Android executable, the Canvas reader's APK) are bound to the executable a
// successful build made: `<executable>.settings.json` holds its digest beside its backend and inlined settings. The bake's own
// receipt cannot stand in, as an interrupted rebuild writes a new one and leaves the old executable.
const digest = (path) => createHash('sha256').update(readFileSync(path)).digest('hex');

/** After `executable` of the app `app` (its directory and manifest) built: its backend, baked grants and inlined
 * settings, bound to it by its digest. `baked` is the bake's output directory, where the build knows it; else the one
 * the executable's dep-info names (`<executable>.d`), whose bytecode or `compat.json` it embeds. */
export function recordBuiltSettings(executable, app, baked = null) {
  const fromDepInfo = !baked;
  let embeddedBytecode = false;
  if (fromDepInfo) {
    let line = '';
    try { line = readFileSync(`${executable}.d`, 'utf8').split(/\r?\n/)[0].trimEnd(); } catch { /* no dep-info */ }
    const at = line.indexOf(': ');
    const deps = at < 0 ? [] : line.slice(at + 2).split(/(?<!\\) /).map((path) => path.replace(/\\ /g, ' '));
    const hbc = deps.find((path) => /[\\/]build[\\/][^\\/]+(?:[\\/]|-)[0-9a-f]{16}[\\/]out[\\/]app\.hbc$/.test(path));
    const found = hbc ?? deps.find((path) => /[\\/]build[\\/][^\\/]+(?:[\\/]|-)[0-9a-f]{16}[\\/]out[\\/]compat\.json$/.test(path));
    embeddedBytecode = Boolean(hbc);
    baked = found ? dirname(isAbsolute(found) ? found : resolve(app.workspace ?? app.dir ?? '.', found)) : null;
  }
  const bytes = readFileSync(executable);
  let staged = null;
  if (baked && existsSync(resolve(baked, 'compat.json'))) staged = JSON.parse(readFileSync(resolve(baked, 'compat.json'), 'utf8'));
  // Cargo can rewrite OUT_DIR before another build records its executable. Read the grants and
  // digest from the same bytes, and accept the staged TypeScript metadata only for that bake.
  const embedded = fromDepInfo ? singleEmbeddedCompat(scanEmbeddedCompat(bytes), app.id) : null;
  const compat = fromDepInfo ? embedded.compat : staged;
  if (embedded?.present && !compat || fromDepInfo && staged && !compat) return;
  const inputs = compat?.inputs;
  const grants = typeof inputs?.grantCeiling === 'string' && (!app.id || inputs.app === app.id) ? inputs.grantCeiling : null;
  const rustGrants = grants !== null && typeof inputs.javascriptGrants === 'string' && typeof inputs.rustGrants === 'string' ? inputs.rustGrants : null;
  // Read TypeScript metadata only when this build actually embeds the module, never from a stale
  // `app.module.json` left in Cargo's OUT_DIR by an earlier TypeScript build.
  const embedsTs = compat ? compatHasTypescript(compat) === true
    : fromDepInfo ? embeddedBytecode : Boolean(baked && existsSync(resolve(baked, 'app.module.json')));
  if (fromDepInfo && embedsTs && compat && (staged?.id !== compat.id || compatHasTypescript(staged) !== true)) return;
  const hasModule = embedsTs && Boolean(baked && existsSync(resolve(baked, 'app.module.json')));
  let backendOrigin = null;
  if (hasModule) try { backendOrigin = JSON.parse(readFileSync(resolve(baked, 'app.module.json'), 'utf8')).backendOrigin ?? null; } catch { /* no TypeScript backend */ }
  const { settings, typescriptSources } = embedsTs && baked ? bakedSettings(baked, app.dir) : {};
  if (!app.manifest?.env?.length && !backendOrigin && !typescriptSources && !embedsTs && grants === null) return;
  writeFileSync(`${executable}.settings.json`, JSON.stringify({
    sha256: createHash('sha256').update(bytes).digest('hex'),
    env: settings?.env ?? {},
    backendOrigin,
    typescriptSources,
    ...(embedsTs || grants !== null ? { typescript: embedsTs } : {}),
    ...(grants !== null ? { grants } : {}),
    ...(rustGrants !== null ? { rustGrants } : {}),
  }));
}

/** Whether the compatibility record describes a TypeScript bake. An incomplete record may be inconclusive. */
export function compatHasTypescript(compat) {
  const inputs = compat?.inputs;
  if (compat?.embedded?.typescript === true || typeof inputs?.javascriptGrants === 'string'
    || typeof inputs?.typescriptModule === 'string' || inputs?.hermesBytecode != null) return true;
  if (inputs && Object.hasOwn(inputs, 'grantCeiling')) return false;
  return undefined;
}

/** Whether the selected build owns the native TypeScript backend. */
export const buildHasTypescript = (build) => build?.typescript
  ?? (typeof build?.backendOrigin === 'string' ? true : compatHasTypescript(build?.compat));

/** Read settings bound to the selected executable's bytes, including for a Cargo hard link. */
export function boundSettings(executable, sha = null, ordinary = null) {
  for (const path of [executable, ordinary]) {
    if (!path) continue;
    try {
      const record = JSON.parse(readFileSync(`${path}.settings.json`, 'utf8'));
      sha ??= digest(executable);
      if (record.sha256 === sha) return record;
    } catch { /* no readable record bound to the executable */ }
  }
  return null;
}

/** A web build's settings, module/checker inputs, and resolved backend origin: from the JS capture, or the paired native build. */
export function builtSettings(out) {
  let record = {}, sourceInputs, backendOrigin = null;
  try { sourceInputs = JSON.parse(readFileSync(resolve(out,'.gen/typescript/__exact_inputs.json'),'utf8')); } catch { /* native receipt below */ }
  try { backendOrigin = JSON.parse(readFileSync(resolve(out,'.gen/typescript/__exact_backend.json'),'utf8')).origin ?? null; } catch { /* native receipt below */ }
  try { record = JSON.parse(readFileSync(resolve(out, '.gen/typescript/__exact_env.json'), 'utf8')); } catch {
    try {
      const receipt = JSON.parse(readFileSync(resolve(out, 'app.module.json'), 'utf8'));
      record = receipt.env ?? {};
      backendOrigin ??= receipt.backendOrigin ?? null;
      sourceInputs = JSON.parse(readFileSync(resolve(out,'app.sources.json'),'utf8'));
    } catch { /* no data module */ }
  }
  return { ...(Object.keys(record).length ? { env: redactSettings(record) } : {}), ...(sourceInputs ? {sourceInputs} : {}), backendOrigin };
}

/** What the agent's `logs` and the build say of each setting a build inlined: `import.meta.env.NAME (source)`,
 * never its value (LLP 1153 D4.7, #2723), and of one a launch may give, that a launch's value replaces it natively. */
export const settingLines = (record) => Object.entries(record ?? {}).map(([name, { source, launch }]) => `import.meta.env.${name} (${source}${launch ? '; a launch that sets it replaces it, except on Android and the web' : ''})`);

/** The values in a web build's marker, as a drive reports them. */
export const builtSettingLines = dist => { try { return settingLines(JSON.parse(readFileSync(resolve(dist, '.exact-build.json'), 'utf8')).env); } catch { return []; } };
export const isSettingInput = key => key.startsWith('import.meta.env.');

/** The settings the native build `bin` of `app` inlined (LLP 1153 D4) whose sources give them otherwise now, as
 * `import.meta.env.NAME`: a change no file shows, which only a rebuild takes in. What it inlined is the record bound to
 * this executable (`boundSettings`); an app that declares settings and has none bound, an executable another build
 * made, has its record named as the change, so the drive says to build again. With `launch`, the environment a drive
 * starts a Linux executable with, a marked name it sets is the launch's value, not a change (LLP 1153.002 D2); an
 * Android build reads the build's value, so it counts there. */
export function bakedSettingChanges(bin, app, { launch = null } = {}) {
  if (!app.manifest?.env?.length) return [];
  const record = boundSettings(bin);
  if (!record) return [`${bin}.settings.json (none, or another build's)`];
  return settingChanges(record.env, process.env, app.dir, { launch }).map(({ name }) => `import.meta.env.${name}`);
}

const STAGE_SOURCE = /\.[cm]?[jt]sx?$/;
const STAGE_DECLARATION = /\.d\.[cm]?ts$/;
const STAGE_SPECIFIER = /(?:\bfrom|\bimport|\brequire|\bmodule|\b(?:types|path)\s*=)(?:\s|\(|\/\*[\s\S]*?\*\/|\/\/[^\n]*)*(['"])([^'"\r\n]+)\1/g;
const STAGE_EXTS = ['.ts', '.tsx', '.d.ts', '.mts', '.d.mts', '.cts', '.d.cts', '.js', '.jsx', '.mjs', '.cjs'];
const STAGE_ALIAS = {
  '.js': ['.ts', '.tsx', '.d.ts', '.js'],
  '.jsx': ['.tsx', '.d.ts', '.jsx'],
  '.mjs': ['.mts', '.d.mts', '.mjs'],
  '.cjs': ['.cts', '.d.cts', '.cjs'],
};

function resolveStageTarget(stage, candidate) {
  const inside = file => {
    const rel = relativeWithin(stage, file);
    if (!rel || rel.split(sep).includes('node_modules')) return null;
    try { return statSync(file).isFile() ? file : null; } catch { return null; }
  };
  const direct = inside(candidate);
  if (direct) return direct;
  const ext = extname(candidate);
  if (Object.hasOwn(STAGE_ALIAS, ext)) {
    const stem = candidate.slice(0, -ext.length);
    for (const alt of STAGE_ALIAS[ext]) {
      const hit = inside(stem + alt);
      if (hit) return hit;
    }
  }
  for (const suffix of STAGE_EXTS) {
    const hit = inside(candidate + suffix);
    if (hit) return hit;
  }
  for (const suffix of STAGE_EXTS) {
    const hit = inside(join(candidate, 'index' + suffix));
    if (hit) return hit;
  }
  return null;
}

/** Staged `node_modules` mirrors and the captured source files whose bare imports
 * need declarations staged (#2374). When `app.ts` or `__exact_entry.ts` exists,
 * walks only files reachable from the entry (plus ambient `*.d.ts` files included
 * by `__exact_tsconfig.json`) so unrelated files inside mounted `typescript.sources`
 * folders do not pull in conflicting package declarations. */
export function stagedSourceFiles(stage) {
  stage = canonicalPath(stage);
  const mirrors = [], all = [], declarations = [];
  const walk = dir => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const path = join(dir, entry.name);
      if (entry.isDirectory() && entry.name === 'node_modules') mirrors.push(path);
      else if (entry.isDirectory()) walk(path);
      else if (entry.isFile() && STAGE_SOURCE.test(entry.name)) {
        if (STAGE_DECLARATION.test(entry.name)) declarations.push(path);
        if (!entry.name.startsWith('__exact_') && path !== resolve(stage, 'app.js')) all.push(path);
      }
    }
  };
  walk(stage);
  const entry = resolve(stage, '__exact_entry.ts'), app = resolve(stage, 'app.ts');
  if (!existsSync(entry) && !existsSync(app)) return { mirrors, files: all };
  let paths = {};
  try { paths = JSON.parse(readFileSync(resolve(stage, '__exact_tsconfig.json'), 'utf8')).compilerOptions?.paths ?? {}; } catch { /* no tsconfig */ }
  const patterns = Object.entries(paths).map(([key, targets]) => {
    const star = key.indexOf('*');
    return { key, star, prefix: star < 0 ? key : key.slice(0, star), suffix: star < 0 ? '' : key.slice(star + 1), targets: Array.isArray(targets) ? targets : [] };
  });
  const seen = new Set(), queue = [];
  const add = file => { if (file && !seen.has(file)) { seen.add(file); queue.push(file); } };
  if (existsSync(entry)) add(entry);
  if (existsSync(app)) add(app);
  for (const d of declarations) add(d);
  try {
    const inputs = JSON.parse(readFileSync(resolve(stage, '__exact_inputs.json'), 'utf8'));
    for (const [rel] of inputs.modules ?? []) {
      const hit = resolveStageTarget(stage, resolve(stage, rel));
      if (hit && STAGE_SOURCE.test(hit)) add(hit);
    }
  } catch { /* no recorded inputs yet */ }
  while (queue.length) {
    const file = queue.shift();
    let text;
    try { text = readFileSync(file, 'utf8'); } catch { continue; }
    const dir = dirname(file);
    for (const [, , spec] of text.matchAll(STAGE_SPECIFIER)) {
      if (spec.startsWith('./') || spec.startsWith('../')) {
        const hit = resolveStageTarget(stage, resolve(dir, spec));
        if (hit && STAGE_SOURCE.test(hit)) add(hit);
        continue;
      }
      for (const pat of patterns) {
        if (pat.star < 0 ? spec !== pat.key : !(spec.startsWith(pat.prefix) && spec.endsWith(pat.suffix) && spec.length >= pat.prefix.length + pat.suffix.length)) continue;
        const mid = pat.star < 0 ? '' : spec.slice(pat.prefix.length, spec.length - pat.suffix.length);
        for (const target of pat.targets) {
          const hit = resolveStageTarget(stage, resolve(stage, pat.star < 0 ? target : target.replace('*', mid)));
          if (hit && STAGE_SOURCE.test(hit)) { add(hit); break; }
        }
        break;
      }
    }
  }
  const files = [...seen].filter(path => !basename(path).startsWith('__exact_') && path !== resolve(stage, 'app.js'));
  return { mirrors, files };
}

/** Captured-layout TypeScript import resolver for an app directory, matching
 * `contract/cli/src/sources/data/script_paths.rs`: resolves `typescript.sources`
 * mounts from `app.json` and `tsconfig.json` `paths` / `baseUrl` / `extends`. */
export function appScriptPaths(rawApp) {
  const app = canonicalPath(rawApp);
  const mounts = new Map();
  try {
    const resolved = join(app, '.shells/app.json');
    const file = statSync(resolved, { throwIfNoEntry: false })?.isFile() ? resolved : join(app, 'app.json');
    const sources = JSON.parse(readFileSync(file, 'utf8'))?.typescript?.sources;
    if (sources && typeof sources === 'object' && !Array.isArray(sources)) {
      for (const [name, target] of Object.entries(sources)) {
        if (typeof name !== 'string' || !name || name.startsWith('.') || /[/\\]/.test(name) || ['node_modules', 'target', 'dist'].includes(name) || typeof target !== 'string' || !target) continue;
        try {
          const dir = canonicalPath(resolve(app, target));
          if (statSync(dir, { throwIfNoEntry: false })?.isDirectory()) mounts.set(name, dir);
        } catch {}
      }
    }
  } catch {}

  const source = capturedPath => {
    const rel = relative(app, capturedPath);
    if (!rel || isAbsolute(rel) || rel === '..' || rel.startsWith('..' + sep)) return null;
    const parts = rel.split(sep);
    if (parts.some(p => p === 'node_modules' || p === 'target' || p === 'dist')) return null;
    if (parts.slice(0, -1).some(p => p.startsWith('.'))) return null;
    const mounted = mounts.get(parts[0]);
    return mounted ? join(mounted, ...parts.slice(1)) : capturedPath;
  };

  const captured = diskPath => {
    const norm = canonicalPath(diskPath);
    for (const [name, dir] of mounts) {
      const rel = relative(dir, norm);
      if (!isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + sep)) {
        return rel ? join(app, name, rel) : join(app, name);
      }
    }
    const rel = relative(app, norm);
    if (!isAbsolute(rel) && rel !== '..' && !rel.startsWith('..' + sep)) {
      return rel ? join(app, rel) : app;
    }
    return null;
  };

  const readPackageJson = dir => {
    const disk = source(join(dir, 'package.json'));
    if (!disk || !statSync(disk, { throwIfNoEntry: false })?.isFile()) return null;
    try {
      const parsed = JSON.parse(readFileSync(disk, 'utf8'));
      return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
    } catch { return null; }
  };

  const browserAlias = (hit, depth) => {
    for (let dir = dirname(hit); withinPath(app, dir); dir = dirname(dir)) {
      const manifest = readPackageJson(dir);
      if (manifest) {
        const browser = manifest.browser;
        if (browser && typeof browser === 'object' && !Array.isArray(browser)) {
          const key = './' + relative(dir, hit).replaceAll('\\', '/');
          if (Object.hasOwn(browser, key)) {
            if (browser[key] === false) return null;
            if (typeof browser[key] === 'string') {
              const next = resolve(dir, browser[key]);
              if (next !== hit) return tsFile(next, depth + 1);
            }
          }
        }
        break;
      }
      if (dir === app) break;
    }
    return hit;
  };

  const tsFile = (capturedBase, depth = 0) => {
    if (depth >= 6) return null;
    const candidates = ['', '.ts', '.tsx', '.mts', '.cts', '.js', '.jsx', '.mjs', '.cjs'].map(e => capturedBase + e);
    for (const [from, to] of [['.js', ['.ts', '.tsx']], ['.jsx', ['.tsx']], ['.mjs', ['.mts']], ['.cjs', ['.cts']]]) {
      if (capturedBase.endsWith(from)) {
        const stem = capturedBase.slice(0, -from.length);
        for (const ext of to) candidates.push(stem + ext);
      }
    }
    for (const cand of candidates) {
      const disk = source(cand);
      if (disk && statSync(disk, { throwIfNoEntry: false })?.isFile()) return browserAlias(cand, depth);
    }
    const manifest = readPackageJson(capturedBase);
    if (manifest) {
      for (const field of ['browser', 'module', 'main']) {
        if (typeof manifest[field] === 'string') {
          const next = resolve(capturedBase, manifest[field]);
          if (next !== capturedBase) {
            const hit = tsFile(next, depth + 1);
            if (hit) return hit;
          }
        }
      }
    }
    for (const index of ['index.ts', 'index.tsx', 'index.mts', 'index.cts', 'index.js', 'index.jsx', 'index.mjs', 'index.cjs']) {
      const cand = join(capturedBase, index);
      const disk = source(cand);
      if (disk && statSync(disk, { throwIfNoEntry: false })?.isFile()) return browserAlias(cand, depth);
    }
    return null;
  };

  const resolveImportTarget = (dir, value, wildcard, kind, depth) => {
    if (depth >= 8) return null;
    if (typeof value === 'string') {
      const target = wildcard === null ? value : value.replace('*', wildcard);
      if (target.startsWith('.')) return tsFile(resolve(dir, target));
      return target && !target.startsWith('exact:') && !target.startsWith('node:') ? { package: target } : null;
    }
    if (Array.isArray(value)) {
      for (const item of value) {
        const hit = resolveImportTarget(dir, item, wildcard, kind, depth + 1);
        if (hit) return hit;
      }
      return null;
    }
    if (value && typeof value === 'object') {
      for (const cond of ['browser', kind === 'require' ? 'require' : 'import', 'default']) {
        if (Object.hasOwn(value, cond)) {
          const hit = resolveImportTarget(dir, value[cond], wildcard, kind, depth + 1);
          if (hit) return hit;
        }
      }
    }
    return null;
  };

  const packageImport = (capturedImporter, spec, kind) => {
    if (!spec.startsWith('#')) return null;
    for (let dir = dirname(capturedImporter); withinPath(app, dir); dir = dirname(dir)) {
      const manifest = readPackageJson(dir);
      if (manifest) {
        const imports = manifest.imports;
        if (!imports || typeof imports !== 'object' || Array.isArray(imports)) return null;
        if (Object.hasOwn(imports, spec)) return resolveImportTarget(dir, imports[spec], null, kind, 0);
        let best = null;
        for (const [key, value] of Object.entries(imports)) {
          if (key.split('*').length !== 2) continue;
          const star = key.indexOf('*'), prefix = key.slice(0, star), suffix = key.slice(star + 1);
          if (!spec.startsWith(prefix) || !spec.endsWith(suffix) || spec.length < prefix.length + suffix.length) continue;
          if (!best || prefix.length > best.p || (prefix.length === best.p && key.length > best.k)) {
            best = { p: prefix.length, k: key.length, value, w: spec.slice(prefix.length, spec.length - suffix.length) };
          }
        }
        return best ? resolveImportTarget(dir, best.value, best.w, kind, 0) : null;
      }
      if (dir === app) break;
    }
    return null;
  };

  const readConfig = (capturedPath, chain) => {
    if (chain.has(capturedPath)) return null;
    const disk = source(capturedPath);
    if (!disk || !statSync(disk, { throwIfNoEntry: false })?.isFile()) return null;
    chain.add(capturedPath);
    let json;
    try { json = Bun.JSONC.parse(readFileSync(disk, 'utf8')); } catch { return null; }
    if (!json || typeof json !== 'object' || Array.isArray(json)) return null;
    const dir = dirname(disk);
    let base = null, paths = null;
    const parents = json.extends === undefined ? [] : Array.isArray(json.extends) ? json.extends : [json.extends];
    for (const parent of parents) {
      if (typeof parent !== 'string' || !parent.startsWith('.')) return null;
      let target = captured(resolve(dir, parent));
      if (!target) return null;
      if (!statSync(source(target) ?? '', { throwIfNoEntry: false })?.isFile() && !target.endsWith('.json')) target += '.json';
      const inherited = readConfig(target, chain);
      if (!inherited) return null;
      if (inherited.base) base = inherited.base;
      if (inherited.paths) paths = inherited.paths;
    }
    const opts = json.compilerOptions ?? {};
    if (opts && typeof opts === 'object' && !Array.isArray(opts)) {
      if (typeof opts.baseUrl === 'string') {
        const resolvedBase = resolve(dir, opts.baseUrl);
        if (!captured(resolvedBase)) return null;
        base = resolvedBase;
      }
      if (opts.paths && typeof opts.paths === 'object' && !Array.isArray(opts.paths)) {
        paths = { dir, map: opts.paths };
      }
    }
    chain.delete(capturedPath);
    return { base, paths };
  };

  const aliasPaths = new Map();
  let aliasBase = null;
  const cfg = readConfig(join(app, 'tsconfig.json'), new Set());
  if (cfg) {
    let valid = true;
    if (cfg.paths) {
      const baseDir = cfg.base ?? cfg.paths.dir;
      for (const [key, values] of Object.entries(cfg.paths.map)) {
        if (key.split('*').length > 2 || !Array.isArray(values) || !values.length) { valid = false; break; }
        const list = [];
        for (const value of values) {
          if (typeof value !== 'string' || isAbsolute(value) || value.split('*').length > 2) { valid = false; break; }
          const hit = captured(resolve(baseDir, value));
          if (!hit) { valid = false; break; }
          list.push(relative(app, hit));
        }
        if (!valid) break;
        if (cfg.base && !captured(resolve(cfg.base, key))) { valid = false; break; }
        aliasPaths.set(key, list);
      }
    }
    if (valid && cfg.base) aliasBase = captured(cfg.base);
    if (!valid) { aliasPaths.clear(); aliasBase = null; }
  }

  const mapped = spec => {
    let targets = aliasPaths.get(spec), wildcard = null;
    if (!targets) {
      let best = null;
      for (const [key, list] of aliasPaths) {
        const star = key.indexOf('*');
        if (star < 0) continue;
        const prefix = key.slice(0, star), suffix = key.slice(star + 1);
        if (!spec.startsWith(prefix) || !spec.endsWith(suffix) || spec.length < prefix.length + suffix.length) continue;
        if (!best || prefix.length > best.p || (prefix.length === best.p && key.length > best.k)) {
          best = { p: prefix.length, k: key.length, list, w: spec.slice(prefix.length, spec.length - suffix.length) };
        }
      }
      if (best) { targets = best.list; wildcard = best.w; }
    }
    if (targets) {
      for (const target of targets) {
        const hit = tsFile(resolve(app, wildcard === null ? target : target.replace('*', wildcard)));
        if (hit) return hit;
      }
    }
    return aliasBase ? tsFile(resolve(aliasBase, spec)) : null;
  };

  return {
    app,
    source,
    tsFile,
    resolve(capturedImporter, spec, kind = 'import') {
      return spec.startsWith('.') ? tsFile(resolve(dirname(capturedImporter), spec))
        : spec.startsWith('#') ? packageImport(capturedImporter, spec, kind)
        : mapped(spec);
    },
  };
}
