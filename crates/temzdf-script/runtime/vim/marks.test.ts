// The Vim mode's marks and jump list (`temzdf test`, doc/dev/testing.md).
import { test } from "temzdf/test";
import type { TestContext } from "temzdf/test";

const lines = (n: number) => Array.from({ length: n }, (_, i) => `line ${i + 1}\n`).join("");

/** The marks (decorations) the Vim mode left in buffer `buf`. */
const left = (t: TestContext, buf: number) =>
  t.action.buffer.decorations({ namespace: "vim-marks", buffer: buf }).length;

/** The marks buffer `buf` names (a-z, A-Z, ' and such). */
const named = (t: TestContext, buf: number) => Object.keys(t.action.getVar("buffer", "vim.marks", buf) ?? {}).length;

const bufferOf = (t: TestContext, pane: number) => t.action.text.info({ pane }).buffer;

/** A second text buffer, shown nowhere; gone after the test. */
function hidden(t: TestContext, text: string): number {
  const buf = t.action.newBuffer({ text });
  t.after(() =>
    t.run(() => {
      t.action.setVar("buffer", "forceDelete", true, buf);
      t.action.deleteBuffer(buf);
    }),
  );
  return buf;
}

test(
  "jumps pushed out of the list free their marks, whichever buffer they are in",
  async (assert, t) => {
    const pane = t.openText(lines(200));
    const a = bufferOf(t, pane);
    const b = hidden(t, lines(200));
    await t.keys("10G20G30G");
    assert.equal(left(t, a), named(t, a) + 3, "three jumps in a");
    t.action.showBuffer(b, pane);
    let keys = "";
    for (let i = 2; i <= 102; i++) keys += `${i}G`;
    await t.keys(keys);
    assert.equal(left(t, a), named(t, a), "a's jumps went with their entries");
    assert.equal(left(t, b), named(t, b) + 100, "a full list in b");
  },
  { timeout: 60_000 },
);

test("closing a pane frees its jump list's marks, in buffers no pane shows too", async (assert, t) => {
  const pane = t.openText(lines(50));
  const a = bufferOf(t, pane);
  const b = hidden(t, lines(50));
  await t.keys("10G20G");
  t.action.showBuffer(b, pane);
  await t.keys("5G");
  assert.equal(left(t, a), named(t, a) + 2);
  assert.equal(left(t, b), named(t, b) + 1);
  t.action.closePane(pane);
  await t.settle();
  assert.equal(left(t, a), named(t, a), "a, shown nowhere");
  assert.equal(left(t, b), named(t, b));
});

test("a file mark set again elsewhere, or deleted from elsewhere, frees its mark", async (assert, t) => {
  const pane = t.openText(lines(10));
  const a = bufferOf(t, pane);
  const b = hidden(t, lines(10));
  await t.keys("jjmA");
  assert.equal(left(t, a), named(t, a));
  const before = left(t, a);
  t.action.showBuffer(b, pane);
  await t.keys("mA");
  assert.equal(left(t, a), before - 1, "out of a");
  assert.equal(left(t, a), named(t, a));
  t.action.showBuffer(a, pane);
  await t.keys("mA");
  assert.equal(left(t, b), named(t, b), "out of b");
  t.action.showBuffer(b, pane);
  await t.keys(":delm A<CR>");
  assert.equal(left(t, a), before - 1, ":delm A from b");
  assert.equal(left(t, a), named(t, a));
});

test("<C-o> and <C-i> go across buffers after a file mark's jump", async (assert, t) => {
  const pane = t.openText(lines(10));
  const a = bufferOf(t, pane);
  const b = hidden(t, lines(10));
  const at = () => [bufferOf(t, pane), t.action.text.cursor({ pane }).line];
  await t.keys("jjmA");
  t.action.showBuffer(b, pane);
  await t.keys("jjj'A");
  assert.deepEqual(at(), [a, 2], "'A");
  await t.keys("<C-o>");
  assert.deepEqual(at(), [b, 3], "back");
  await t.keys("<C-i>");
  assert.deepEqual(at(), [a, 2], "forward");
});

/** Delete buffer `buf` after the test (its changes too). */
function dropAfter(t: TestContext, buf: number): void {
  t.after(() =>
    t.run(() => {
      if (!t.action.buffers({ all: true }).some((b) => b.id === buf)) return;
      t.action.setVar("buffer", "forceDelete", true, buf);
      t.action.deleteBuffer(buf);
    }),
  );
}

test(":enew goes into the jump list: <C-o> and <C-i> go between the buffers", async (assert, t) => {
  const pane = t.openText("first\nsecond\n");
  const a = bufferOf(t, pane);
  const at = () => [bufferOf(t, pane), t.action.text.cursor({ pane }).line];
  await t.keys("j:enew<CR>");
  const b = bufferOf(t, pane);
  dropAfter(t, b);
  await t.keys("iabc<Esc>:enew<CR>");
  const c = bufferOf(t, pane);
  dropAfter(t, c);
  assert.notEqual(b, a);
  assert.notEqual(c, b);
  await t.keys("<C-o>");
  assert.deepEqual(at(), [b, 0], "back to the one typed in");
  assert.equal(t.action.text.line(0, { pane }), "abc");
  await t.keys("<C-o>");
  assert.deepEqual(at(), [a, 1], "back to the first");
  await t.keys("<C-i>");
  assert.deepEqual(at(), [b, 0]);
  await t.keys("<C-i>");
  assert.deepEqual(at(), [c, 0], "forward to the last");
});

test(":e FILE, :bn and :b N go into the jump list; :b of the shown buffer does not", async (assert, t) => {
  const pane = t.openText(lines(5));
  const a = bufferOf(t, pane);
  const b = hidden(t, lines(5));
  const at = () => [bufferOf(t, pane), t.action.text.cursor({ pane }).line];
  const jumps = () => t.action.getVar("pane", "vim.jumps", pane);
  // :bn: b is the next one (made last).
  await t.keys("jj:bn<CR>");
  assert.deepEqual(at(), [b, 0], ":bn");
  await t.keys("<C-o>");
  assert.deepEqual(at(), [a, 2], "back from :bn");
  await t.keys("<C-i>");
  assert.deepEqual(at(), [b, 0], "forward again");
  // :b N.
  await t.keys(`j:b ${a}<CR>`);
  assert.equal(bufferOf(t, pane), a, ":b N");
  await t.keys("<C-o>");
  assert.deepEqual(at(), [b, 1], "back from :b N");
  // :b of the buffer shown: no jump.
  const before = jumps();
  await t.keys(`:b ${b}<CR>`);
  assert.deepEqual(jumps(), before, "nothing recorded (a jump takes a new mark)");
  // :e FILE.
  await t.keys("gg:e tests/fixtures/sample.md<CR>");
  const file = bufferOf(t, pane);
  dropAfter(t, file);
  assert.notEqual(file, b, ":e FILE");
  await t.keys("<C-o>");
  assert.deepEqual(at(), [b, 0], "back from :e FILE");
  await t.keys("<C-i>");
  assert.equal(bufferOf(t, pane), file, "forward to the file");
});
