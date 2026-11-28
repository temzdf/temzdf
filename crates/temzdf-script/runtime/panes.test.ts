// temzdf/panes (runtime/panes.ts): the previous pane by the panes'
// useTime, and the pane a prompt works for (`temzdf test`,
// doc/dev/testing.md).
import { cancelPrompt, openPrompt } from "temzdf";
import { contextPane, prevPane } from "temzdf/panes";
import { test } from "temzdf/test";
import type { TestContext } from "temzdf/test";

const prev = (t: TestContext, tab?: number) => t.run(() => prevPane(tab));

test("prevPane: the pane focused before, in the order the focus went", async (assert, t) => {
  const first = t.action.focusedPane()!;
  const a = t.openText("a\n");
  assert.equal(prev(t), first);
  const b = t.openText("b\n");
  assert.equal(prev(t), a);
  t.action.focusPane(first);
  assert.equal(prev(t), b, "the focused pane is never its own previous one");
  t.action.focusPane(a);
  assert.equal(prev(t), first);
});

test("prevPane: a closed pane's turn goes to the one before it", async (assert, t) => {
  const first = t.action.focusedPane()!;
  const a = t.openText("a\n");
  const b = t.openText("b\n");
  assert.equal(prev(t), a);
  t.action.closePane(a);
  await t.settle();
  assert.equal(t.action.focusedPane(), b);
  assert.equal(prev(t), first);
});

test("prevPane: a prompt focused last is skipped", async (assert, t) => {
  const first = t.action.focusedPane()!;
  const a = t.openText("a\n");
  const prompt = t.run(() => openPrompt({ prompt: "> " }))!;
  t.after(() => t.run(() => cancelPrompt(prompt.buffer)));
  await t.settle();
  assert.equal(t.action.focusedPane(), prompt.pane);
  // The prompt stays open, focused after `a`.
  t.action.focusPane(first);
  await t.settle();
  assert.true(
    t.action.panes().some((p) => p.id === prompt.pane),
    "still open",
  );
  assert.equal(prev(t), a, "not the prompt");
});

test("prevPane: panes with skipFocusBack are skipped, and so are panes never focused", async (assert, t) => {
  const first = t.action.focusedPane()!;
  const a = t.openText("a\n");
  const b = t.openText("b\n");
  t.action.setVar("pane", "skipFocusBack", true, a);
  assert.equal(prev(t), first, "not a");
  t.action.setVar("pane", "skipFocusBack", false, a);
  assert.equal(prev(t), a, "only true counts");
  // A float that never took the focus.
  const f = t.action.openFloat({ buffer: t.action.panes().find((p) => p.id === b)!.buffer }, { focus: false });
  t.after(() => t.action.closePane(f));
  assert.equal(t.action.panes().find((p) => p.id === f)?.useTime, undefined);
  assert.equal(prev(t), a, "not the float");
});

test("prevPane: another tab page's pane focused last", async (assert, t) => {
  const first = t.action.focusedPane()!;
  const a = t.openText("a\n");
  t.action.focusPane(first);
  t.action.focusPane(a);
  const pane = t.action.newTab({ buffer: t.action.newBuffer() })!;
  t.after(() => t.action.closeTab(2));
  await t.settle();
  assert.equal(t.action.currentTab(), 2);
  assert.equal(prev(t), undefined, "alone on its tab page");
  assert.equal(prev(t, 1), a, "the first tab page's");
  t.action.gotoTab(1);
  await t.settle();
  assert.equal(prev(t), first);
  assert.equal(prev(t, 2), pane);
  assert.throws(() => prev(t, 9), /no tab page 9/);
});

test("contextPane: the focused pane, or a prompt's origin", async (assert, t) => {
  const a = t.openText("a\n");
  assert.equal(
    t.run(() => contextPane()),
    a,
  );
  const prompt = t.run(() => openPrompt({ prompt: "> " }))!;
  t.after(() => t.run(() => cancelPrompt(prompt.buffer)));
  await t.settle();
  assert.equal(t.action.focusedPane(), prompt.pane);
  assert.equal(
    t.run(() => contextPane()),
    a,
    "the pane the prompt was opened from",
  );
});
