// temzdf/pwd: working directories by scope, as Vim's :cd, :tcd and :lcd
// (doc/design/working-directories.md): the workspace's (`:cd`), a tab
// page's (`:tcd`) and a pane's (`:lcd`, Vim's window-local one). Each is
// a variable of its owner (`temzdf-internal-pwd`, which the session
// knows nothing of); the process's working directory never changes. A
// relative path is taken from the pane's, else its tab page's, else the
// workspace's, else `startDir`. enable() (namespace builtin-pwd; the
// defaults do) copies a pane's own directory to the panes split from it.
import { action, dispatch, schedule, startDir, stdpath } from "temzdf";
import { stat } from "temzdf/fs";
import { keyset } from "temzdf/keyset";
import { isAbsolute, join, normalize, parse as parsePath, SEPARATOR } from "temzdf/path";
import * as z from "zod/mini";
import { check, isNullish, parse } from "./lib/validate";

/** Where a working directory is set: the current workspace (`:cd`), a
 * tab page (`:tcd`) or a pane (`:lcd`). */
export type PwdScope = "workspace" | "tab" | "pane";
/** A scope, and whose: `id` as getVar takes it (a pane's id, a tab
 * page's number from 1; the focused pane, the current tab page when left
 * out; none for the workspace). */
export type PwdOpt = { scope: PwdScope; id?: number };

/** The variable each scope keeps its directory in. */
const VAR = "temzdf-internal-pwd";

const scopes = z.enum(["workspace", "tab", "pane"]);
const pwdOpt = z.strictObject({ scope: scopes, id: z.optional(z.number()) });
const getOpt = z.union([pwdOpt, z.strictObject({ scope: z.literal("auto"), pane: z.optional(z.number()) })]);
const unsetOpt = z.strictObject({ scope: z.enum(["tab", "pane"]), id: z.optional(z.number()) });
const resolveOpt = z.optional(z.strictObject({ pane: z.optional(z.number()) }));

/** `p` without `.` and `..` and without a separator at its end (but a
 * root's). */
function tidy(p: string): string {
  const n = normalize(p);
  const trailing = SEPARATOR === "\\" ? /[\\/]+$/ : /\/+$/;
  return n.length > parsePath(n).root.length ? n.replace(trailing, "") : n;
}

/** A variable's value as a directory (undefined unless a string). */
const dirOf = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);

/** A workspace has no id yet (getVar refuses one too). */
function noWorkspaceId(what: string, o: { scope: string; id?: number }): void {
  if (o.scope === "workspace" && o.id !== undefined) throw new TypeError(`${what}: a workspace takes no id`);
}

/** Run `fn` with the plain `action` working, from a dispatched task of its
 * own (as temzdf/storage does): after an `await` no call's context is left. */
function inTask<T>(fn: () => T): Promise<T> {
  return new Promise((resolve, reject) => {
    dispatch((ctx) => {
      try {
        resolve(ctx.atomic(fn));
      } catch (e) {
        reject(e);
      }
    });
  });
}

/** The pane or tab page `scope` means without an id, now; undefined where
 * no call's context is (it is then the one current when it is set). */
function currentOwner(scope: PwdScope): number | undefined {
  try {
    if (scope === "pane") return action.focusedPane();
    if (scope === "tab") return action.currentTab();
  } catch {
    // No context (after an await): decided when it is set.
  }
  return undefined;
}

/** Set the working directory of `opt`'s scope to `dir`: an absolute path
 * of a directory there (symbolic links followed), kept with `.` and `..`
 * taken out and no separator at its end (links not resolved). Only that
 * scope changes. Rejected when `dir` is relative, not there or no
 * directory. */
export async function set(dir: string, opt: PwdOpt): Promise<void> {
  check("pwd.set", z.string(), dir, "dir");
  const o = parse("pwd.set", pwdOpt, opt, "opt");
  noWorkspaceId("pwd.set", o);
  if (!isAbsolute(dir)) throw new Error(`pwd.set: ${dir}: not an absolute path`);
  const id = o.id ?? currentOwner(o.scope);
  const path = tidy(dir);
  if (!(await stat(path)).isDirectory) throw new Error(`pwd.set: ${dir}: not a directory`);
  await inTask(() => {
    if (o.scope === "workspace") action.setVar("workspace", VAR, path);
    else action.setVar(o.scope, VAR, path, id);
  });
}

/** The working directory of `opt`'s scope: the pane's, the tab page's or
 * the workspace's own (undefined when unset; the workspace's is
 * `startDir` then), or with `{ scope: "auto", pane? }` the one in effect
 * for `pane` (the focused one): its own, else its tab page's, else the
 * workspace's. The workspace's and "auto" are never undefined. */
export function get(opt: PwdOpt | { scope: "auto"; pane?: number }): string | undefined {
  const o = parse("pwd.get", getOpt, opt, "opt");
  if (o.scope === "auto") return auto(o.pane);
  noWorkspaceId("pwd.get", o);
  if (o.scope === "workspace") return workspaceDir();
  return dirOf(action.getVar(o.scope, VAR, o.id));
}

function workspaceDir(): string {
  return dirOf(action.getVar("workspace", VAR)) ?? startDir;
}

/** The directory in effect for `pane` (the focused one). */
function auto(pane?: number): string {
  const p = pane ?? action.focusedPane();
  if (p === undefined) return workspaceDir();
  const own = dirOf(action.getVar("pane", VAR, p));
  if (own !== undefined) return own;
  // A float on every tab page: the current one's.
  const tab = action.panes().find((x) => x.id === p)?.tab ?? action.currentTab();
  return dirOf(action.getVar("tab", VAR, tab)) ?? workspaceDir();
}

/** Forget the working directory of a tab page or a pane (the current
 * one's): the next scope out is in effect again. The workspace's stays. */
export function unset(opt: { scope: "tab" | "pane"; id?: number }): void {
  const o = parse("pwd.unset", unsetOpt, opt, "opt");
  action.setVar(o.scope, VAR, undefined, o.id);
}

/** `path` made absolute: `~` and `~/...` in the home directory
 * (`stdpath("home")`), a relative path in the directory in effect for
 * `pane` (the focused one; `get({ scope: "auto", pane })`), an absolute
 * one as it is; `.` and `..` taken out. Whether it is there is not
 * looked at. Code run from a prompt passes `contextPane()` as `pane`. */
export function resolve(path: string, opt?: { pane?: number }): string {
  check("pwd.resolve", z.string(), path, "path");
  const o = parse("pwd.resolve", resolveOpt, opt, "opt");
  const home = stdpath("home");
  const tilde = SEPARATOR === "\\" ? /^~(?:[\\/]|$)/ : /^~(?:\/|$)/;
  if (home !== undefined && tilde.test(path)) return tidy(join(home, path.slice(1)));
  if (isAbsolute(path)) return tidy(path);
  return tidy(join(auto(o?.pane), path));
}

/** Copy a pane's own working directory to the panes split from it (Vim's
 * new windows take their window's :lcd). */
const inherit = keyset("builtin-pwd", (d) => {
  d.hook("PaneOpened", (pane, _kind, from) => {
    if (isNullish(from)) return;
    const dir = dirOf(action.getVar("pane", VAR, from));
    if (dir === undefined) return;
    // (Hooks only read.) Unless the pane got its own meanwhile.
    schedule(() => {
      try {
        if (action.getVar("pane", VAR, pane) === undefined) action.setVar("pane", VAR, dir, pane);
      } catch {
        // It closed meanwhile.
      }
    });
  });
});

/** Working directories (doc/config.md, "Working directories"): set, get,
 * unset and resolve, and the copying to split panes (namespace
 * builtin-pwd). */
const pwd = {
  enable: () => inherit.enable(),
  disable: () => inherit.disable(),
  get enabled() {
    return inherit.enabled;
  },
  set,
  get,
  unset,
  resolve,
};
export default pwd;
