// The prompts' history (runtime/history.ts): the API (add, list, set,
// maxCount), what it keeps in temzdf/storage, and the keys in the Vim mode's command line, <C-b>: and the
// search (`temzdf test`, doc/dev/testing.md).
import { isPrompt } from "temzdf";
import { command } from "temzdf/command";
import * as completion from "temzdf/ff/completion";
import history from "temzdf/history";
import storage from "temzdf/storage";
import { module, test } from "temzdf/test";
import type { TestContext } from "temzdf/test";

const NS = "history-test";

/** The focused pane's cursor line (the prompt's). */
const line = (t: TestContext) => t.action.text.line(t.action.text.cursor().line);

async function keys(t: TestContext, k: string): Promise<void> {
  await t.keys(k);
  await completion.whenIdle();
  await t.settle();
}

const list = (t: TestContext, ns: string) => t.run(() => history.list(ns));

/** `:Hist ARGS`, doing nothing (namespace NS), gone after the test. */
function hist(t: TestContext): void {
  t.run(() => command.add("Hist", () => {}, { namespace: NS }));
  t.after(() => t.run(() => command.clear({ namespace: NS })));
}

/** Run each of `lines` in the Vim mode's command line, in a new text
 * pane. */
async function ran(t: TestContext, lines: readonly string[]): Promise<void> {
  hist(t);
  t.openText("one\ntwo\n");
  for (const l of lines) await keys(t, `:${l}<CR>`);
}

module("history", {
  beforeEach(_assert, t) {
    t.run(() => {
      history.set("cmdline", []);
      history.set("search", []);
      history.set("t", []);
    });
  },
});

test("add: the newest first, the same line moved to the front, blank lines not kept", (assert, t) => {
  t.run(() => {
    history.add("t", "one");
    history.add("t", "two");
    history.add("t", "three");
    history.add("t", "one");
    history.add("t", "");
    history.add("t", "  \t");
  });
  assert.deepEqual(list(t, "t"), ["one", "three", "two"]);
  assert.deepEqual(list(t, "other"), [], "another namespace is empty");
});

test("list returns a copy", (assert, t) => {
  t.run(() => history.add("t", "one"));
  const l = list(t, "t");
  l.push("two");
  assert.deepEqual(list(t, "t"), ["one"]);
});

test("maxCount: the fallback, then the namespace's own; the oldest go", (assert, t) => {
  const was = t.run(() => history.options.maxCount);
  t.after(() =>
    t.run(() => {
      history.options.maxCount = was;
      delete history.options.namespaces.t;
    }),
  );
  t.run(() => {
    history.options.maxCount = 2;
    for (const l of ["a", "b", "c"]) history.add("t", l);
  });
  assert.deepEqual(list(t, "t"), ["c", "b"]);
  t.run(() => {
    history.options.namespaces.t = { maxCount: 3 };
    for (const l of ["d", "e"]) history.add("t", l);
  });
  assert.deepEqual(list(t, "t"), ["e", "d", "c"], "the namespace's over the fallback");
  t.run(() => {
    history.options.namespaces.t = {};
    history.add("t", "f");
  });
  assert.deepEqual(list(t, "t"), ["f", "e"], "without its own, the fallback");
});

test("set replaces as given: empty lines, repeats and more than maxCount stay until the next add", (assert, t) => {
  const was = t.run(() => history.options.maxCount);
  t.after(() =>
    t.run(() => {
      history.options.maxCount = was;
    }),
  );
  t.run(() => {
    history.options.maxCount = 3;
    history.set("t", ["a", "", "a", "b", "c"]);
  });
  assert.deepEqual(list(t, "t"), ["a", "", "a", "b", "c"]);
  t.run(() => history.add("t", "b"));
  assert.deepEqual(list(t, "t"), ["b", "a", ""], "the next add moves b and cuts to maxCount");
  t.run(() => history.set("t", []));
  assert.deepEqual(list(t, "t"), []);
});

test("the command line keeps the lines run, not those cancelled", async (assert, t) => {
  await ran(t, ["Hist one", "Hist two", "Hist one"]);
  await keys(t, ":Hist gone<Esc>");
  assert.false(t.run(() => isPrompt()));
  assert.deepEqual(list(t, "cmdline"), ["Hist one", "Hist two"]);
  assert.deepEqual(list(t, "search"), []);
});

test("<Up>/<Down> go through the lines starting as the line did, back to it past the newest", async (assert, t) => {
  await ran(t, ["Hist apple", "Hist banana", "Hist apricot"]);
  await keys(t, ":Hist ap<Up>");
  assert.equal(line(t), "Hist apricot");
  await keys(t, "<Up>");
  assert.equal(line(t), "Hist apple", "banana skipped");
  await keys(t, "<Up>");
  assert.equal(line(t), "Hist apple", "nothing older matches: nothing happens");
  await keys(t, "<Down>");
  assert.equal(line(t), "Hist apricot");
  await keys(t, "<Down>");
  assert.equal(line(t), "Hist ap", "past the newest: the line typed");
  await keys(t, "<Down>");
  assert.equal(line(t), "Hist ap");
  assert.equal(t.action.text.cursor().character, "Hist ap".length);
  await keys(t, "<Esc>");
});

test("<Up> on a line no history line starts with does nothing", async (assert, t) => {
  await ran(t, ["Hist apple"]);
  await keys(t, ":Hist x<Up>");
  assert.equal(line(t), "Hist x");
  await keys(t, "<Esc>");
});

test("<Up> puts the cursor at the end; typing ends the walk, the next <Up> starts from the new line", async (assert, t) => {
  await ran(t, ["Hist apple", "Hist banana", "Hist apricot"]);
  await keys(t, ":<Up>");
  assert.equal(line(t), "Hist apricot");
  assert.equal(t.action.text.cursor().character, "Hist apricot".length);
  await keys(t, "<Up>");
  assert.equal(line(t), "Hist banana");
  await keys(t, "<BS><BS><BS><BS><BS>");
  assert.equal(line(t), "Hist b");
  await keys(t, "<Up>");
  assert.equal(line(t), "Hist banana", "from the newest, with the line as the prefix");
  await keys(t, "<Down>");
  assert.equal(line(t), "Hist b");
  await keys(t, "<Esc>");
});

test("<C-p>/<C-n> go through every line", async (assert, t) => {
  await ran(t, ["Hist apple", "Hist banana", "Hist apricot"]);
  await keys(t, ":Hist ap<C-p>");
  assert.equal(line(t), "Hist apricot");
  await keys(t, "<C-p>");
  assert.equal(line(t), "Hist banana", "not narrowed");
  await keys(t, "<C-p><C-p>");
  assert.equal(line(t), "Hist apple", "nothing older: nothing happens");
  await keys(t, "<C-n><C-n><C-n>");
  assert.equal(line(t), "Hist ap");
  assert.false(
    t.run(() => completion.active()),
    "no completion started",
  );
  await keys(t, "<Esc>");
});

test("the search has its own history, / and ? together", async (assert, t) => {
  await ran(t, ["Hist one"]);
  await keys(t, "/two<CR>");
  await keys(t, "?one<CR>");
  assert.deepEqual(list(t, "search"), ["one", "two"]);
  assert.deepEqual(list(t, "cmdline"), ["Hist one"]);
  await keys(t, "/<Up>");
  assert.equal(line(t), "one");
  await keys(t, "<Up>");
  assert.equal(line(t), "two");
  await keys(t, "<Up>");
  assert.equal(line(t), "two", "no Ex line");
  assert.false(t.run(() => completion.active()));
  await keys(t, "<Esc>");
  await keys(t, ":<Up>");
  assert.equal(line(t), "Hist one", "no search");
  await keys(t, "<Esc>");
});

test("<C-b>: shares the history of :", async (assert, t) => {
  await ran(t, ["Hist one"]);
  await keys(t, "<C-b>:<Up>");
  assert.equal(t.action.currentMode(), "input");
  assert.equal(line(t), "Hist one");
  await keys(t, "<C-u>Hist two<CR>");
  assert.deepEqual(list(t, "cmdline"), ["Hist two", "Hist one"]);
  await keys(t, ":<Up>");
  assert.equal(line(t), "Hist two");
  await keys(t, "<Esc>");
});

test("while a completion runs <C-n> selects its candidates, even with the history's keys registered last", async (assert, t) => {
  t.run(() => {
    history.disable();
    history.enable();
  });
  await ran(t, ["Hist one"]);
  await keys(t, ":tabn<Tab>");
  assert.true(t.run(() => completion.active()));
  await keys(t, "<C-n>");
  assert.equal(line(t), "tabnew", "a candidate, not the history");
  await keys(t, "<C-n>");
  assert.equal(line(t), "tabnext");
  await keys(t, "<C-e><Esc>");
});

test("<C-n> in : or / without a history does not start a completion", async (assert, t) => {
  await ran(t, []);
  await keys(t, ":tabn<C-n>");
  assert.false(t.run(() => completion.active()));
  assert.equal(line(t), "tabn");
  await keys(t, "<C-p>");
  assert.false(t.run(() => completion.active()));
  assert.equal(line(t), "tabn");
  await keys(t, "<Esc>");
  await keys(t, "/o<C-n>");
  assert.false(t.run(() => completion.active()));
  await keys(t, "<Esc>");
});

// ------------------------------------------------------- the storage

const stored = {
  local: storage.local.namespace("builtin-history"),
  session: storage.session.namespace("builtin-history"),
};

/** history.options.storage (and namespace t's) set for the test. */
function storageFor(t: TestContext, where: "local" | "session" | "none", ns?: "none" | "session"): void {
  t.run(() => {
    history.options.storage = where;
    if (ns !== undefined) history.options.namespaces.t = { storage: ns };
  });
  t.after(() =>
    t.run(() => {
      history.options.storage = "local";
      delete history.options.namespaces.t;
    }),
  );
}

test("the lines added go to storage.local (namespace builtin-history)", async (assert, t) => {
  await ran(t, ["Hist one", "Hist two"]);
  assert.deepEqual(await stored.local.get("cmdline"), { cmdline: ["Hist two", "Hist one"] });
  t.run(() => history.add("t", "x"));
  await t.settle();
  assert.deepEqual((await stored.local.get("t")).t, ["x"]);
});

test('storage "session" keeps them in storage.session, "none" nowhere', async (assert, t) => {
  await stored.session.remove("t");
  storageFor(t, "session");
  t.run(() => history.add("t", "s"));
  await t.settle();
  assert.deepEqual(await stored.session.get("t"), { t: ["s"] });
  assert.deepEqual((await stored.local.get("t")).t, [], "not local (emptied before the test)");
  storageFor(t, "session", "none");
  t.run(() => history.add("t", "n"));
  await t.settle();
  assert.deepEqual(await stored.session.get("t"), { t: ["s"] }, "the namespace's own: none");
  assert.deepEqual(list(t, "t"), ["n", "s"], "in memory still");
});

test("an add reads the stored lines first: those of other sessions come in", async (assert, t) => {
  await t.settle();
  // As another session would have written them.
  await stored.local.set({ t: ["other", "older"] });
  t.run(() => history.add("t", "mine"));
  assert.deepEqual(list(t, "t"), ["mine"], "at once: memory alone");
  await t.settle();
  assert.deepEqual(list(t, "t"), ["mine", "other", "older"]);
  assert.deepEqual((await stored.local.get("t")).t, ["mine", "other", "older"]);
});

test("enable reads the stored lines; those added meanwhile stay the newest", async (assert, t) => {
  t.run(() => history.set("t", ["both", "new"]));
  await t.settle();
  // Written by another session since.
  await stored.local.set({ t: ["stored", "both"] });
  t.run(() => {
    history.disable();
    history.enable();
  });
  await t.settle();
  assert.deepEqual(list(t, "t"), ["both", "new", "stored"]);
});
