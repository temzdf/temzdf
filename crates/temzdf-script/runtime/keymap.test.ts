// keymap.add in a namespace (`temzdf test`, doc/dev/testing.md): mappings
// of the same keys in one namespace are added, not replaced, so they may
// differ in `when`; keymap.remove with the namespace takes them all.
import { keymap } from "temzdf";
import { test } from "temzdf/test";

const namespace = "test-keymap";

test("mappings of one key in one namespace stay side by side and take turns by condition", async (assert, t) => {
  t.openText("x\n");
  const log: string[] = [];
  let pdfLike = false;
  t.run(() => {
    keymap.add("vim/normal", "gZ", () => log.push("plain"), { namespace });
    keymap.add("vim/normal", "gZ", () => log.push("conditional"), { namespace, when: () => pdfLike });
  });
  t.after(() => t.run(() => keymap.clear({ namespace })));
  assert.equal(t.run(() => keymap.get({ mode: "vim/normal", namespace, lhs: "gZ" })).length, 2, "both are kept");
  await t.keys("gZ");
  pdfLike = true;
  await t.keys("gZ");
  assert.deepEqual(log, ["plain", "conditional"], "the last registered whose condition holds runs");
  t.run(() => keymap.remove("vim/normal", "gZ", { namespace }));
  assert.equal(t.run(() => keymap.get({ namespace })).length, 0, "remove with the namespace takes them all");
});
