// What the e2e harness does differently per host OS (not per display
// server: those are backends/): finding this run's temzdf among the
// processes (the harness and its guard, guard.ts), the run's private
// runtime directory, the environment the command runs in, and the program
// links would open with.

import { execFile } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import type { Procs } from "./procs.ts";

/** The run's runtime directory: short, as socket paths are limited (on
 * macOS /tmp itself, $TMPDIR is long there: doc/terminals/macos.md). */
export function makeRuntimeDir(): string {
  const base = process.platform === "darwin" ? "/tmp" : (process.env.TMPDIR ?? tmpdir());
  return mkdtempSync(path.join(base, "temzdf-e2e."));
}

/** Whether temzdf of this run still runs (a viewer or a session server):
 * known by its environment (XDG_STATE_HOME=OUTDIR/state). */
export async function temzdfAlive(outdir: string, procs: Procs): Promise<boolean> {
  const ps = async (args: string[]) => (await procs.exec("ps", args)).stdout;
  return (await temzdfPids(outdir, ps)).length > 0;
}

/** This user's processes of temzdf of this run (a viewer, a client, a
 * session server), known by their environment (XDG_STATE_HOME=OUTDIR/state).
 * PS runs ps with the arguments given, on macOS (by default ps itself). */
export async function temzdfPids(outdir: string, ps: (args: string[]) => Promise<string> = runPs): Promise<number[]> {
  const want = `XDG_STATE_HOME=${outdir}/state`;
  if (process.platform === "linux") {
    const uid = process.getuid?.();
    const pids: number[] = [];
    for (const p of readdirSync("/proc")) {
      if (!/^[0-9]+$/.test(p)) continue;
      try {
        if (statSync(`/proc/${p}`).uid !== uid) continue;
        if (readFileSync(`/proc/${p}/comm`, "utf8").trim() !== "temzdf") continue;
        if (readFileSync(`/proc/${p}/environ`, "latin1").split("\0").includes(want)) pids.push(Number(p));
      } catch {
        // Gone, or not ours to read.
      }
    }
    return pids;
  }
  // macOS: ps -E adds the environment to the command line.
  return psTemzdfPids(await ps(["-Eww", "-U", String(process.getuid?.()), "-o", "pid=,ucomm=,command="]), want);
}

/** ps's standard output (it exits 1 when it lists nothing). */
function runPs(args: string[]): Promise<string> {
  return new Promise((resolve, reject) =>
    execFile("ps", args, { maxBuffer: 64 << 20, encoding: "utf8" }, (err, stdout) =>
      err && typeof err.code !== "number" ? reject(err) : resolve(stdout),
    ),
  );
}

/** The PIDs in `ps -E -o pid=,ucomm=,command=` output of the temzdf with
 * WANT in its environment. ucomm, not comm: macOS 27's comm is argv[0] cut
 * to 16 characters (`target/debug/tem`); ucomm is the executable's name. */
export function psTemzdfPids(stdout: string, want: string): number[] {
  const pids: number[] = [];
  for (const l of stdout.split("\n")) {
    const [pid, ucomm] = l.trim().split(/\s+/);
    if (ucomm === "temzdf" && /^[0-9]+$/.test(pid ?? "") && l.includes(want)) pids.push(Number(pid));
  }
  return pids;
}

/** Variables the command must not inherit: a temzdf session around the
 * harness would make a session refuse to show itself inside. */
const unset = [
  "TEMZDF_LOG_DIR",
  "TEMZDF_SESSION_NAME",
  // The harness's own (scripts/e2e/options.ts, node:test's child process).
  "E2E_OPTS",
  "NODE_TEST_CONTEXT",
];

/** The environment COMMAND runs in: the harness's without `unset`, its
 * state and recorded input in OUTDIR, and PATH starting with BIN. */
export function cleanEnv(outdir: string, bin: string, base: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = { ...base };
  for (const k of unset) delete env[k];
  env.XDG_STATE_HOME = `${outdir}/state`;
  env.TEMZDF_RECORD_INPUT = `${outdir}/input.txt`;
  env.PATH = `${bin}:${base.PATH ?? ""}`;
  return env;
}

/** Links are not opened: what temzdf opens them with (`open` on macOS,
 * `xdg-open` elsewhere) only notes them in OUTDIR/opened.txt (a browser
 * would open them on the desktop of whoever runs the harness). Returns the
 * directory to put first on PATH. */
export function openerShim(runtimeDir: string, outdir: string): string {
  const bin = path.join(runtimeDir, "bin");
  mkdirSync(bin, { recursive: true });
  const opener = process.platform === "darwin" ? "open" : "xdg-open";
  const file = path.join(bin, opener);
  writeFileSync(file, `#!/bin/sh\necho "$*" >> '${path.join(outdir, "opened.txt").replaceAll("'", `'\\''`)}'\n`);
  chmodSync(file, 0o755);
  return bin;
}
