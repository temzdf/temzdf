// Web pages (namespace builtin-pane-webview, doc/design/webview.md; a
// prototype): `:browser URL` opens an http(s) page in the focused pane,
// drawn by a Chromium-based browser found on PATH (on Windows also where
// Edge and Chrome install); the mode `webview`
// scrolls it, zooms it (by webview.options.zoomLevels, also with
// Ctrl+wheel: the CtrlWheel event), goes back and forward, and copies the
// selection. The mouse goes to the page; a pinch magnifies it (the server,
// webview.setMagnify). Defined
// when enabled: `import webview from "temzdf/pane/webview";
// webview.enable();` (defaults.ts does).
import { action, platform, waitResolved } from "temzdf";
import type { MapContext } from "temzdf";
import { keyset } from "temzdf/keyset";
import { exists } from "temzdf/fs";
import { exepath } from "temzdf/process";
import { prefix } from "../lib/prefix";

const M = "webview";

/** The browsers looked for on PATH, in order. */
const BROWSERS = ["chromium", "chromium-browser", "google-chrome-stable", "google-chrome", "msedge", "chrome"];

/** Where Windows installs Edge and Chrome (not on PATH), looked at after it. */
const WINDOWS_BROWSERS = [
  "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
  "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
  "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
];

/** Where macOS installs Chromium, Chrome and Edge (not on PATH), looked at after it. */
const MAC_BROWSERS = [
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
];

/** The first browser found: on PATH, then where Windows or macOS installs them. */
async function findBrowser(): Promise<string | undefined> {
  for (const name of BROWSERS) {
    const exe = await exepath(name);
    if (exe !== undefined) return exe;
  }
  const installed = platform.os === "windows" ? WINDOWS_BROWSERS : platform.os === "macos" ? MAC_BROWSERS : [];
  for (const path of installed) {
    if (await exists(path, { isFile: true })) return path;
  }
  return undefined;
}

/** Settings (webview.options in a configuration). */
export const options: {
  /** The zoom steps `+` and `-` go through (1 is 100%): Chrome's by default. */
  zoomLevels: number[];
} = {
  zoomLevels: [0.25, 1 / 3, 0.5, 2 / 3, 0.75, 0.8, 0.9, 1, 1.1, 1.25, 1.5, 1.75, 2, 2.5, 3, 4, 5],
};

/** The zoom step after (`dir` 1) or before (-1) `now` in `levels`. */
export function nextZoom(levels: readonly number[], now: number, dir: 1 | -1): number {
  const sorted = [...levels].filter((z) => Number.isFinite(z) && z > 0).sort((a, b) => a - b);
  if (sorted.length === 0) return now;
  const eps = 1e-6;
  if (dir > 0) return sorted.find((z) => z > now + eps) ?? sorted[sorted.length - 1]!;
  return [...sorted].reverse().find((z) => z < now - eps) ?? sorted[0]!;
}

/** `:browser URL`: the page in the focused pane. */
function browser(url: string): void {
  if (url === "") throw new Error("E471: Argument required");
  if (!/^https?:\/\//.test(url)) throw new Error(`browser: only http:// and https:// URLs: ${url}`);
  const pane = action.focusedPane();
  waitResolved(async (ctx) => {
    const exe = await findBrowser();
    if (exe === undefined) {
      ctx.action.message(`browser: no Chromium-based browser found (${BROWSERS.join(", ")} on PATH)`, { error: true });
      return;
    }
    try {
      ctx.action.webview.open(url, { executable: exe, pane: pane ?? undefined });
    } catch (e) {
      ctx.action.message(e instanceof Error ? e.message : String(e), { error: true });
    }
  });
}

/** A zoom step in (1) or out (-1), or 100% (0), in `pane` (the focused one). */
function zoom(dir: 1 | -1 | 0, pane?: number): void {
  const opts = pane === undefined ? undefined : { pane };
  const now = action.webview.zoom(opts);
  action.webview.setZoom(dir === 0 ? 1 : nextZoom(options.zoomLevels, now, dir), opts);
}

/**
 * Ctrl+wheel notches gathered (`gathered`, what was left before) with
 * `delta` more: the whole zoom steps they make (positive in) and what is
 * left. Turning the other way drops what was gathered.
 */
export function gatherNotches(gathered: number, delta: number): { steps: number; left: number } {
  const sum = Math.sign(gathered) === -Math.sign(delta) ? delta : gathered + delta;
  const steps = Math.trunc(sum);
  return { steps, left: sum - steps };
}

/** Ctrl+wheel notches not yet a zoom step, by pane. */
const gathered = new Map<number, number>();

const keys = keyset("builtin-pane-webview", (d) => {
  d.command("browser", (c) => browser(c.args.trim()), { desc: "open an http(s) URL in a web page in this pane" });
  d.map(M, ["j", "<Down>"], () => action.webview.scroll("down"));
  d.map(M, ["k", "<Up>"], () => action.webview.scroll("up"));
  d.map(M, ["<C-d>"], () => action.webview.scroll("halfDown"));
  d.map(M, ["<C-u>"], () => action.webview.scroll("halfUp"));
  d.map(M, ["<C-f>", "<PageDown>"], () => action.webview.scroll("pageDown"));
  d.map(M, ["<C-b>", "<PageUp>"], () => action.webview.scroll("pageUp"));
  d.map(M, ["gg"], () => action.webview.scroll("top"));
  d.map(M, ["G"], () => action.webview.scroll("bottom"));
  d.map(M, ["+", "="], () => zoom(1));
  d.map(M, ["-"], () => zoom(-1));
  d.map(M, ["0"], () => zoom(0));
  d.map(M, ["<C-o>"], () => action.webview.back());
  d.map(M, ["<C-i>"], () => action.webview.forward());
  d.map(M, ["y"], (_c: MapContext) => action.webview.copy());
  d.map(M, [prefix], () => action.switchMode("normal"));
  // Ctrl+wheel (trackpads' pixels as fractions of a notch): a zoom step a
  // notch. Its hooks may act.
  d.hook("CtrlWheel", (pane, delta) => {
    const { steps, left } = gatherNotches(gathered.get(pane) ?? 0, delta);
    gathered.set(pane, left);
    for (let i = 0; i < Math.abs(steps); i++) zoom(steps > 0 ? 1 : -1, pane);
  });
  d.hook("PaneClosed", (pane) => {
    gathered.delete(pane);
  });
});

/** Web pages' keys and `:browser` (namespace builtin-pane-webview). */
const webview = {
  enable: () => keys.enable(),
  disable: () => keys.disable(),
  get enabled() {
    return keys.enabled;
  },
  options,
};
export default webview;
