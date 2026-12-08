// The Vim mode's command line (`temzdf test`, doc/dev/testing.md).
import { test } from "temzdf/test";
import type { Assert, TestContext } from "temzdf/test";

const matches = (t: TestContext, pane: number) =>
  t.action.buffer.decorations({ namespace: "vim-incsearch", pane }).map((d) => d.range);

async function incsearch(assert: Assert, t: TestContext, pane: number): Promise<void> {
  await t.keys("/paragraph", { flush: false });
  const shown = matches(t, pane);
  assert.equal(shown.length, 1, "shown");
  assert.equal(shown[0].end.character - shown[0].start.character, "paragraph".length);
  await t.keys("<Esc>");
  assert.deepEqual(matches(t, pane), [], "gone");
}

test("incsearch shows the match in the searching pane", async (assert, t) => {
  const pane = t.openText("one\nparagraph\n");
  await incsearch(assert, t, pane);
});

test("incsearch shows the match in a Markdown viewer's text mode", async (assert, t) => {
  t.openText("beside\n");
  const pane = t.action.markdown.open("tests/fixtures/sample.md");
  t.after(() => t.run(() => t.action.closePane(pane)));
  t.action.focusPane(pane);
  assert.equal(t.action.markdown.mode(pane), "text");
  await incsearch(assert, t, pane);
});
