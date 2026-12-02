// `temzdf/internal`: APIs for building temzdf itself further (plugin
// managers, ...). NOTHING HERE IS STABLE: names, arguments and behaviour
// may change in any release, without notice.
//
// `plugin()`: hooks on how modules are resolved and loaded, in the form of
// esbuild's plugins (a subset, the same names and meanings): `onResolve`
// and `onLoad` callbacks chosen by a `filter` and a `namespace`, tried in
// the order they were registered. Unlike esbuild's, the callbacks are
// synchronous: QuickJS resolves and loads modules synchronously, `import()`
// included (doc/design/script-host.md, "Module hooks"). The host calls them
// (crates/temzdf-script/src/host.rs, `Resolve` and `Load`) through the
// prelude's `__temzdfModules`.

import { isAbsolute } from "temzdf/path";

/** How `onLoad`'s `contents` are read: `"ts"` has its types stripped (as
 * the configuration has), `"json"` and `"text"` become a module whose
 * default export is the value or the text. */
export type Loader = "js" | "ts" | "json" | "text";

/** Which paths a callback is for (as esbuild's `OnResolveOptions` and
 * `OnLoadOptions`). */
export interface PluginOptions {
  /** Tested on the path: on the import string for `onResolve`, on the
   * resolved path for `onLoad`. */
  filter: RegExp;
  /** Only paths in this namespace (`onResolve`: the importing module's);
   * left out, any namespace. */
  namespace?: string;
}

/** What an `onResolve` callback gets. */
export interface OnResolveArgs {
  /** The import string, as written. */
  path: string;
  /** The importing module's path (in its namespace). */
  importer: string;
  /** The importing module's namespace (`"file"`: a file). */
  namespace: string;
  /** What the `onLoad` callback that loaded the importing module returned
   * as its `pluginData`. */
  pluginData: unknown;
}

/** What an `onResolve` callback returns to resolve the import; undefined
 * leaves it to the next callback, then to the host's own rules. */
export interface OnResolveResult {
  /** In the namespace `"file"`, an absolute path. */
  path: string;
  /** `[a-z][a-z0-9_-]+`, not `"temzdf"` (default: `"file"`). */
  namespace?: string;
  /** Given to the `onLoad` callbacks of the module. */
  pluginData?: unknown;
}

/** What an `onLoad` callback gets. */
export interface OnLoadArgs {
  path: string;
  namespace: string;
  /** What the `onResolve` callback that resolved the module returned as
   * its `pluginData`. */
  pluginData: unknown;
}

/** What an `onLoad` callback returns to give the module's source;
 * undefined leaves it to the next callback, then (only in the namespace
 * `"file"`) to reading the file. */
export interface OnLoadResult {
  /** The source: text, or UTF-8 bytes. */
  contents: string | Uint8Array;
  /** Default: by the path's extension (`.ts` and `.mts`: `"ts"`, `.json`:
   * `"json"`, else `"js"`). */
  loader?: Loader;
  /** Given to the `onResolve` callbacks of the module's imports. */
  pluginData?: unknown;
}

/** What `setup` gets (as esbuild's `PluginBuild`). */
export interface PluginBuild {
  /** Resolve imports whose string matches. */
  onResolve(options: PluginOptions, callback: (args: OnResolveArgs) => OnResolveResult | undefined): void;
  /** Give the source of modules whose path matches. */
  onLoad(options: PluginOptions, callback: (args: OnLoadArgs) => OnLoadResult | undefined): void;
  /** Resolve `path` as an import from `importer` would be: every plugin's
   * `onResolve` callbacks, then the host's rules. Throws when it cannot
   * be resolved. */
  resolve(path: string, options: { importer: string; namespace?: string }): { path: string; namespace: string };
}

/** A plugin (as esbuild's `Plugin`): `setup` registers its callbacks,
 * synchronously. */
export interface TemzdfPlugin {
  name: string;
  setup(build: PluginBuild): void;
}

type Callback<A, R> = { plugin: string; filter: RegExp; namespace: string | undefined; callback: (args: A) => R };

const resolvers: Callback<OnResolveArgs, OnResolveResult | undefined>[] = [];
const loaders: Callback<OnLoadArgs, OnLoadResult | undefined>[] = [];
/** `pluginData` by module name: from `onResolve` (for its `onLoad`), from
 * `onLoad` (for its imports' `onResolve`). */
const resolvedData = new Map<string, unknown>();
const loadedData = new Map<string, unknown>();

type Native = {
  setHooks(
    resolve: (name: string, base: string) => string | undefined,
    load: (name: string) => [string, boolean] | undefined,
  ): void;
  resolveDefault(base: string, name: string): string;
};
const native = (globalThis as unknown as { __temzdfModules: Native }).__temzdfModules;
let installed = false;

const NAMESPACE = /^[a-z][a-z0-9_-]+$/;
const LOADERS: readonly string[] = ["js", "ts", "json", "text"];

/** "temzdf" and the names under "temzdf/" are the host's: no hook sees
 * them (host.rs, `is_reserved_module`). */
const reserved = (name: string): boolean => name === "temzdf" || name.startsWith("temzdf/");

/** The name QuickJS knows a module by: a file's path, else `ns:path`. */
const moduleName = (namespace: string, path: string): string => (namespace === "file" ? path : `${namespace}:${path}`);

/** A module's namespace and path from its name. Names that are not
 * `ns:path` of a namespace hooks can make (absolute paths, Windows' drives,
 * `temzdf:defaults`, `temzdf eval`'s steps) are files. */
function parseName(name: string): { namespace: string; path: string } {
  const colon = name.indexOf(":");
  const ns = colon < 0 ? "" : name.slice(0, colon);
  return NAMESPACE.test(ns) && ns !== "temzdf" && ns !== "file"
    ? { namespace: ns, path: name.slice(colon + 1) }
    : { namespace: "file", path: name };
}

const isThenable = (v: unknown): boolean =>
  typeof v === "object" && v !== null && typeof (v as { then?: unknown }).then === "function";

/** `callback(args)`, its errors and results naming the plugin. */
function call<A, R>(kind: string, c: Callback<A, R>, args: A): R {
  let r: R;
  try {
    r = c.callback(args);
  } catch (e) {
    throw new Error(`plugin ${c.plugin}: ${kind}: ${e instanceof Error ? e.message : String(e)}`, { cause: e });
  }
  if (isThenable(r)) throw new TypeError(`plugin ${c.plugin}: ${kind} callbacks must return synchronously`);
  if (r !== undefined && (typeof r !== "object" || r === null)) {
    throw new TypeError(`plugin ${c.plugin}: ${kind} returned ${typeof r}, not an object or undefined`);
  }
  return r;
}

const applies = (c: { filter: RegExp; namespace: string | undefined }, namespace: string, path: string): boolean => {
  if (c.namespace !== undefined && c.namespace !== namespace) return false;
  c.filter.lastIndex = 0;
  return c.filter.test(path);
};

/** The module `name` imported from the module `base` names, by the
 * `onResolve` callbacks; undefined: none resolved it. */
function hookResolve(name: string, base: string): string | undefined {
  const importer = parseName(base);
  for (const c of resolvers) {
    if (!applies(c, importer.namespace, name)) continue;
    const r = call("onResolve", c, {
      path: name,
      importer: importer.path,
      namespace: importer.namespace,
      pluginData: loadedData.get(base),
    });
    if (r === undefined) continue;
    if (typeof r.path !== "string") throw new TypeError(`plugin ${c.plugin}: onResolve returned no path`);
    const ns = r.namespace ?? "file";
    if (ns !== "file" && (!NAMESPACE.test(ns) || ns === "temzdf")) {
      throw new TypeError(
        `plugin ${c.plugin}: onResolve: ${JSON.stringify(ns)} is not a namespace ([a-z][a-z0-9_-]+, not "temzdf")`,
      );
    }
    if (ns === "file" && !isAbsolute(r.path)) {
      throw new TypeError(`plugin ${c.plugin}: onResolve: ${r.path} is not an absolute path (the namespace "file")`);
    }
    const resolved = moduleName(ns, r.path);
    if (r.pluginData !== undefined) resolvedData.set(resolved, r.pluginData);
    return resolved;
  }
  // Nothing to be relative to (esbuild: no resolveDir).
  if (importer.namespace !== "file" && (name.startsWith("./") || name.startsWith("../"))) {
    throw new Error(
      `cannot import ${JSON.stringify(name)} from ${base}: no onResolve callback resolved it, and the namespace ${JSON.stringify(importer.namespace)} has no directory`,
    );
  }
  return undefined;
}

/** The module `name`'s source by the `onLoad` callbacks, and whether it is
 * TypeScript; undefined: the file is read. */
function hookLoad(name: string): [string, boolean] | undefined {
  const { namespace, path } = parseName(name);
  for (const c of loaders) {
    if (!applies(c, namespace, path)) continue;
    const r = call("onLoad", c, { path, namespace, pluginData: resolvedData.get(name) });
    if (r === undefined) continue;
    const contents =
      typeof r.contents === "string"
        ? r.contents
        : r.contents instanceof Uint8Array
          ? new TextDecoder().decode(r.contents)
          : undefined;
    if (contents === undefined) throw new TypeError(`plugin ${c.plugin}: onLoad returned no contents`);
    const loader = r.loader ?? (/\.m?ts$/.test(path) ? "ts" : /\.json$/.test(path) ? "json" : "js");
    if (!LOADERS.includes(loader)) {
      throw new TypeError(
        `plugin ${c.plugin}: onLoad: ${JSON.stringify(loader)} is not a loader (${LOADERS.join(", ")})`,
      );
    }
    if (r.pluginData !== undefined) loadedData.set(name, r.pluginData);
    switch (loader) {
      case "ts":
        return [contents, true];
      case "json": {
        let value: unknown;
        try {
          value = JSON.parse(contents);
        } catch (e) {
          throw new SyntaxError(`plugin ${c.plugin}: onLoad: ${name}: ${e instanceof Error ? e.message : String(e)}`);
        }
        return [`export default ${JSON.stringify(value)};\n`, false];
      }
      case "text":
        return [`export default ${JSON.stringify(contents)};\n`, false];
      default:
        return [contents, false];
    }
  }
  if (namespace !== "file")
    throw new Error(`cannot load ${name}: no onLoad callback in the namespace ${JSON.stringify(namespace)} loaded it`);
  return undefined;
}

function checkOptions(plugin: string, kind: string, options: PluginOptions): void {
  if (typeof options !== "object" || options === null || !(options.filter instanceof RegExp)) {
    throw new TypeError(`plugin ${plugin}: ${kind} needs { filter: RegExp }`);
  }
  if (options.namespace !== undefined && typeof options.namespace !== "string") {
    throw new TypeError(`plugin ${plugin}: ${kind}: namespace is not a string`);
  }
}

/** Register a plugin: `setup` runs now and registers its callbacks, which
 * stay as long as the configuration is loaded (a reload starts afresh).
 * They see the imports that resolve from now on: not those of the module
 * calling this, resolved before it ran. A module is resolved and loaded
 * once by its name (QuickJS keeps it): the same name gets its first
 * source. */
export function plugin(p: TemzdfPlugin): void {
  if (typeof p !== "object" || p === null || typeof p.name !== "string" || typeof p.setup !== "function") {
    throw new TypeError("plugin: needs { name: string, setup(build) }");
  }
  const name = p.name;
  const build: PluginBuild = {
    onResolve(options, callback) {
      checkOptions(name, "onResolve", options);
      if (typeof callback !== "function") throw new TypeError(`plugin ${name}: onResolve needs a callback`);
      resolvers.push({ plugin: name, filter: options.filter, namespace: options.namespace, callback });
    },
    onLoad(options, callback) {
      checkOptions(name, "onLoad", options);
      if (typeof callback !== "function") throw new TypeError(`plugin ${name}: onLoad needs a callback`);
      loaders.push({ plugin: name, filter: options.filter, namespace: options.namespace, callback });
    },
    resolve(path, options) {
      const namespace = options?.namespace ?? "file";
      const base = moduleName(namespace, String(options?.importer ?? ""));
      const resolved = reserved(path) ? undefined : hookResolve(path, base);
      return resolved === undefined
        ? { path: native.resolveDefault(base, path), namespace: "file" }
        : parseName(resolved);
    },
  };
  if (isThenable(p.setup(build))) throw new TypeError(`plugin ${name}: setup must run synchronously`);
  if (!installed) {
    native.setHooks(hookResolve, hookLoad);
    installed = true;
  }
}
