// `stdpath()`, `startDir` and `platform` (src/prelude.ts, from the session's
// ToHost::Load): what a test session's environment makes them. `temzdf
// test` points every XDG_* directory and TEMZDF_LOG_DIR into the run's
// temporary directory, where the scratch buffer's file is too.
import { platform, startDir, stdpath } from "temzdf";
import { realPath, stat } from "temzdf/fs";
import { dirname, isAbsolute, join, SEPARATOR } from "temzdf/path";
import { test } from "temzdf/test";
import type { TestContext } from "temzdf/test";

/** The run's temporary directory: where scratch.txt is. */
function runDir(t: TestContext): string {
  const b = t.action.buffers().find((b) => b.name === "scratch.txt");
  const path = b === undefined ? undefined : t.action.text.info({ pane: b.panes[0] }).path;
  if (path === undefined) throw new Error("no scratch.txt");
  return dirname(path);
}

test("stdpath: the XDG directories of the run, temzdf's in them", async (assert, t) => {
  const dir = await realPath(runDir(t));
  for (const [kind, sub] of [
    ["config", "config"],
    ["state", "state"],
    ["cache", "cache"],
    ["data", "data"],
  ] as const) {
    const p = stdpath(kind);
    assert.true(p !== undefined && isAbsolute(p), `${kind}: ${p}`);
    // (Not made: only the directory above it is there.)
    assert.equal(await realPath(dirname(p!)), join(dir, sub), kind);
    assert.equal(p!.slice(dirname(p!).length + 1), "temzdf", kind);
  }
  assert.equal(await realPath(stdpath("log")!), join(dir, "log"), "TEMZDF_LOG_DIR as it is");
  assert.true((await stat(stdpath("home")!)).isDirectory, "the home directory");
  assert.throws(() => stdpath("runtime" as never), TypeError);
});

test("startDir: the session's working directory, absolute", async (assert) => {
  assert.true(isAbsolute(startDir), startDir);
  assert.true((await stat(startDir)).isDirectory);
});

test("platform: the server's, frozen, Windows where paths are", (assert) => {
  for (const key of ["os", "arch", "family"] as const) assert.true(platform[key] !== "", key);
  assert.equal(platform.family === "windows", SEPARATOR === "\\", platform.family);
  assert.equal(platform.os === "windows", platform.family === "windows", platform.os);
  assert.true(Object.isFrozen(platform));
});
