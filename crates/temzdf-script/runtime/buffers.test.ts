// temzdf/buffers (runtime/buffers.ts): a text file changed elsewhere is
// read again (autoread), its diff limited to
// buffers.options.reloadDiffTimeout (`temzdf test`, doc/dev/testing.md).
// Times are not measured: a limit of 0 shows itself in what the reload
// did to a mark between two changed lines.
import { stdpath } from "temzdf";
import buffers from "temzdf/buffers";
import { join, SEPARATOR } from "temzdf/path";
import { run } from "temzdf/process";
import { test } from "temzdf/test";
import type { TestContext } from "temzdf/test";

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

let made = 0;
/** A new directory in the run's cache directory (scripts make none). */
async function newDir(): Promise<string> {
  made += 1;
  const dir = join(stdpath("cache")!, `buffers-test-${made}`);
  const r = await run(SEPARATOR === "\\" ? ["cmd", "/c", "mkdir", dir] : ["mkdir", "-p", dir]);
  if (!r.success) throw new Error(`mkdir: ${new TextDecoder().decode(r.stderr)}`);
  return dir;
}

/** Ten lines in a file shown in a pane, a mark on the fifth; the file is
 * then written again by another buffer with the second and ninth lines
 * changed, and autoread reads it with `limit` as the option. Whether the
 * mark stayed where it was. */
async function markKeptByAutoread(t: TestContext, limit: number | undefined): Promise<boolean> {
  const a = t.action;
  const before = buffers.options.reloadDiffTimeout;
  buffers.options.reloadDiffTimeout = limit;
  t.after(() => {
    buffers.options.reloadDiffTimeout = before;
  });
  const old = Array.from({ length: 10 }, (_, i) => `line ${i + 1}\n`).join("");
  const changed = old.replace("line 2\n", "two\n").replace("line 9\n", "nine\n");
  const path = join(await newDir(), "ten.txt");
  const pane = t.openText(old);
  const buffer = a.panes().find((p) => p.id === pane)!.buffer;
  a.write({ buffer, path });
  const fifth = { start: { line: 4, character: 0 }, end: { line: 4, character: 6 } };
  const mark = a.buffer.addDecoration(fifth, { buffer });
  const other = a.newBuffer({ text: changed });
  a.write({ buffer: other, path, force: true });
  a.deleteBuffer(other);
  while (a.text.getText(undefined, { pane }) !== changed) {
    if (t.signal.aborted) throw new Error("the change was never read");
    await sleep(20);
  }
  const m = a.buffer.decoration(mark, { buffer });
  const { start, end } = m?.range ?? fifth;
  const at = [start.line, start.character, end.line, end.character].join();
  return m !== undefined && !m.deleted && at === "4,0,4,6";
}

test("autoread limits the diff to 100 ms by default", (assert) => {
  assert.equal(buffers.options.reloadDiffTimeout, 100);
});

test("autoread without a limit changes only the lines that changed", async (assert, t) => {
  assert.true(await markKeptByAutoread(t, undefined), "the mark between them stays");
});

test("autoread passes buffers.options.reloadDiffTimeout to reload", async (assert, t) => {
  assert.false(await markKeptByAutoread(t, 0), "0 ms: one replacement over the mark");
});
