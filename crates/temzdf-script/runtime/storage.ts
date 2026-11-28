// temzdf/storage: a key-value store for any module, shaped as browsers'
// extension `storage` API (doc/design/storage.md): `storage.session` (the
// server's memory: across configuration reloads and script host restarts,
// gone with the session) and `storage.local` (a file per namespace under
// the state directory, shared by every session, kept across sessions).
// `storage.local.namespace("NAME")` gives a StorageArea: get, set, remove
// and clear, each a Promise. Values are what JSON holds.
//
// Each call goes to the session (the actions storage.*) from a dispatched
// task of its own, so that it works anywhere (a mapped function, after an
// `await`), the session's tests wait for it, and calls run in the order
// made. Values cross as JSON text, keeping their nulls.
import { dispatch } from "temzdf";

/** What a stored value may be: what JSON holds. */
export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };

/** Keys and their values. */
export type Items = { [key: string]: JsonValue };

/** One namespace of an area (as browsers' `StorageArea`). */
export interface StorageArea {
  /** The items of `keys`: one key, a list of keys, an object of keys and
   * their defaults (given for the keys not there), or nothing for all. The
   * keys not there are left out. */
  get(keys?: string | readonly string[] | Items | null): Promise<Items>;
  /** Set the items, the other keys kept. Rejected for a value JSON does
   * not hold (undefined, a function, a Date, a Map, NaN, ...) and when the
   * namespace would hold more than 10 MiB. */
  set(items: Items): Promise<void>;
  /** Remove one key or a list of keys. */
  remove(keys: string | readonly string[]): Promise<void>;
  /** Remove every key of the namespace (only of this one). */
  clear(): Promise<void>;
}

/** An area: `storage.session` or `storage.local`. */
export interface Area {
  /** The namespace `name` (ASCII letters, digits, `-`, `_` and `.`;
   * others throw a TypeError). Nothing is read yet. Namespaces keep
   * modules from colliding; any module may read any of them. */
  namespace(name: string): StorageArea;
}

type AreaName = "local" | "session";
type Method = "get" | "set" | "remove" | "clear";

const NAME = /^[A-Za-z0-9._-]+$/;

/** What makes `v` not JSON (at `path`), or undefined when it is. */
function notJson(v: unknown, path: string, seen: Set<object>): string | undefined {
  if (v === null || typeof v === "boolean" || typeof v === "string") return undefined;
  if (typeof v === "number") return Number.isFinite(v) ? undefined : `${path} is ${v}`;
  if (typeof v !== "object") return `${path} is ${v === undefined ? "undefined" : `a ${typeof v}`}`;
  if (seen.has(v)) return `${path} refers to itself`;
  seen.add(v);
  try {
    if (Array.isArray(v)) {
      for (let i = 0; i < v.length; i++) {
        if (!(i in v)) return `${path}[${i}] is a hole`;
        const e = notJson(v[i], `${path}[${i}]`, seen);
        if (e !== undefined) return e;
      }
      return undefined;
    }
    const proto = Object.getPrototypeOf(v);
    if (proto !== Object.prototype && proto !== null) {
      return `${path} is a ${(v as object).constructor?.name ?? "object"}, not a plain object`;
    }
    for (const [k, e] of Object.entries(v)) {
      const why = notJson(e, `${path}.${k}`, seen);
      if (why !== undefined) return why;
    }
    return undefined;
  } finally {
    seen.delete(v);
  }
}

/** `items` as JSON text, or a TypeError saying what is not JSON. */
function itemsJson(what: string, items: unknown): string {
  if (typeof items !== "object" || items === null || Array.isArray(items)) {
    throw new TypeError(`${what}: the items are an object`);
  }
  const why = notJson(items, "items", new Set());
  if (why !== undefined) throw new TypeError(`${what}: not JSON: ${why}`);
  return JSON.stringify(items);
}

/** A key or a list of keys as JSON text, or a TypeError. */
function keysJson(what: string, keys: unknown): string {
  const ok = typeof keys === "string" || (Array.isArray(keys) && keys.every((k) => typeof k === "string"));
  if (!ok) throw new TypeError(`${what}: keys are a string or a list of strings`);
  return JSON.stringify(keys);
}

/** Run the action storage.`method` from a dispatched task of its own. */
function call(method: Method, opts: Record<string, string>): Promise<unknown> {
  return new Promise((resolve, reject) => {
    dispatch(async (ctx) => {
      try {
        resolve(await ctx.action.storage[method](opts as never));
      } catch (e) {
        reject(e);
      }
    });
  });
}

function storageArea(area: AreaName, namespace: string): StorageArea {
  const where = { area, namespace };
  const what = (m: Method) => `storage.${area}.namespace(${JSON.stringify(namespace)}).${m}`;
  // (Async functions: what they throw rejects them.)
  return Object.freeze({
    async get(keys?: string | readonly string[] | Items | null): Promise<Items> {
      let json: string | undefined;
      if (keys === undefined || keys === null) json = undefined;
      else if (typeof keys === "string" || Array.isArray(keys)) json = keysJson(what("get"), keys);
      else json = itemsJson(what("get"), keys);
      const text = await call("get", json === undefined ? where : { ...where, keys: json });
      return JSON.parse(text as string) as Items;
    },
    async set(items: Items): Promise<void> {
      await call("set", { ...where, items: itemsJson(what("set"), items) });
    },
    async remove(keys: string | readonly string[]): Promise<void> {
      await call("remove", { ...where, keys: keysJson(what("remove"), keys) });
    },
    async clear(): Promise<void> {
      await call("clear", where);
    },
  });
}

function area(name: AreaName): Area {
  return Object.freeze({
    namespace(ns: string): StorageArea {
      if (typeof ns !== "string" || !NAME.test(ns)) {
        throw new TypeError(`storage.${name}.namespace: ${JSON.stringify(ns)}: letters, digits, '-', '_' and '.' only`);
      }
      return storageArea(name, ns);
    },
  });
}

/** The server's memory: across configuration reloads and script host
 * restarts, gone when the session ends. */
export const session: Area = area("session");
/** A file per namespace under the state directory: shared by every
 * session (a get reads the file, a write changes only the keys it names),
 * kept across sessions; in memory with `--clean`. */
export const local: Area = area("local");

/** The scripts' storage (doc/config.md, "Storage"). */
const storage = Object.freeze({ session, local });
export default storage;
