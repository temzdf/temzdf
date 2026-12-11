# Configuration

temzdf is configured with a JavaScript or TypeScript program, as Vim is with
a vimrc: `$XDG_CONFIG_HOME/temzdf/config.ts` or `config.js` (falling back to
`~/.config/temzdf/`; both at once is an error), or the file given with
`--config FILE`. It runs in the script host, isolated from the session (WebAssembly)
(`doc/design/script-host.md` has the execution model). The shipped defaults
(`crates/temzdf-script/runtime/defaults.ts`) run first; the configuration can
map over or remove anything in them. `--clean` runs only the defaults.

The defaults only enable shipped modules. Importing one does nothing by
itself; `enable()` defines its mappings (in a namespace of its own) and
hooks, `disable()` takes them away (`keymap.clear({ namespace })` and
removing the hooks), `enabled` says which:

| Module | Namespace | What |
|---|---|---|
| `temzdf/pane/pdf` | `builtin-pane-pdf` | PDF panes' keys, `/` to search |
| `temzdf/pane/terminal` | `builtin-pane-terminal` | terminal panes' keys, their visual mode (`<C-b>[`), no status line on terminal panes |
| `temzdf/pane/markdown` | `builtin-pane-markdown` | the Markdown viewer's keys: its graphics mode, links and the outline in its text mode |
| `temzdf/pane/webview` | `builtin-pane-webview` | web pages (a prototype): `:browser URL` and the mode `webview` |
| `temzdf/mode/normal` | `builtin-mode-normal` | the normal mode: panes, tab pages, floating panes, `<C-b>]` put, detach, kill |
| `temzdf/mode/input` | `builtin-mode-input` | prompts' `input` mode (readline's keys, `<CR>`, `<Esc>`) |
| `temzdf/buffers` | `builtin-buffers` | hooks: unsaved changes kept, files changed elsewhere read again (`buffers.options.reloadDiffTimeout`) |
| `temzdf/preview` | `builtin-preview` | `:preview FILE`: a PDF or Markdown file in its viewer, in the focused pane (as `:edit`) |
| `temzdf/pwd` | `builtin-pwd` | working directories: a pane's own (`:lcd`) goes to the panes split from it |
| `temzdf/history` | `builtin-history` | the prompts' line history: `<Up>`/`<Down>`, `<C-p>`/`<C-n>` in `:`, `<C-b>:` and the Vim mode's `/` and `?` |
| `temzdf/edit/vim` | `builtin-edit-vim` | text panes edit as Vim does (the default) |
| `temzdf/edit/notepad` | `builtin-edit-notepad` | text panes edit without modes, as Notepad does (not enabled by default) |

They are made with `temzdf/keyset`, which configurations can use too:
`keyset(namespace, (d) => { d.map(...); d.command(...); d.hook(...) })`
returns a `Keyset` defined only while enabled (its mappings and commands in
that namespace, its hooks removed on `disable()`). `vim.options` holds the
Vim mode's settings; the mode's state is not shown.

```ts
import vim from "temzdf/edit/vim";
import notepad from "temzdf/edit/notepad";
vim.disable();
notepad.enable(); // text panes without modes
```

A broken configuration (a syntax error, an exception, a top-level `await`)
is reported in a floating message and the log, and temzdf runs with what
was registered before the problem (at least the defaults). Loading has no
time limit: one that never ends holds the session (after 8 s a notice says
so) until `<C-c>` ends it, as such a problem.

```ts
import { action, defineMode, keymap, o, on } from "temzdf";

o.timeoutlen = 500;

// Page view: J scrolls down (3J: three times; counts are arguments).
keymap.add("pdf", "J", (ctx) => action.scrollDown(ctx.count), { desc: "scroll" });
// A window submode entered from the normal mode; the normal mode's keys
// work in it too.
defineMode("window", { transient: true, keepalive: "always" });
keymap.add("normal", "w", () => action.switchMode("window"));
keymap.add("window", "v", () => {
  action.split("right");
  action.exitMode();
});
// Mapped functions are synchronous (dispatch() for asynchronous work).
keymap.add("terminal", "<C-b>m", (ctx) => action.sendText(`make -j${ctx.count ?? 4}\n`));
// Only in floating terminal panes.
keymap.add("terminal", "<C-b>q", () => action.toggleFloating(), { when: (ctx) => ctx.floating });
keymap.remove("normal", "x", { namespace: "builtin-mode-normal" });
on("ModeChanged", (old, now) => console.log(`${old} -> ${now}`));
```

`temzdf print-types > temzdf.d.ts` writes the API's TypeScript declarations
(`temzdf` and the shipped modules, `temzdf/NAME`, as one file: the
repository's `crates/temzdf-script/ts-types/temzdf-all.d.ts`); point the
editor's TypeScript at it (`"files": ["./temzdf.d.ts"]` in tsconfig.json, as
`tests/e2e/configs/tsconfig.json` does). TypeScript is
type-stripped, so only erasable syntax works (no `enum`, no `namespace` with
values); errors report positions in the source as written. Imports: relative
paths and `"temzdf"`; no npm packages or Node APIs. `temzdf/internal` holds APIs
with no compatibility promised (`plugin()`: hooks on how modules resolve
and load, `doc/design/script-host.md`); this page does not describe them. Relative imports resolve
as TypeScript's do: `./util` finds `util.ts` or `util.js`, `./util.js` finds
`util.ts`, a directory its `index.ts` or `index.js`. `console.log` goes to the
log, as do promise rejections nothing handled (by the time the promise jobs
waiting to run have run: a handler added later in the same turn counts).
Scripts have no time limit, loading the configuration, timers, promise
jobs and dispatched tasks included: make what you start halt, since a script that never does keeps
the script host to itself (mappings and hooks wait). To stop one, press a
mapped key (the session then waits for the host and says so) and `<C-c>`,
which stops what runs at that moment; or restart the host with `temzdf
action reload-config`.

Paths: `temzdf/path` is JSR's [`@std/path`](https://jsr.io/@std/path)
(its functions and constants, with its documentation in the declarations)
in the style of the OS temzdf runs on (Windows': drive letters, `\` and
`/`); `temzdf/path/posix` and `temzdf/path/windows` are either style on any
OS. There is no `resolve`: the script host has no working directory of
its own, and what reaches one (`relative` between relative paths) throws a
`TypeError`; `temzdf/pwd`'s `resolve` (Working directories) takes a path
from the working directory `:cd` set.

```ts
import { basename, join } from "temzdf/path";
join("/home/me/doc", "..", "notes.md"); // "/home/me/notes.md"
basename("/home/me/doc/main.tex", ".tex"); // "main"
```

Files: `temzdf/fs` reads them asynchronously, as Deno's API and JSR's
`@std/fs` do: `readTextFile`, `readFile` (a `Uint8Array`), `stat`, `lstat`,
`readDir` (an async iterable of `{ name, isFile, isDirectory, isSymlink }`),
`realPath` and `exists(path, { isFile?, isDirectory? })`. Read-only;
absolute paths only (a relative one is a `TypeError`); regular files of at
most 64 MiB, directories of at most 100k entries. Failures are classes of
`errors` (`NotFound`, `PermissionDenied`, `IsADirectory`, `NotADirectory`,
`NotAFile`, `TooLarge`, `TooMany`, `Other`), whose messages are the same on
every OS. They are read on threads of their own, and settle once nothing
runs (after the promise jobs already queued).

```ts
import { dispatch } from "temzdf";
import { exists, readDir, readTextFile } from "temzdf/fs";
import { join } from "temzdf/path";
dispatch(async (ctx) => {
  const dir = "/home/me/doc";
  if (await exists(join(dir, "main.tex"), { isFile: true })) {
    const text = await readTextFile(join(dir, "main.tex"));
    ctx.action.message(`${text.length} characters`);
  }
  for await (const e of readDir(dir)) if (e.name.endsWith(".pdf")) console.log(e.name);
});
```

Commands: `temzdf/process` runs them and finds them, asynchronously.
`run(argv, { cwd?, env?, stdin?, timeout?, signal?, waitDelay?, killTree?
})` runs `argv[0]` with the rest as its arguments (no shell) to its end and
gives `{ code, signal, success, stdout, stderr, incomplete }`, the output as
`Uint8Array`s (`TextDecoder` makes text of them); a command that fails is a
result, not an error. `cwd` is absolute (default: the session server's
working directory), `env` is added to the server's environment, `stdin` (a
string or bytes) is written to it, `timeout` (milliseconds, the whole call:
its output waited for too) kills it, as aborting `signal` does. As Go's
`exec.Cmd`, `run` waits for its output to close, also after it ended: a
process it started that holds stdout or stderr is waited for. `waitDelay`
(milliseconds) bounds that wait, counted from its end or from its being
killed: then what was written until then is returned with `incomplete`
true (and the command killed if it still runs). Killing it kills its
descendants too, by default (`killTree: false`: only the command, while it
runs): its process group on Unix, its Job object on Windows, even after it
ended, until its output was waited for. What is waited for and what is
killed are decided apart: a process is waited for when it holds the
output, killed when it is still in the group or Job. One that left them
(`setsid`, `CREATE_BREAKAWAY_FROM_JOB`) holding the output keeps `run`
waiting, even past `timeout`, unless `waitDelay` is given. What a command
leaves running after it ended by itself (`foo &`) is never killed unless
someone asks it to stop. Failures are
classes of `errors` (`NotFound`, `PermissionDenied`, `TimedOut`, `TooLarge`:
more than 64 MiB of output, `Other`). `exepath(name)` is where a command is
(an absolute path, or `undefined`) as `run` finds it, `executable(name)`
whether there is one (Vim's `exepath()` and `executable()`): PATH's
directories in order, on Windows with PATHEXT's extensions. Each command
runs on a thread of its own; those still running when the configuration is
loaded again or the session ends are killed. Await them in a dispatched
task, or in `waitResolved`'s (below) for keys to wait for them.

```ts
import { dispatch } from "temzdf";
import { executable, run } from "temzdf/process";
dispatch(async (ctx) => {
  if (!(await executable("git"))) return;
  const r = await run(["git", "rev-parse", "--short", "HEAD"], { cwd: "/home/me/doc", timeout: 5000 });
  if (r.success) ctx.action.message(`at ${new TextDecoder().decode(r.stdout).trim()}`);
});
```

Waiting for one before the next key: `waitResolved(fn)` starts a task as
`dispatch` does, but holds the user's input (keys, the mouse, pastes, other
clients, `temzdf action`) until it is done, as a synchronous mapped function
does: what is typed meanwhile is handled after it (Vim's `:r !cmd`). Other
tasks, timers and hooks go on meanwhile, so the text may change under it: a
mark keeps the place. There is no time limit; after 8 s a notice says how to
stop it. `<C-c>` gives it up: the input held is dropped, `ctx.signal` is
aborted (`run` given it kills the command), and its further commands are
refused.

```ts
import { keymap, waitResolved } from "temzdf";
import { run } from "temzdf/process";
// Vim's :r !date: the output on the lines below the cursor's.
keymap.add("vim/normal", "<Space>d", () =>
  waitResolved(async (ctx) => {
    const a = ctx.action;
    const pane = a.focusedPane();
    if (pane === undefined) return;
    const line = a.text.cursor({ pane }).line;
    const end = { line, character: a.text.line(line, { pane }).length };
    // A mark (an empty decoration) follows edits made meanwhile; the
    // pane's own, it goes if the pane closes.
    const mark = a.buffer.addDecoration({ start: end, end }, { pane });
    const r = await run(["date"], { signal: ctx.signal });
    ctx.atomic(() => {
      const at = a.buffer.decoration(mark, { pane });
      const out = new TextDecoder().decode(r.stdout).replace(/\n$/, "");
      if (at && !at.deleted) a.text.insert(`\n${out}`, at.range.start, { pane });
      a.buffer.deleteDecoration(mark, { pane });
    });
  }),
);
```

Places: `startDir` is the directory the session was started in (the
session server's working directory, which never changes; relative paths
in Ex commands start from it until `:cd` says otherwise, `temzdf/pwd`),
and `stdpath(kind)` where temzdf's directories are, as Neovim's
`stdpath()` (nothing is made; undefined when the environment does not
say): `"config"` (`$XDG_CONFIG_HOME/temzdf`, else `~/.config/temzdf`; not
`--config`'s file), `"state"` (`$XDG_STATE_HOME/temzdf`, else
`~/.local/state/temzdf`), `"log"` (`$TEMZDF_LOG_DIR`, else the state
directory), `"cache"` (`$XDG_CACHE_HOME/temzdf`, else `~/.cache/temzdf`),
`"data"` (`$XDG_DATA_HOME/temzdf`, else `~/.local/share/temzdf`) and
`"home"` (the home directory). On Windows the state, cache and data
directories are `%LOCALAPPDATA%\temzdf\state`, `cache` and `data` unless
the XDG variable is set.
`platform` is what the session server was built for, as Rust's
`std::env::consts` says: `platform.os` (`"linux"`, `"macos"`,
`"windows"`, ...), `platform.arch` (`"x86_64"`, `"aarch64"`, ...) and
`platform.family` (`"unix"` or `"windows"`). It is the server's, not a
client's: where pages, programs and paths are.

```ts
import { platform, startDir, stdpath } from "temzdf";
import { join } from "temzdf/path";
const notes = join(stdpath("data") ?? startDir, "notes.md");
if (platform.os === "macos") {
  // ...
}
```

Storage: `temzdf/storage` keeps keys and values for scripts, in the
server's memory or on disk, shaped as browsers' extension `storage` API
("Storage" below).

A value the API may leave out (no count typed, no focused pane, an unset
option) is `undefined`, never `null`; `x == null` checks for either.

What the API is passed is checked when it is called: a wrong value throws a
`TypeError` naming the call and the argument. Option objects (`keymap.add`'s,
`defineMode`'s, `on`'s, `openPrompt`'s, `command.add`'s, ...) take only the
keys they have: a misspelled one (`{ nowiat: true }`) throws
(`keymap.add(x): options: Unrecognized key: "nowiat"`) instead of being
dropped.

## Storage

`temzdf/storage` is a key-value store for any module, shaped as browsers'
extension `storage` API (`doc/design/storage.md`). It has two areas:

- `storage.session`: the server's memory. It outlives configuration
  reloads and script host restarts and goes when the session ends.
- `storage.local`: a file per namespace,
  `$XDG_STATE_HOME/temzdf/storage/NAMESPACE.json` (else
  `~/.local/state/temzdf/storage/`; pretty JSON, readable by you
  alone). Every running session shares it: `get` reads the file, and a
  write changes only the keys it names, so sessions writing other keys
  keep each other's (for one key the last write wins). With `--clean` it
  is kept in memory as `storage.session` is.

`area.namespace(name)` gives a namespace's `StorageArea` (names: ASCII
letters, digits, `-`, `_`, `.`; any module may read any namespace).
Its methods return Promises:

- `get(keys?)`: one key, a list of keys, an object of keys and their
  defaults, or nothing for all; an object back, without the keys not
  there.
- `set(items)`: sets those keys, the others kept. Values are what JSON
  holds (strings, finite numbers, booleans, null, arrays, plain objects);
  anything else (`undefined`, a function, a `Date`, a `Map`) rejects it,
  as does a namespace growing beyond 10 MiB.
- `remove(keys)` (one key or a list), `clear()` (that namespace only).

A file that is not a JSON object is moved to `NAMESPACE.json.broken`
(`.broken.1`, ...) and the namespace starts empty; a message says so.

```ts
import { keymap } from "temzdf";
import storage from "temzdf/storage";
const counts = storage.local.namespace("my-counter");
keymap.add("vim/normal", "<Space>c", () => {
  // The Promise settles later: no need to wait for it here.
  void (async () => {
    const { n } = await counts.get({ n: 0 });
    await counts.set({ n: (n as number) + 1 });
  })();
});
```

## Modes and keys

Like Vim, temzdf is always in a mode; the window's status line (the bottom
row, `showstatusline`) names it at its left, with the session's name (and,
with several tab pages, the current one's number) at its right, as
Neovim's global status line and tmux's status line do. What it says is
built in for now. Built in:

| Mode | Unmapped keys | Counts | |
|---|---|---|---|
| `normal` | dropped | yes | operating mode: panes and the session |
| `terminal` | to the pane | no | terminal panes (pass-through, like Neovim's Terminal mode) |
| `pdf` | dropped | yes | PDF panes |
| `markdown` | dropped | yes | Markdown viewers in the graphics mode (see "The Markdown viewer") |
| `webview` | dropped | yes | web pages (see "Web pages (prototype)") |
| `edit` | typed text goes in | no | text panes, unless `o.basemode` says otherwise (the shipped Vim editor makes it `vim/normal`; see "Text panes") |
| `input` | typed characters go in | no | prompts (`openPrompt`: the search's line) |
| `visual` | dropped | yes | a terminal's output selected and copied by keys (see "The visual mode") |

Focusing a pane puts temzdf in that pane's mode. `switchMode` enters a
mode on the mode history (at most `modehistory` entries), `exitMode` returns
to the previous one, and below the history there is always `normal`. The
design is in doc/design/keymaps.md.

Mappings go from a key sequence to a synchronous function, which gets the
key's context (`ctx.count`: the count typed before the keys, or undefined;
`ctx.keys`: the keys that ran it).
`action.<command>(...)` runs a command now; commands that repeat take the
count as an argument (`(ctx) => action.scrollDown(ctx.count)`). Keys typed
while a mapped function runs wait for it, so a mode it switches to is in
place for the next key. Sequences
work as in Vim: a key that starts a longer mapping waits `timeoutlen`
milliseconds (unless the shorter mapping has `nowait`); in a pass-through
mode keys that time out go to the pane.

`keymap.add(mode, lhs, rhs, { nowait, desc, when, namespace, priority })`:

- **`when`**: a condition, `(ctx) => boolean`: the mapping exists only
  while it holds; otherwise the key is looked up as if it were not there
  (another mapping, else the mode's `fallback`). `ctx` is the context of
  the sequence's first key: `pane`, `paneKind` (`"terminal"`, `"pdf"`, `"edit"`, `"markdown"`: a
  Markdown viewer in either mode, `"webview"`),
  `floating`, `mode`, `keys` (typed before). Conditions run in the script
  host, synchronously, and may only read: options (`o.x`), mappings
  (`keymap.get`) and the commands that change nothing (`action.panes()`,
  `action.buffers()`, `action.tabs()`, `action.registers()`,
  `action.text.line()`, `action.text.cursor()`, `action.text.search()`,
  `action.getVar()`, `action.markdown.outline()`, ...; hooks may call the
  same, and `action.message()` besides); anything else throws. One
  that throws counts as false. Only keys some conditional mapping could
  take ask the host. Use conditions for what happens to you (a pane's
  kind, a state of the program), modes for what you enter on purpose.
- **Several mappings of a key** are tried by `priority` (higher first),
  then the last registered first, so the configuration's come before the
  shipped defaults; the first whose condition holds runs. A disabled
  longer mapping does not make a key wait.
- **`namespace`**: what `keymap.remove`, `keymap.clear` and
  `keymap.get` pick mappings by. Mappings are always added, in a
  namespace too: one namespace may map a key several times, with
  different conditions. The shipped modules have a namespace each (the
  table above): `keymap.remove(mode, lhs, { namespace: "builtin-pane-pdf" })`
  removes that namespace's mappings of the keys (all of them),
  `keymap.remove(mode, lhs)` every mapping of the keys.
- `keymap.clear({ mode, namespace })` removes every mapping of the mode and
  the namespace (as Vim's `:mapclear`); each one left out means all of
  them: `keymap.clear({ namespace: "builtin-pane-pdf" })` removes a shipped
  module's (its `disable()` also removes its hooks), `keymap.clear()` every
  mapping.
- `keymap.get({ mode, namespace, lhs })` lists the mappings of the mode,
  the namespace and the keys (each one left out means all of them) as
  `keymap.add` takes them (functions included): to copy some into another
  mode, or to show them. It is a snapshot.

`defineMode(name, { fallback, count, transient, keepalive, timeout })`
makes a mode (or changes one). Properties left out are the mode below's
(then `drop` and no counts). **`fallback`** says what keys no mapping
takes do: `"drop"`, `"passthrough"` (to the focused pane: typed into a
terminal, an input or a text pane), or a function `(ctx, key) => void`
given the key (`key.keys` in notation, `key.text` what it types or
undefined): reading one key (`f{char}`) is a transient mode with a fallback
function (a transient mode's own fallback function takes the keys it
does not map instead of leaving, whatever its `keepalive`), and leaving a
mode on a key it does not know is `fallback: () => action.exitMode()`. A **transient** mode (a submode, as
kana/vim-submode or Emacs' transient keymaps) sits over the mode it was
entered from:

- `keepalive: "mapped"` (the default): it stays while its own keys are
  typed; another key leaves it and is handled again below.
- `keepalive: "always"`: it stays; keys it does not map go to the modes
  below it.
- `keepalive: (ctx) => boolean`: it stays while the condition holds.
- `timeout`: it is left after that many milliseconds without keys.

A focus change leaves submodes, as it leaves the `normal` mode.

```ts
defineMode("resize", { transient: true, timeout: 1500 });
keymap.add("resize", "+", (ctx) => action.resizePane("taller", ctx.count ?? 1));
keymap.add("resize", "-", (ctx) => action.resizePane("shorter", ctx.count ?? 1));
keymap.add("normal", "s", () => action.switchMode("resize")); // <C-b>s++-
```

Key notation follows Neovim: `j`, `G`, `%`, `<C-h>`, `<M-x>`, `<D-k>`,
`<S-Tab>`, `<CR>`, `<Esc>`, `<Space>`, `<BS>`, `<Tab>`, `<lt>`, `<Bar>`,
`<Bslash>`, `<F1>`..`<F35>`, `<Up>`, `<PageDown>`, ... Keys the kitty keyboard
protocol tells apart can be mapped apart: `<S-a>` (Shift and a) and `A`
(Caps Lock), `<C-i>` and `<Tab>`, `<C-m>` and `<CR>`, `<C-[>` and `<Esc>`,
`<C-h>` and `<BS>`. A typed key matches its own form first and then the form
legacy terminals send, so mapping `A` or `<Tab>` covers both everywhere.
`<C-c>` cannot be mapped: it interrupts a running script function and
cancels pending keys and counts.

`feedkeys(keys, { remap })` feeds keys as if typed (after the running
mapping); an error in a script function, or `action.beep()` (failing
quietly, as Vim's beep), drops what was fed and not yet run (a macro
stops). `action.sendText(text)` writes straight to the terminal pane.
A command that fails throws; uncaught, its message shows as it is
(`write: ... changed on disk`), other errors as `script error: ...`.

`on(event, fn, { nested?, once?, signal? })` returns a function that
removes the hook; a `KeyTyped` hook holds every key until it ran, so hook
it only while needed. As `addEventListener`'s, `once` removes it after it
ran once, and aborting `signal` removes it (an aborted one adds none):
`on("ModeChanged", fn, { signal: ctx.signal })` in `waitResolved` hears
the mode only while the input waits for the task (`fn` is not called
after `<C-c>`). Hooks may only call what `when` above lists (and
`action.message()`), except where an event says its hooks may act; `schedule(fn)` runs `fn` at the safe
point (after the current invocation and its hooks, before the next key,
in the order scheduled), where it may change things. The events are
`Events` in `temzdf print-types`; besides those this document describes,
`PaneClosePre(pane)` (may cancel, as `BufferDeletePre`), `PaneClosed(pane)`,
`PaneFocused(pane)`, `DocumentReloaded(path)`, `BufferCreated(buffer, kind)`,
`BufferDeleted(buffer)` and `BufferHidden(buffer, kind)`.

`SynctexInverse(pane, { file, line, column })` hears an inverse search: a
Ctrl+click on a PDF page whose SyncTeX file says what source produced it
(`file` absolute, `line` 1-based, `column` 1-based when TeX recorded one,
rarely; else undefined). Its hooks may act themselves (open the source),
as `SessionReady`'s and `InvokePost`'s; without one, the pane shows the
location. An editor is started with `temzdf/process` (on the session
server's machine); doc/design/synctex.md has Vim's and Neovim's:

```ts
import { dispatch, on } from "temzdf";
import { run } from "temzdf/process";
on("SynctexInverse", (_pane, { file, line }) => {
  dispatch(async () => {
    await run(["nvim", "--server", "/tmp/nvim.sock", "--remote-send", `:e ${file}<CR>${line}G`]);
  });
});
```

`CtrlWheel(pane, delta, x, y)` hears a wheel turned with Ctrl held over
a web page, which the page does not get: `delta` in wheel notches,
positive for the wheel turned up (in), a trackpad's pixels as fractions
(100 pixels to the notch; sideways only: no event); `x` and `y` the
pointer in the pane's pixels. Its hooks may act themselves, as
`SynctexInverse`'s; `temzdf/pane/webview` zooms the page with it.

`PaneScrolled(pane, { buffer, first, last, previous })` hears a text
pane (a Markdown viewer's text mode too) show other lines, as Vim's
`WinScrolled`: `first` and `last` are the buffer lines of its top and
bottom rows (0-based, as positions'; a wrapped line's rows and virtual
lines count as their line's; below the text's end, its last line),
`previous` those of the last event (undefined when the pane is new or
showed another buffer). Scrolling of any kind (the wheel, `text.scroll`,
`text.reveal`, the cursor pulling the view along), a new size and lines
inserted or deleted above fire it, once for all an invocation and its
hooks did, and only when the lines ended up different; scrolling
sideways or within a wrapped line and edits that leave the line numbers
in sight alone do not (`TextChanged` hears edits). PDF and terminal
panes and the Markdown graphics mode do not fire it.

### Default mappings

| Mode | Keys | Action |
|---|---|---|
| `terminal`, `pdf`, `markdown` | `<C-b>` | enter the `normal` mode (the prefix) |
| `terminal` | `<C-S-v>`, `<D-v>` | paste the clipboard (GUI clients; a terminal client's terminal pastes with its own keys) |
| `normal` | `%` / `"` | split right / below (the same document, or a new shell) |
| `normal` | `h` `j` `k` `l`, arrows | move the focus (back to that pane's mode) |
| `normal` | `+` `-` `<` `>` | the pane taller / shorter / narrower / wider (counts; as Vim's `<C-w>+` ...) |
| `normal` | `=` | every tiled pane the same size (Vim's `<C-w>=`) |
| `normal` | `\|` / `_` | the pane as wide / as high as the others allow; `{N}\|` N cells wide (Vim's `<C-w>\|` / `<C-w>_`) |
| `normal` | `H` `J` `K` `L` | move the pane to the left / bottom / top / right edge, the full height or width there (Vim's `<C-w>H` ...) |
| `normal` | `r` / `R` | rotate the panes in the pane's row or column (Vim's `<C-w>r` / `<C-w>R`; counts) |
| `normal` | `o` | next pane |
| `normal` | `w` | show or hide the floating panes (with none, open a floating shell) |
| `normal` | `W` | open a floating shell |
| `normal` | `e` | turn the pane floating, or tiled again |
| `normal` | `x` | close the pane (its buffer stays, hidden) |
| `normal` | `gt` / `gT` | next / previous tab page; `{N}gt` goes to tab page N, `{N}gT` N back (Vim) |
| `normal` | `T` | move the pane to a new tab page (Vim's `<C-w>T`) |
| `normal` | `d` | detach (`temzdf attach NAME` attaches again) |
| `normal` | `q` | end the session |
| `normal` | `<C-b>` | send `<C-b>` to the pane |
| `normal` | `<Esc>` | back to the pane's mode |
| `normal` | `[` `v` | the `visual` mode (a terminal pane; so `<C-b>[` from it, as tmux's copy mode) |
| `normal` | `]` `p` | put the newest copy (any pane's, see Copies and registers) into the pane (tmux's `<C-b>]`) |
| `normal` | `:` | an Ex command line below the pane, in any pane (see Ex commands) |
| `pdf` | `q` | close the pane (see Buffers) |
| `pdf` | `<Esc>` | clear the selection, else the search, else close the pane |
| `pdf` | `j` `k` / `<Down>` `<Up>` | scroll (counts) |
| `pdf` | `h` `l` / `<Left>` `<Right>` | scroll sideways (counts) |
| `pdf` | `<Space>` `<PageDown>` `<C-f>` / `b` `<PageUp>` | page down / up (counts) |
| `pdf` | `d` / `u` | half a page down / up (counts) |
| `pdf` | `g` `<Home>` / `G` `<End>` | first page / end (or page N with a count) |
| `pdf` | `<C-o>` `<BS>` `<M-Left>` / `<M-Right>` | link history back / forward (counts) |
| `pdf` | `+` `=` / `-` / `0` `w` | zoom in / out (counts) / fit width |
| `pdf` | `/` | search: a prompt below the pane (typing shows the first hit; `<CR>` searches, `<Esc>` cancels) |
| `pdf` | `n` / `N` | next / previous match of the search (`searchFor`; counts): from the current match while it is in sight, else from the top of the view, as Vim's from the cursor |
| `pdf` | `y` | copy the selection (into the copy history and the clipboard) |
| `pdf` | `<Tab>` | outline |
| `input` | `<BS>` `<C-h>` / `<Del>` `<C-d>` | delete the character before / after the caret; `<BS>` `<C-h>` on an empty `<C-b>:` command line cancels it, as the Vim mode's `:` does |
| `input` | `<Left>` / `<Right>` / `<Home>` `<C-a>` / `<End>` `<C-e>` | caret: a character left / right, the start / end |
| `input` | `<M-b>` `<C-Left>` / `<M-f>` `<C-Right>` | caret: a word left / right |
| `input` | `<Up>` / `<Down>` | caret: a line up / down (in `<C-b>:` and the commands finder's `edit`: the history, "Prompt history"; the Vim mode's `:`, `/` and `?` have it in `vim/cmdline`; the search prompts of PDF panes, the Markdown graphics mode and the `visual` mode have none) |
| `input` | `<C-w>` / `<C-u>` / `<C-k>` | delete the word before the caret / to the start / to the end |
| `input` | `<CR>` / `<Esc>` | accept / cancel the prompt (a search: search / cancel; the input closes) |
| `input` | `<C-S-v>`, `<D-v>` | paste the clipboard (GUI clients) |
| `input` | `<C-b>` | the normal mode |
| `visual` | `h` `j` `k` `l`, arrows | a character / row (counts) |
| `visual` | `0` `<Home>` / `^` / `$` `<End>` | the first column / the first character / the last character of the row (counts) |
| `visual` | `w` `b` `e` / `W` `B` `E` | words / blank-separated words (counts) |
| `visual` | `gg` / `G` | the first row of the scrollback / the last row with text (row N with a count) |
| `visual` | `H` `M` `L` | the top / middle / bottom row shown (`H` / `L`: the Nth from the top / bottom with a count) |
| `visual` | `<C-u>` `<C-d>` / `<PageUp>` / `<C-f>` `<PageDown>` | half a screen up / down, a screen up / down (the view with it; counts) |
| `visual` | `<C-y>` / `<C-e>` | the view a row up / down (counts) |
| `visual` | `[[` / `]]` | the shell prompt above / below (shells that mark prompts, OSC 133; counts) |
| `visual` | `v` / `V` / `<C-v>` | select characters / rows / a block from the cursor; the same key again stops selecting |
| `visual` | `o` | the cursor to the other end of the selection |
| `visual` | `y` / `Y` | copy the selection / the selected rows (else the cursor's, counts) and leave |
| `visual` | `/` / `?` / `n` `N` | search the scrollback forwards / backwards (a prompt, as the PDF search) / next, previous match (counts) |
| `visual` | `<Esc>` / `q` | drop the selection, else leave / leave |
| `visual` | `<C-b>` | the normal mode (`<Esc>` there comes back) |

While a PDF pane's outline has the focus, keys go to it directly (fixed
keys). The search (`/`) is the shipped configuration's: a function mapped
in `defaults.ts` opens a prompt (`openPrompt`) below the PDF pane, whose
`onChange` previews the query (`searchPreview`) and whose `<CR>` and
`<Esc>` search or cancel; closed any other way, the search is cancelled. A
configuration can replace it with its own (`keymap.add("pdf", "/", ...)`).
Mouse handling is built in. Dragging a
border between panes resizes them, in any mode (the pointer shows a resize
shape over borders); programs in terminal panes get their new size when the
button is released. Panes stay at least 10 columns by 4 rows. In terminal
panes the left button selects (drag; double click a word, triple click a
line) and releasing copies to the clipboard (OSC 52 through the client's
terminal); where the program uses the mouse, hold Shift, or select from the
`normal` mode. A click on a link a program printed (OSC 8) opens it with
`linkopener`.

In `temzdf-gui`, where the window system reports trackpad pinches (macOS
and Wayland; not X11 or Windows), a pinch zooms a PDF pane about the
pointer, as Ctrl and the wheel do but by the fingers' amount. In the
Markdown viewer's graphics mode it magnifies the page as browsers do,
without laying it out again (1 to 5 times; separate from the zoom, which
lays it out again): two fingers then move it every way, the text is
painted sharp at the magnification when the fingers leave, and it stays
until pinched back. A web page's pane magnifies the page the same way, 1
to 4 times (Chromium's limit; Web pages below).

### The visual mode

Keys select and copy a terminal's output, its scrollback included (Vim's
Visual mode on a terminal buffer, tmux's copy mode). `<C-b>[` (or `v` in
the `normal` mode) enters it in the focused terminal pane: a cursor of its
own at the program's cursor, nothing selected; the window's status line says
`VISUAL` (`VISUAL CHAR`, `VISUAL LINE`, `VISUAL BLOCK` with a selection), and
the pane's top right how far the view is back. `v`, `V`
and `<C-v>` start a selection of characters, rows or a block; `y` copies it
(into the copy history as characters, lines or a block, and to the
clipboard with OSC 52, as the mouse's: soft-wrapped rows joined, trailing
blanks dropped; rows end with a line break) and leaves. Keys do not reach the
program meanwhile; its output goes on, and the cursor and the selection stay
on their characters. Leaving returns the view to the live screen.

Searching (`/`, `?`) is plain text, case-insensitive (Unicode's case,
full-width letters too, as the Markdown viewer's), matches shown black on
yellow; a match across a soft wrap is not found. While the search's input
line has the focus the visual mode waits, and `<CR>` or `<Esc>` there comes
back to it; so does `<Esc>` from the `normal` mode entered with `<C-b>`.
Focusing another pane ends nothing either: the selection stays until keys
reach that terminal again. In the visual mode the mouse is its own: a click
moves the cursor, a drag selects characters (double click a word, triple
click a row) without copying, the wheel scrolls with the cursor kept in
view. `switchMode("visual")` refuses panes that are not terminals.

When the script host is down (it exited: a trap, the memory cap), mappings
are off and a fixed keymap works: `<C-b>d` detaches,
`<C-b>q` ends the session, `<C-b>r` restarts the host. Other keys go to a
terminal pane as typed and do nothing in other panes (a PDF pane's keys too:
they are all mappings); the mouse works as usual. A floating message says so.

## Options

Set with `o.<name> = value` (read with `o.<name>`); they apply at once.
An option without a value (unset) reads as undefined, and `o.<name> = undefined`
unsets it.

| Option | Default | |
|---|---|---|
| `timeoutlen` | `1000` | milliseconds a key that starts a longer mapping waits |
| `splitright` | `true` | `split()` without a side goes right (else left) |
| `splitbelow` | `true` | splits towards the bottom go below (else above) |
| `modehistory` | `100` | modes the history keeps |
| `copyhistory` | `30` | entries the copy history keeps (see Copies and registers) |
| `clipboard` | `"all"` | what goes to the client's clipboard as well: copies and deletes (`"all"`, Vim's `clipboard=unnamedplus`), `"copies"`, or `"none"`; a copy to a named register never does |
| `scrollstep` | `60` | pixels per wheel step, before flick acceleration (PDF panes, the Markdown viewer's graphics mode) |
| `scrollsmoothness` | `60` | easing time constant in milliseconds (smaller is snappier; the same panes) |
| `keyscrollsmooth` | `true` | keys that scroll (lines, pages and half pages, the first and last page, back and forward) ease as the wheel does; `false`: they move at once, and holding a line key does not speed up (the same panes; the wheel still eases) |
| `linkopener` | unset | command opening external links, the URI appended (`["firefox"]`); unset: `xdg-open` / `open`. Runs in the client; a failure shows as a message. Only `http`, `https`, `mailto` and `ftp` links open, and `file` links to existing documents: regular files, not executable, not of a kind openers launch (`.desktop`, `.command`, scripts, ...): documents and programs are not trusted. On Windows (opener unset: `url.dll`'s handler) a `file` link opens when it names a document by its extension (`pdf`, `txt`, `md`, `html`, pictures, ...); another file or a folder is shown in Explorer instead, and paths on other computers (UNC, network drives) are not followed |
| `linkpreview` | `true` | preview internal links (references, citations, the outline) when the pointer rests on one |
| `linkpreviewdelay` | `300` | milliseconds before the preview |
| `forwardflash` | `1500` | how long a forward search's highlight stays: milliseconds (`0`: no highlight), or `"input"`: until the next key or mouse input (a click, a wheel step, a drag; a key's release, a modifier alone and the pointer moving do not count) |
| `reloaddebounce` | `200` | milliseconds after the PDF last changed before reloading |
| `reloadanchor` | `"position"` | `"position"` keeps the page and place on it (as Skim, Okular); `"text"` finds the line read a third down the screen in the new PDF (falling back to the position) |
| `remainonexit` | `false` | a shown terminal whose program ended keeps its panes (tmux's `remain-on-exit`) |
| `showtabline` | `"auto"` | when the tab line shows (Vim's): `"never"`, `"auto"` (with two tab pages or more), `"always"` |
| `showstatusline` | `"always"` | whether the window's status line shows (its bottom row: the mode, the session, the tab page): `"always"`, `"never"` |
| `foreground`, `background` | unset | default colours (`"#rrggbb"`) of GUI clients and terminal panes (programs asking with OSC 10/11 are told); unset: the client's own. A terminal client's terminal keeps its own |
| `palette` | `[]` | the first colours of the 256-colour palette (`["#000000", "#cd0000", ...]`), for GUI clients and terminal panes (OSC 4); the rest stay the default |
| `guifont` | `[{ font: "JetBrains Mono", size: 14 }]` | the GUI client's fonts, `{ font, size? }` (size in points, 4 to 200; left out: the first font's, else 14). The first installed one sets the cell size; a character goes to the first font of the list that has it, at that font's size, then (as WezTerm) to the built-in JetBrains Mono, Noto Color Emoji and Symbols Nerd Font Mono, then the system's fonts for its script. A font that is not installed is skipped: `temzdf ls-fonts` shows what the list resolves to |
| `guifontwide` | `[]` | fonts tried first for wide (CJK) characters, as `guifont` |
| `guiglyphoverflow` | `"beforespace"` | whether GUI clients draw a character one cell wide into the next cell too, for glyphs wider than their cell (Nerd Font icons): `"beforespace"` when that cell is blank (not at a row's end), `"always"` whatever is there, `"never"`: cut at its own cell. The cells stay as they are. WezTerm's `allow_square_glyphs_to_overflow_width`, except that every glyph may spill (not only square ones), by one cell at most, and none is shrunk |
| `basemode` | `{}` | the base mode (the bottom of the mode history) of panes of each kind by its name, e.g. `{ edit: "vim/normal" }` (a Markdown viewer in its text mode is an `edit` pane here, a `markdown` one in its graphics mode); a kind left out (or a mode not defined) has its own mode. Set any time (editors' `enable()` do): the focused pane takes its new base at once, the others when focused. A text buffer made with `newBuffer({ basemode })` or `openFile(path, { basemode })` uses its own |
| `wrap` | `true` | text panes wrap long lines (else they scroll sideways) |
| `linebreak` | `false` | wrap after a blank rather than anywhere |
| `breakindent` | `false` | continuation rows start at the line's indent |
| `showbreak` | `""` | shown at the start of continuation rows |
| `tabstop` | `8` | display columns between tab stops |
| `number` | `"off"` | line numbers in text panes: `"off"`, `"absolute"`, `"relative"`, `"both"` (relative, the cursor's line absolute) |
| `cursorline` | `false` | highlight the cursor's line |
| `scrolloff` | `0` | rows kept between the cursor and the top or bottom of text panes |
| `swapfile` | `true` | keep text buffers' text in swap files while they are edited (as Neovim), so what was not saved survives a crash: `$XDG_STATE_HOME/temzdf/swap/` (else `~/.local/state/temzdf/swap/`), readable by the user only, gone when the buffer is deleted or the session ends normally (one ended by SIGTERM, SIGHUP or SIGINT keeps those with unsaved changes) |
| `fileIgnoreCase` | `"auto"` | whether names of files that differ only in case name the same file, for a file that is not there yet (opening `New.txt`, then `new.txt`): `true`, `false`, or `"auto"`: as the file system of the nearest directory there says (a Windows directory's case-sensitivity flag, macOS' `pathconf(_PC_CASE_SENSITIVE)`, a Linux directory's casefold flag), else yes on Windows and macOS, no elsewhere. Names compared ignoring case are also compared in one Unicode normalization (`é` as one character or as `e` and an accent), except on Windows, whose NTFS tells those apart. Files that are there are the same when they are one file on disk (a symlink, a hard link, another case where the file system ignores it), whatever this says. A file already open is found by its name first, so changing it never makes two open buffers one |
| `updatetime` | `4000` | milliseconds after the last change before a swap file is written |
| `directory` | unset | where swap files go (Vim's `'directory'`): a path (`~/` is the home directory, a relative one from where the session started); unset or `""` is `$XDG_STATE_HOME/temzdf/swap/`. Swap files started before a change stay where they are |
| `undodir` | unset | where undo files go (Vim's `'undodir'`), as `directory`; unset or `""` is `$XDG_STATE_HOME/temzdf/undo/` |
| `markdownmode` | `"text"` | the mode Markdown viewers open in (`markdown.open`): `"text"` (a text pane) or `"graphics"` (pixels, like a PDF page) |
| `undofile` | `false` | keep text buffers' undo trees in files (Vim's undofile): written when the buffer is written, read back when the file is opened again if it still holds what was written. In `$XDG_STATE_HOME/temzdf/undo/` (else `~/.local/state/temzdf/undo/`), readable by the user only. Off by default: deleted text stays in them |

## Buffers

What a pane shows is a buffer, as in Vim: a document or a terminal. Several
panes can show one buffer (a split PDF pane shows the same document; a split
terminal pane starts a new shell, `showBuffer` shows the same terminal). As
Vim's `:split`, the new pane shows the same place: a PDF at the same point
and zoom, a Markdown viewer at the same line in the same mode (a float split
from a graphics viewer is in its text mode), a text buffer with the same
cursor and scroll.

- Closing a pane hides its buffer: a terminal keeps running, a document
  stays open (reloading as it changes) and keeps its position for the next
  pane that shows it. Closing the last pane ends the session, hidden
  buffers or not (as if every buffer were Vim's `buftype=nofile`); so does
  the last pane's program ending. Buffers belong to no tab page: any tab's
  panes can show them.
- Buffers with a file (PDFs, Markdown documents, text) watch it: a PDF
  or Markdown document reloads as it changes, a text buffer as the hook
  `FileChangedOnDisk` says (below). `reload(buffer?, opts?)` (the focused
  pane's buffer without one; the Vim mode's `:e` with no file name, in PDF
  and Markdown panes too) reads the file again now and watches it again:
  when auto-reload stopped (watching failed, the system's limit of
  watches, a watch lost, see `doc/dev/known-issues.md`), it brings it
  back, and a failure is said again. A PDF reloads at once (no
  `reloaddebounce`), once for all its panes, each keeping its place as an
  auto-reload does (`reloadanchor`); terminals and web pages have no file
  (an error). No key of the PDF mode reloads by default: map one to
  `reload()`.
- A text buffer's reload changes only the lines that differ (a diff of the
  two texts), so marks and cursors outside them stay. `opts.diffTimeout`
  limits, in milliseconds, how long that diff may take (left out: no
  limit; `0`: no diff at all; negative or not a number: an error): two
  long texts differing on almost every line take long to compare (about
  0.3 s at 10,000 lines, half a minute at 100,000), and the session waits
  meanwhile. Past the limit, the part not compared yet is replaced as one
  piece: the text is the file's all the same, but marks in that part move
  to its edge or go. PDF and Markdown reloads have no diff and ignore it.
  The shipped auto-reload of text buffers and `:e` pass
  `buffers.options.reloadDiffTimeout` (100 ms, below).
- When a shown terminal's program ends, its panes close (unless
  `remainonexit`); a hidden one stays, marked as ended, until it was shown
  and hidden again.
- `buffers()` lists them (`id`, `kind`, `name`, the `panes` showing it,
  `exited`, `modified`, `attrs`), but `unlisted` ones (`buffers({ all:
  true })` lists those too); `showBuffer(id, pane?)` shows one in a pane (Vim's `:buffer`);
  `edit(path)` opens a file in the focused pane (`:edit`; a PDF by its
  extension, anything else as text); `terminal({ pane? })` starts a new
  shell in a pane (the focused one) instead of what it shows (`:terminal`);
  `deleteBuffer(id?)`
  hangs a terminal's program up (SIGHUP to its process group on Unix,
  its console closed on Windows) or closes a document, and closes its
  panes; a program that ignores the hang-up (`nohup`, `setsid`) goes on,
  as when a terminal emulator's window closes.
  A Markdown viewer's buffer is its document (kind `markdown`) in either
  mode, and its panes are of kind `markdown` in either mode: switching
  modes keeps it, `deleteBuffer` closes its panes in both modes, and
  `showBuffer` opens it in the viewer. Like a PDF, a document whose last
  pane closed stays, hidden, and shows again at the line it was at.
- A terminal shown in several panes is as large as the largest (as in
  Neovim); smaller panes show its bottom left part.

For example, a mapping that shows the next hidden buffer:

```ts
keymap.add("normal", "n", () => {
  const hidden = action.buffers().filter((b) => b.panes.length === 0);
  if (hidden.length > 0) action.showBuffer(hidden[0].id);
});
```

## Copies and registers

The session keeps what is copied (`doc/design/registers.md`): a terminal's
selection (the mouse's, the visual mode's `y`, OSC 52 from its program), a
PDF's selection (released with the mouse, or `y`; as characters), the
Markdown graphics mode's selection (the same), the Vim mode's yanks and deletes, scripts' `copyText` and
`temzdf copy`. `history({ limit? })` lists the entries, newest first (at
most `o.copyhistory`): `{ id, text, kind, how, register, source, time }`,
`kind` `"char"`, `"line"` (ending with a line break) or `"block"`, `how`
`"copy"` or `"delete"`, `source` the buffer's `{ kind, name, buffer }`.

- `copyText(text, { kind?, how?, register?, append?, clipboard? })` records an
  entry and returns it; it goes to the client's clipboard as `o.clipboard`
  says, unless `clipboard` says otherwise or it names a `register`;
- named registers: `register(name)`, `registers()`, `setRegister(name,
  entry | { text, kind? } | undefined)`; any string names one (the Vim mode uses
  `a`-`z`);
- `put({ register?, index?, pane? })` puts an entry into a pane: pasted
  into a terminal (lines without their last line break), typed into a text
  pane (lines go in before the cursor's line), a prompt too;
- `forgetCopy(id?)` drops an entry, or everything; the hook `Copied(entry)`
  hears every new one;
- `copy()` copies the focused PDF pane's selection and always returns a
  Promise of the entry (undefined when nothing is selected): the text of
  pages never shown is read first ("Copying: reading N pages…"), so the
  entry is in only once it settles (`await action.copy()`). It is rejected
  when the copy is dropped: another copy took its place, the document was
  reloaded ("Copy dropped: the document changed") or the pane closed;
- `readClipboard({ primary? })` reads the client's clipboard and returns a
  Promise: a terminal client asks its terminal (OSC 52; kitty and Ghostty
  may ask you first, WezTerm does not answer), the GUI reads its own; no
  answer within 10 s fails it. Await it in a dispatched task; inside
  `ctx.atomic(fn)` the plain `action` works too:

```ts
import { dispatch, keymap } from "temzdf";
keymap.add("terminal", "<C-S-p>", () =>
  dispatch(async (ctx) => {
    // The clipboard into register c, for a later put({ register: "c" }).
    ctx.action.copyText(await ctx.action.readClipboard(), { register: "c" });
  }),
);
```

From a shell, `cmd | temzdf copy [-r NAME] [--line]` records standard
input and `temzdf paste [-r NAME] [-n N]` prints an entry (in the session
the shell runs in, else `-s NAME`); they work over SSH, where OSC 52 may
not reach.

## Floating panes

A floating pane shows a buffer, as any pane, in a frame over the tiled panes
(nothing below shows through it). `openFloat(what?, opts?)` opens one:
`what` is `{ buffer: id }`, `{ file: path }` or `{ command: [...] }` (a new
shell by default); `opts` take `width`, `height` (the content's, in cells,
or `"N%"` of the screen for the whole float), `col`, `row` (centred when
left out), `title` and `focus: false`. The default is a centred float of
80% by 80%. `col` and `row` count from the top left of the room panes take
(below the tab line), as `screenSize()` and `text.screenPosition()` do.
`border: false` leaves out the frame and the title: the content sits at
`col`, `row`, as small as one cell. `focusable: false` makes a float that
never takes the focus (a popup beside the pane being typed in): opening it
leaves the focus where it was, clicks and the wheel go through it to what
is below, `focusNextPane` and `moveFocus` skip it, `focusPane` refuses
it, and `toggleFloats` neither hides it nor counts it. `panes()` lists
it with `focusable: false`. `temzdf action open-float FILE.pdf` and `temzdf action
open-float -- htop` work as `new-pane`. `tabpage` says where it shows, as
for Vim's popups: `0` (default) the tab page it opens on, `-1` every tab
page, `N` tab page N.

- Focusing a float raises it. `moveFocus` moves among the floats (or among
  the tiled panes, where the focus is); `focusNextPane` goes through the
  floats, then the tiled panes. A click on a tiled pane focuses it and the
  floats stay.
- `toggleFloats()` shows or hides them all; hidden, their programs keep
  running and the focus goes back to the tiled pane focused last. Each tab
  page shows or hides its own; floats on every tab page follow the current
  one's. The stacking is one for all tab pages.
- Splitting, or `newPane`, while a float has the focus opens another float,
  two cells right and down.
- `resizePane("right", 5)` widens a float (its right or bottom edge moves);
  `floatConfig(pane, opts)` moves or resizes one, or changes its title,
  `border`, `focusable` or `tabpage`.
  With the mouse, its title edge moves it and its other edges and corners
  resize it.
- `toggleFloating(pane?)` turns a tiled pane floating and back (beside the
  tiled pane focused last; a float on every tab page becomes a pane of the
  current one); the last tiled pane cannot float.
- Closing a tab page's last tiled pane puts the topmost shown float of that
  tab page in its place (not one on every tab page); with none, the tab
  page closes (see Tab pages).
- A float's program exiting closes it (unless `remainonexit`).

## Tab pages

As in Vim, a tab page is a layout of panes with its own focus; buffers are
shared, and a terminal shown in several tab pages is as large as its
largest pane in any of them. All clients show the same tab page.

- With two tab pages or more (`showtabline`), the top row is the tab line:
  each tab page's number and name (`renameTab`) or focused buffer, the
  current one highlighted. A click there goes to that tab page; a middle
  click closes it.
- `newTab(what?)` opens a tab page after the current one (`what` as for
  `openFloat`; a shell by default; `temzdf action new-tab FILE.pdf` or
  `new-tab -- htop`), `closeTab(n?)` closes one with its panes (their
  buffers stay; the last tab page stays: `killSession` ends the session),
  `nextTab(n?)`, `prevTab(n?)` and `gotoTab(n)` go to one (counted from 1;
  `gt`, `gT`; `nextTab(n)` goes to tab page n, `prevTab(n)` n back), `moveTab(to?)` moves the current one as Vim's `:tabmove`
  (after tab page `to`, `0` first, none last, or `"+1"` / `"-1"`),
  `breakPane(pane?)` moves a pane to a new tab page (`T`), `tabs()` lists
  them, `currentTab()` gives the current one's number.
- Closing a tab page's last pane (or its program ending) closes the tab
  page, unless a float of its own shows (it takes the place); the tab page
  after it becomes current. With the last tab page, the session ends.
- `panes()` gives each pane's `tab` (undefined for a float on every tab page).
- Hooks: `TabEntered(n)`, `TabClosed(n)`.

## Working directories

As Vim's `:cd`, `:tcd` and `:lcd`, a working directory can be set for the
workspace, a tab page or a pane (`temzdf/pwd`,
`doc/design/working-directories.md`): a relative path is taken from the
pane's, else its tab page's, else the workspace's, else `startDir`. They
are scripts' variables; the session server's own working directory never
changes, and what a terminal's shell is in is its own business.

- `:cd DIR` sets the workspace's and forgets the tab page's and the pane's,
  `:tcd DIR` (`:tc`) the tab page's and forgets the pane's, `:lcd DIR`
  (`:lc`) the pane's. A relative `DIR` is taken from the directory in
  effect (as Vim 9.2 does: after `:cd A`, `:lcd B`, `:tcd sub` the tab
  page's is `A/B/sub`), `~` is the home directory, no `DIR` is the home
  directory. One that is not there changes nothing and says so. `:pwd`
  (`:pw`) shows the directory in effect.
- `pwd.set(dir, { scope, id? })` (a Promise: rejected when `dir` is
  relative, not there or no directory; kept without `.`, `..` and a
  separator at its end, symbolic links not resolved; only that scope
  changes), `pwd.get({ scope, id? })` (the scope's own; the workspace's is
  `startDir` while unset) or `pwd.get({ scope: "auto", pane? })` (the one
  in effect for a pane), `pwd.unset({ scope, id? })` (a tab page's or a
  pane's) and `pwd.resolve(path, { pane? })` (absolute, `.` and `..`
  taken out, `~` expanded; not looked for). `scope` is `"workspace"`,
  `"tab"` or `"pane"`; `id` as `getVar`'s (a pane's id, a tab page's
  number; the focused pane, the current tab page when left out; none for
  the workspace). Without `pane`, the focused pane: code run from a prompt
  passes `contextPane()` (`temzdf/panes`).
- `pwd.enable()` (the defaults do) copies a pane's own directory to a pane
  split from it (`PaneOpened`'s `from`, at the next safe point), as Vim's
  windows do with `:lcd`.

```ts
import { action, keymap } from "temzdf";
import pwd from "temzdf/pwd";
import { dirname } from "temzdf/path";
// <Space>c in a text pane: this tab page into the file's directory.
keymap.add("vim/normal", "<Space>c", () => {
  const file = action.text.info().path;
  if (file === undefined) return;
  pwd.set(dirname(file), { scope: "tab" }).catch((e) => console.log(`cd: ${e}`));
});
```

## The previous pane

`panes()` gives each pane's `useTime`: when it last got the focus, a count
of the focus changes of the whole session (larger is later), undefined for
a pane never focused. `PaneOpened(pane, kind, from)` gives the pane a new
pane came from: the pane split, else the pane focused when it was asked
for (a float, a new tab page, `newPane`, a PDF's pane once its file
opened), undefined for none. `temzdf/panes` decides from them
(`doc/design/working-directories.md`):

- `prevPane(tab?)`: the pane focused last in tab page `tab` (counted from
  1; the current one by default), leaving out the focused pane, prompts,
  panes never focused and panes whose variable `skipFocusBack` is `true`
  (`action.setVar("pane", "skipFocusBack", true, pane)` for a popup of
  your own); undefined when there is none (Vim's `winnr("#")`);
- `contextPane()`: the focused pane, or while a prompt is focused the pane
  it was opened from (`promptOrigin()`): what code run from a prompt passes
  as `pane` where `action.*` would take the focused one.

```ts
import { action, keymap } from "temzdf";
import { prevPane } from "temzdf/panes";
// <C-b>; back to the pane focused before, as tmux's last-pane.
keymap.add("normal", ";", () => {
  const p = prevPane();
  if (p !== undefined) action.focusPane(p);
  action.exitMode();
});
```

## Status lines

Each pane's bottom row is its status line, drawn by the session as text: a
PDF pane's says its file, the search (`/query 3/12`, `3/12+` while pages
are still searched, `no match`), the page and the zoom, and its messages
(errors); a Markdown graphics pane's its file, `markdown`, the search's
count (`3/12`, `no match`), the zoom and how far down it is; a terminal's
is blank. A search that finds nothing, in any pane, also says `Pattern not
found: QUERY` in the floating notice at the top right. The shipped
configuration hides the terminals' (a `PaneOpened` hook calling
`action.statusLine(false, id)`); without the script host every pane has one.
A pane one row high shows its status line only. Changing what they say
comes later (`doc/design/floating-panes.md`).

## Prompts

A prompt is a line typed and then run, as Vim's command-line window: a
text buffer (`nofile`, `unlisted`) in a pane, its base mode `input`, its
prompt inline virtual text at its start (style `Prompt`).
`openPrompt({ prompt, text?, side?, height?, mode?, style?, onLine?,
onCancel?, onChange? })` opens one below the focused pane (one row high,
without wrapping or numbers: `text.setOptions` for the pane) and returns
`{ buffer, pane }`. It is an ordinary text pane: typed characters,
input-method text and pastes go in (lines and all), `text.*` edits it.
`acceptPrompt()` (the `input` mode's `<CR>`) hands the cursor's line to
`onLine`; `cancelPrompt()` (`<Esc>`), or closing it any other way, calls
`onCancel`; `onChange(line)` hears the cursor's line as it changes (a
preview). Either way the pane and the buffer go and the focus goes back.
`isPrompt(buffer?)` says whether a buffer is an open prompt, and
`promptOrigin(buffer?)` which pane was focused when it opened (where the
focus goes back; a mapping's `when` in the prompt gets the prompt's pane).
The shipped prompts mark their buffer with the variable `promptType`
(`PROMPT_TYPE_VAR` in `temzdf/command`), telling what they are for:
`"cmdline"` for Ex command lines (the Vim mode's `:`, `<C-b>:`, the
commands finder's `edit`), `"search"` for the Vim mode's `/` and `?`.
`promptType(ctx?)` from `temzdf/command` gives it for a pane (a mapping's
context's, else the focused one; undefined for a pane that is no such
prompt), and `isCmdline(ctx?)` says whether it is `"cmdline"`, for
`when`: mappings can differ by the kind of prompt. A script opening a
prompt of its own may set the variable too (`action.setVar("buffer",
PROMPT_TYPE_VAR, "cmdline", buffer)`). The `input`
mode maps readline's keys (`<C-a>`, `<C-e>`, `<C-w>`, `<C-u>`, `<C-k>`,
`<M-b>`, `<M-f>`, arrows) to `text.*`.

### Prompt history

`temzdf/history` keeps the lines run in prompts, by namespace, in the
script host's memory and in the scripts' storage ("Storage" above), so
that they last across configuration reloads and sessions
(`doc/design/prompt-history.md`). The shipped
prompts use their `promptType` as the namespace: `cmdline` (the Vim
mode's `:`, `<C-b>:`, the commands finder's `edit`) and `search` (the Vim
mode's `/` and `?`). Each prompt adds its line when it runs it (`<CR>`);
a line cancelled with `<Esc>` is not kept, nor one a script runs with
`command.execute`.

- `history.add(ns, line)`: keep `line` as the newest of `ns`. An empty or
  blank line is not kept; the same line already there moves to the
  front; the oldest beyond the namespace's `maxCount` go. A prompt of
  your own calls it in its `onLine`.
- `history.list(ns)`: the lines, the newest first (a copy).
- `history.set(ns, lines)`: replace them as given (the newest first),
  without tidying: empty lines, repeats and more than `maxCount` stay
  until the next `add`. `history.set(ns, [])` empties it.
- `history.options.maxCount` (1000): how many lines a namespace keeps;
  `history.options.namespaces[ns] = { maxCount }` sets a namespace's own.
- `history.options.storage` (`"local"`): where the lines are kept besides
  memory, `history.options.namespaces[ns].storage` a namespace's own:
  `"local"` on disk (`storage.local`, namespace `builtin-history`, a key
  per history namespace), shared by every session and kept across
  sessions; `"session"` across configuration reloads, not on disk;
  `"none"` in memory only (reloading the configuration empties it).

Each `add` puts the line in memory at once, then reads the stored lines
(other sessions may have added some), adds the line to them, writes them
back and takes them as the lines; `set` writes its lines as they are.
`history.enable()` reads the stored lines in (the lines added before they
came stay the newest). A failure to keep them (a namespace beyond the
storage's limit) is said once and stops nothing.

```ts
import history from "temzdf/history";
history.options.maxCount = 200;
history.options.namespaces.search = { maxCount: 50, storage: "session" };
```

The keys (namespace `builtin-history`, in the modes `vim/cmdline` and
`input`, only in a prompt with a `promptType`):

| Keys | Action |
|---|---|
| `<Up>` / `<Down>` | an older / newer line starting with the line as it was when you began (put in place of the cursor's line, the cursor at its end); nothing when no older one matches; past the newest, the line you typed comes back |
| `<C-p>` / `<C-n>` | while a completion runs: its previous / next candidate; otherwise an older / newer line, of all of them |

Editing the line (typing, deleting) ends the walk: the next `<Up>` starts
from the newest with the line as it is now. `history.disable()` takes the
keys away (`<Up>`/`<Down>` move between the lines again, and
`<C-p>`/`<C-n>` do nothing in those prompts while no completion runs);
the API keeps working.

## Ex commands

`temzdf/command` keeps the Ex commands scripts define and runs command
lines (`doc/design/ex-commands.md`): the Vim mode's `:` in text panes and
`<C-b>:` in any pane run them, and the Vim mode's own commands are defined
with it (those on text only in text panes).

```ts
import { command, parseBang, resolveRange } from "temzdf/command";
command.add("write", (c) => {
  const [force, file] = parseBang(c.args);
  // ...
}, { shortName: "w" });
command.execute("w! | quit");
```

- `command.add(name, fn, { shortName?, when?, prefix?, bar?, desc?,
  namespace?, complete? })`: names are letters only; the empty name gets the lines
  without one (a range alone, `:5`, or `:!...`); `:wri` runs `write` when
  `shortName` is at most that long (without one, only the full name).
  Among the commands whose `when` holds (the context a mapping's `when`
  gets), an exact name wins over an abbreviation, then the one defined
  last. `command.remove(name, { namespace? })`, `command.clear({
  namespace? })` and `command.list()` as `keymap`'s; `command.list({
  live: true, pane? })` only the commands whose `when` holds for a pane
  (the focused one), and `command.find(name, { pane? })` the command a
  name (or an abbreviation) runs there.
- `fn` gets `{ name, args, range, mods, line }`: `args` everything after
  the name, untrimmed (`:w!` and `:w !sort` differ); no `!` or arguments
  parsed for it (`parseBang`, `splitArgs`; `splitBar` splits at the
  first `|` not after a backslash, `parsePrefix` takes a Vim range off
  the start).
- `prefix: "vim-range"` accepts a Vim range (`%`, `.`, `$`, numbers,
  `'x`, `/pat/`, `+N`, `,` and `;`), passed as typed; `resolveRange(c.range,
  env)` turns it into lines with `env`'s current line, last line and
  marks. Without it a range is `E481`.
- `bar: "auto"` (the default) runs the command up to `|` (`\|` is a `|`)
  and then the rest; `bar: "handle"` passes the rest, `|` included, and
  the command runs what it wants of it with `command.execute(rest, {
  mods? })` (`:normal`, `:g`, modifiers such as `:vertical` passing
  `mods`).
- `complete` says how the arguments complete in the command line (Vim's
  `-complete=`): `"buffer"` (buffer names, matching anywhere in the name,
  case ignored unless you type an upper-case letter), `"command"`
  (command names, by prefix), or a function `({ args, name, bang, context
  }) => { start?, items, match? } | undefined`: `args` is what was typed
  of the arguments up to the cursor (after `!` and blanks), `context` the
  pane the command line runs in (as a mapping's); `items` are strings or
  `{ value, kind?, description? }`, matched from `start` in `args` (by
  default the last word) by `match` (`"prefix"`, the default, respecting
  case; `"substring"`; `"fuzzy"`). It must only read. The Vim mode's
  `:buffer` and `:bdelete` complete buffers, `:set` its option names.
- Errors reach the caller of `command.execute` and stop the rest; an
  unknown name is `E492`; more than 100 nested `command.execute` calls are
  `E169`.

## Text panes

A file opens as text unless its extension is `.pdf` (`temzdf FILE`,
`newPane`, `edit`, `openFloat({ file })`, `newTab({ file })`, ...; a file that does not exist yet opens
empty), or with `openFile(path, { basemode?, pane? })`, which returns the
pane (`pane`: show it in that pane instead, as Vim's `:e`).
`newBuffer({ text?, path?, basemode?, attrs? })` makes a text buffer
without a pane (returns it; show it as any buffer). `attrs` (Vim's
`buftype`, several at once; `setBufferAttrs(buf, attrs)` changes them,
`text.info().attrs` reads them): `"nofile"` is tied to no file, never
modified (nothing to lose: no unsaved-changes refusal) and written only to
a path given; `"unlisted"` is for a script's own use, left out of
`buffers()` and the Vim mode's `:ls`; `"readonly"` is
written only with `force` (Vim's `'readonly'`). Files are UTF-8 (a BOM kept);
binary files are refused, and so are others unless named:
`openFile(path, { encoding: "shift_jis" })` (Encoding Standard labels;
nothing is guessed) reads one, and writing keeps its encoding. Line endings stay as read (CRLF
files are LF inside), and `write({ path?, force?, buffer? })` writes the
focused pane's buffer to a temporary file renamed over the file (its
permissions kept, a symlink's target written); a file changed on disk
since it was read needs `force`.

Focused, a text pane puts the session in its base mode, `edit` unless
`o.basemode` or the buffer says otherwise (see Options): pass-through,
so typed text, input-method text and pastes go in at the cursor,
replacing the selection. The shipped Vim editor (`temzdf/edit/vim`,
enabled by default) makes text panes start in its `vim/normal` mode
instead (see "The Vim mode" below). `temzdf/edit/notepad`'s mappings
(enabled in its place) edit without modes: arrows,
`<Home>`, `<End>`, `<C-Left>`/`<C-Right>` (words), `<C-Home>`/`<C-End>`,
`<PageUp>`/`<PageDown>` move, with Shift they select; `<CR>`, `<Tab>`,
`<BS>`, `<Del>`, `<C-BS>`/`<C-Del>` (words), `<Esc>` drops the selection,
`<C-s>` writes, `<C-z>`/`<C-y>` (or `<C-S-z>`) undo and redo,
`<C-S-v>`/`<D-v>` paste, `<C-b>` is the prefix. Unsaved changes are kept: deleting the buffer or ending the
session (`kill-session`, closing the last pane) is refused while a text
buffer has them (the shipped `BufferDeletePre` and `SessionEndPre` hooks
cancel it, saying why, unless the buffer's variable `forceDelete` is true,
as the Vim mode's `:bd!` sets it); `temzdf kill-session NAME --force` ends anyway. Closing
a pane is fine: its buffer stays, hidden (`buffers()` lists it,
`modified` true). A file changed elsewhere is read again when its buffer
has no unsaved changes (`FileChangedOnDisk`, `reload(buffer?, opts?)`: one
undoable step, and the file watched again); otherwise a message says so, and writing it then needs
`write({ force: true })`. The mouse: a click puts the cursor, dragging selects, the
wheel scrolls.

That reload, and the Vim mode's `:e`, limit the diff to
`buffers.options.reloadDiffTimeout` milliseconds (100; `reload`'s
`diffTimeout`, above): a file rewritten on almost every line (a formatter,
a generated file) is read again at once, the part not compared in time
replaced as one piece (marks in it move to its edge or go). `undefined`
takes as long as the diff needs:

```ts
import buffers from "temzdf/buffers";
buffers.options.reloadDiffTimeout = undefined;
```

Swap files (`o.swapfile`) are named as Neovim's (`%path%of%it.swp`, then
`.swo`, `.swn`, ... when taken) and hold the owner (session, pid, host)
and the whole text; written when the file is opened, `o.updatetime` after
the last change and when the file is written. Opening a file whose swap
file belongs to a session still running passes over it with a message
(Neovim's W325) and starts the next name. One of a session that is gone
(it crashed, or was killed) is told by the hook `SwapExists(buffer,
info)` (`info`: `{ swap, session, pid, host, time, modified, newer }`,
also `swapInfo(buffer?)`), and the buffer waits for an answer: the
shipped `temzdf/buffers` asks as Neovim does (E325 ATTENTION: `o` open
read-only, `e` edit anyway, `r` recover, `d` delete it, `q`/`a` quit;
the message stays until the key). A configuration answers with
`text.recover({ swap? })` (its text, as one undoable change),
`deleteSwap(path)` and `useSwap(buffer?)` (its own swap file, the first
free name); nobody hearing `SwapExists`, the file is edited anyway.
Buffers without a file have no swap file. The buffer attribute
`"readonly"` makes `write` need `force` and shows `[RO]`.
`message(text, { error: true })` shows a message until the next key, as
errors are (questions asked).

Editors are scripts on the primitives in the `text` namespace (the
focused pane's unless `{ pane }` is given last) and the `buffer`
namespace (a text buffer's, taken as `{ buffer }` or through a pane,
below; so far its decorations). Positions are
`{ line, character }` (zero based, `character` in UTF-16 units, as
JavaScript strings index; out of range is clamped), ranges
`{ start, end }`:

- queries: `text.lineCount()`, `text.line(n)`, `text.getText(range?)`,
  `text.cursor()`, `text.selection()`, `text.offsetAt(pos)`,
  `text.positionAt(offset)`, `text.info()`, `text.visibleRange()`,
  `text.screenPosition(pos?)` (the cell `{ col, row }` where a position,
  the cursor by default, shows, counted as `openFloat`'s `col` and `row`;
  undefined when the pane does not show it), and `screenSize()` (`{
  width, height }` of the room those count in: the screen without the tab
  line and the window's status line);
- edits: `text.edit([{ range, newText }, ...])` takes LSP's `TextEdit[]`
  as they come (ranges in the text before the edit, not overlapping;
  insertions at one point go in the array's order), `text.insert(text, at?)`,
  `text.delete(range)`, `text.replace(range, text)`, `text.type(text)`
  (as typed: replaces the selection, consecutive typing is one undo
  step), `text.erase(unit?, count?)` (the selection, else from the
  cursor);
- motions: `text.positionOf(from, unit, count?)` (where, without moving)
  and `text.move(unit, count?, { select? })`, by `"grapheme"`,
  `"wordStart"`, `"wordEnd"` (just after a word; words split at
  punctuation and between scripts, so unspaced Japanese is several
  words), `"bigWordStart"`, `"bigWordEnd"` (words split at blanks only,
  Vim's `W` and `E`), `"lineStart"`, `"firstNonBlank"`, `"lineEnd"`, `"line"` (keeping
  the column), `"displayLine"`, `"page"`, `"documentStart"`,
  `"documentEnd"`; negative counts go backwards;
- the cursor and view: `text.setCursor(pos, { select?, keepColumn? })`
  (`keepColumn` keeps the column vertical moves aim for),
  `text.setSelection(anchor, active, kind?)` (`"char"`, `"line"`,
  `"block"`), `text.clearSelection()`, `text.setCursorStyle(style)`,
  `text.scroll(rows)`, `text.reveal(pos?, "minimal" | "center" | "top")`;
- search: `text.search(pattern, { from?, backward?, wrap?, lines?, group?,
  word? })` and `text.searchAll(pattern, { range?, group?, word? })` take Rust regex
  syntax (`^` and `$` at lines; back references and look-around work too),
  and give `{ range, groups }`; `highlightPattern(ns, pattern | undefined,
  style?)` paints a pattern's matches in every text pane (`Search` by
  default), what hlsearch is;
- decorations and marks, a buffer's: `buffer.addDecoration(range, {
  style?, namespace?, priority?, startGravity?, endGravity?, ttl?,
  virtText?, virtTextPos?, buffer?, pane? })` returns an id (an empty
  range without a style is a mark). Each `buffer.*` works on the text
  buffer `buffer`, else the one the pane `pane` shows (in a Markdown
  viewer's text mode its drawing, which no buffer id names), else the
  focused pane's; with both, `pane` must show `buffer`. With `pane`, the
  pane's own: one added is shown only there and goes when the pane closes
  (it stays in its buffer, not shown, while the pane shows another), and
  `decorations` and `clearNamespace` take the pane's own alone. They follow edits, collapse and are flagged `deleted` when their
  text goes (undo restores them). `virtText: [{ text, style? }]` shows text
  that is not in the buffer at the range's start: `virtTextPos: "inline"`
  (the default) between the characters, taking columns (the cursor never
  goes in it; text inserted at its place goes after it with the default
  gravity), `"eol"` after the line's end, `"overlay"` over the text (as
  Neovim's `virt_text_pos`); a prompt is inline virtual text at a line's
  start. Images: `loadImage(path)` reads an image (PNG, JPEG, GIF's
  first frame, WebP or SVG) and returns its id (the same file again replaces it under that id, redrawn), `unloadImage(id)`
  drops it (a Markdown pane showing the same file and the script do not
  remove the image from each other: it goes when neither uses it); `virtImage: { image, alt?, maxCols? }` with `virtTextPos:
  "inline"` shows it between the characters, one row high and as wide as
  its aspect asks in the client's cells (at most `maxCols` and the pane),
  after any `virtText`; frontends that draw no images (and a dropped
  image) show `alt` there. `conceal: { text?, image?, cursorLine? }`
  shows a range within one line as other text (`[{ text, style? }]` or a
  string, `\alpha` as `α`), an image (one row high, as `virtImage`) or
  nothing (as Vim's `conceal`); the cursor's line shows its text unless
  `cursorLine: true`. Searching, selecting and editing see the text.
  `virtLines: { text?, image?, above? }` shows lines that are not in the
  buffer below the range's first line (above it with `above: true`):
  each of `text` one line (`[{ text, style? }]` or a string, cut at the
  pane's edge), then `image` (`{ image, alt?, maxCols?, maxRows? }`) as
  many rows high as its pixels fill; the cursor skips them and scrolling
  goes through them a row at a time.
  `buffer.decoration(id)`, `buffer.decorations({ namespace?, range? })`,
  `buffer.moveDecoration(id, range)`, `buffer.deleteDecoration(id)`,
  `buffer.clearNamespace(ns)`, each with `{ buffer?, pane? }` last. Styles are highlight groups:
  `highlight(name, { fg, bg, bold, italic, underline, undercurl, inverse,
  strikethrough, faint, overline })`, colours `"#rrggbb"`, a palette index
  or `"default"`; built in: `Selection`, `Search`, `IncSearch`,
  `CursorLine`, `LineNr`, `CursorLineNr`, `NonText`, `SpecialKey`,
  `CursorUnfocused`; importing `temzdf/ff` (fuzzy finders' and
  completion's lists, `doc/design/completion.md`) defines `FFMatch`,
  `FFSelection` and `FFMarked` when the session is ready (your own
  `highlight()` in a `SessionReady` hook of your configuration wins);
- smaller ones: `text.findPair(at?, { open?, close?, direction? })` (Vim's
  `%`, nesting counted), `text.wordchars()` and
  `text.setWordchars(class)` (a buffer's word characters, a regex class:
  Vim's `iskeyword`), `getVar(scope, name, id?)` and
  `setVar(scope, name, value, id?)` (`"buffer"`, `"pane"`, `"tab"`: Vim's
  `b:`, `w:`, `t:`; `"workspace"`: the current workspace's, which Vim has
  nothing for, and which takes no `id`; JSON values, kept by the server,
  gone with their owner);
- undo: `text.undo()` and `text.redo()` (return the changed ranges; the
  cursor goes back where the step started), `text.undoBegin()` /
  `text.undoEnd()` (one step across mappings, e.g. a Vim Insert session),
  `text.undoBoundary()`. A step is one mapping (or key, paste, `temzdf
  action`), typing merged; moving the cursor ends a typing step.

Options for text panes: `wrap`, `linebreak`, `breakindent`, `showbreak`,
`tabstop`, `number`, `cursorline`, `scrolloff` (see Options).
`text.setOptions({ wrap?, number?, cursorline?, scrolloff?, highlights? })`
sets them for one pane over the session's; `highlights` draws groups as
others in that pane alone, as Neovim's `winhighlight` (`{ CursorLine:
"PickedLine", CursorUnfocused: "None" }` colours the cursor's line and
hides the underline of the cursor while the pane is not focused; `"None"`
draws nothing; it replaces the pane's last ones, `{}` none). The status
line shows the file, `[+]` when modified, the mode, the encoding, the line
ending, the line and column and the position in the file.

### The Vim mode

Text panes start in Vim's normal mode (`temzdf/edit/vim`, enabled by the
defaults; `doc/design/vim-mode.md` has what it does and does not do): motions,
operators with counts and text objects, registers (on the copy history:
`"0` is also a terminal's newest copy, `"+p` reads the client's
clipboard), the insert and visual
modes (characters, lines, blocks), `u`, `<C-r>`, `.`, marks and the jump
list (`m`, `'`, `` ` ``, `<C-o>`, `<C-i>`), macros (`q`, `@`), searching
with Vim's patterns (`/ ? n N * #`, hlsearch, incsearch) and Ex commands
(`:w :q :wq :x :e :s :d :y :noh :set :marks :delm`, `:s///c`, Vim's
ranges, `|`; for panes, buffers and tab pages, also from `<C-b>:` in any
pane, `:sp :vs :new :vnew :enew :close :only :bn :bp :b :ls :bd :tabnew
:tabn :tabp :tabc :tabo :wa :qa :wqa`, `:cd :tc[d] :lc[d] :pw[d]` (Working
directories), and `:ter[minal]`: a shell in the
focused pane, instead of what it shows; no arguments yet). File names
given to `:e`, `:sp`, `:vs`, `:new`, `:vnew`, `:tabnew`, `:tabedit`, `:w`,
`:wq`, `:x`, `:exit` and `:preview` are taken from the working directory
in effect. `import vim from "temzdf/edit/vim";
vim.options.shiftwidth = 2;` changes its settings. Its mappings are in the
namespace `builtin-edit-vim`; `vim.disable()` takes them away
(`temzdf/edit/notepad` edits without modes instead).

### Completion

`temzdf/ff/completion` completes words in text panes while text is typed
(the modes `vim/insert`, `vim/cmdline`, `input` and `edit`), from sources
a configuration registers (`doc/design/completion.md`). A source says
where completion applies (`findContext`, called as you type) and collects
candidates; the engine narrows them to what was typed since the anchor and
shows them in a popup below the cursor (above when it does not fit).

```ts
import * as completion from "temzdf/ff/completion";
import { prefix } from "temzdf/ff/builtin";

const fruit = {
  // Where the word before the cursor starts; the same anchor keeps what
  // was collected (prev), a new one collects again.
  findContext: (prev) => {
    const anchor = completion.wordStart();
    return prev?.anchor.character === anchor.character && prev.anchor.line === anchor.line
      ? prev
      : { anchor, detail: undefined };
  },
  async *source() {
    for (const [id, value] of ["apple", "apricot", "banana"].entries()) {
      yield { id, value, detail: {}, kind: "fruit" };
    }
  },
};
completion.add(fruit, { namespace: "mine", matcher: prefix(), auto: true, minLength: 2 });
```

- `completion.add(source, { when?, priority?, namespace?, group?, auto?,
  minLength?, matcher?, sorter?, action? })`: `when` as a mapping's;
  sources mix by `priority` (higher first), then in the order added;
  `group` N shows only when no earlier group has a match; `auto` starts
  completing as you type once the query has `minLength` characters (1),
  else only by hand; `matcher` (`fuzzy()` from `temzdf/ff/builtin` by
  default; `prefix()`, `substring()`) and `sorter` (`byScore()`) narrow
  and order a source's candidates; `action` runs when one is accepted
  (`replaceAction()`, the default: the item's text replaces its range).
  `completion.remove(source, { namespace? })`, `completion.clear({
  namespace? })`, `completion.get()`. `completion.firstOf(a, b, ...)` is
  one source: the first of them that applies.
- A source is `{ findContext(prev), source({ detail }, { signal }) }`, or
  `curator({ query, detail }, { signal })` for one that wants the query
  when it collects. `findContext` returns a new context `{ anchor, detail
  }` (collect again), `prev` (keep what was collected) or `undefined`
  (does not apply). Helpers it may call: `completion.cursor()`,
  `lineBeforeCursor()`, `wordStart(chars?)`, `textFrom(anchor)`,
  `bufferInfo()` (path, name, file type as the extension). Candidates are
  items (`{ id, value, detail }`) with `insertText?` (what goes in instead
  of `value`), `range?` (what it replaces), `kind?` and `description?`
  (columns of the popup).
- Selecting a candidate puts its text in at once; `<C-e>` puts back what
  was typed, `<C-y>` (or typing on) keeps it. The candidates put in are
  one undo step. Completion ends when you leave the mode, the cursor goes
  before the anchor or past what was typed, no source applies, or (when
  started by hand) the word changes.
- `completion.start()`, `next()`, `prev()`, `accept()`, `cancel()` for
  your own mappings; `completion.active()` (a completion runs) and
  `completion.visible()` (its popup shows: it hides while nothing
  matches) for their `when`; `completion.info()` (what it shows: the
  pane, the selected item, how many match) and `await
  completion.whenIdle()` (until the sources are done and the popup shows
  what they found) for tests and status lines. `completion.configure({
  maxHeight?, maxWidth?, renderer?, modes? })` sets the popup (`renderer`
  `columns()` by default: the label, the kind and the description).

The keys (namespace `builtin-ff-completion`, in the modes above):

| Keys | Action |
|---|---|
| `<C-n>` / `<C-p>` | the next / previous candidate (put in); without a completion, start one, except in a prompt with a `promptType` (`:`, `/`, ...), where they go through the history ("Prompt history") |
| `<Tab>` / `<S-Tab>` | in the Ex command line only (`isCmdline`): start a completion, then the next / previous candidate; elsewhere `<Tab>` stays the mode's own |
| `<C-y>` | while completing: keep the candidate |
| `<C-e>` | while completing: put back what was typed, and stop |

`import { keys } from "temzdf/ff/completion"; keys.disable();` takes them
away; mapping the same keys in your configuration replaces them (map with
`when: completion.active` and `priority: 1` or more to win over `<C-y>`
and `<C-e>`).

In the Ex command line (`:` and `<C-b>:`) the defaults complete Ex
commands by hand (`<Tab>`; `<C-n>`/`<C-p>` select once it runs): the
command's name where one is typed (at the
start, after a range, which leaves only the commands taking one, and
after a `|` of a command that stops there), by prefix as Vim, and its
arguments as its `complete` option says. The commands and their `when`
are those of the pane the command line runs in (`promptOrigin`). `<CR>`
with a candidate in runs the line as it is. The source is
`completion.exCommands` (namespace `builtin-ff-cmdline`); `import {
commandLine } from "temzdf/ff/completion"; commandLine.disable();` takes
it away.

### Fuzzy finders

`:FF NAME ARGS` (or `ff.start(NAME, args)` from `temzdf/ff`) opens a fuzzy
finder: a frame centred on the screen, titled with the finder's name and
its counts (matched / collected, marked, `...` while collecting), with a
prompt on its first row and the matches below. What you type in the
prompt is the query; the matches narrow as you type. Finder names
complete in the command line (`:FF <Tab>`). Shipped finders:

| Finder | Candidates | Actions (default first) |
|---|---|---|
| `buffers` | the listed buffers (`[+]` with unsaved changes) | `open` (in the pane you started from), `split`, `vsplit` (each marked one in a new pane), `delete` |
| `lines` | the lines of the current text buffer, numbered | `jump` (the cursor to the line's first non-blank) |
| `commands` | the Ex commands there, with their descriptions | `execute` (`:NAME`), `edit` (a command line with `NAME ` in it, for the arguments) |

The keys in the prompt (namespace `builtin-ff-finder`, in the mode
`input` while `isFinder()` holds, priority 1 over the mode's own; the
rest of `input`'s keys edit the query):

| Keys | Action |
|---|---|
| `<C-n>` / `<Down>`, `<C-p>` / `<Up>` | the next / previous candidate |
| `<PageDown>` / `<PageUp>` | a screen down / up |
| `<Tab>` | mark the candidate (or unmark it), then the next |
| `<CR>` | the default action on the marked candidates, else the selected one (nothing when there is neither) |
| `<C-a>` | pick the action from a finder over the finder's actions (`<Esc>` there comes back); in the prompt `<C-a>` is no longer the line's start: `<Home>` still is |
| `<Esc>` | close the finder |

`<C-c>` cannot be mapped (it cancels pending keys), so it does not close a
finder. Moving the focus elsewhere (a click, a key of the prefix) closes
it too. Accepting closes the finder first and runs the action in the pane
you started it from. Keys acting on the list typed before it shows the
query typed so far wait for it (`abc<CR>` typed at once accepts a match
of `abc`); text typed meanwhile still goes into the prompt at once, so
`<C-a>split<CR>` typed at once types `split` into the finder's query, not
the action picker's.

`import { finderKeys } from "temzdf/ff"; finderKeys.disable();` takes the
keys away; to change one, map it in `input` with `when: isFinder` and
`priority: 1` (or more), calling the showing finder's methods:

```ts
import { keymap } from "temzdf";
import { active, isFinder } from "temzdf/ff";

keymap.add("input", "<C-j>", () => active()?.next(), { when: isFinder, priority: 1 });
keymap.add("input", "<C-s>", () => active()?.accept("split"), { when: isFinder, priority: 1 });
```

A finder's methods: `next(n?)`, `prev(n?)`, `page(n?)`, `first()`,
`last()`, `toggleMark()`, `accept(name?)`, `pickAction()`, `cancel()`,
`close()`. `finderCommand` (namespace `builtin-ff`) is `:FF`.

Defining one (`ff.define(name, { source | curator, matchers?, sorters?,
renderers?, actions, defaultAction, desc? })`, again to replace it,
`ff.undefine(name)`; `ff.finders()` lists them):

```ts
import { action } from "temzdf";
import * as ff from "temzdf/ff";
import { chosenItems } from "temzdf/ff";
import { substring } from "temzdf/ff/builtin";

ff.define("tabs", {
  desc: "tab pages: go",
  source: {
    // Called when the finder starts: read the session here, before the
    // first await (afterwards the plain `action` no longer works).
    collect() {
      const tabs = action.tabs();
      return (async function* () {
        for (const t of tabs) yield { id: t.index, value: `tab ${t.index}`, detail: { index: t.index } };
      })();
    },
  },
  matchers: [substring()], // fuzzy() by default; sorters: [byScore()] by default
  actions: {
    // In a dispatched task, once the finder closed: o.action is the task's,
    // o.atomic(fn) runs fn where the plain `action` works.
    go: { invoke: (p, o) => { if (p.item) o.action.gotoTab(p.item.detail.index); } },
    count: { invoke: (p, o) => o.atomic(() => action.message(`${chosenItems(p).length} chosen`)) },
  },
  defaultAction: "go",
});
```

An action returning `true` opens the finder again, its query and marks
kept. A curator (`{ curate({ args, query }, { signal }) }`) collects again
for each query. `args` are the words after the name in `:FF NAME ARGS`.
Previewers are accepted (`previewers`) but nothing previews yet.

## The Markdown viewer

`markdown.open(path, { pane? })` shows a Markdown file (GitHub-flavoured:
tables, task lists, strikethrough, autolinks, footnotes, alerts; `$`,
`$$` and ```` ```math ```` math) in a new pane, or in `pane`. `.md` files
still open in the text editor; the viewer is opened with the function, or
with `:preview FILE` (`temzdf/preview`: a `.md`, `.markdown` or `.pdf`
file in its viewer, in the focused pane as `:edit` does). The
file is read again when it changes, each pane keeping its place. Two
modes, per pane, switched in place with `markdown.setMode("text" |
"graphics", { pane? })` (`markdown.mode()` says which; `o.markdownmode`
the one a viewer opens in):

- **text**: a text pane on a buffer that cannot be changed (the
  `nomodifiable` attribute): Vim's keys move, select and copy (what is
  copied is the text shown). Paragraphs wrap at the pane's width, tables
  get borders, code blocks are highlighted (Vim's groups `Comment`,
  `String`, `Keyword`, `Function`, `Type`, `Number`, `Constant`,
  `Special`, `PreProc`, `Operator`), math is drawn as Unicode text
  (libtexprintf, as `utftex`). Images show where kitty graphics are
  (one in a paragraph of its own below its line, others in place of
  their alt text) and their alt text elsewhere. Highlight groups:
  `MarkdownH1` to `MarkdownH6`, `MarkdownBold`, `MarkdownItalic`,
  `MarkdownStrike`, `MarkdownCode`, `MarkdownCodeBlock`, `MarkdownLink`,
  `MarkdownImage`, `MarkdownMath`, `MarkdownQuote`, `MarkdownListMarker`,
  `MarkdownTask`, `MarkdownTableBorder`, `MarkdownTableHeader`,
  `MarkdownRule`, `MarkdownFootnote`, `MarkdownHtml` and
  `MarkdownAlertNote`, `...Tip`, `...Important`, `...Warning`,
  `...Caution`.
- **graphics**: the page in pixels, GitHub-like (light), math drawn by
  RaTeX; the mode `markdown`. Without kitty graphics it says so.

Links: a click (or `markdown.follow()` at the cursor of the text mode)
opens a URL with the link opener, goes to `#heading` in the document, and
opens another `.md` or `.pdf` file in the same pane; `markdown.back()`
returns. `markdown.goto(anchor)` shows a heading (anchors as GitHub makes
them), `markdown.outline()` lists the headings. Images are read from
files only; `markdown.loadRemoteImages()` fetches the http(s) ones of the
document in the background.

In the graphics mode, `markdown.scroll(rows)`, `markdown.page(n)`,
`markdown.top()`, `markdown.bottom()`, `markdown.zoom("in" | "out" |
"reset")`, and `searchFor` / `searchPreview` / `searchCancel` (the `/`
prompt) mark the matches (plain text, case-insensitive with Unicode's
case), `markdown.searchNext(dir)` goes through them (from the current
match while it is in sight, else from the top of the view, as `n` in a PDF).
A drag from text selects it (past the top or bottom the page scrolls on)
and its release copies it, as a PDF's selection; `markdown.copy()` copies
it again, `markdown.clearSelection()` forgets it.

Keys (`temzdf/pane/markdown`): in the graphics mode `j`/`k` (`<Down>`/`<Up>`,
`<C-e>`/`<C-y>`), `<Space>`/`f`/`<C-f>`/`<PageDown>` and `b`/`<PageUp>`
pages, `d`/`u` (`<C-d>`/`<C-u>`) half pages, `g`/`G` (`<Home>`/`<End>`),
`+`/`=`, `-`, `0` zoom, `/`, `n`/`N`, `<BS>`/`<C-o>`/`<M-Left>` back,
`<Tab>` the text mode, `o`/`gO` the outline, `q` closes, `y` copies the
selection again and `<Esc>` forgets it; in the text mode, on a viewer
only, `<CR>` follows the link at the cursor (elsewhere it moves down as
Vim's), `<BS>` goes back, `<Tab>` the graphics mode and `gO` the outline:
a floating list of the headings (`j`/`k`, `<Down>`/`<Up>`, `<C-n>`/`<C-p>`,
`<CR>` goes there, `q`/`<Esc>` closes).

## Web pages (prototype)

`:browser URL` (`temzdf/pane/webview`) shows an `http://` or `https://`
page in the focused pane, instead of what it shows, drawn by a headless
Chromium-based browser found on `PATH` (`chromium`, `chromium-browser`,
`google-chrome-stable`, `google-chrome`, `msedge`, `chrome`; then, on
Windows, Edge's and Chrome's install folders and, on macOS, Chromium,
Google Chrome and Microsoft Edge in `/Applications`, by `platform.os`;
none: an error), started with
the first page and ended with the last (`doc/design/webview.md`). A page is a buffer of the kind `webview` named by its title; hidden,
it stops drawing; deleted, its tab in the browser closes.

- The mouse goes to the page: the wheel scrolls it, clicks follow links,
  dragging selects (releasing the button copies the selection into the
  copy history). Links opening new windows do nothing yet; nothing can be
  typed into the page yet.
- The mode `webview`: `j`/`k` (`<Down>`/`<Up>`), `<C-d>`/`<C-u>` half
  screens, `<C-f>`/`<C-b>` (`<PageDown>`/`<PageUp>`) screens (`<C-b>`
  does not work with the default settings: the prefix `<C-b>`, mapped
  later in the same mode, takes it first), `gg`/`G`
  the top/bottom, `+`/`=`, `-` and `0` zoom (laid out again, as the
  browser's own zoom; steps from `webview.options.zoomLevels`, Chrome's by
  default), `<C-o>`/`<C-i>` back/forward, `y` copies the selection.
- `Ctrl` and the wheel zoom by the same steps, a step a notch (a
  trackpad's pixels gathered, 100 to the notch; turning the other way
  drops what was gathered), in the pane under the pointer. The wheel with
  `Ctrl` is not the page's: it is the `CtrlWheel` event ("Modes and keys"), which
  `temzdf/pane/webview` hooks; without a hook it does nothing.
- A pinch (`temzdf-gui` on macOS and Wayland) magnifies the page as
  Chrome's trackpad pinch does: about the fingers, nothing laid out again,
  1 to 4 times, separate from the zoom. While the fingers move the last
  frame is scaled; when they leave the magnification is rounded to
  hundredths and the browser draws the page sharp at it (within 100 CSS
  pixels of an edge, it keeps that edge in place instead, as Chrome
  does). The page hears the pinch then, as Chrome's `wheel` events with
  `ctrlKey`, and may cancel it (maps zoom their map instead): the pane
  then shows what the browser did. Magnified, the wheel and two fingers
  move inside the magnified view first, then scroll the page; another
  page is shown unmagnified; a new pane size keeps the magnification.
  `webview.setMagnify(factor)` magnifies about the pane's middle (no key
  does by default).
- Actions: `webview.open(url, { executable, pane? })`,
  `webview.zoom({ pane? })`, `webview.setZoom(factor, { pane? })`,
  `webview.magnify({ pane? })`, `webview.setMagnify(factor, { pane? })`,
  `webview.scroll(how, { pane? })` (`"down"`, `"up"`, `"halfDown"`,
  `"halfUp"`, `"pageDown"`, `"pageUp"`, `"top"`, `"bottom"`),
  `webview.back`, `webview.forward`, `webview.copy` (each `{ pane? }`).

## Commands

`action.*` runs the commands of the registry
(`crates/temzdf-server/src/session/commands.rs`; `temzdf print-types` lists
them with their signatures): the session's (`split`, `newPane`, `moveFocus`,
`focusNextPane`, `focusPane`, `resizePane`, `equalizePanes`, `maximizePane`, `movePane`, `rotatePanes`, `closePane`,
`openFloat`, `floatConfig`,
`toggleFloats`, `toggleFloating`, `newTab`, `closeTab`, `nextTab`,
`prevTab`, `gotoTab`, `moveTab`, `renameTab`, `breakPane`, `tabs`,
`currentTab`, `buffers`, `showBuffer`, `edit`,
`deleteBuffer`, `killSession`, `detach`, `reloadConfig`, `message`,
`beep` (fail quietly, as Vim's beep: queued `feedkeys` keys dropped),
`invoke(target, { count })` (run an `InvokePre`/`InvokePost` target again),
the visual mode's (`visual.left`, `visual.wordForward`, `visual.top`,
`visual.charwise`, `visual.yank`, `visual.escape`, ...: one for each key of
the table above, taking a count, `visual.down(3)`, where it says so; `visual.searchFor(query, pane?,
backward?)`, `visual.searchPreview`, `visual.searchCancel(pane?)` take the
terminal's pane, as the PDF search does),
`statusLine` (shows or hides a pane's status line, its bottom row:
`statusLine(false)` hides the focused pane's, `statusLine(true, id)` shows
pane `id`'s, `statusLine()` turns it the other way; the content gets or
gives back the row; `temzdf action status-line off`), `sendText`, `paste` (the client's clipboard, or `"primary"`; GUI clients:
terminal clients paste with the terminal's keys; keys, mouse and text that
come after it, typed or fed, wait for the text, at most 10 s, `<C-c>`
gives the paste up), `fontSize` (GUI
clients' font: `fontSize(16)` sets the first font of `guifont` to 16 points
and scales the other sizes given with it, `fontSize("+1")` / `fontSize("-1")`
one point more or less for each, `fontSize()` back to the
configured sizes; terminal clients keep their terminal's font), `feedkeys`, `switchMode`, `exitMode`, `currentMode`, `panes`,
`focusedPane`, `sessionName`) and the page view's (`scrollDown`, `zoomIn`,
`nextMatch`, ...: every action of the PDF table above, taking a count,
`scrollDown(3)`, where it says "counts"), and the searches of a PDF pane (the focused one, else `pane`):
`searchFor(query, pane?)` searches for `query` (the place it starts from
goes on the back history, the first hit is shown once known; `""` clears
the search; `temzdf action search-for needle`); `searchPreview(query,
pane?)` shows the first hit as a query is typed (Vim's incsearch: from where
the preview began; nothing found or empty, back there), and `searchFor` of
it then keeps that hit and puts where the preview began on the back
history; `searchCancel(pane?)` drops the search, a preview's view back
where it began.
Commands named `ns.name` are in a namespace: `action.ns.name()`
(`temzdf action ns.name`), the name camelCased as the others
(`text.get-text` is `action.text.getText`).
`temzdf action NAME ARGS...` runs the same commands from a shell (`temzdf
action split right`), as `temzdf eval` does in JavaScript (`temzdf eval -c
'temzdf.action.split("right")'`, "Running code from the command line"
below). `resizePane("left", 5)` moves a border of the focused
pane five cells left (as tmux's `resize-pane -L 5`), `resizePane("wider",
5)` makes it five cells wider (as Vim's `5<C-w>>`), `resizePane({ width:
40 })` sets its size.
`split` returns the new pane and also takes an object: `split({ side:
"bottom", buffer: b, height: 1, pane: p })` splits pane `p` (the focused
one by default) and shows buffer `b` there (else what the split pane shows);
`width` (a split to the side) or `height` (up or down), in cells or `"N%"`
of the screen, makes the new pane that size and keeps it so (as Vim's
`winfixwidth` / `winfixheight`: resizing the screen and `equalizePanes`
leave it, `resizePane` and dragging its border change it; it may be smaller
than other panes can be). `scope: "screen"` (or `split("right",
"screen")`) puts the new pane at that edge of the whole screen instead.
`equalizePanes("width" | "height")` makes only the widths or the heights
the same. `focusPane(id)` focuses a pane, going to its tab page.
`panes()` gives each pane's `rect` (in cells from the screen's top left,
its status line included, a float's frame not).

## Running code from the command line

`temzdf eval` runs JavaScript or TypeScript in a running session's script
host (as Neovim's `--remote-expr` or `emacsclient --eval`): the way to
drive a session, or ask it something, from a shell.

```sh
temzdf eval -p -c 'temzdf.action.panes().length'   # prints 2
temzdf eval -c 'temzdf.action.split("right")'
temzdf eval -c 'const p = temzdf.action.panes()' -c 'console.log(p.map((x) => x.kind))'
temzdf eval script.ts                               # a file
temzdf eval - < script.ts                           # standard input
temzdf eval -s NAME ...   # session NAME (else the one this runs in, else the only one)
```

- The code runs as a dispatched task: `await` works. It sees one name of
  its own, `temzdf` (what `import * as temzdf from "temzdf"` gives),
  whose `action` and `atomic` are the task's (`ctx.action`, `ctx.atomic`),
  so `temzdf.action.*` works after an `await` too; the rest of the API
  (`o`, `keymap`, `on`, `feedkeys`, ...) wants a context, as in a task:
  `temzdf.atomic(() => temzdf.o.timeoutlen)`. Other shipped modules come
  by `await import("temzdf/ff")`; `import` statements work as well (a
  file's relative ones from its directory, others' from the current
  one), and `import { action } from "temzdf"` gives the task's too, so a
  file can be written with the editor's types. TypeScript is stripped of
  its types, as the configuration is.
- Each `-c` runs in turn, stopping at the first that fails; what one
  declares at its top level (`const`, `let`, functions, classes, imports)
  the later ones see, as a browser console's inputs do. A FILE or `-c`,
  not both. Declarations last for that one `temzdf eval`; globals
  (`globalThis.x = 1`) stay until the script host restarts.
- Output as Node's: `console.log`, `info` and `debug` print to stdout,
  `console.error` and `warn` to stderr (the eval's own: the session's log
  keeps the configuration's), when the code ends. `-p` prints the last
  value (of the last statement, when it is an expression; a Promise
  awaited) as JSON, `undefined` for undefined and functions.
- An exception: its message and where on stderr (`-c 2: Error: boom` and
  its stack, `FILE:LINE:COLUMN`), and the exit code is 1.
- `--timeout SECONDS` (default 10): how long to wait for the session, as
  `temzdf action`'s.

`temzdf ls` lists the sessions by name and state (`detached` or `N
attached`, and `(current)` for the one it runs in); `-v` adds each
server's pid and log file. What a session has open, `temzdf eval` asks:
`temzdf eval -s NAME -p -c 'temzdf.action.buffers().map((b) => b.name)'`.
`temzdf attach [NAME]` attaches to a session (the only one when NAME is
left out); `-c` creates session NAME (with FILE, or a shell) when it does
not exist. `temzdf kill-all-sessions [--force]` ends every session, as
`kill-session` each one.

## Testing scripts

`temzdf/test` writes tests of what keys and scripts do, on QUnit
(`test(name, async (assert, t) => { ... })`, `t.keys("dd")` types keys
and waits for the session), and `temzdf test FILE...` runs each file in
a session of its own and prints TAP. The shipped scripts are tested this
way (`crates/temzdf-script/runtime/**/*.test.ts`); how to write one is in
`doc/dev/testing.md` ("Script tests") for now.

## Terminals without graphics

In a terminal without the kitty graphics protocol, inside tmux or zellij
(not supported since 2026-12-09: temzdf is a multiplexer itself, so run it
outside them; detected from the terminal's XTVERSION answer, not from
`TMUX` or `ZELLIJ`), or with `TERMPIX_GRAPHICS=off`, the client runs as
text only: terminal panes, the
status lines, borders and messages work; a PDF pane shows "PDF viewer
disabled (no kitty graphics protocol support)" in its middle, and a
message at the start (until the next key) says why. When a pane gets
images later (a program in a terminal pane shows one, a PDF pane opens),
a message names it, once until its images go and come back, at most one
message every five seconds. Only that client is affected: a client in a
terminal with graphics attached to the same session sees everything.

## Environment

Settings a client needs before it talks to a session are environment
variables, as are a few the session and its panes read or set:

| Variable | |
|---|---|
| `TERMPIX_BACKEND` | `layered` or `composited`: how frames reach the terminal (default: detected) |
| `TERMPIX_MEDIUM` | `direct`, `shm` or `file`: how pixels are transferred (default: detected; `direct` mimics SSH) |
| `TERMPIX_GRAPHICS` | `off`: run as in a terminal without the kitty graphics protocol (text only; see "Terminals without graphics" above) |
| `TEMZDF_ZLIB_LEVEL` | zlib level (0-9) of inline transfers, default 2 (do not use 1 with Ghostty 1.3.1, see doc/terminals/terminal-compat.md) |
| `TEMZDF_LOG_DIR` | where logs go (default `$XDG_STATE_HOME/temzdf`; on Windows without `XDG_STATE_HOME`, `%LOCALAPPDATA%\temzdf\state`, as are the swap and undo directories): `temzdf.log` for viewers and clients, `NAME.log` for session NAME. Logs are the user's alone (0600; they name the files opened and the sessions' sockets); the directory is made 0700, and the default one is made so if it is not |
| `TEMZDF_PIXELS` | `shared` (default) or `socket`: how a client takes frames' pixels from the session, in shared memory or inside the messages (`doc/design/session-server.md`); always inside the messages on Windows |
| `TEMZDF_TIMING` | set: the session server and clients log how long frames take (`timing:` lines; `scripts/timing.sh`, `doc/dev/performance.md`) |
| `TEMZDF_GUI` | the `temzdf-gui` that `temzdf ls-fonts` runs (default: next to `temzdf`, else on `PATH`) |
| `TEMZDF_SESSION_NAME` | set by a session in its panes' programs: the session `temzdf copy`, `paste`, `eval`, `action` and `ls-fonts` run in talk to |
| `XDG_RUNTIME_DIR` | where sessions' sockets go (else the per-user temporary directory on macOS, `<temp dir>/temzdf-<uid>` on other Unix, `%LOCALAPPDATA%` on Windows) |
| `SHELL` (`COMSPEC` on Windows) | the shell a new terminal pane runs (default `/bin/sh`, `cmd.exe`) |
| `TERMPIX_TRACE` | `FILE`: record every byte written to the terminal there (`doc/dev/debugging.md`) |

`temzdf ls-fonts` shows the fonts GUI clients use, as `wezterm ls-fonts`
does: each font of `guifont` and `guifontwide` with its file (`<built-in>`
for the bundled ones) or `not found`, and the fallbacks after them. It
takes the lists of the configuration, of `-s NAME` (or of the session it
runs in, as changed there), or `--font NAME[:SIZE]` given (repeated;
`--font-wide` likewise). `--text TEXT` shows the font of each character of
TEXT, `--list-system` every font available. It needs `temzdf-gui`, which
has the fonts built in.
