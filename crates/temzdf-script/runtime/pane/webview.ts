// Web pages (namespace builtin-pane-webview, doc/design/webview.md; a
// prototype): `:browser URL` opens an http(s) page in the focused pane,
// drawn by a Chromium-based browser found on PATH; the mode `webview`
// scrolls it, zooms it (by webview.options.zoomLevels), goes back and
// forward, and copies the selection. The mouse goes to the page. Defined
// when enabled: `import webview from "temzdf/pane/webview";
// webview.enable();` (defaults.ts does).
import { action, waitResolved } from "temzdf";
import type { MapContext } from "temzdf";
import { keyset } from "temzdf/keyset";
import { exepath } from "temzdf/process";
import { prefix } from "../lib/prefix";

const M = "webview";

/** The browsers looked for on PATH, in order. */
const BROWSERS = ["chromium", "chromium-browser", "google-chrome-stable", "google-chrome"];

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
    let exe: string | undefined;
    for (const name of BROWSERS) {
      exe = await exepath(name);
      if (exe !== undefined) break;
    }
    if (exe === undefined) {
      ctx.action.message(`browser: no Chromium-based browser on PATH (${BROWSERS.join(", ")})`, { error: true });
      return;
    }
    try {
      ctx.action.webview.open(url, { executable: exe, pane: pane ?? undefined });
    } catch (e) {
      ctx.action.message(e instanceof Error ? e.message : String(e), { error: true });
    }
  });
}

function zoom(dir: 1 | -1 | 0): void {
  const now = action.webview.zoom();
  action.webview.setZoom(dir === 0 ? 1 : nextZoom(options.zoomLevels, now, dir));
}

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
