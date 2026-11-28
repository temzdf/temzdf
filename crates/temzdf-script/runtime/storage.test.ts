// The scripts' storage (runtime/storage.ts): the StorageArea API on both
// areas, and what it refuses (`temzdf test` keeps the state directory in a
// temporary directory; doc/dev/testing.md).
import storage from "temzdf/storage";
import type { Area } from "temzdf/storage";
import { module, test } from "temzdf/test";

for (const [name, area] of [
  ["session", storage.session],
  ["local", storage.local],
] as [string, Area][]) {
  module(`storage.${name}`, {
    async beforeEach() {
      await area.namespace("storage-test").clear();
      await area.namespace("storage-test-other").clear();
    },
  });

  test("get in its four shapes; the keys not there are left out", async (assert) => {
    const ns = area.namespace("storage-test");
    await ns.set({ a: 1, b: "two", c: [true, { d: null }] });
    assert.deepEqual(await ns.get(), { a: 1, b: "two", c: [true, { d: null }] }, "all");
    assert.deepEqual(await ns.get(null), { a: 1, b: "two", c: [true, { d: null }] }, "null: all");
    assert.deepEqual(await ns.get("a"), { a: 1 }, "one key");
    assert.deepEqual(await ns.get("none"), {}, "a key not there");
    assert.deepEqual(await ns.get(["a", "b", "none"]), { a: 1, b: "two" }, "a list");
    assert.deepEqual(await ns.get([]), {}, "an empty list");
    assert.deepEqual(await ns.get({ a: 0, z: "default" }), { a: 1, z: "default" }, "defaults");
  });

  test("defaults from a namespace never written", async (assert) => {
    const ns = area.namespace(`storage-test-never-${name}`);
    assert.deepEqual(await ns.get({ n: 0 }), { n: 0 });
    assert.deepEqual(await ns.get(), {});
  });

  test("null stays null", async (assert) => {
    const ns = area.namespace("storage-test");
    await ns.set({ n: null, l: [1, null] });
    const got = await ns.get(["n", "l"]);
    assert.strictEqual(got.n, null);
    assert.deepEqual(got.l, [1, null]);
    assert.true("n" in got);
  });

  test("set keeps the other keys; remove and clear", async (assert) => {
    const ns = area.namespace("storage-test");
    await ns.set({ a: 1, b: 2, c: 3 });
    await ns.set({ a: 10 });
    assert.deepEqual(await ns.get(), { a: 10, b: 2, c: 3 });
    await ns.remove("a");
    assert.deepEqual(await ns.get(), { b: 2, c: 3 });
    await ns.remove(["b", "none"]);
    assert.deepEqual(await ns.get(), { c: 3 });
    await area.namespace("storage-test-other").set({ k: "v" });
    await ns.clear();
    assert.deepEqual(await ns.get(), {});
    assert.deepEqual(await area.namespace("storage-test-other").get(), { k: "v" }, "only its namespace");
  });

  test("calls not awaited run in order", async (assert) => {
    const ns = area.namespace("storage-test");
    const set = ns.set({ a: 1 });
    const get = ns.get("a");
    await set;
    assert.deepEqual(await get, { a: 1 });
  });

  test("values JSON does not hold are refused", async (assert) => {
    const ns = area.namespace("storage-test");
    const cyclic: Record<string, unknown> = {};
    cyclic.self = cyclic;
    const bad: [string, unknown][] = [
      ["undefined", { a: undefined }],
      ["a function", { a: () => 1 }],
      ["a Date", { a: new Date(0) }],
      ["a Map", { a: new Map() }],
      ["NaN", { a: Number.NaN }],
      ["Infinity", { a: [Number.POSITIVE_INFINITY] }],
      ["a cycle", cyclic],
      ["not an object", [1]],
    ];
    for (const [what, items] of bad) {
      await assert.rejects(ns.set(items as never), TypeError, what);
    }
    assert.deepEqual(await ns.get(), {}, "nothing set");
    await assert.rejects(ns.get({ a: undefined } as never), TypeError, "defaults are JSON too");
    await assert.rejects(ns.remove(1 as never), TypeError, "keys are strings");
  });

  test("namespace names: letters, digits, '-', '_' and '.'", (assert) => {
    assert.ok(area.namespace("a-b_c.9"));
    for (const bad of ["", "a/b", "a b", "../x"]) {
      assert.throws(() => area.namespace(bad), TypeError, bad);
    }
  });
}

module("storage");

test("the areas are apart", async (assert) => {
  await storage.session.namespace("storage-test").set({ where: "session" });
  await storage.local.namespace("storage-test").set({ where: "local" });
  assert.deepEqual(await storage.session.namespace("storage-test").get("where"), { where: "session" });
  assert.deepEqual(await storage.local.namespace("storage-test").get("where"), { where: "local" });
});
