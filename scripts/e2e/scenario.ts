// `scenario(def, body)`: an e2e scenario (tests/e2e/NAME.ts) on node:test.
// In the process main.ts starts for it (E2E_OPTS set), each run asked for
// (a terminal, a display) becomes a test: the display server and the
// terminal running the scenario's COMMAND start, BODY drives them with the
// helpers (all bound to the test's abort signal), the cells are judged, and
// everything started ends in the test's `after` (and through the run's
// guard, guard.ts, however this process ends). Each judgement is a
// subtest (a FAIL does not stop the scenario; a SKIP is the judgement's),
// and a line of OUTDIR/expect.txt as scripts/e2e.sh wrote it. Imported
// anywhere else, it only returns the definition.

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";
import { type TestContext, test } from "node:test";
import { type CommandSpec, commandLine, runFiles } from "./command.ts";
import { type Helpers, helpers } from "./helpers.ts";
import { drawReferences } from "./judge.ts";
import { type Options, received, type Term } from "./options.ts";
import { Run, StartError } from "./run.ts";

export interface ScenarioDef extends CommandSpec {
  /** Files to set up before the run (relative to the repository's root),
   * those the scenario changes in FILES, the run's own directory
   * ({@link runFiles}, made empty before). */
  prepare?: (fs: Helpers["fs"], files: string) => void | Promise<void>;
  /** The window's size, when not 900x600 (`-s`). */
  size?: { width: number; height: number };
  /** Japanese input (`-I`). */
  ime?: boolean;
  /** Seconds before the run is ended as failed (default 180: the longest
   * scenario takes about 25 s, scroll_demo may wait for a still screen six
   * times, 20 s at most each). */
  timeout?: number;
  /** The terminal (or the GUI) is meant to end during the scenario: its
   * being gone at the end is no crash. */
  ends?: boolean;
}

export type Body = (t: TestContext, h: Helpers) => Promise<void>;

export interface Scenario {
  def: ScenarioDef;
  body: Body;
}

/** What a run of the scenario left for main.ts (OUTDIR/result.json). */
export interface RunResult {
  /** The run got through its scenario (else it stopped: exit 1). */
  done: boolean;
  /** The terminal (or the GUI) had died by the end (exit 3). */
  crashed: boolean;
  /** Why it stopped, when it did. */
  error?: string;
}

export function scenario(def: ScenarioDef, body: Body): Scenario {
  for (const o of received() ?? []) {
    test(`${o.name ?? "scenario"} (${o.term})`, { timeout: (def.timeout ?? 180) * 1000 }, (t) =>
      runScenario(t, o, def, body),
    );
  }
  return { def, body };
}

async function runScenario(t: TestContext, o: Options, def: ScenarioDef, body: Body): Promise<void> {
  const result: RunResult = { done: false, crashed: false };
  const write = () => writeFileSync(path.join(o.outdir, "result.json"), `${JSON.stringify(result)}\n`);
  try {
    let rec: Run["rec"];
    {
      // Everything the run started ends at the end of this block, however
      // it is left.
      await using r = new Run(o, o.command ?? commandLine(def, o.outdir), t.signal);
      rec = r.rec;
      // After a timeout node:test does not wait for this function (the
      // process ends once the tests did): its `after` waits for the same
      // cleanup.
      t.after(() => r.procs.cleanup());
      // A signal (Ctrl+C reaches this process, main.ts passes SIGTERM on)
      // ends the run with its cleanup: what it started is in process groups
      // of its own, which the signal does not reach. The exit handler is
      // the last resort (with the run's guard, guard.ts).
      const signals = { SIGINT: 2, SIGTERM: 15, SIGHUP: 1 } as const;
      const onSignal = (sig: keyof typeof signals) => {
        void r.procs.cleanup().finally(() => process.exit(128 + signals[sig]));
      };
      for (const sig of Object.keys(signals) as (keyof typeof signals)[]) process.once(sig, onSignal);
      const onExit = () => r.procs.killAllSync();
      process.on("exit", onExit);
      t.after(() => {
        process.off("exit", onExit);
        for (const sig of Object.keys(signals) as (keyof typeof signals)[]) process.off(sig, onSignal);
      });
      r.report = async (verdict, name, line) => {
        await t.test(name, (s) => {
          if (verdict === "SKIP") s.skip(line);
          else if (verdict === "FAIL") throw new Error(line);
        });
      };
      const files = runFiles(o.outdir);
      rmSync(files, { recursive: true, force: true });
      mkdirSync(files, { recursive: true });
      await def.prepare?.(helpers(r).fs, files);
      await r.start();
      // The recorded times start here (the first screen is up).
      r.rec.startEvents();
      r.rec.phase("actions");
      await body(t, helpers(r));
      await drawReferences(r);
      result.crashed = (await r.quit()).crashed && !def.ends;
    }
    rec.phase("done");
    result.done = true;
  } catch (e) {
    result.error = e instanceof Error ? e.message : String(e);
    if (e instanceof StartError) console.error(result.error);
    throw e;
  } finally {
    write();
  }
}

export type { Term };
