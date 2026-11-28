// The Vim mode's :cd, :tcd, :lcd and :pwd (runtime/vim/ex.ts on
// temzdf/pwd), and the file names of :e and the others taken from the
// working directory (`temzdf test`, doc/dev/testing.md). Relative
// arguments follow what Vim 9.2 was seen to do.
import { action, stdpath } from "temzdf";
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
  const base = join(stdpath("cache")!, `cd-test-${made}`);
  const dirs = [base, ...subdirs.map((d) => join(base, ...d.split("/")))];
  const r = await run(SEPARATOR === "\\" ? ["cmd", "/c", "mkdir", ...dirs] : ["mkdir", "-p", ...dirs]);
  if (!r.success) throw new Error(`mkdir: ${new TextDecoder().decode(r.stderr)}`);
  return realPath(base);
}

/** Every working directory unset. */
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

/** Run Ex command lines in turn; the errors they showed. */
async function ex(t: TestContext, ...lines: string[]): Promise<string[]> {
  const errors: string[] = [];
  for (const line of lines) errors.push(...(await t.keys(`:${line}<CR>`, { allowErrors: true })).errors);
  return errors;
}

/** Each scope's directory, and the one in effect. */
const dirs = (t: TestContext) =>
  t.run(() => ({
    workspace: pwd.get({ scope: "workspace" }),
    tab: pwd.get({ scope: "tab" }),
    pane: pwd.get({ scope: "pane" }),
    auto: pwd.get({ scope: "auto" }),
  }));

module("cd", {
  beforeEach(_assert, t) {
    t.run(clear);
    t.openText("text\n");
  },
  afterEach(_assert, t) {
    t.run(clear);
  },
});

test(":cd A, :lcd B, :tcd sub: the tab page's is B/sub", async (assert, t) => {
  const root = await tree("A/B/sub");
  assert.deepEqual(await ex(t, `cd ${root}`, "cd A", "lcd B", "tcd sub"), []);
  const d = dirs(t);
  assert.equal(d.auto, join(root, "A", "B", "sub"), "relative to the pane's B");
  assert.equal(d.tab, d.auto);
  assert.equal(d.pane, undefined, ":tcd took the pane's away");
  assert.equal(d.workspace, join(root, "A"));
});

test(":cd A, :tcd T, :lcd B, :cd sub: the workspace's is B/sub", async (assert, t) => {
  const root = await tree("A/T/B/sub");
  assert.deepEqual(await ex(t, `cd ${root}`, "cd A", "tcd T", "lcd B", "cd sub"), []);
  const d = dirs(t);
  assert.equal(d.auto, join(root, "A", "T", "B", "sub"), "relative to the pane's B");
  assert.equal(d.workspace, d.auto);
  assert.deepEqual([d.tab, d.pane], [undefined, undefined], ":cd took the tab page's and the pane's away");
});

test(":cd A, :tcd T, :lcd sub: the pane's is T/sub", async (assert, t) => {
  const root = await tree("A/T/sub");
  assert.deepEqual(await ex(t, `cd ${root}`, "cd A", "tcd T", "lcd sub"), []);
  const d = dirs(t);
  assert.equal(d.auto, join(root, "A", "T", "sub"), "relative to the tab page's T");
  assert.equal(d.pane, d.auto);
  assert.equal(d.tab, join(root, "A", "T"), ":lcd leaves the tab page's");
  assert.equal(d.workspace, join(root, "A"));
});

test(":cd with no argument is the home directory; short names as Vim's", async (assert, t) => {
  const root = await tree("a", "b");
  assert.deepEqual(await ex(t, `tc ${join(root, "a")}`, `lc ${join(root, "b")}`), []);
  assert.equal(dirs(t).tab, join(root, "a"));
  assert.equal(dirs(t).pane, join(root, "b"));
  assert.deepEqual(await ex(t, "cd"), []);
  const d = dirs(t);
  assert.equal(await realPath(d.workspace!), await realPath(stdpath("home")!));
  assert.deepEqual([d.tab, d.pane], [undefined, undefined]);
});

test("a failed :cd changes nothing and says why", async (assert, t) => {
  const root = await tree("a", "b");
  assert.deepEqual(await ex(t, `cd ${root}`, "tcd a", "lcd ../b"), []);
  const before = dirs(t);
  for (const cmd of ["cd", "tcd", "lcd"]) {
    const errors = await ex(t, `${cmd} missing`);
    assert.equal(errors.length, 1, `${cmd}: ${errors}`);
    assert.true(errors[0]!.includes("missing"), errors[0]);
    assert.deepEqual(dirs(t), before, `${cmd} changed nothing`);
  }
});

test(":pwd shows the directory in effect", async (assert, t) => {
  const root = await tree("a");
  assert.deepEqual(await ex(t, `cd ${root}`, "lcd a"), []);
  const r = await t.keys(":pw<CR>");
  assert.deepEqual(r.messages, [join(root, "a")]);
});

test("after :cd, :e, :sp, :tabnew and :w take relative names from it", async (assert, t) => {
  const root = await tree("d");
  const d = join(root, "d");
  // (openFile wants files that are there.)
  for (const name of ["one.txt", "two.txt", "four.txt"]) {
    t.run(() => {
      const b = t.action.newBuffer({ path: join(d, name), text: `${name}\n` });
      t.action.write({ buffer: b });
      t.action.setVar("buffer", "forceDelete", true, b);
      t.action.deleteBuffer(b);
    });
  }
  assert.deepEqual(await ex(t, `cd ${d}`, "e one.txt"), []);
  const path = () => t.action.text.info().path!;
  assert.equal(path(), join(d, "one.txt"));
  assert.deepEqual(await ex(t, "sp two.txt"), []);
  assert.equal(path(), join(d, "two.txt"));
  t.after(() => t.action.closePane());
  assert.deepEqual(await ex(t, "w ../three.txt"), []);
  assert.equal(await realPath(join(root, "three.txt")), join(root, "three.txt"), "written beside d");
  assert.deepEqual(await ex(t, "tabnew four.txt"), []);
  t.after(() => t.action.closeTab());
  assert.equal(path(), join(d, "four.txt"));
  assert.equal(dirname(path()), d);
});

test(":cd x | sp y reads y in x, as Vim (the rest runs once the directory is set)", async (assert, t) => {
  const root = await tree("d");
  const d = join(root, "d");
  t.run(() => {
    const b = t.action.newBuffer({ path: join(d, "one.txt"), text: "one\n" });
    t.action.write({ buffer: b });
    t.action.setVar("buffer", "forceDelete", true, b);
    t.action.deleteBuffer(b);
  });
  assert.deepEqual(await ex(t, `cd ${root}`, "cd d | sp one.txt"), []);
  t.after(() => t.action.closePane());
  assert.equal(t.action.text.info().path, join(d, "one.txt"));
  assert.equal(dirs(t).workspace, d);
});

test("a failed :cd runs nothing after its |, and keeps the scopes inside it", async (assert, t) => {
  const root = await tree("a", "b");
  assert.deepEqual(await ex(t, `cd ${root}`, "tcd a", "lcd ../b"), []);
  const before = dirs(t);
  const path = t.action.text.info().path;
  for (const cmd of ["cd", "tcd", "lcd"]) {
    const errors = await ex(t, `${cmd} missing | tcd ${root}`);
    assert.equal(errors.length, 1, `${cmd}: ${errors}`);
    assert.true(errors[0]!.includes("missing"), errors[0]);
    assert.deepEqual(dirs(t), before, `${cmd}: nothing changed, the :tcd after | not run`);
    assert.equal(t.action.text.info().path, path);
  }
});

test(":sp FILE takes the name from the pane's own directory", async (assert, t) => {
  const root = await tree("d");
  const d = join(root, "d");
  t.run(() => {
    const b = t.action.newBuffer({ path: join(d, "one.txt"), text: "one\n" });
    t.action.write({ buffer: b });
    t.action.setVar("buffer", "forceDelete", true, b);
    t.action.deleteBuffer(b);
  });
  assert.deepEqual(await ex(t, `lcd ${d}`, "sp one.txt"), []);
  t.after(() => t.action.closePane());
  assert.equal(t.action.text.info().path, join(d, "one.txt"));
});
