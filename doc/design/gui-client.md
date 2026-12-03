# GUI client: design

The GUI client (`temzdf-gui`), step 4 of the session server's plan
(`doc/design/session-server.md`): a native window that attaches to a
session as the TTY client does. Toolkit research is in
`doc/survey/gui-stack.md`; this document narrows it to the client the code
needed, the gaps in the protocol it had to close, what was decided with the
user (every **(decide)** item as recommended, 2026-10-27; see "Decisions")
and how it was built. What is left (platforms and features) is in
`todo.md`; checks on macOS are in `doc/terminals/macos.md`.

## As built (2026-10-28)

`temzdf-gui [-s NAME] [--clean] [FILE]` (`crates/temzdf-gui`) attaches to session
NAME (started with FILE if it does not exist), a new session for FILE, the
only session, or a new shell; new sessions without a NAME are named as
`temzdf [FILE]` names them (alfa, bravo, ...). It starts servers with the
`temzdf` next to it (else on `PATH`). With `--clean` a session it starts runs no
configuration script, as `temzdf --clean`. Closing the window detaches, and so does another program destroying it
(`xdotool windowclose`). `--render-frame PNG
[--size WxH] [--scale S]` draws the session offscreen instead.

- **Protocol and server** (G0): `MouseEventKind::ScrollBy` (amounts in
  hundredths of a pixel or a notch, with the source: wheel, fingers,
  inertia; PDF pages follow fingers exactly, terminals add rows up),
  `ClientMsg::Text` (committed input-method text: typed in pass-through
  modes, keys elsewhere), `ClientMsg::Focus`, the `paste` command with
  `Effect::Paste`, and `ServerMsg::Appearance` (options `foreground`,
  `background`, `palette`, `guifont`, `guifontwide`; terminal panes answer
  OSC 4/10/11 from them). Discovery and spawning moved to
  `crates/temzdf-client` (and `temzdf-protocol`'s `discovery`).
- **Drawing** (G1): `drawlist.rs` turns a frame into ordered draws (kitty's
  z bands, cell backgrounds, glyphs, decorations, cursor, preedit), pure and
  tested under Miri; `render.rs` executes it with wgpu (textured quads,
  glyphon in "web" colour mode on non-sRGB targets, so blending matches the
  mock terminal) into the window or offscreen. Cells come from the font:
  the advance of `0`, ascent + descent + line gap, rounded up.
- **Fonts**: `o.guifont` and `o.guifontwide` are lists of `{ font, size? }`
  (`fonts.rs`). As WezTerm: the configured fonts, then the built-in
  JetBrains Mono, Noto Color Emoji and Symbols Nerd Font Mono, then
  cosmic-text's lists for the script and locale and every installed font.
  The first installed font sets the cell, so a missing one does not break
  the grid; each glyph takes the first font of the list that has all its
  characters, at that font's size. A glyph is drawn within its cells,
  but a character one cell wide may spill into the next cell
  (`o.guiglyphoverflow`; by default when that cell is blank, as in
  WezTerm): Nerd Font icons are often nearly two cells wide with an
  advance of one. The bundled fonts are the upstream files listed with their URLs and sha256 in `crates/temzdf-gui/fonts.toml`
  (not nixpkgs' builds from source, which differ byte for byte), embedded
  by `build.rs` (about 14 MB, most of it the emoji font): Nix fetches them
  (`bundleFonts` in `flake.nix`, passed in `TEMZDF_BUNDLED_FONTS`); without
  Nix `cargo xtask fetch-fonts` puts them in `target/fonts/`; a build with
  neither has none and uses the system's. `cargo xtask update-fonts` moves
  the list to newer releases. `temzdf ls-fonts`
  (`temzdf-gui ls-fonts` behind it) shows what the lists resolve to.
  Sizes are points: logical pixels on macOS, 96 dpi elsewhere, as in
  Ghostty.
- **Input** (G2): keys as the kitty protocol reports them (`input.rs`,
  `translate`, tested), pointer events in pixels, wheel and trackpad as
  `ScrollBy`, trackpad pinches as `Pinch` (winit 0.31 reports them on
  macOS and Wayland only: X11 and Windows send none; no headless
  compositor or virtual pointer here can make one, so they are tested
  from the event on), focus, IME (preedit drawn at the cursor, the candidate window
  placed there with `request_ime_update`, commits as `Text`), the clipboard
  through arboard (primary selection on Linux), links and inverse search
  through `temzdf-client`. `<C-S-v>` and `<D-v>` paste in terminal panes.
  Keys held as the window gains the focus (winit reports them as synthetic
  presses on X11 and Windows) were pressed for another window: they, their
  repeats and their release are dropped (`Input::keyboard`;
  `tests/e2e/gui-focus.ts`: Ctrl+D ending a shell in another window).
- **Scale on X11**: winit takes it from `WINIT_X11_SCALE_FACTOR`, else the
  DPI in XSETTINGS (`Xft/DPI`) or the X resources (`Xft.dpi`), else the
  monitor's pixels per millimetre (17/12 on the user's 3840-pixel, 698 mm
  monitor with Xfce's custom DPI off). GTK, Qt and GLFW use 1 without a DPI
  setting, so the window and its text came out larger than Ghostty's;
  without one `temzdf-gui` sets `WINIT_X11_SCALE_FACTOR=1` before winit
  starts (`x11scale.rs`). Set the variable to override it. Xvfb reports
  monitors as 0 mm (winit then uses 1), and resets its properties when the
  last client leaves unless started with `-noreset`.
- **Packaging**: `nix build` builds both binaries; the libraries winit and
  wgpu load (`guiLibs` in `flake.nix`) go into `temzdf-gui`'s RUNPATH, so
  the binary works alone outside the dev shell (on Nix: it needs glibc 2.44
  from the same nixpkgs). It cannot be a static binary: it must dlopen the
  system's Vulkan driver.

Where it departs from the design below:

- No input area in `Frame`: PDF prompts already put `Frame.cursor` at their
  caret, so the GUI places the input method at the cursor cell.
- winit's X11 backend loads libXfixes, libXrender, libXext, libXinerama,
  libxcb and libXss besides the libraries listed first; the dev shell and
  the package carry them.
- With fcitx5 over XIM, Mozc draws the composing text in its own window at
  the cursor (winit's X11 input style); the GUI's own preedit drawing shows
  where the input method sends preedit (Wayland's text-input, macOS).
- Default colours (no `foreground` / `background` set): foreground
  `#d8d8d8`, background `#1e1e1e`, xterm's palette.

Tests: `crates/temzdf-gui/tests/gpu.rs` (offscreen on lavapipe: layers
against the CPU reference, text in its cells), unit tests of the draw list,
palette, fonts and key translation, `scripts/e2e.sh -t gui` with
`tests/e2e/gui.ts` (judged against `--render-frame`) and
`tests/e2e/gui-ime.ts` (`-I`: fcitx5 with Mozc, committed Japanese and
a paste reach a shell).

On Wayland (headless sway, `scripts/e2e.sh -d wayland`) the same scenarios
pass, Japanese input included: fcitx5 attaches through input-method-v2,
the GUI gets preedit and commits through text-input-v3 (winit), and
fcitx5's candidate window opens below the cursor (2026-10-29).

On Windows `temzdf-gui` is a GUI program (`windows_subsystem`): no
console window of its own, and, as is the custom there, no output to the
console it was started from. Shells do not wait for a GUI program, so
output attached to that console (`AttachConsole`, tried first) came
after the next prompt, and PowerShell's line editor drew over it.
Output that is redirected or piped is written there (`ls-fonts`,
`--render-frame`'s errors; `scripts/e2e.sh` and SSH runs). Without a
standard error, errors and clap's help show in a message box; other
output is dropped. The terminal's program is `temzdf`, as `wezterm` is
for `wezterm-gui`: `temzdf ls-fonts` pipes `temzdf-gui ls-fonts` and
prints it. `scripts/e2e.sh -d windows` runs `gui.ts` in the
Windows VM (2026-11-23, "Windows in a VM" in `doc/dev/testing.md`).
Underlines take the text colour (the scene's cells carry no SGR 58 colour,
in the terminal frontend too); curly, dotted and dashed ones are drawn as
fills in `drawlist.rs`, their pattern following the window's x so
neighbouring cells join up.

## What the GUI client is

A second frontend of the session protocol (`crates/temzdf-protocol`), next
to the TTY client. The server stays as it is: it composes one scene per
frame (`temzdf_scene::Frame`: image layers, text grids, cursor, pointer,
title) and sends image changes, frames and effects; the client draws and
sends input back. Local only (a Unix socket, large images in shared
memory).

What the TTY client does and what the GUI does instead:

| Concern | TTY client (`temzdf-tty`, `crates/temzdf/src/client.rs`) | GUI client |
|---|---|---|
| Surface | the terminal; probed capabilities; cell size from the terminal | a window; cell size from the font and the scale factor |
| `Hello { geometry, hints }` | cells and cell pixels of the terminal; hints from backend and medium | cells and cell pixels of the window's grid; `exact_scaling` and `fast_uploads` both true |
| Image store | mirrored into termpix's compositor | mirrored into GPU textures |
| Layers | kitty placements or composited strips | textured quads: z order, clipped to their rectangle, scaled |
| Text grids | escape sequences and characters (only what changed) | glyphs from a font atlas, cell backgrounds, decorations |
| Cursor, title, pointer | escape sequences | drawn cursor (shape), window title, cursor icon |
| Effects | OSC 52 copy, `xdg-open`/`open`, `sh -c` | the native clipboard, the same commands |
| Input | parsed escape sequences into `KeyEvent`/`MouseEvent` | window events translated into the same types |
| Pacing | `FrameAck` after the terminal took the bytes | `FrameAck` after presenting |

The GUI reuses: the protocol, session discovery and server spawning,
`temzdf-scene` and `termpix-core`'s event types. It needs no `termpix`.
Discovery and spawning (`name_for`, `first_pane`, `spawn_server`,
`resolve`) moved from the binary crate into `crates/temzdf-client` for it,
and so did the connection (`Connection`: the reader thread, `Hello`;
`request`) both clients and `render-session` open (the attach loop itself
is TTY-specific).

Tab pages came while this was planned: the current tab is the session's,
the same for every client, and the session composes the tab line (a text
grid on the top row, clicks handled by the session). The GUI draws it like
any text and needs no tabs of its own.

## Gaps in the protocol and server (2026-10-26)

Found by reading the code against what a window delivers; each needed a
change on the server side, testable without a GUI. How each was closed is
in "As built" above.

1. **Precise scrolling.** `MouseEventKind::Scroll(direction)` carries no
   amount: a wheel step is one event and PDF panes animate it
   (`KineticScroll`). Trackpads deliver pixel deltas with phases, and macOS
   adds its own momentum. Needed: a scroll event with `dx`, `dy`, a unit
   (pixels or lines) and a phase; PDF panes then follow pixel deltas
   directly (no easing of their own when the OS supplies momentum), terminal
   panes turn them into rows (accumulating fractions). This is what makes
   "GUI-grade" scrolling real; the TTY path keeps the discrete steps.
2. **Text input (IME).** Committed text (Japanese input, dead keys, the
   macOS character palette) is not a key; sending it as `Paste` would
   bracket it in terminals. Needed: `ClientMsg::Text(String)`, typed into
   the focused pane (terminals: written as typed; a PDF prompt: inserted).
   **(decide)** whether text goes through the key mappings: recommended no
   in pass-through modes (`terminal`), and in other modes each character as
   a key (as Vim treats IME input in Normal mode), so `normal`-mode
   mappings stay reachable with an IME on.
3. **Where the text cursor is.** The IME needs the caret position to place
   its candidate window, and the client draws the preedit there. For
   terminal panes `Frame.cursor` (cells) suffices. Prompts drawn as pixels
   by PDF panes (search) have no cell cursor. Needed: an optional input area
   (pixel rectangle) in `Frame`, set by whatever has the text focus.
4. **Colours.** `Color::Default` and `Color::Indexed` are left to the outer
   terminal's theme today. A window must resolve them itself: a palette
   (16 + 216 + 24 grey, or all 256), default foreground and background,
   cursor and selection colours. **(decide)** where the theme lives:
   recommended as session options (`o.palette`, `o.foreground`,
   `o.background`) sent to clients with frames (the TTY client ignores
   them), so programs in terminal panes can be answered consistently when
   they query colours (OSC 4/10/11, which libghostty can answer once it
   is given the palette).
5. **Fonts.** The client decides the cell size, so fonts are client-side.
   **(decide)** where they are configured: recommended Neovim's model, a
   session option (`o.guifont = "JetBrains Mono:h13"`, plus
   `o.guifontwide` for CJK) read by GUI clients, so one configuration
   serves every GUI client; the alternative is a GUI-only file
   (`client.ts`, see decision 22 in `doc/design/scripting.md`).
6. **Pasting.** In a terminal the outer terminal pastes (Ctrl-Shift-V,
   Cmd-V) and the client sees bracketed paste. A GUI must pick the key and
   read the clipboard itself. The server cannot read a client's clipboard.
   Recommended: the key is a mapping like any other (`keymap.add("terminal",
   "<D-v>", () => action.paste())`, `<C-S-v>` on Linux), and `paste` is an effect
   the client answers with `ClientMsg::Clipboard` carrying the effect's
   ticket (the primary selection too, on X11 and Wayland, for middle
   click). The session holds the input after it until the answer (or 10 s,
   or `<C-c>`): `<C-S-v><CR>` fed at once would otherwise send the Return
   before the text.
7. **Focus.** The TTY client parses focus reports (`termpix::input::Event::
   Focus`) but does not forward them; terminal panes report focus only on
   pane changes. Needed: `ClientMsg::Focus(bool)` for both clients (programs
   like Vim refresh on focus-in).
8. **Images in shared memory.** Large images come in shared memory, mapped
   and uploaded to textures without a copy (`doc/design/session-server.md`,
   "Pixels"; `TEMZDF_PIXELS=socket` sends them inside the messages). Measured
   before and after in `doc/dev/performance.md`, "Session socket".
9. **One geometry for all clients.** Frames are rendered for the latest
   client's geometry, cell size included (decided: tmux's `latest`). A GUI
   at 2x and a terminal over SSH alternate; each switch re-renders tiles at
   the new density. Per-client rendering stays out of the first version.
10. **Pixel chrome.** A PDF pane's status bar, outline, prompts and link
    previews are pixels drawn by `termpix-ui` at the cell size the client
    reports, so they are sharp at any scale but use termpix-ui's font, not
    the GUI's. The session's own chrome is already text grids (float
    titles, floating messages, the tab line), so the GUI needs its text
    renderer from the start. Moving the PDF chrome to text grids fixes the
    rest for both clients (the status bar moved, 2026-10-31: the pane
    status lines; the rest is in `todo.md`); not a blocker.

## Facts checked for this plan (2026-10-26, rechecked 2026-10-27)

Rechecked on crates.io on 2026-10-27: winit 0.31.0-beta.4 is still the
newest (0.30.13 the stable one), wgpu is 30.0.1, glyphon 0.12.0 depends on
wgpu ^30 and cosmic-text ^0.19, arboard is 3.7.0.


Collected by a research agent; **[V]** verified from the source named, **[I]**
inferred.

- **winit**: stable 0.30.13 (2026-03); 0.31 is not released, betas up to
  0.31.0-beta.4 (2026-10-24), split into backend crates (`winit-wayland`)
  [V, crates.io API, the v0.31.0-beta.4 `Cargo.toml`]. In 0.31:
  - `Ime` has `Preedit(text, cursor in UTF-8 bytes)`, `Commit`,
    `DeleteSurrounding`. `request_ime_update` applies IME changes at once.
    Betas 3 and 4 fix macOS IME locking, preedit with emoji, and Wayland
    text input dropped on seat changes. Since beta.4 no empty `Preedit`
    comes before `Commit` [V, winit releases, docs.rs].
  - `MouseWheel` carries a `ScrollSource` that tells finger scrolling from
    system momentum (macOS, Wayland) since beta.4; `PixelDelta` and
    `LineDelta` as before [V]. That is the phase information gap 1 needs.
  - `ModifiersKey` tells which modifier key is pressed (left/right) [V].
  - sctk-adwaita client-side decorations stay a default feature [V];
    fractional-scale-v1 and cursor-shape-v1 are presumably still supported
    as in 0.30 [I].
- **Prior art**:
  - Neovide re-enabled IME preedit in 2026-02 by sending preedit and
    commit to Neovim (a Lua API plus a plugin), so the server draws it in
    its grid [V, neovide PR #3221].
  - WezTerm draws the preedit itself by default
    (`ime_preedit_rendering = "Builtin"`), or lets the OS do it [V].
  - Alacritty draws the preedit over the cells, accounting for wide
    characters [V]. Candidate windows go astray when the IME cursor area is
    not the real caret (a report with zellij inside Alacritty) [V]. So the
    input area (gap 3) must always be the focused caret's rectangle.
- **Clipboard**: `arboard` 3.7.0 (2026-10-15); Wayland through the
  `wayland-data-control` feature (`wl-clipboard-rs`), X11 otherwise [V].
  The primary selection is available through `GetExtLinux`/`SetExtLinux` [I].
- **softbuffer** 0.4.8 (2025-12) [V]: CPU presentation on Wayland, X11 and
  macOS in physical pixels [I]. It remains a fallback option.
- **Headless wgpu**:
  - wgpu's own CI runs on Mesa's lavapipe, which shows up as a CPU adapter
    [V, wgpu's CI workflow and https://github.com/gfx-rs/wgpu/blob/trunk/docs/testing.md].
  - On NixOS: `mesa` and `vulkan-loader`, with `VK_DRIVER_FILES` pointing
    at lavapipe's ICD file [I].
  - Output is stable for a pinned Mesa (the flake pins it) and differs from
    real GPUs in anti-aliasing [I].

## Decisions (the user, 2026-10-27: every recommendation)

- Text input (gap 2) goes through the key mappings as keys, one per
  character, except in pass-through modes (`terminal`), where it is typed.
- The theme (gap 4) is session options (`o.palette`, `o.foreground`,
  `o.background`) sent to clients with frames; libghostty answers colour
  queries from them.
- Fonts (gap 5) are session options (`o.guifont`, `o.guifontwide`, lists
  of `{ font, size? }`), read by GUI clients.
- Pasting (gap 6) is a mapping to a `paste` command; the client answers the
  `paste` effect with `ClientMsg::Paste` (the primary selection too).
- winit 0.31 beta, pinned exactly, updated as betas come.
- A separate crate and binary, `temzdf-gui`, spawning sessions with
  `temzdf` (next to itself, else on `PATH`).
- wgpu from the start, the scene first turned into a plain draw list.
- No standalone mode: the GUI always attaches to a session (starting one as
  `attach -c` does).
- One window per session; the session's tab pages show through its tab
  line. Several windows per session or a session switcher: later.
- macOS: Option as Alt by default, a setting for composing characters
  (kitty's `macos_option_as_alt`); Cmd is `<D-...>`.
- Closing the window detaches; a configurable action ends the session.
- Decorations: server-side where the compositor offers them, client-side
  otherwise; no custom title bar at first.

Also decided (the user, 2026-10-27):

- First target: the user's Xfce (X11, xfwm4). Wayland and macOS follow;
  e2e tests run xfwm4 on Xvfb first.
- Default font "UDEV Gothic NF" at 14 (points), since changed to the
  built-in JetBrains Mono with WezTerm's fallbacks (2026-10-27); no colours given, so the
  theme defaults are ours (the default foreground and background of the
  session's chrome, xterm's 256-colour palette).
- The dev shell already has the tools (`flake.nix`: Vulkan loader,
  lavapipe as `TEMZDF_LAVAPIPE_ICD`, the font as `TEMZDF_TEST_FONTS`,
  xfwm4, sway, grim, wtype, fcitx5 with Mozc; keys and the pointer on
  sway were later driven by `crates/wlinput` instead of wtype).

The items below were the questions and their recommendations.

## The questions and the reasons for the decisions

- **winit version.** **(decide)** 0.30.13 (stable) or 0.31 beta (pinned
  exactly). 0.31 has the IME fixes and the scroll source this client wants,
  and the GUI will not ship before it settles. Recommended: 0.31 beta,
  pinned, updated as betas come.

Besides the (decide) items above:

- **Binary.** **(decide)** `temzdf gui [-s NAME] [FILE]` in the same binary,
  or a separate `temzdf-gui`. The same binary is simpler for users (one
  install, the server spawned by the same executable); a separate one keeps
  wgpu and winit out of the terminal binary (build time, size, and SSH hosts
  that need no GUI). Recommended: a separate crate and binary, `temzdf-gui`,
  that spawns sessions with `temzdf` (found next to itself or on `PATH`).
- **Renderer.** **(decide)** wgpu from the start, or a CPU renderer first
  (softbuffer + `vello_cpu`/`parley`, both already dependencies of
  `termpix-ui`) with wgpu later. Recommended: wgpu, with the scene turned
  into a plain draw list first (testable without a GPU, see Testing), since
  a full-window CPU blit at 4K every frame costs too much for smooth
  scrolling.
- **Standalone mode.** The TTY binary can run without a server
  (`temzdf standalone pdf FILE`). Recommended: the GUI always attaches to a session
  (starting one, as `attach -c` does); closing the window detaches, a
  configurable action ends the session.
- **Window per session.** One window shows one session (as a terminal does),
  with the session's tab pages in its tab line. Several windows per session
  or a session switcher are later.
- **macOS modifiers.** `<D-...>` (Cmd) already exists in the notation.
  **(decide)** Option as Alt (`<M-...>`) or as a character composer:
  recommended a setting, default "Alt" (what terminal users expect), as
  kitty's `macos_option_as_alt`.
- **Quitting and closing.** **(decide)** what closing the window does:
  recommended detach (the session survives, as a terminal window closing
  under tmux).
- **Decorations.** Server-side where the compositor offers them
  (xdg-decoration: wlroots, KWin, xfwl4), client-side otherwise (GNOME);
  no custom title bar in the first version.

## Problems and risks

- **IME on Wayland** depends on text-input-v3 support in the compositor and
  the IME (fcitx5, ibus); xfwl4 advertises it, sway since 1.9 has it with
  input-method-v2. Preedit drawing, cursor area updates and commit timing
  are where GUI terminals have had bugs; the user types Japanese, so this
  must be tested early on each platform. Checked on headless sway 1.12
  with fcitx5 5.1.23 and Mozc (`tests/e2e/gui-ime.ts -d wayland`):
  preedit at the cursor, the candidate window below it, the commit and a
  paste reach the shell.
- **Fonts**: CJK fallback, wide cells (a CJK glyph spans two cells, the
  scene already marks width), emoji colour glyphs, bold and italic faces,
  and keeping glyphs exactly on the cell grid (no subpixel drift between
  rows). Ligatures are out of scope.
- **Text and image ordering**: layers have z, text grids are drawn above
  all layers today (the TTY can do nothing else). The GUI must honour the
  same rule: tiles (z below the cell background) under text, images from
  programs with kitty's z (text above negative z, below positive z), and
  floating messages on top.
- **Resizing**: the window changes size in pixels continuously; the grid
  changes in whole cells. The remainder is padding (centred or at the
  right/bottom). Live-resize on macOS blocks the event loop.
- **Fractional scales** (1.25, 1.5): cell sizes round to whole physical
  pixels; layers are already in pixels, so nothing else changes.
- **Large textures**: PDF tiles are 512 px squares at most today, well under
  GPU limits; an image beyond the GPU's `max_texture_dimension_2d` (a
  program may show a 10000 px one) is scaled down to fit when uploaded
  (`Renderer::upload_pending` in `crates/temzdf-gui/src/render.rs`).
  Upload cost per frame needs a budget (staging belt).
- **Uploads when drawn**: images that come are kept, the last of each key
  (their pixels shared, not copied), and uploaded just before the next
  draw; textures dropped meanwhile get an empty submit. wgpu frees an
  upload's staging memory and dropped textures only at a submit, and a
  hidden window (`Occluded`, which it acknowledges frames at once for)
  draws nothing: uploading every frame of a web page that came kept them
  all, about a gigabyte in seconds on macOS (2026-12-03; 300 frames of
  4 MB: 1.2 GB before, 8 MB after, on lavapipe).
- **Testing on GPUs we do not have**: CI has no GPU; pixel tests need a
  software adapter (Mesa lavapipe/llvmpipe), and its output differs from a
  real GPU in anti-aliasing, so comparisons need tolerance or must avoid
  filtering.
- **The dev shell** has the GUI's test tools since 2026-10-27 (the Vulkan
  loader and lavapipe, xfwm4, headless sway, `grim`, `fcitx5` with Mozc;
  keys and the pointer on sway through `crates/wlinput`); the `ci` shell has none of them, so GPU and window tests skip
  there.
- **Miri**: the draw list and input translation are plain Rust and run
  under `scripts/miri.sh`; tests that open a window or a GPU device get
  `#[cfg_attr(miri, ignore = "...")]`.
- **NixOS**: wgpu needs the Vulkan loader and drivers at runtime
  (`vulkan-loader` and `/run/opengl-driver/lib`, as `doc/survey/gpu.md`
  notes). Solved without a wrapper: the libraries go into the binary's
  RUNPATH ("Packaging" above).
- **Licences**: MuPDF's AGPL covers the server; the GUI client links no
  MuPDF, so it could be licensed separately if ever wanted.

## Testing approach

As for the rest of temzdf, everything but the "feel" should be checked
without a human:

- **Draw list**: the scene (frame + images) becomes a list of draw
  operations (quads with texture, source, destination, z; glyph runs with
  cell positions and colours; cursor) in a pure function. Unit-tested with
  the existing scene fixtures; the GPU stage only executes the list.
- **Offscreen GPU rendering**: render a frame into a texture and read it
  back (wgpu with a software adapter in CI), compare with a CPU reference
  for the image layers (`termpix::mock::MockTerminal` already composes
  layers) and with stored expectations for text (tolerances for
  anti-aliasing). `--render-frame` gets a GUI twin.
- **Input translation**: winit's event types cannot be built in tests, so
  translation goes through our own intermediate struct (key, text,
  modifiers, location), unit-tested for the kitty-equivalent output
  (`<S-a>`, `<C-i>`, Option/Cmd, keypad, dead keys).
- **End to end**: under Xvfb on Linux (X11) and headless sway (Wayland,
  `WLR_BACKENDS=headless`, screenshots with `grim`, keys and the pointer
  with `crates/wlinput`), the
  GUI driven like `scripts/e2e.sh` drives terminals; on macOS through
  `scripts/macos-gui.sh` (virtual display). IME needs fcitx5 or ibus in the
  test session; at least one scripted Japanese commit per platform.
