// temzdf/pwd (runtime/pwd.ts): working directories by scope, their
// checks, the order a relative path looks them up in, and the copy to a
// split pane (`temzdf test`, doc/dev/testing.md). The Ex commands on them
// are in vim/cd.test.ts.
import { action, startDir, stdpath } from "temzdf";
import { realPath } from "temzdf/fs";
import { dirname, join, SEPARATOR } from "temzdf/path";
import { run } from "temzdf/process";
import pwd from "temzdf/pwd";
import { module, test } from "temzdf/test";
import type { TestContext } from "temzdf/test";

/** What pwd keeps in its owners' variables. */
const VAR = "temzdf-internal-pwd";

let made = 0;
/** A new directory with `subdirs` (`/` between names) in it, made by
 * `mkdir` in the run's cache directory (scripts make none); its real path. */
async function tree(...subdirs: string[]): Promise<string> {
  made += 1;
  const base = join(stdpath("cache")!, `pwd-test-${made}`);
  const dirs = [base, ...subdirs.map((d) => join(base, ...d.split("/")))];
  const r = await run(SEPARATOR === "\\" ? ["cmd", "/c", "mkdir", ...dirs] : ["mkdir", "-p", ...dirs]);
  if (!r.success) throw new Error(`mkdir: ${new TextDecoder().decode(r.stderr)}`);
  return realPath(base);
}

/** Every working directory unset: the workspace's, each tab page's and
 * each pane's. */
function clear(): void {
  action.setVar("workspace", VAR, undefined);
  for (const tab of action.tabs()) action.setVar("tab", VAR, undefined, tab.index);
  for (const p of action.panes()) {
    try {
      action.setVar("pane", VAR, undefined, p.id);
    } catch {
      // Closed meanwhile.
    }
  }
}

const get = (t: TestContext, opt: Parameters<typeof pwd.get>[0]) => t.run(() => pwd.get(opt));

module("pwd", {
  beforeEach(_assert, t) {
    t.run(clear);
  },
  afterEach(_assert, t) {
    t.run(clear);
  },
});

test("set: an absolute path of a directory, else rejected", async (assert, t) => {
  const dir = await tree();
  await assert.rejects(pwd.set("relative/dir", { scope: "workspace" }), /not an absolute path/);
  await assert.rejects(pwd.set(join(dir, "missing"), { scope: "workspace" }), /no such file/);
  const scratch = t.action.text.info({ pane: t.action.buffers().find((b) => b.name === "scratch.txt")!.panes[0] });
  await assert.rejects(pwd.set(scratch.path!, { scope: "workspace" }), /not a directory/);
  assert.equal(get(t, { scope: "workspace" }), startDir, "nothing set");
  await assert.rejects(pwd.set(dir, { scope: "workspace", id: 1 }), TypeError);
  await assert.rejects(pwd.set(dir, { scope: "elsewhere" as never }), TypeError);
});

test("set keeps the path tidy: no . or .., no separator at the end", async (assert, t) => {
  const dir = await tree("a/b");
  await pwd.set(`${join(dir, "a", ".", "b", "..")}${SEPARATOR}`, { scope: "workspace" });
  assert.equal(get(t, { scope: "workspace" }), join(dir, "a"));
  await pwd.set(`${dir}${SEPARATOR}${SEPARATOR}`, { scope: "tab" });
  assert.equal(get(t, { scope: "tab" }), dir);
});

test("get: auto looks at the pane, its tab page, the workspace, then startDir", async (assert, t) => {
  const dir = await tree("w", "t", "p");
  const auto = () => get(t, { scope: "auto" });
  assert.equal(auto(), startDir, "nothing set");
  assert.equal(get(t, { scope: "workspace" }), startDir, "the workspace's falls back too");
  assert.equal(get(t, { scope: "tab" }), undefined);
  assert.equal(get(t, { scope: "pane" }), undefined);
  await pwd.set(join(dir, "w"), { scope: "workspace" });
  assert.equal(auto(), join(dir, "w"));
  await pwd.set(join(dir, "p"), { scope: "pane" });
  assert.equal(auto(), join(dir, "p"), "the pane's before the workspace's");
  await pwd.set(join(dir, "t"), { scope: "tab" });
  assert.equal(auto(), join(dir, "p"), "the pane's before the tab page's");
  assert.equal(get(t, { scope: "tab" }), join(dir, "t"), "each scope its own");
  assert.equal(get(t, { scope: "workspace" }), join(dir, "w"), "set wrote its own scope only");
  t.run(() => pwd.unset({ scope: "pane" }));
  assert.equal(auto(), join(dir, "t"), "then the tab page's");
  t.run(() => pwd.unset({ scope: "tab" }));
  assert.equal(auto(), join(dir, "w"));
  assert.throws(() => t.run(() => pwd.unset({ scope: "workspace" } as never)), TypeError);
  assert.throws(() => get(t, { scope: "workspace", id: 1 }), TypeError);
});

test("ids: a pane's id, a tab page's number", async (assert, t) => {
  const dir = await tree("a", "b", "c");
  const first = t.action.focusedPane()!;
  const other = t.openText("other\n");
  await pwd.set(join(dir, "a"), { scope: "pane", id: first });
  assert.equal(get(t, { scope: "pane" }), undefined, "the focused pane is another");
  assert.equal(get(t, { scope: "pane", id: first }), join(dir, "a"));
  assert.equal(get(t, { scope: "auto", pane: first }), join(dir, "a"));
  assert.equal(get(t, { scope: "auto", pane: other }), startDir);
  t.action.newTab({ buffer: t.action.newBuffer() });
  t.after(() => t.action.closeTab(2));
  await t.settle();
  await pwd.set(join(dir, "b"), { scope: "tab", id: 1 });
  await pwd.set(join(dir, "c"), { scope: "tab" });
  assert.equal(get(t, { scope: "tab", id: 1 }), join(dir, "b"));
  assert.equal(get(t, { scope: "tab" }), join(dir, "c"), "the current one is tab page 2");
  assert.equal(get(t, { scope: "auto", pane: other }), join(dir, "b"), "a pane of tab page 1");
  t.run(() => pwd.unset({ scope: "tab", id: 1 }));
  assert.equal(get(t, { scope: "tab", id: 1 }), undefined);
  assert.equal(get(t, { scope: "tab" }), join(dir, "c"), "the other stays");
});

test("resolve: ~, relative and absolute paths, tidied", async (assert, t) => {
  const dir = await tree("w", "p");
  const home = stdpath("home")!;
  const resolve = (p: string, opt?: { pane?: number }) => t.run(() => pwd.resolve(p, opt));
  assert.equal(resolve("~"), join(home));
  assert.equal(resolve("~/notes/x.md"), join(home, "notes", "x.md"));
  assert.equal(resolve("~x"), join(startDir, "~x"), "only ~ and ~/ are the home directory");
  assert.equal(resolve("a/../b.txt"), join(startDir, "b.txt"), "from startDir while nothing is set");
  await pwd.set(join(dir, "w"), { scope: "workspace" });
  assert.equal(resolve("a.txt"), join(dir, "w", "a.txt"));
  const other = t.openText("other\n");
  await pwd.set(join(dir, "p"), { scope: "pane", id: other });
  assert.equal(resolve("a.txt"), join(dir, "p", "a.txt"), "the focused pane's");
  assert.equal(resolve(`..${SEPARATOR}x${SEPARATOR}`, { pane: other }), join(dir, "x"));
  const absolute = join(dir, "w", ".", "y", "..", "z");
  assert.equal(resolve(absolute), join(dir, "w", "z"), "absolute, tidied");
  assert.equal(dirname(resolve("q")), join(dir, "p"));
});

test("a pane split from one with its own directory gets it too", async (assert, t) => {
  const dir = await tree("p");
  const pane = t.openText("one\n");
  await pwd.set(join(dir, "p"), { scope: "pane" });
  t.action.setVar("pane", "skipFocusBack", true, pane);
  const buffer = t.action.panes().find((p) => p.id === pane)!.buffer;
  const split = t.action.split({ side: "right", buffer })!;
  await t.settle();
  assert.equal(get(t, { scope: "pane", id: split }), join(dir, "p"));
  assert.equal(t.action.getVar("pane", "skipFocusBack", split), undefined, "only the directory");
  t.action.closePane(split);
  // None of its own: none copied.
  t.run(() => pwd.unset({ scope: "pane" }));
  const bare = t.action.split({ side: "right", buffer })!;
  t.after(() => t.action.closePane(bare));
  await t.settle();
  assert.equal(get(t, { scope: "pane", id: bare }), undefined);
});
