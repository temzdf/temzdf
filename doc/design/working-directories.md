# Working directories and the previous pane

Vim's `:cd`, `:tcd` and `:lcd`, and what they stand on: the previous
pane, the pane a new pane came from, and the places scripts may need
(where the session started, the home directory, the standard
directories). Decided with the user on 2026-11-28, after looking at Vim,
Neovim, Emacs, tmux, kitty, i3, browsers and VS Code; **(user)** marks the
user's decisions.

## The previous pane

- The session records facts only; what counts as the previous pane is
  the scripts' business **(user)**, as Emacs does it: each window has a
  use time (`use_time`, a counter bumped when it is selected), and
  `get-mru-window` picks by it with its own rules. tmux keeps one
  "last pane" per window and kitty a short history of focused windows,
  both inside the program: a rule there (skip popups, skip prompts) could
  not be changed by a configuration.
- The fact is `panes()`'s `useTime` **(user)**: when the pane last got the
  focus, one count for the whole session raised on every focus change
  (wherever `PaneFocused` is heard, entering a tab page included;
  `Session::used` in `crates/temzdf-server/src/session.rs`), undefined
  for a pane never focused. A count, not a clock: two changes in the same
  millisecond still come in order.
- `temzdf/panes` (`crates/temzdf-script/runtime/panes.ts`) decides
  **(user)**: `prevPane(tab?)` is the pane of that tab page (the current
  one by default) with the largest `useTime`, leaving out the focused
  pane, prompts, panes whose variable `skipFocusBack` is `true` and panes
  never focused. A closed pane is simply gone from the list, so the pane
  focused before it takes its turn (MRU, as Emacs and kitty). The panes
  of a tab page are `tabs()`'s (its tiled panes and its own floats; a
  float on every tab page is no tab page's).
- `contextPane()` is the pane the user works in: the focused pane, or
  while a prompt is focused the pane it was opened from (`promptOrigin()`),
  as Vim's `prevwin_curwin()` takes the window the command-line window
  came from. `action.*` act on the focused pane when given no pane; code
  run from a prompt (completing a file name) passes `contextPane()`
  itself, rather than every default guessing whether a prompt means its
  origin.
- Not made **(user)**: a `<C-w>p` key, options for the rule
  (`paneConfig`), and choosing the pane focused after the focused pane
  closes by it (the layout's neighbour, as now).

## The pane a new pane came from

- `PaneOpened(pane, kind, from)` **(user)**: for a split, the pane split
  (`split`'s `pane` when given, else the focused pane); for anything else
  (a float, a new tab page, `newPane`, a PDF's pane once its file opened)
  the pane focused when the pane was asked for, undefined when there was
  none (the first pane). A pane waiting for its document keeps the pane
  focused when it began to wait (`Waiting::from` in
  `crates/temzdf-server/src/session/pdf.rs`); one that closed meanwhile
  gives undefined. The argument comes last, so hooks written for two
  arguments go on working.
- It is what a working directory set for a pane (`:lcd`) is copied from,
  as Vim's new window takes its window's local directory.

## Where the session started, and the standard directories

- `startDir` (the `temzdf` module) is the directory the session was
  started in: the session server's working directory, which the server
  never changes **(user)** (`doc/design/scripting.md`, decision 32).
  It is what a relative path is taken from while no working directory is
  set, as the server itself took them before.
- `stdpath(kind)` **(user)**, as Neovim's: `config`, `state`, `log`,
  `cache`, `data` and `home`, where they are (nothing is made), undefined
  when the environment does not say. `config` is the default place, not
  `--config`'s file; the sockets' directory is not given **(user)**. On
  Windows `cache` and `data` go beside `state`, under
  `%LOCALAPPDATA%\temzdf\` **(user)**.
- How they reach scripts **(user)**: no action asks for them. The server
  sends them with `ToHost::Load` when it starts the host (`HostEnv`, found
  once and sent unchanged by a reload), `crates/temzdf-script/src/host.rs`
  hands them to the prelude when it loads the configuration, and the
  prelude gives them to the `temzdf` module. A host on the server's thread
  of its own has no environment to read (WASI gives it none), and an
  action would be a round trip for values that never change.
