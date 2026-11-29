// What a web page's hover costs between the session server and a client
// (the GUI, or a terminal with `-- sh -c '...; exec target/release/temzdf
// --clean'`): run with TEMZDF_TIMING=1 in the environment, then read the
// `timing:` lines with scripts/timing.sh OUTDIR (doc/dev/performance.md).
// Needs a Chromium-based browser on PATH (doc/design/webview.md); the page
// comes from python3's http.server on 127.0.0.1:8765. HiDPI on X11:
// WINIT_X11_SCALE_FACTOR=2 and -s 1800x1200 (the GUI).
// Not judged. The pointer goes onto a link that changes colour under it
// and off again, ten times, a second apart: each crossing is one frame of
// the whole page from the browser to the screen.

import { scenario } from "../../scripts/e2e/scenario.ts";

const DIR = "target/e2e-webview";
const PORT = 8765;
const PAGE = `<!doctype html><title>Hover</title>
<style>body{margin:0;font:20px sans-serif} a{position:fixed;top:0;left:0;width:300px;height:100%;
background:#ccf;color:#00f} a:hover{background:#f88}</style>
<a href="#">a link that changes colour under the pointer</a><p style="margin-left:320px">text</p>`;

export default scenario(
  {
    command: [
      "sh",
      "-c",
      `python3 -m http.server ${PORT} -b 127.0.0.1 -d ${DIR} >/dev/null 2>&1 & exec target/release/temzdf-gui --clean`,
    ],
    env: { SHELL: "/bin/sh", PS1: "$ " },
    prepare(fs) {
      fs.mkdir(DIR);
      fs.write(`${DIR}/hover.html`, PAGE);
    },
  },
  async (_t, { pause, keys, type, move, shot }) => {
    await pause(2);
    await keys("ctrl+b");
    await type(`:browser http://127.0.0.1:${PORT}/hover.html\n`);
    await pause(3);
    await shot("page");
    for (let i = 0; i < 10; i++) {
      await move(60, 100);
      await pause(1);
      await move(850, 300);
      await pause(1);
    }
    await shot("done");
  },
);
