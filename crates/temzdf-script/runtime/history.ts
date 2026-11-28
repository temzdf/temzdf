// temzdf/history: the prompts' line history (doc/design/prompt-history.md),
// in the script host's memory and, as options.storage says, in
// temzdf/storage (namespace builtin-history, a key per history namespace:
// "local" on disk, shared by every session, "session" across configuration
// reloads, "none" not kept). Lines are kept by namespace: "cmdline"
// (the Vim mode's `:`, `<C-b>:`, the commands finder's edit) and "search"
// (the Vim mode's `/` and `?`), the prompts' promptType; each prompt adds
// its line itself when it runs it (history.add in its onLine). The keys
// (namespace builtin-history, in the prompts marked with promptType) go
// through it: <Up>/<Down> the lines starting as the line did, <C-p>/<C-n>
// every line. Defined when enabled: `import history from
// "temzdf/history"; history.enable();` (defaults.ts does).
import { action, dispatch, schedule } from "temzdf";
import type { KeyContext } from "temzdf";
import { promptType } from "temzdf/command";
import { keyset } from "temzdf/keyset";
import storage from "temzdf/storage";
import type { StorageArea } from "temzdf/storage";
import * as z from "zod/mini";
import { check } from "./lib/validate";

/** Where a namespace's lines are kept besides the script host's memory:
 * `"local"` in `storage.local` (on disk, shared by every session),
 * `"session"` in `storage.session` (across configuration reloads, not on
 * disk), `"none"` nowhere (gone with the script host). */
export type HistoryStorage = "local" | "session" | "none";

/** Settings of the history (history.options in a configuration). */
export const options: {
  /** How many lines a namespace keeps (the oldest go first), when
   * `namespaces[ns].maxCount` does not say. */
  maxCount: number;
  /** Where the lines are kept, when `namespaces[ns].storage` does not
   * say. */
  storage: HistoryStorage;
  /** Settings by namespace. */
  namespaces: Record<string, { maxCount?: number; storage?: HistoryStorage }>;
} = {
  maxCount: 1000,
  storage: "local",
  namespaces: {},
};

/** Each namespace's lines, the newest first. */
const store = new Map<string, string[]>();

function limit(ns: string): number {
  const n = options.namespaces[ns]?.maxCount ?? options.maxCount;
  return Number.isFinite(n) ? Math.max(0, Math.floor(n)) : Number.POSITIVE_INFINITY;
}

// ------------------------------------------------------- the storage

/** The storage namespace holding the lines (a key per history
 * namespace, its lines the newest first). */
const STORAGE_NAMESPACE = "builtin-history";

function whereOf(ns: string): HistoryStorage {
  return options.namespaces[ns]?.storage ?? options.storage;
}

function areaOf(where: HistoryStorage): StorageArea | undefined {
  return where === "none" ? undefined : storage[where].namespace(STORAGE_NAMESPACE);
}

/** The stored lines of a key (what is not a string left out). */
const linesOf = (v: unknown): string[] => (Array.isArray(v) ? v.filter((l): l is string => typeof l === "string") : []);

/** The storage's reads and writes, one after another (the last one's
 * Promise, never rejected). */
let queue: Promise<void> = Promise.resolve();
/** How many are queued or running (a step's result replaces the lines in
 * memory only when it is the last: one queued later had lines added). */
let queued = 0;
/** A failure was said (once). */
let warned = false;

/** Queue `step` after the others, in a dispatched task waiting for it
 * (the session's tests wait for it too); a failure is said once and
 * stops nothing. */
function enqueue(step: () => Promise<void>): void {
  queued += 1;
  const run = queue.then(step).finally(() => {
    queued -= 1;
  });
  queue = run.catch(() => {});
  dispatch(async (ctx) => {
    try {
      await run;
    } catch (e) {
      if (warned) return;
      warned = true;
      const why = e instanceof Error ? e.message : String(e);
      ctx.action.message(`history: cannot keep the lines: ${why}`, { error: true });
    }
  });
}

/** Write `ns`'s lines to its storage as `change` makes them of the
 * stored ones (read first: other sessions may have added some), and take
 * them in memory too. */
function save(ns: string, change: (stored: string[]) => string[]): void {
  const area = areaOf(whereOf(ns));
  if (area === undefined) return;
  enqueue(async () => {
    const lines = change(linesOf((await area.get(ns))[ns]));
    await area.set({ [ns]: lines });
    if (queued === 1) store.set(ns, lines);
  });
}

/** Take the stored lines in (scheduled by history.enable(): after the
 * configuration has run, so that its history.options count): those added
 * meanwhile stay the newest. */
function load(): void {
  enqueue(async () => {
    const used = new Set([options.storage, ...Object.values(options.namespaces).map((n) => n.storage)]);
    for (const where of ["local", "session"] as const) {
      if (!used.has(where)) continue;
      const stored = await storage[where].namespace(STORAGE_NAMESPACE).get();
      for (const [ns, v] of Object.entries(stored)) {
        if (whereOf(ns) !== where) continue;
        const added = store.get(ns) ?? [];
        const lines = [...added, ...linesOf(v).filter((l) => !added.includes(l))];
        lines.splice(limit(ns));
        store.set(ns, lines);
      }
    }
  });
}

/** Add `line` as the newest of `ns`: an empty or blank line is not
 * kept, the same line already there moves to the front, the oldest beyond
 * the namespace's maxCount go. In memory at once; then the stored lines
 * are read, the line added to them alike and written back, and the
 * result is the namespace's lines. */
export function add(ns: string, line: string): void {
  check("history.add", z.string(), ns, "ns");
  check("history.add", z.string(), line, "line");
  if (line.trim() === "") return;
  const max = limit(ns);
  const added = (lines: string[]) => {
    const l = lines.filter((x) => x !== line);
    l.unshift(line);
    l.splice(max);
    return l;
  };
  store.set(ns, added(store.get(ns) ?? []));
  save(ns, added);
}

/** The lines of `ns`, the newest first (a copy). */
export function list(ns: string): string[] {
  check("history.list", z.string(), ns, "ns");
  return [...(store.get(ns) ?? [])];
}

/** Replace the lines of `ns` with `lines` (the newest first) as they are:
 * empty lines, repeats and more than maxCount stay (maxCount applies at
 * the next add). Written to the storage as they are too. */
export function set(ns: string, lines: readonly string[]): void {
  check("history.set", z.string(), ns, "ns");
  check("history.set", z.readonly(z.array(z.string())), lines, "lines");
  store.set(ns, [...lines]);
  const copy = [...lines];
  save(ns, () => copy);
}

// ------------------------------------------------------------- the keys

/** Going through the history in one prompt buffer. */
interface Walk {
  /** Where in the namespace's lines (list(ns)); -1: the line typed. */
  index: number;
  /** What the line was when the walk began: <Up>/<Down> take the lines
   * starting with it, and going past the newest puts it back. */
  typed: string;
  /** The line last put in: once the line differs, the walk is over. */
  last: string;
}

/** The walks under way, by prompt buffer. */
const walks = new Map<number, Walk>();

function bufferOf(ctx: KeyContext): number | undefined {
  return action.panes().find((p) => p.id === ctx.pane)?.buffer;
}

/** Go `dir` (1: older, -1: newer) to the next line starting with the
 * walk's typed line (`filter`), else with anything. */
function walk(ctx: KeyContext, dir: 1 | -1, filter: boolean): void {
  const ns = promptType(ctx);
  const buffer = bufferOf(ctx);
  if (ns === undefined || buffer === undefined) return;
  const pane = { pane: ctx.pane };
  const at = action.text.cursor(pane).line;
  const now = action.text.line(at, pane);
  let w = walks.get(buffer);
  if (w === undefined || w.last !== now) {
    // Nothing went in yet, or the line was edited since: begin again
    // from it, at the newest.
    w = { index: -1, typed: now, last: now };
    walks.set(buffer, w);
  }
  const lines = list(ns);
  const prefix = filter ? w.typed : "";
  let i = Math.min(w.index, lines.length);
  for (;;) {
    i += dir;
    if (i < 0 || i >= lines.length) break;
    if (lines[i]!.startsWith(prefix)) break;
  }
  if (i >= lines.length) return; // Nothing older matches.
  if (i < -1) return; // Already at the line typed.
  const text = i < 0 ? w.typed : lines[i]!;
  w.index = Math.max(i, -1);
  w.last = text;
  action.text.replace({ start: { line: at, character: 0 }, end: { line: at, character: now.length } }, text, pane);
  action.text.setCursor({ line: at, character: text.length }, pane);
}

/** In a prompt marked with promptType. */
const inPrompt = (ctx: KeyContext) => promptType(ctx) !== undefined;

const keys = keyset(
  "builtin-history",
  (d) => {
    // As completion's keys: vim/cmdline maps them itself, before input's.
    const modes = ["vim/cmdline", "input"];
    // Over the input mode's own <Up>/<Down> (moving between the lines).
    d.map(modes, ["<Up>"], (ctx) => walk(ctx, 1, true), {
      when: inPrompt,
      priority: 1,
      desc: "history: older line starting the same",
    });
    d.map(modes, ["<Down>"], (ctx) => walk(ctx, -1, true), {
      when: inPrompt,
      priority: 1,
      desc: "history: newer line starting the same",
    });
    // Below completion's <C-n>/<C-p> (priority 0), which take them while
    // a completion runs and leave them to these otherwise in prompts.
    d.map(modes, ["<C-p>"], (ctx) => walk(ctx, 1, false), {
      when: inPrompt,
      priority: -1,
      desc: "history: older line",
    });
    d.map(modes, ["<C-n>"], (ctx) => walk(ctx, -1, false), {
      when: inPrompt,
      priority: -1,
      desc: "history: newer line",
    });
    d.hook("BufferDeleted", (buffer) => {
      walks.delete(buffer);
    });
  },
  () => walks.clear(),
);

/** The prompts' history (doc/config.md, "Prompt history"): add, list and
 * set by namespace, options, and the keys (namespace builtin-history).
 * enable() also reads the stored lines. */
const history = {
  enable: () => {
    keys.enable();
    schedule(load);
  },
  disable: () => keys.disable(),
  get enabled() {
    return keys.enabled;
  },
  add,
  list,
  set,
  options,
};
export default history;
