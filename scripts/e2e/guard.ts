// The guard of an e2e run: a process of its own that cleans up after the
// run however the harness ends (its end, an exception, a timeout, a signal,
// process.exit, SIGKILL). The harness (procs.ts, run.ts) starts it with a
// pipe on its standard input and tells it, a JSON line each, what to clean
// up: the process groups it starts, the run's runtime directory, the
// temzdf to end the run's sessions with, and the run's OUTDIR (its temzdf
// processes have XDG_STATE_HOME=OUTDIR/state in their environment). When
// the pipe closes (the OS closes it however the harness ends) the guard
// ends the run's sessions, then the run's temzdf processes, then the
// groups still there, and removes the directory; each step does nothing
// when there is nothing left. The harness's own cleanup closes the pipe at
// its end and waits for the guard, so there is one cleanup either way.
//
// Run as `node scripts/e2e/guard.ts` (by `startGuard`), its log on its
// standard error.

import { type ChildProcess, execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { closeSync, existsSync, openSync, rmSync } from "node:fs";
import type { Socket } from "node:net";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { temzdfPids } from "./host.ts";

/** What the harness tells the guard, a JSON line each. */
export type GuardMessage =
  /** A process group the harness started (its leader's PID). */
  | { group: number }
  /** A group the harness ended (or whose leader ended): not to signal. */
  | { drop: number }
  /** The run's runtime directory: removed at the end. */
  | { dir: string }
  /** The run's OUTDIR: its temzdf processes are ended. */
  | { marker: string }
  /** The temzdf to list and end the run's sessions with, and its
   * environment (XDG_RUNTIME_DIR the run's directory). */
  | { temzdf: string; env: NodeJS.ProcessEnv };

/** The harness's side of a guard. */
export class Guard {
  readonly child: ChildProcess;
  readonly #stdin: Socket;

  constructor(child: ChildProcess) {
    this.child = child;
    this.#stdin = child.stdin as Socket;
    // A guard that could not start: the messages go nowhere.
    this.#stdin.on("error", () => {});
  }

  send(msg: GuardMessage): void {
    if (this.#stdin.writable) this.#stdin.write(`${JSON.stringify(msg)}\n`);
  }

  /** Until what was sent is in the pipe. */
  flushed(): Promise<void> {
    return new Promise((resolve) => {
      if (!this.#stdin.writable) return resolve();
      this.#stdin.write("", () => resolve());
    });
  }

  /** Closes the pipe (the guard cleans up) and waits for the guard to end,
   * at most S seconds: whether it did. */
  async close(s = 10): Promise<boolean> {
    this.#stdin.end();
    const { child } = this;
    if (child.exitCode !== null || child.signalCode !== null || child.pid === undefined) return true;
    // Kept referenced while waiting: the loop would end otherwise.
    child.ref();
    let timer: NodeJS.Timeout | undefined;
    try {
      return await Promise.race([
        once(child, "exit").then(() => true),
        new Promise<boolean>((resolve) => {
          timer = setTimeout(() => resolve(false), s * 1000);
        }),
      ]);
    } finally {
      clearTimeout(timer);
      child.unref();
    }
  }
}

/** Starts a guard, its log into LOG. It is in a process group of its own
 * (a Ctrl+C in the terminal does not reach it) and holds neither the
 * harness's loop nor its exit. */
export function startGuard(log: string): Guard {
  const fd = openSync(log, "a");
  let child: ChildProcess;
  try {
    child = spawn(process.execPath, [import.meta.filename], { detached: true, stdio: ["pipe", "ignore", fd] });
  } finally {
    closeSync(fd);
  }
  child.on("error", (e) => console.error(`e2e: the guard did not start: ${e.message}`));
  child.unref();
  (child.stdin as Socket).unref();
  return new Guard(child);
}

// ---- The guard's process.

interface Told {
  groups: Set<number>;
  dirs: Set<string>;
  markers: Set<string>;
  temzdf?: { bin: string; env: NodeJS.ProcessEnv };
}

function log(line: string): void {
  process.stderr.write(`guard ${process.pid}: ${line}\n`);
}

function take(told: Told, line: string): void {
  let m: Partial<Record<string, unknown>>;
  try {
    m = JSON.parse(line) as Partial<Record<string, unknown>>;
  } catch {
    log(`not a message: ${line}`);
    return;
  }
  // Never 0 or 1 (-0 and -1 are not groups of the run's).
  const pid = (v: unknown) => Number.isInteger(v) && (v as number) > 1;
  if (pid(m.group)) told.groups.add(m.group as number);
  else if (pid(m.drop)) told.groups.delete(m.drop as number);
  else if (typeof m.dir === "string" && m.dir !== "") told.dirs.add(m.dir);
  else if (typeof m.marker === "string" && m.marker !== "") told.markers.add(m.marker);
  else if (typeof m.temzdf === "string" && typeof m.env === "object" && m.env !== null) {
    told.temzdf = { bin: m.temzdf, env: m.env as NodeJS.ProcessEnv };
    // Not the environment into the log.
    log(`told temzdf ${m.temzdf}`);
    return;
  } else {
    log(`not a message: ${line}`);
    return;
  }
  log(`told ${line}`);
}

function signal(pid: number, sig: NodeJS.Signals | 0): boolean {
  try {
    process.kill(pid, sig);
    return true;
  } catch {
    return false;
  }
}

function exec(bin: string, args: string[], env: NodeJS.ProcessEnv): Promise<string> {
  return new Promise((resolve) =>
    execFile(bin, args, { env, timeout: 5000, encoding: "utf8" }, (err, stdout, stderr) => {
      if (err) log(`${bin} ${args.join(" ")}: ${err.message.trim()} ${stderr.trim()}`);
      resolve(err ? "" : stdout);
    }),
  );
}

/** Until COND holds, at most S seconds: whether it did. */
async function until(cond: () => boolean | Promise<boolean>, s: number): Promise<boolean> {
  const deadline = performance.now() + s * 1000;
  for (;;) {
    if (await cond()) return true;
    if (performance.now() >= deadline) return false;
    await sleep(100);
  }
}

/** Everything told, in order; what is gone already is skipped. */
async function cleanUp(told: Told): Promise<void> {
  // 1. The run's sessions, through temzdf with the run's runtime directory
  // (no other session is reached from there).
  const t = told.temzdf;
  const runtime = t?.env.XDG_RUNTIME_DIR;
  if (t && runtime && told.dirs.has(runtime) && existsSync(runtime)) {
    const ls = await exec(t.bin, ["ls"], t.env);
    for (const line of ls.split("\n").filter(Boolean)) {
      const name = line.split(" ")[0]!;
      log(`kill-session ${name}`);
      await exec(t.bin, ["kill-session", name], t.env);
    }
  }
  // 2. The run's temzdf processes: SIGTERM, SIGKILL after 2 s.
  for (const marker of told.markers) {
    const ours = (await temzdfPids(marker)).filter((p) => p > 1 && p !== process.pid);
    if (ours.length === 0) continue;
    log(`SIGTERM temzdf ${ours.join(" ")}`);
    for (const p of ours) signal(p, "SIGTERM");
    const left = async () => (await temzdfPids(marker)).filter((p) => ours.includes(p));
    if (await until(async () => (await left()).length === 0, 2)) continue;
    const still = await left();
    log(`SIGKILL temzdf ${still.join(" ")}`);
    for (const p of still) signal(p, "SIGKILL");
  }
  // 3. The groups the harness started and did not end itself.
  const groups = [...told.groups].filter((g) => signal(-g, 0));
  if (groups.length > 0) {
    log(`SIGTERM groups ${groups.join(" ")}`);
    for (const g of groups) signal(-g, "SIGTERM");
    if (!(await until(() => groups.every((g) => !signal(-g, 0)), 2))) {
      const still = groups.filter((g) => signal(-g, 0));
      log(`SIGKILL groups ${still.join(" ")}`);
      for (const g of still) signal(-g, "SIGKILL");
    }
  }
  // 4. The runtime directory.
  for (const dir of told.dirs) {
    if (!existsSync(dir)) continue;
    log(`removing ${dir}`);
    try {
      rmSync(dir, { recursive: true, force: true });
    } catch (e) {
      log(`removing ${dir}: ${e instanceof Error ? e.message : e}`);
    }
  }
}

async function main(): Promise<void> {
  // Only the pipe's end ends it: not a Ctrl+C or a hang-up of the terminal
  // the harness ran in.
  process.on("SIGINT", () => {});
  process.on("SIGHUP", () => {});
  log(`watching ${process.ppid}`);
  const told: Told = { groups: new Set(), dirs: new Set(), markers: new Set() };
  for await (const line of createInterface({ input: process.stdin })) if (line.trim() !== "") take(told, line);
  log("the harness is gone: cleaning up");
  await cleanUp(told);
  log("done");
}

if (import.meta.main) await main();
