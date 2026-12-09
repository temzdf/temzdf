# Webview panes (prototype)

Web pages in panes: `:browser URL` shows a page, drawn by a headless
Chromium as pixels, scrolled, selected, zoomed and clicked through. A
prototype to see how it feels (built on the branch `dev-webview`, merged
into `dev` on 2026-12-02), built as step 5 of
`doc/design/session-server.md` ("web panes") begins; the research behind
it is `doc/survey/webview-viewer.md`. Decided with the user on
2026-11-29; **(user)** marks the user's decisions. What was left for later
is in `todo.md` ("Deferred").

## The engine

- **Headless Chromium over the DevTools protocol (CDP)** **(user)**: the
  only engine that runs the pages people use today (JavaScript building
  them) and hands out pixels from a process of its own. Servo is too slow
  in software yet, Blitz runs no JavaScript, system webviews give no pixels
  back (the survey's comparison).
- **The user's own Chromium-based browser** **(user)**: temzdf neither
  bundles nor downloads one. The script side looks for it on `PATH`
  (`chromium`, `chromium-browser`, `google-chrome-stable`, `google-chrome`,
  `msedge`, `chrome`, through `temzdf/process`'s `exepath`; then where
  Windows installs Edge and Chrome, or where macOS installs Chromium,
  Chrome and Edge (`/Applications/*.app`), as they are not on `PATH`,
  told apart by `platform.os`) and hands
  the path to the server:
  which browser is a policy, kept in the scripts. Choosing it in the
  configuration is for later.
- **A thin synchronous client of our own** **(user)**
  (`crates/temzdf-webview`), not `chromiumoxide` (tokio only, 119 crates
  with hyper and reqwest, 5 MB of generated protocol compiled every build)
  nor `headless_chrome` (synchronous but WebSocket only and the whole
  protocol generated at build time, events on its own threads): the subset
  a pane needs is about fifteen methods and events, and the session server
  has no async runtime.
- **A pipe, not a port** **(user)**: Chromium started with
  `--remote-debugging-pipe` reads commands on fd 3 and writes on fd 4
  (JSON, each message ended by NUL). A debugging port listens on
  127.0.0.1 without authentication, so any local user could take the
  browser over (its cookies, `file://`); the pipe is the parent's alone,
  and needs no WebSocket crate. On Unix the pipes become fds 3 and 4 in
  `pre_exec` (unsafe, async-signal-safe calls only). On Windows (added on
  the user's request the same day) Chromium takes them as the C runtime's
  descriptors 3 and 4, which a parent passes in `STARTUPINFOW.lpReserved2`
  (a count, a flag byte each, a handle each: what libuv does for Puppeteer
  and Playwright), so it is started with a `CreateProcessW` of our own,
  the pipes' child ends inheritable only until it returns.
- **Handles a spawn on another thread may take** (decided with the user
  after an unsafe review, 2026-11-29): Windows inherits by a flag on the
  handle, so whatever is inheritable when any thread calls
  `CreateProcessW` goes to that child. Our pipes' child ends are, while
  `spawn` runs, and std's `Command` (the scripts' `temzdf/process` runs it
  on a thread of its own) inherits every inheritable handle: a command
  started then holds a copy of the browser's reply pipe, and the reading
  thread sees no end until it exits. Nothing on our side can prevent that
  (a broker process or writing into a suspended child, as Raymond Chen and
  purplesyringa's "race-free handle inheritance" describe, need more than
  Chromium offers), so it is made harmless instead: dropping a browser
  mutes its reading thread (nothing more reaches the session, not even
  the end, which would mark a later browser's pages gone), cancels its
  read on Windows (`CancelSynchronousIo`) and lets it go after a second
  otherwise; it ends with its pipe when the last copy closes. The other
  way round, Chromium inherits only its pipes and the null device
  (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, as Python's `subprocess` since
  3.7 and Go's `syscall` do), not another spawn's stdio pipes.
- **One browser per session** **(user)**, started by the first page,
  ended with the last: a page is a target attached in flat mode, its
  messages told apart by `sessionId`, each in a window of its own
  (`Target.createTarget` with `newWindow`, 2026-12-03): as tabs of one
  window, Chromium stopped the ones not in front, and a second page
  opened stopped the first one's frames even when it was shown again. A
  window per page is also what lets a hidden page be minimised on its own
  (below). A temporary profile
  (`--user-data-dir` in a new 0700 directory
  `$TMPDIR/temzdf-webview-<pid>-<n>`, removed at the end) keeps the
  user's own profile out; the sandbox stays on. Profiles a session left
  behind (killed, crashed) are removed when a browser starts: those
  owned by the user whose `<pid>` and whose Chromium (its
  `SingletonLock`, a link to `<host>-<pid>` on Unix) no longer run.
- **The GPU** **(user, 2026-12-03)**: Chromium is started with
  `--enable-gpu` (it was `--disable-gpu`, from the survey's setup, with no
  reason recorded). Headless Chromium on Linux forces SwiftShader, WebGL
  on the CPU, unless `--use-gl`, `--use-angle` or `--enable-gpu` is given
  (`chrome/browser/headless/headless_mode_init.cc`, under
  `BUILDFLAG(IS_LINUX)`, "for consistency across headless environments";
  `--disable-gpu` plays no part in it, so dropping it changed nothing). On
  github.com's front page (WebGL), Chromium 158 on an NVIDIA GPU, 1200x800,
  20 s: 785-806% CPU with `--disable-gpu`, 62-63% with `--enable-gpu`
  (its GPU process on the GPU, `nvidia-smi`), the same 15-17 frames a
  second. With the GPU devices hidden (`bwrap` over `/dev/dri` and
  `/dev/nvidia*`) the GPU process came up `--use-gl=disabled` by itself
  and the page went on drawing, at 32%: without a GPU pages draw on the
  CPU, but WebGL and WebGPU are presumably off (not checked). Chromium's
  `b60b30bf32` (2026-10-27, after 158) adds `--disable-gpu` instead of
  SwiftShader there, SwiftShader only with `--enable-unsafe-swiftshader`.
  To watch for: the source says Vulkan initialisation crashes on
  Ozone/headless unless an ANGLE implementation is named, which the
  forced SwiftShader avoided; it did not on the NVIDIA GPU, and
  `--use-angle=gl-egl` (65% in the same test) is the way out if it does.
  On macOS and Windows that code does not force SwiftShader, so there
  `--disable-gpu` alone kept the GPU off (not checked).

## A page in a pane

- `:browser URL` replaces what the focused pane shows **(user)**, a web
  pane too (opening another URL in the same page is for later). Only
  `http://` and `https://` **(user)**; anything else, or no URL, is an
  error.
- A page is a buffer of the kind `webview` **(user)**: replaced or closed,
  its pane's page stays hidden (`:b` shows it again). A page draws only
  while a pane on screen shows it (the current tab's panes and its shown
  floats) and a client is attached **(user)**: on another tab, in hidden
  floats, hidden or with every client detached, it has its screencast
  stopped and its window minimised (`Browser.setWindowBounds`, the window
  from `Browser.getWindowForTarget`; restored before the screencast
  starts again): the page sees itself hidden (`document.visibilityState`)
  and its animations stop. With only the screencast stopped it still saw
  itself visible and went on drawing, `requestAnimationFrame` at about 60
  a second: github.com took 89-91% CPU so against 62% shown; minimised,
  1% (Chromium 158 on the GPU, 2026-12-03). Freezing it
  (`Page.setWebLifecycleState` `frozen`, 2%) is not used: made `active`
  again with the screencast restarted, the page stayed hidden and sent no
  frames. Deleting the buffer closes the target. Shown in two panes, both
  show its frames, sized for the pane focused last. Its name is its title
  (read from `document.title` after each load: headless Chromium's target
  info keeps the host as the title), else its URL.
- **Opening a page** (2026-12-10): the target is made on `about:blank`,
  attached, and sent `Page.enable` and `Runtime.enable`; it goes to its
  URL (`Page.navigate`) only once both have replied (a failed one counts
  as replied). Sent back to back, the navigation to another site (another
  renderer process) could commit and load before Chromium applied
  `Page.enable` on a busy machine, and none of the events the title is
  read on (`Page.frameNavigated`, `loadEventFired`) came: the page showed,
  its title never did. Shown, its screencast starts just before
  `Page.navigate`, on `about:blank`: started then it carries over to the
  URL's page, where one sent while the browser swapped the processes
  failed ("Not attached to an active page") and no frame ever came.
  Shown, hidden or resized meanwhile, only the window and the viewport
  follow; the screencast starts with the navigation, at the size then.
  The title is also read when the top frame (its id the target's)
  stops loading (`Page.frameStoppedLoading`, sent by the browser
  process), should the page's own events be missed.
- **Frames**: `Page.startScreencast` **(user)**, PNG (JPEG blurs text),
  one frame in flight, acknowledged once shown, so Chromium waits when the
  session cannot keep up; nothing comes while the page is still. The
  viewport is the pane's size in device pixels. Frames are decoded on the
  reading thread and shown whole, as one image: no diff yet **(user)**.
  Diffing helps little when scrolling (the whole view moves); what would
  help is shifting the last frame or rendering taller than the view, to be
  measured first.
- **Scrolling** **(user)**: the wheel goes to Chromium as it is (it picks
  what scrolls); keys of the `webview` mode scroll by script
  (`window.scrollBy`), no glide of our own.
- **Selection** **(user)**: mouse presses, drags and releases go to
  Chromium (click counts made by the pane, as `MouseEvent` has none), its
  own selection kept; releasing the button, or `y`, copies the selection's
  text (`getSelection()`) into the copy history.
- **Zoom** **(user)**: the browser's own kind, laid out again:
  `Emulation.setDeviceMetricsOverride` with a CSS viewport `1 / zoom` as
  wide and a device scale factor of `zoom` (screen size to match, not
  mobile, scrollbars hidden). Screencast frames come at the view's size
  in its own pixels, the CSS viewport's: a page at 200% came half the
  pane's size (drawn sharp, then shrunk) and filled a quarter of it
  (found 2026-12-03, Chromium 158). So the override also scales the view's
  image by `zoom` (`scale`) and keeps the view the pane's size in device
  pixels (`dontSetVisibleSize`, then `Emulation.setVisibleSize`):
  frames are the pane's size, sharp at every zoom. Without `scale` the
  view is the pane's size but the page drawn at 100% in it; the first
  frames after a zoom can still be of the zoom before. CDP has no zoom command (Chrome's zoom steps
  live in its UI, absent headless), so the steps are the scripts':
  `webview.options.zoomLevels`, Blink's `kPresetBrowserZoomFactors` by
  default; the server takes a factor. Per pane, kept across pages.
- **`Ctrl` and the wheel** **(user, 2026-12-03)**: not the page's. The
  server turns it into the hook event `CtrlWheel(pane, delta, x, y)`
  (wheel notches, positive in; a trackpad's pixels 100 to the notch;
  sideways only: none; the pointer in pane pixels), a hook allowed to act;
  `temzdf/pane/webview` gathers it per pane and takes a zoom step a whole
  notch, dropping what was gathered when the wheel turns the other way.
  What zooms is the scripts' policy, as the steps are; without a hook
  nothing happens. Real Chrome first gives the page a cancellable `wheel`
  event with `ctrlKey` (maps zoom their map with it); here the page hears
  nothing of it (`todo.md`).
- **Pinch** **(user, 2026-12-03)**: Chrome's trackpad pinch, a
  magnification of what is shown, nothing laid out again (the visual
  viewport scaled), 1 to 4 times, about the fingers, separate from the
  zoom. While the fingers move the last frame is scaled in the session
  (the layer's source and destination; shrinking leaves the pane blank
  where the frame does not reach) by the Markdown viewer's formula (the
  magnification times `1 + delta / 10000`); when they leave it is rounded
  to hundredths and Chromium is told once, as one
  `Input.synthesizePinchGesture` (below), which then draws it sharp.
  `webview.setMagnify` does the same about the pane's middle; no key by
  default. The session knows what each frame shows from the screencast's
  metadata (`pageScaleFactor`, `scrollOffsetX`/`Y`: the magnification and
  where the visual viewport is in the page), so it can scale any frame,
  Chromium's in-between ones too, to the view it wants, and shows frames
  as they are again once one shows that view. When the pinch is over it
  reads what Chromium did (`Page.getLayoutMetrics`'s `cssVisualViewport`)
  and shows that: the page may have cancelled the pinch (**(user)**:
  accepted), an edge may have held. Another page in the top frame shows
  unmagnified (Chromium resets it too); a new pane size keeps it; a press
  or the wheel while a magnification waits for its frames shows
  Chromium's frames. Magnified, the wheel goes to Chromium as ever, which
  moves inside the magnified view first and then scrolls the page, as
  Chrome does. Positions sent are device pixels divided by the
  magnification: Chromium divides them by the zoom itself (the view's
  image is scaled by it, Zoom above) and adds where the magnified view
  is, but not the magnification. A trackpad's pixels are divided by the
  zoom times the magnification (wheel amounts are CSS pixels).
- **Which command pinches** (an experiment with Chromium 158 on
  2026-12-03, a page whose pixels say where they are in it): no CDP
  command is Chrome's trackpad pinch itself, and a `mouseWheel` with Ctrl
  through `Input.dispatchMouseEvent` magnifies nothing. Three candidates,
  checked for (a) frames magnified, (b) about a point, (c) the wheel moving
  inside the magnified view first, (d) clicks hitting what is shown, (e)
  the magnification read back, (f) another page unmagnified:

  | Command | a | b | c | d | e | f |
  |---|---|---|---|---|---|---|
  | `Emulation.setPageScaleFactor` | yes | no | yes | yes | yes | yes |
  | `Input.synthesizePinchGesture` (`gestureSourceType: "mouse"`) | yes | yes | yes | yes | yes | yes |
  | `Emulation.setDeviceMetricsOverride`'s `viewport` | yes | yes | no | no | no | - |

  `setPageScaleFactor` scales about the visual viewport's top left and
  nothing moves that viewport but the wheel, which the page or a
  scrolling element under the pointer may take: not about the fingers.
  `viewport` crops and scales the image in document coordinates: the
  page scrolls under a crop that stays, clicks are not mapped and the
  page's visual viewport stays unmagnified. `synthesizePinchGesture` is
  chosen **(user)**. What was found about it: its position is in CSS
  pixels of what is shown (device pixels divided by the zoom and the
  magnification, unlike a mouse event's), strictly inside the view ("Position out of bounds" at
  its edge), its `scaleFactor` relative to the magnification now; it
  plays over time (about a tenth of a second for a doubling at
  `relativeSpeed` 100000, a third at the default 800), its reply coming
  when it is over, frames in between; within 100 CSS pixels of an edge
  the view keeps that edge instead of the point (Chrome's own pinch
  snaps so too); the page gets it as `wheel` events with `ctrlKey`, the
  first cancellable, and cancelling it leaves the page unmagnified.
  Both commands stop at 4 times (asked for 10, 4; for 0.5, 1): Chromium's
  limit for pages not laid out as mobile ones, hence 1 to 4 **(user)**
  rather than the Markdown viewer's 5.
- **Links** **(user)**: clicks and hovering go to Chromium; `<C-o>` and
  `<C-i>` go back and forward in its history. Links opening new tabs or
  windows do nothing for now (exposing that to the user's scripts is for
  later). No typing into the page **(user)**.
- Before the first frame the pane shows the URL and "loading…"; when the
  browser exits it says so (`:browser` starts it again); a page that fails
  to load shows Chromium's error page.

## Tests

- The client against a fake Chromium, every run: messages split on NUL
  however reads cut them, replies matched to their commands, sessions,
  screencast frames decoded and acknowledged (with what they show), mouse
  events and zoom turned into the protocol's parameters, pinches sent
  and read back, titles and URLs followed, the stream's end reported; in
  the session (`crates/temzdf-server/src/session/webview.rs`, the
  browser a recorder) the frame scaled about the fingers while they
  move, what is sent when they leave, and what Chromium did shown.
- Against the real Chromium when one is on `PATH` (skipped, saying so,
  otherwise; neither the dev shell nor CI has one: nixpkgs' is 1.7 GiB):
  a page served by the test shows, scrolls, has its selection read, zooms
  (frames the pane's size) and follows a link; a pinch magnifies it about
  its point, the wheel then moves inside the magnified view and a click
  hits what is drawn under it (`crates/temzdf-webview/tests/chromium.rs`).
