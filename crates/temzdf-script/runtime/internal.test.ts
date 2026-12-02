// temzdf/internal (runtime/internal.ts): plugin()'s module hooks, on
// modules of their own namespaces. Plugins cannot be removed and stay for
// the whole file, so each test takes namespaces and filters no other test
// matches. Hooks on files are tested with the host
// (crates/temzdf-script/tests/host/cases.rs), which makes them.
import { plugin } from "temzdf/internal";
import { test } from "temzdf/test";

/** A plugin giving the modules of namespace `ns` from `sources` (by path,
 * with their loaders), resolving `ns:` imports into it. */
function virtual(ns: string, sources: Record<string, { contents: string; loader?: "js" | "ts" | "json" | "text" }>) {
  plugin({
    name: ns,
    setup(build) {
      build.onResolve({ filter: new RegExp(`^${ns}:`) }, (args) => ({
        path: args.path.slice(ns.length + 1),
        namespace: ns,
      }));
      build.onLoad({ filter: /.*/, namespace: ns }, (args) => sources[args.path]);
    },
  });
}

/** Import `name` (a computed specifier, as plugin managers would). */
const load = (name: string): Promise<Record<string, unknown>> => import(name);

test("modules of a namespace of their own, by each loader", async (assert) => {
  virtual("loaders", {
    js: { contents: "export const v = 'js';" },
    ts: { contents: "const v: string = 'ts'; export { v };", loader: "ts" },
    "data.json": { contents: '{ "a": [1, 2] }' },
    text: { contents: "a\n'b'", loader: "text" },
  });
  assert.equal((await load("loaders:js")).v, "js");
  assert.equal((await load("loaders:ts")).v, "ts", "types stripped");
  assert.deepEqual((await load("loaders:data.json")).default, { a: [1, 2] }, "json by the extension");
  assert.equal((await load("loaders:text")).default, "a\n'b'");
});

test("imports inside a hooked module go through the hooks too", async (assert) => {
  virtual("inner", {
    a: { contents: 'import { b } from "inner:b"; export const a = `a${b}`;' },
    b: { contents: "export const b = 'b';" },
  });
  assert.equal((await load("inner:a")).a, "ab");
});

test("callbacks are tried in order, undefined passes to the next, filters choose", async (assert) => {
  const calls: string[] = [];
  plugin({
    name: "first",
    setup(build) {
      build.onResolve({ filter: /^order:/ }, (args) => {
        calls.push(`first ${args.path}`);
        return args.path === "order:mine" ? { path: "mine", namespace: "order" } : undefined;
      });
      build.onResolve({ filter: /^never-matches-anything$/ }, () => {
        calls.push("unmatched");
        return undefined;
      });
    },
  });
  plugin({
    name: "second",
    setup(build) {
      build.onResolve({ filter: /^order:/ }, (args) => {
        calls.push(`second ${args.path}`);
        return { path: "theirs", namespace: "order" };
      });
      build.onLoad({ filter: /.*/, namespace: "order" }, (args) => ({
        contents: `export const who = "${args.path}";`,
      }));
    },
  });
  assert.equal((await load("order:mine")).who, "mine");
  assert.equal((await load("order:other")).who, "theirs");
  assert.deepEqual(calls, ["first order:mine", "first order:other", "second order:other"]);
});

test("pluginData goes from onResolve to onLoad, and from onLoad to the imports' onResolve", async (assert) => {
  const seen: unknown[] = [];
  plugin({
    name: "data",
    setup(build) {
      build.onResolve({ filter: /^data:/ }, (args) => {
        seen.push([
          "resolve",
          args.path,
          args.importer.startsWith("a") ? args.importer : "-",
          args.namespace,
          args.pluginData,
        ]);
        return { path: args.path.slice(5), namespace: "data", pluginData: `r ${args.path}` };
      });
      build.onLoad({ filter: /.*/, namespace: "data" }, (args) => {
        seen.push(["load", args.path, args.pluginData]);
        return args.path === "a"
          ? { contents: 'export { b } from "data:b";', pluginData: "from a" }
          : { contents: "export const b = 1;" };
      });
    },
  });
  assert.equal((await load("data:a")).b, 1);
  assert.deepEqual(seen, [
    ["resolve", "data:a", "-", "file", undefined],
    ["load", "a", "r data:a"],
    ["resolve", "data:b", "a", "data", "from a"],
    ["load", "b", "r data:b"],
  ]);
});

test("temzdf and its modules never reach the hooks", async (assert) => {
  const seen: string[] = [];
  plugin({
    name: "greedy",
    setup(build) {
      build.onResolve({ filter: /^temzdf/ }, (args) => {
        seen.push(args.path);
        return undefined;
      });
    },
  });
  assert.equal(typeof (await load("temzdf/fs")).readTextFile, "function");
  assert.equal(typeof (await load("temzdf")).dispatch, "function");
  assert.deepEqual(seen, []);
});

test("build.resolve runs the plugins' onResolve, then the host's rules", async (assert) => {
  let resolve: ((path: string, options: { importer: string; namespace?: string }) => unknown) | undefined;
  plugin({
    name: "resolver",
    setup(build) {
      build.onResolve({ filter: /^byresolve:/ }, () => ({ path: "x", namespace: "byresolve" }));
      resolve = build.resolve;
    },
  });
  assert.deepEqual(resolve?.("byresolve:a", { importer: "/a/b.js" }), { path: "x", namespace: "byresolve" });
  const own = resolve?.("./c.js", { importer: "/a/b.js" }) as { path: string; namespace: string };
  assert.equal(own.namespace, "file");
  assert.true(own.path.endsWith("c.js"), own.path);
  assert.throws(() => resolve?.("bare-name", { importer: "/a/b.js" }), /cannot import "bare-name"/);
});

test("mistakes reject the import, naming the plugin", async (assert) => {
  plugin({
    name: "wrong",
    setup(build) {
      build.onResolve({ filter: /^wrong:/ }, (args) => {
        const what = args.path.slice(6);
        if (what === "throws") throw new Error("no such thing");
        if (what === "async") return Promise.resolve({ path: "x", namespace: "wrong" }) as never;
        if (what === "relative") return { path: "relative/path" };
        if (what === "badns") return { path: "x", namespace: "C" };
        return { path: what, namespace: "wrong" };
      });
      build.onLoad({ filter: /^(unloaded|rel)$/, namespace: "wrong" }, (args) =>
        args.path === "rel" ? { contents: 'import "./sibling.js";' } : undefined,
      );
    },
  });
  await assert.rejects(load("wrong:throws"), /plugin wrong: onResolve: no such thing/);
  await assert.rejects(load("wrong:async"), /plugin wrong: onResolve callbacks must return synchronously/);
  await assert.rejects(load("wrong:relative"), /relative\/path is not an absolute path/);
  await assert.rejects(load("wrong:badns"), /"C" is not a namespace/);
  await assert.rejects(load("wrong:unloaded"), /no onLoad callback in the namespace "wrong" loaded it/);
  await assert.rejects(load("wrong:rel"), /the namespace "wrong" has no directory/);
  assert.throws(
    () => plugin({ name: "x", setup: (b) => b.onLoad({ filter: "x" } as never, () => undefined) }),
    TypeError,
  );
  assert.throws(() => plugin({ name: "y", async setup() {} }), /setup must run synchronously/);
});
