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
  `msedge`, `chrome`, through `temzdf/process`'s `exepath`; on Windows
  then where Edge and Chrome install, as they are not on `PATH`) and hands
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
  ended with the last: a page is a target (a tab) attached in flat mode,
  its messages told apart by `sessionId`. A temporary profile
  (`--user-data-dir` in a new 0700 directory, removed at the end) keeps
  the user's own profile out; the sandbox stays on.

## A page in a pane

- `:browser URL` replaces what the focused pane shows **(user)**, a web
  pane too (opening another URL in the same page is for later). Only
  `http://` and `https://` **(user)**; anything else, or no URL, is an
  error.
- A page is a buffer of the kind `webview` **(user)**: replaced or closed,
  its pane's page stays hidden (`:b` shows it again) with its screencast
  stopped; deleting the buffer closes the target. Shown in two panes, both
  show its frames, sized for the pane focused last. Its name is its title
  (read from `document.title` after each load: headless Chromium's target
  info keeps the host as the title), else its URL.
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
  screencast frames decoded and acknowledged, mouse events and zoom turned
  into the protocol's parameters, titles and URLs followed, the stream's
  end reported.
- Against the real Chromium when one is on `PATH` (skipped, saying so,
  otherwise; neither the dev shell nor CI has one: nixpkgs' is 1.7 GiB):
  a page served by the test shows, scrolls, has its selection read, zooms
  and follows a link (`crates/temzdf-webview/tests/chromium.rs`).
