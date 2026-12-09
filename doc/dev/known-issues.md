# Known issues

Problems we know about and left in place, with why and what a fix would
take. Most came out of a bug audit in October 2026 (IDs like `PDF-9` are
that report's); the fixed findings are in the git log (`git log --grep`
with the subject, not the ID: commit messages do not carry IDs). Larger
planned work stays in `todo.md`.

## PDF and SyncTeX

- **SyncTeX ignores page rotation and the CropBox (PDF-9).** Forward and
  inverse search map SyncTeX's coordinates (TeX points from the MediaBox's
  top-left) straight onto the rendered page
  (`crates/temzdf-pdfcore/src/synctex.rs`). A rotated page (pdflscape's
  landscape pages, `/Rotate`) or a CropBox that does not start at the
  MediaBox origin puts the highlight, and the spot inverse search looks up,
  in the wrong place. A fix transforms through the page's rotation and
  CropBox origin, as MuPDF's page transform does; it needs a fixture with
  such pages to test against.

## Terminal panes

- **F26–F35 are not sent (TERM-10).** The key encoder is libghostty-vt's,
  whose key set ends at F25, so higher function keys typed into a terminal
  pane are dropped (`crates/temzdf-term/src/keys.rs`). Few keyboards have
  them; a fix encodes them by hand (kitty protocol: `CSI 57389..57398 u`).

- **Scrollback is limited by bytes, not lines.** A terminal pane keeps
  10 MB of history (`SCROLLBACK_BYTES` in `crates/temzdf-term/src/lib.rs`),
  so the rows kept depend on the pane's width: about 13,600 at 80 columns,
  5,500 at 200. libghostty-vt's `max_scrollback` says lines but is bytes
  (it was 10,000 here once, which kept a few hundred rows). A limit in
  lines waits for the line-limit API in the Rust crate (`todo.md`).

## Session protocol and CLI

- **The protocol version is checked only after decoding (SRV-10).** `Hello`
  carries `VERSION`, but a client and server of different versions may
  already fail to decode each other's first message and report a decode
  error rather than a version mismatch. A fixed-length version prefix
  before the first message would make the mismatch always readable.
  (The rest of that finding, reading lengths incrementally and a deadline
  for the first message, is fixed.)
- **Paths that are not UTF-8 are refused (CLI-7).** The protocol carries
  paths as strings, so the client refuses such paths with an error
  (`864d9ac`) instead of mangling them; so does starting a session whose
  log would be in such a directory (the server reports its log to `ls`).
  Carrying them as bytes (`OsString` on Unix) would accept them.

## Script host

- **A recursion a few hundred calls deep ends the host.** Found on
  2026-11-18 (`doc/survey/script-host-transport.md`, "boa instead of
  QuickJS"): `function g(n){return n?g(n-1)+1:0}` ran at depth 400 and
  trapped at 700 (`wasm trap: call stack exhausted`), even inside
  `try`/`catch`. The host ends and the session's mappings are off until
  `<C-b>r`. QuickJS (quickjs-ng 0.16.2, from `rquickjs-sys` 0.14.0)
  checks its stack against a limit (1 MiB by default, which throws a
  catchable `RangeError`), but not when built for WASI: `JS_NewRuntime2`
  sets the size to 0 and `update_stack_limit` ignores it under `__wasi__`,
  so `JS_SetMaxStackSize` does nothing there. Its check measures the C
  stack in linear memory, not the wasm call stack that runs out here
  (wasmtime's `max_wasm_stack`, 512 KiB by default: probably the limit hit,
  not checked). A larger `Config::max_wasm_stack`
  (`crates/temzdf-script-runner/src/engine_config.rs`, with a thread stack
  to match) only moves the depth.

  Why QuickJS turned the check off for WASI: no reason is recorded. It came
  with quickjs-ng's "Add WASI support" (`fb03ca2`, PR #264, 2024-02),
  neither its message nor the PR mentioning the stack. Probably the limit
  underflowed: the default WASI linker stack (64 KiB in wasm-ld, from
  memory) is smaller than the 1 MiB limit, so "stack top minus limit" goes
  below address 0 (inferred). quickjs-ng PR #1700 (`a2563ad`, merged
  2026-09-16, in v0.17.0) turned it back on: the 1 MiB default on WASI,
  `JS_SetMaxStackSize` effective, the check off only where the limit would
  underflow the stack top, a 2 MiB stack in its own CMake build, and a test
  that an overflow is caught and the runtime goes on. `rquickjs-sys` 0.14.0
  (the newest) still bundles 0.16.2.

  Even with it, the two stacks are independent, which the PR's test says
  itself ("Use a large interpreter frame so QuickJS's linear-memory stack
  guard trips before Wasmtime's independent WebAssembly call stack is
  exhausted": a function of 1024 arguments). How much of each stack a call
  takes depends on the code (interpreted functions, native code recursing
  as in `JSON.stringify`, proxies and getters between them), so no limit
  makes QuickJS's check always come first; our guest also has Rust's 1 MiB
  wasm stack, equal to the default limit, so the check would probably stay
  off unless the limit is set lower (inferred). Tuning the limits is only
  a best effort. The more robust direction: tell a `call stack exhausted`
  trap apart, restart the host on its own and say which call recursed too
  deep, instead of leaving the mappings off until `<C-b>r`.
- **An interrupted task may not report that it ended (part of SCR-4).** When
  the host interrupts a script (on the session's interrupt), QuickJS's
  interrupt is uncatchable: `finally` blocks and promise
  handlers are skipped, so an async task cut off mid-way never sends
  `taskDone` itself. Inside `atomic` this used to wedge the session (all input
  held, SCR-N1); now the host closes an atomic section left open once no code
  runs (`close_cut_off` in `crates/temzdf-script/src/host.rs`) and ends its
  task, and the session lets a task's section go on `<C-c>` and on its
  `taskDone`. A task cut off outside `atomic` still stays in `script.tasks`
  until the host is dropped; nothing waits on it.
- **The completion popup shows empty for a frame as it opens.** Found on
  2026-11-26: on the first `<Tab>` in the command line the popup appears
  for a frame with no candidates (its first line blank, `~` below), then
  with them. `layout()` in `crates/temzdf-script/runtime/ff/completion/index.ts`
  opens the float and `attach`es the list in the atomic section that
  `begin()`'s `merged.onChange` dispatches, but the list writes its lines
  in a task of its own (`#kick()` in `crates/temzdf-script/runtime/ff/list.ts`), and the
  daemon may send a frame in between. A probe test caught one such frame,
  about 10 ms before the lines came. The list cannot write first: text
  actions act through a pane (`text_target` in
  `crates/temzdf-server/src/session/text.rs`). Opening the popup again
  after nothing matched probably does the same (inferred). A fix: a list
  option (`lazy`, say) calling `open` in the atomic section that writes
  the first lines, and again when lines come after the pane went, with
  completion opening its popup through it; tested in a host test that
  looks at every frame the daemon could send (`!holds_frames()`).
- **The last history line can miss the disk when the session is killed
  at once.** Found on 2026-11-28: `history.add` in
  `crates/temzdf-script/runtime/history.ts` writes to `storage.local`
  after the line runs, asynchronously (a storage task, then the
  session's storage worker in `crates/temzdf-server/src/session/storage.rs`).
  A session killed within milliseconds of `<CR>` can lose that line; a
  line typed just before `<C-b>q` or `temzdf kill-session` was seen to
  reach the file. Left as is with the user (Vim loses its history to a
  kill too). A fix: the session waits for the storage worker's queue
  before it ends.

## Watching files

- **On Windows, a directory removed together with its parent can stay
  unwatched** (2026-12-04, `crates/temzdf-watchfs`). For a file in
  `a\b`, removing `a` with everything in it and making `a\b` again is
  missed when the watcher hears `a\b` go before `a` is gone: `a`'s
  identity, checked then, is still the old one, and Windows
  (ReadDirectoryChangesW) never reports a watched directory's own
  removal, so the new `a` is not watched and the file's auto-reload stops
  until it is opened again. It takes two levels removed at once (e.g.
  Sphinx's `make clean` removing `_build` around `_build/latex/*.pdf`);
  one level is watched again. In the VM
  `a_directory_made_again_with_its_parents_is_watched_again` failed 6 of
  20 runs (19 of 20 before the anchors were checked again); it is ignored
  on Windows. Watching the parent's parent too, or checking the identities
  again a moment after re-watching, would close it (left by the user:
  rare, Windows only, and `reload()`, the Vim mode's `:e`, or opening the
  file again recovers: reloading watches the file again).

## Webview panes

- **On Windows a change's screencast frame is sometimes never sent**
  (2026-12-04, Edge in the Windows VM; about 1% of runs of
  `two_pages_of_one_browser_both_draw`, never on Linux). After a
  `Runtime.evaluate` that changes the page succeeds, the browser sends
  nothing on the pipe for 15 s and more, while temzdf's reader keeps
  reading other messages; the page has the change (it is visible, loaded,
  coloured); only a further change to the page brings a frame, already
  showing it. So a still page can stay drawn as it was until it changes
  again. Measured with every message logged as read from the pipe: no
  frame limit (none were un-acked) and no capture interval tells the lost
  ones apart. Not known: whether Chrome on Windows does it too (only Edge
  was tried), and which recovery works (`Page.stopScreencast` and
  `startScreencast` again, or `Page.captureScreenshot`, are untried; a
  change to the page works but is not ours to make). A fix would ask for
  a frame when none came some hundreds of milliseconds after input or a
  script; the tests that wait for one frame after one change (that one,
  the hidden page's last step, the first test's scroll and zoom) fail on
  Windows meanwhile.
- **A new page's title sometimes never comes in time** (Windows and Linux)
  (2026-12-04, Edge on the GitHub Windows runner, CI run 47309535658,
  once in two runs of the same commit). In
  `a_pinch_in_chromium_magnifies_the_page_moves_inside_it_first_and_clicks_hit_what_is_shown`
  the page's title ("Grid", from `Target.targetInfoChanged`) did not
  come within 60 s of opening it, while the other three real-browser
  tests, one of them waiting for a title the same way, passed; the job
  run again passed. Nothing on the way from opening a page to its title
  had changed since the last green run. No log of the messages was kept
  (`WEBVIEW_TEST_DEBUG` prints them), so whether the browser sent nothing
  at all, as with the screencast frame above, is not known. It happened
  on Linux too (2026-12-09, Chromium of the Nix dev shell, the
  check-with-nix job of CI run 48327369293, the same test and wait),
  with nothing on that way changed since the last green run: not
  Windows-only, so not a Windows-only cause.

## GUI client

- **A DPI set after `temzdf-gui` started on X11 without one is not
  followed**: the scale stays 1 (`WINIT_X11_SCALE_FACTOR`, set at start by
  `crates/temzdf-gui/src/x11scale.rs`) until the window is opened again.
  Following it would need winit to fall back to 1 itself, or the GUI to
  watch XSETTINGS and rescale.

## Dependencies

- **MuPDF mishandles an ActualText that ends with the start of its
  glyphs.** In `do_extract_within_actualtext` (`source/fitz/stext-device.c`,
  MuPDF 1.27.2 and master as of 2026-11-03), an ActualText that is all of
  the start of the glyphs it covers ("Ab" over "Abc") leaves no ActualText
  after the matching prefix, which an `assert(z != 0)` says cannot happen
  ("Shut coverity up"). Typst 0.14 writes such PDFs for tall brackets: a
  "(" built from a top piece, extenders and a bottom piece carries the
  ActualText "(", and its ToUnicode CMap maps the top piece alone to "(".
  A debug build of MuPDF aborted there when searching
  or selecting such a PDF, taking the session down; so MuPDF is built
  optimized, without assertions, in debug builds too (`Cargo.toml`,
  `[profile.dev.package.mupdf-sys]`), as it ships. Past the assertion the
  code goes on with the count `z` at 0: the remaining glyphs lose their text
  (searching finds "Ab", not "Abc"), and nothing is read past the string as
  long as no glyph's Unicode value is -1. One that is would match
  `rune_index`'s -1 and make `z--` wrap around (a `size_t`), and the
  following loops read past the end of the ActualText string. MuPDF's PDF
  interpreter gives glyphs without Unicode U+FFFD, so no path to -1 is
  known, but none is ruled out (a crafted ToUnicode CMap, say). The test is
  `search_through_actualtext_that_ends_before_its_glyphs` in
  `crates/temzdf-pdfcore/src/pdf.rs`. A fix belongs in MuPDF (report it
  upstream: handle `z == 0` there by extracting the rest as plain text);
  meanwhile `TextPageFlags::IGNORE_ACTUALTEXT` for search and selection
  would avoid the code entirely, at the price of searching what the glyphs
  say instead of their ActualText.

## Tests and CI

- **CI runs no tests on macOS.** Linux runs the gate, Windows runs it for
  the crates that build there (`check-windows` in `.github/workflows/ci.yml`),
  but macOS gets `nix build` only, so platform-specific code (socket path
  limits, `SUN_PATH` 104, shm, the pty) is tested on macOS only by hand
  (`doc/terminals/macos.md`).
- **`Term::settle` can stop early under load.** It returns after `quiet`
  passes with no output, which says nothing came in that time, not that the
  program is done. Tests should wait for what they expect (`wait_for`,
  `wait_text`) and use `settle` only to let trailing frames pass.
