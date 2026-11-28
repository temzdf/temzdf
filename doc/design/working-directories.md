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

## Working directories

- Three scopes **(user)**: the workspace (`:cd`), a tab page (`:tcd`) and
  a pane (`:lcd`). Vim's `:lcd` is a window's, and a pane is temzdf's
  window, so `:lcd` is the pane's, not a buffer's (a buffer-local `:bcd`,
  as proposed for Neovim, would give a buffer shown in two panes one
  directory for both, and a terminal's buffer has its shell's anyway).
- Each is a variable of its owner, `temzdf-internal-pwd`
  (`getVar("workspace" | "tab" | "pane", ...)`), which the session knows
  nothing of **(user)**; the server's own working directory never changes
  (`doc/design/scripting.md`, decision 32). Vim changes its process's
  directory on every `:lcd` and window switch (`chdir()`), and every
  window, autocommand and plugin then sees the directory of whatever
  window is current at that moment: one server serves every client and
  pane, so the directory is looked up, never made current.
- `temzdf/pwd` (`crates/temzdf-script/runtime/pwd.ts`) **(user)**:
  `set(dir, { scope, id? })` checks that `dir` is absolute and a directory
  that is there (`temzdf/fs`'s `stat`, symbolic links followed) and keeps
  it with `.` and `..` taken out and no separator at its end, links not
  resolved; it writes its own scope only. `get` with `"auto"` looks at the
  pane, its tab page, then the workspace, and falls back to `startDir`, so
  the workspace's and `"auto"` are never undefined. `unset` takes a tab
  page or a pane, never the workspace. `resolve(path, { pane? })` makes
  `~` and `~/...` the home directory, a relative path one in the directory
  in effect for `pane`, and tidies; it does not look whether the path is
  there. `id` means what `getVar`'s does (a tab page by number), and
  without `pane` the focused pane is meant, as `action.*` mean it
  (`contextPane()` above).
- `set` returns a Promise (the check reads the file system) and writes
  from a dispatched task of its own, as `temzdf/storage` does: after the
  `await` no call's context is left. The pane or tab page it means
  without an `id` is taken when it is called.
- Relative arguments of `:cd`, `:tcd` and `:lcd` are taken from the
  directory in effect (`"auto"`), and each forgets the scopes inside its
  own once it worked **(user)**: `:cd` the tab page's and the pane's,
  `:tcd` the pane's (Vim's and Neovim's `post_chdir`). Checked in Vim 9.2
  with the user: `:cd A`, `:lcd B`, `:tcd sub` gives `A/B/sub`; `:cd A`,
  `:tcd T`, `:lcd B`, `:cd sub` gives `A/T/B/sub`; `:cd A`, `:tcd T`,
  `:lcd sub` gives `A/T/sub` (`crates/temzdf-script/runtime/vim/cd.test.ts`
  has the three). No argument is the home directory. A failure changes
  nothing and shows `E344` with why; the commands run their `set` in
  `waitResolved`, so keys typed after them wait for it. So does the rest
  of the command line **(user)**: what follows `|` runs once the directory
  is set, as `:s///c` runs it once answered, so `:cd x | e y` reads `y` in
  `x`, as Vim does (`set` checks the directory asynchronously); after a
  failure it does not run, as in Vim.
- `:pwd` shows the directory in effect only **(user)**: no scope shown,
  no `:verbose`.
- File names of `:e`, `:sp`, `:vs`, `:new`, `:vnew`, `:tabnew`,
  `:tabedit`, `:w`, `:wq`, `:x`, `:exit` and `:preview` go through
  `resolve` **(user)**. Until a `:cd`, the result is what it was: the
  server took relative paths from its working directory, `startDir`.
- A pane split from a pane with its own directory gets it too **(user)**,
  as Vim's new windows take their window's `:lcd`: `pwd.enable()`
  (namespace `builtin-pwd`, enabled by `crates/temzdf-script/runtime/defaults.ts`)
  hooks `PaneOpened` and copies `from`'s variable. Hooks only read, so the
  copy is written at the next safe point (`schedule`), and not over a
  directory the new pane got meanwhile. `skipFocusBack` is not copied.

## Acting on another pane

- Scripts act on another pane by passing it to the action (`pane`, `id`
  arguments), not by switching to it for a while as Vim's `win_execute()`
  does **(user)**; there is no such switch now, and none is planned
  while switching would disturb what runs meanwhile: hooks, focus
  reports, modes and working directories all follow the focus (Vim's
  patch 9.1.2138 fixed one such case). Once every action takes its target
  and a temporary switch could break nothing, it may come. An action that
  takes no pane gets the argument when something needs it
  (`doc/design/scripting.md`, decision 33).

## Not made

In `todo.md` (under "Deferred"): `:cd -`, a `DirChanged` event,
`:verbose` and showing the scope, `resolve` in the other commands, the
finders and `temzdf action`, file name completion, new terminals starting
in the working directory, and from above `<C-w>p`, `paneConfig` and the
focus after closing.
