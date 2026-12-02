# Webview previewer research

Question (2026-10-25): the Markdown viewer (`doc/survey/markdown-viewer.md`) grows
into a general **webview-based previewer**: show arbitrary HTML/CSS/JS through
`termpix`, e.g. Markdown rendered by JS toolchains (markdown-it, KaTeX,
mermaid), HTML exported by other tools (Typst, pandoc, Jupyter/Quarto,
reveal.js slides), SVG, or a local dev server. Full JS and modern CSS become
required, pixels must arrive continuously (scrolling, animation, live reload),
and input must reach the page. Linux and macOS, no display server or GPU, over
SSH.

This changes the Markdown conclusion: Blitz has no JS, so it is at most a
no-JS fast path.

Status: a prototype was built from this on 2026-11-29 (on the branch
`dev-webview`, merged into `dev` on 2026-12-02; `doc/design/webview.md`: headless Chromium over CDP, the
user's own browser, a pipe). Figures are marked **[M]** measured,
**[C]** cited, **[E]** estimated. Versions and dates were collected by a
research agent on that date.

## Measurements [M]

Chromium 156.0.8078.47 (nixpkgs), `--headless --disable-gpu`, `DISPLAY` and
`WAYLAND_DISPLAY` unset, i7-14700 (28 threads), Linux 6.18; an 1800x1200
viewport on a long page with grid, gradients, tables and code, driven by a
small CDP client:

| Operation | Median | p90 | Size |
|---|---|---|---|
| `Page.captureScreenshot`, full 1800x1200, PNG | 77 ms | 95 ms | 146 KiB |
| same, PNG `optimizeForSpeed` | 66 ms | 77 ms | 265 KiB |
| same, JPEG | 63 ms | 73 ms | 158 KiB |
| same, WebP | 112-125 ms | 134-147 ms | 86 KiB |
| clip 400x100 (any format) | ~50 ms | 51 ms | 2-4 KiB |
| wheel, then screenshot (round trip) | 84 ms | 96 ms | |
| tall full-page capture, 1800x20000 PNG | 354 ms | | 4.9 MiB |

`Page.startScreencast`: an idle page sends no frames; a CSS animation gives
60 fps of full 1800x1200 frames (199 KiB JPEG q90, 270 KiB PNG on average);
wheel to next frame 35 ms median (PNG), 39 ms (JPEG), at most 42/50 ms, with
Chromium's smooth scrolling on. Small clipped screenshots cost as much as big
ones, so screencast is the path for continuous updates. All Chromium processes
together: 1137 MiB RSS (overcounts shared pages). The nixpkgs Chromium closure
is 1.7 GiB including GTK.

## Engines

### Headless Chromium over CDP (recommended)

- Since Chrome 132 `--headless` is the "new" headless mode (full Chrome without
  UI); the old one ships separately as `chrome-headless-shell` [C:
  developer.chrome.com/blog/removing-headless-old-from-chrome]. Rust clients:
  `chromiumoxide` 0.9.1, `headless_chrome` 1.0.22; the CDP subset we need is
  small enough for a thin client of our own.
- Frames: `startScreencast` (JPEG or PNG only, full viewport, acknowledged,
  `maxFramesInFlight`), `captureScreenshot` (JPEG/PNG/WebP, `clip`), and
  `HeadlessExperimental.beginFrame` for deterministic frames (needs
  BeginFrameControl targets; in practice `chrome-headless-shell` only, to
  verify). No dirty rectangles: we diff frames ourselves. Decoding an
  1800x1200 frame costs about 5-15 ms [E].
- Input: `Input.dispatchMouseEvent` (move/hover, press, drag, wheel with pixel
  deltas), `dispatchKeyEvent`, `insertText` (termpix delivers committed text,
  so preedit is not needed).
- Selection: a dispatched drag selects natively; copy with
  `Runtime.evaluate("getSelection().toString()")` and OSC 52.
- Scrolling: let the page scroll (sticky headers, lazy loading, `vh`, JS
  scroll handlers all depend on it). A tall image scrolled by us breaks those
  and is slow (354 ms, 4.9 MiB per 20k px). Our kinetic scroll can drive the
  page offset (wheel deltas or `scrollTo`, with `--disable-smooth-scrolling`)
  [E].
- Reload keeping the position: `Page.reload`, then restore from an element
  anchor (element at the viewport top plus offset) via JS; or patch the DOM
  (e.g. morphdom for Markdown); dev servers keep it themselves (HMR).
- Distribution: the user's Chrome/Chromium, or a downloaded Chrome for Testing
  `chrome-headless-shell` (~100-150 MB [E]). BSD-3 plus third-party notices.

### CEF off-screen rendering (`cef` crate 156.x, tauri-apps/cef-rs)

`OnPaint` delivers raw BGRA plus dirty rectangles (with shared textures off):
no encode/decode. Input through `SendMouseWheelEvent`, `SendKeyEvent`,
`ImeCommitText`. But multi-process, hundreds of MB [E], an `.app` bundle with
helpers on macOS, and headless Linux without X11 is doubtful (reports suggest
Xvfb). Best frame path in theory, heaviest integration. Reconsider if
Chromium's encode/decode cost dominates.

### Servo (`servo` 0.7.0, MPL-2.0)

First crates.io release 2026-04 (LTS every six months, monthly releases may
break the API). In-process Rust with JS (SpiderMonkey) and raw RGBA through
`SoftwareRenderingContext` + `read_to_image(rect)`, but software GL is slow,
web compatibility has gaps, the build is huge and no macOS software path is
confirmed. Re-evaluate at the next LTS.

Update (2026-11-17, `servo` 0.8.0, released 2026-11-07; read from the
release notes and sources, not built): the rendering path is unchanged.
`SoftwareRenderingContext` is still WebRender on OpenGL through surfman's
software adapter (`Connection::create_software_adapter`), read back with
`read_to_image(rect)`; no damage rectangles, no GL-free renderer (vello is
used for canvas only). Since 0.7.0: SpiderMonkey ESR 153 (from 0.6.0),
surfman 0.14, embedder API additions (`WebView::clear_session_history`,
running JS in CSP-restricted documents, online/offline reports), and a C
API (`ffi/capi`) meant to become a stable ABI later; the rest is web
compatibility. LTS: 0.6.0 (2026-09) is the current one, best effort,
security fixes only, nine months of support, a new one every six months,
so the next is due around 2027-03. nixpkgs has 0.7.0. Nothing here changes
the conclusion; still unconfirmed: the speed of software GL and a macOS
software path.

### Other installed browsers (added 2026-11-02)

Which browsers a user may already have can serve the same way:

- **Chromium-based browsers** (Chrome, Edge, Brave, Vivaldi, Opera) speak
  CDP: the recommended path covers them all.
- **Firefox**: its CDP implementation is gone (Firefox 141 is the first
  release without it; ESR can still turn it on), replaced by W3C WebDriver
  BiDi [C: fxdx.dev/cdp-retirement-in-firefox,
  selenium.dev/blog/2025/remove-cdp-firefox]. BiDi has what we need except
  the frame stream: `browsingContext.captureScreenshot` (with `clip`),
  `input.performActions` (pointer, wheel, keys), `script.evaluate`. The
  screencast being specified for BiDi records video for test runs, not
  frames to a client [C: w3.org/groups/wg/browser-tools-testing/activity/2026,
  wiki.mozilla.org/WebDriver/RemoteProtocol/WebDriver_BiDi/Milestone_20],
  and there is no `beginFrame`. So Firefox works only by polling screenshots
  and diffing them, heavier while scrolling or animating: a possible second
  engine behind the engine trait, not a first one. `firefox --headless
  --screenshot` takes one picture and cannot be driven.
- **Safari** (`safaridriver`, WebDriver): macOS only, no headless mode, needs
  the window on screen. Unsuitable.
- **Playwright's patched Firefox and WebKit** have their own protocol with a
  screencast, but they are Playwright's builds to download, not the user's
  browser.
- **WPE WebKit** (WebKitWebDriver) and **Servo**/**Ladybird** (partial
  WebDriver): see below and above.

In practice only Chromium-based browsers are both likely installed and able to
stream frames; Firefox over BiDi is the runner-up.

### Rejected

- **System webviews as Tauri/wry use them** (WebKitGTK, WKWebView,
  WebView2): `wry` shows the webview in a native window and has no pixel
  readback; driving the platform APIs directly means a backend per platform,
  WebKitGTK needing GTK and a display server (details in
  `doc/survey/markdown-viewer.md`, "System webviews"). Reusing the user's
  installed browser is the recommended Chromium path above instead.
- **WPE WebKit**: headless WPEPlatform backend and Skia CPU rendering exist,
  but Linux only and no maintained Rust bindings.
- **macOS WKWebView** snapshots: AppKit main thread, misbehaves detached from
  a window, doubtful over SSH, and a second backend.
- **Ladybird/LibWeb**: no stable embedding API (alpha targeted for 2026).
  Since then version 1.0 came out (the user, 2026-11-29): to look at again,
  for a headless mode and how fast its JavaScript is.
- **Lightpanda**: headless browser without a rendering engine (no pixels).
  Still so on 2026-11-17 (its `--dump png` draws only the text), and
  AGPL-3.0.
- **Kitesurf** (cloudflare/kitesurf, Apache-2.0) **and litesurf**
  (tani/litesurf; npm `litesurf` 0.0.1), added 2026-11-17, read from the
  repositories, not run. Kitesurf is a CDP browser engine for Cloudflare
  Workers on Blitz 0.3.0-beta.4 (the version `temzdf-mdview` uses), a self-declared proof of
  concept. Only its Rust part (DOM, layout, paint, Boa) is WebAssembly,
  built with wasm-bindgen for a JS host; page JS runs in a workerd (V8)
  isolate per page (Worker Loader), Boa only for code generated at run time.
  So it cannot run in our wasmtime or QuickJS. Locally it runs through
  `wrangler dev` (Node, Miniflare, workerd; the build needs Bazel, nightly
  Rust, pnpm); litesurf ships the prebuilt engine (about 63 MB) with a Node
  22+ launcher for Miniflare/workerd. Without Node only by starting workerd
  ourselves (unverified: Worker Loader without Miniflare, configuration
  stability, workerd in nixpkgs). Worth keeping in mind: its terminal client
  draws from a scene stream with damage rectangles (a `Kitesurf.*` CDP
  extension), rasterized by an engine-supplied `scene_host.wasm` with a
  plain byte ABI in wasmtime, which our server could host. Rejected for
  now: web compatibility at Blitz's level, an external Node/workerd
  process, and interfaces that change fast; revisit as a second engine
  behind the engine trait once it settles.
- **Blitz**: no JS; only a no-JS fast path. Note: the two research passes
  disagreed on its state (0.3.0-beta vs 0.2.4 "pre-alpha"); check before use.

## Architecture

- A separate binary (`temzdf-web`) depending only on `termpix` and
  `termpix-ui`, with an engine trait (`resize`, frames, input, `eval`,
  `reload`); Chromium/CDP first, CEF or Servo later. Our UI chrome (status bar,
  URL/search line, link hints) stays termpix-ui layers above the page layer.
- Frame path: screencast PNG (JPEG q90 blurs text) -> decode on a worker ->
  diff against the previous frame in tiles or strips -> send only changed
  parts (Layered: tiles re-placed; Composited/Placeholders: changed strips).
- SSH bandwidth: a full frame is 8.6 MB raw, likely 0.5-2 MB after our
  zlib+base64 [E]; cap the frame rate when congested (`is_congested`) and use
  `maxFramesInFlight=1` for backpressure. Scrolling changes the whole
  viewport; later, detect pure vertical shifts (screencast metadata reports
  `scrollOffsetY`), re-place existing tiles and send only the exposed band.
- Viewport = terminal pixel size; `deviceScaleFactor` from cell size or user
  zoom. Link hover can go to our status bar via hit testing in JS [E].
- Editor sync, in layers: source positions provided by the content
  (markdown-it `data-source-line`, pandoc `sourcepos` `data-pos`); an opt-in
  hook for previewed pages (`postMessage` or `window.__temzdf.scrollToLine`);
  text-anchor matching (find the cursor line's text with a TreeWalker; send
  clicked text back to the editor); proportional scroll as the last resort.
  Typst HTML export and Jupyter output appear to have no source maps (check).

## Recommendation

1. **Headless Chromium over CDP**, screencast plus our own tile diff: works
   today on Linux and macOS without display or GPU, full fidelity, 60 fps and
   ~35 ms wheel-to-frame locally [M].
2. **CEF OSR** only if encode/decode cost or latency proves limiting.
3. **Servo**: revisit in about six months.

Risks: an external ~1 GiB-RSS browser and its startup time; scroll feel
(engine latency + decode + terminal transfer); SSH bandwidth while scrolling or
animating; no dirty rectangles; Chromium flag churn; running arbitrary JS and
`file://` (keep the browser sandbox on, temporary `--user-data-dir`); missing
fonts on headless servers.

## Suggested first spike (not started)

`temzdf-web URL|FILE`, about 300 lines: CDP client -> screencast PNG -> decode
-> termpix layer; forward wheel, click, drag and keys; copy via OSC 52.
Measure, under `TERMPIX_TRACE` with `TERMPIX_MEDIUM=direct` and `shm`, in kitty
and zellij and once on macOS: cold start to first frame, wheel-to-photon
latency and fps, decode + diff time per frame, bytes per scroll step and per
second of animation (with and without tile diff and shift reuse), idle CPU
(should be ~0), memory, PNG vs JPEG text quality, and position kept across
`Page.reload` vs a DOM patch.
