# Prompt history

The prompts' line history: the lines run in the Vim mode's `:`, `/` and
`?`, `<C-b>:` and the commands finder's `edit`, brought back with
`<Up>`/`<Down>` and `<C-p>`/`<C-n>`. Decided with the user on 2026-11-28;
**(user)** marks the user's decisions. Built in two stages
(`crates/temzdf-script/runtime/history.ts`, the module `temzdf/history`):
stage 1 in the script host's memory, stage 2 kept in the scripts' storage
(`doc/design/storage.md`).

## Stage 1: in the script host's memory

- The history is **a script module** (`temzdf/history`), kept in the
  script host's memory **(user)**: in stage 1 reloading the configuration
  or restarting the script host started it empty (Vim loses its history
  too when it is killed or crashes before writing viminfo); keeping it in
  the scripts kept the server unchanged, and stage 2 makes it last.
- Lines are kept **by namespace**, which every call names **(user)**:
  `cmdline` (`:`, `<C-b>:`, the finder's `edit`) and `search` (`/` and
  `?` together, as Vim's search history). The namespace of a prompt is its
  `promptType` (below), as it is.
- **The API** **(user)**:
  - `history.add(ns, line)`: an empty or blank line is not kept; the same
    line already there is moved to the front; the oldest beyond `maxCount`
    go.
  - `history.list(ns)`: the lines, the newest first, a copy.
  - `history.set(ns, lines)`: replaces them as given, without tidying
    (empty lines, repeats and more than `maxCount` stay; `maxCount`
    applies at the next `add`), so a script can restore what it saved.
  - `history.options.maxCount` (1000) and
    `history.options.namespaces[ns].maxCount` (the namespace's own, over
    it), shaped as `vim.options`.
- **Recording** **(user)**: no hook, and `openPrompt` unchanged. Each
  prompt calls `history.add` first in its own `onLine`, so recording asks
  nothing of the prompt API. A line cancelled with `<Esc>` is not kept
  (`onLine` is not called), nor a line a script runs with
  `command.execute`.
- **`promptType`** **(user)**: the buffer variable telling what a prompt
  is for (`PROMPT_TYPE_VAR` in `temzdf/command`), `"cmdline"` or
  `"search"`, replacing the earlier `cmdline` variable (`":"`, `"/"`,
  `"?"`). A general variable rather than one for the command line, so that
  mappings can differ by the kind of prompt (`when`); the direction of a
  search is the Vim mode's own business and stays there.
  `isCmdline()` keeps its name: `promptType() === "cmdline"`.

## The keys

In the namespace `builtin-history` (`history.enable()`, the defaults
enable it), in the modes `vim/cmdline` and `input` (as completion's), only
in prompts with a `promptType` **(user)**.

- `<Up>`/`<Down>` **(user)**: the line as it was when the walk began is
  the prefix; only the lines starting with it are gone through. The line
  found replaces the cursor's line, the cursor at its end. With no older
  match nothing happens; past the newest the line typed comes back. Once
  the line is edited (it differs from what was put in), the walk is over:
  the next `<Up>` starts from the newest with that line as the prefix.
- `<C-p>`/`<C-n>` **(user)**: while a completion runs, they select its
  candidates as before; otherwise they go through every line (`<C-p>`
  older). In prompts with a `promptType` completion no longer starts on
  `<C-n>`/`<C-p>` (`<Tab>` starts it in the command line); in
  `vim/insert` and `edit` nothing changed.
- The walk (its place, the line typed, the line last put in) is kept by
  prompt buffer and dropped when the buffer goes (`BufferDeleted`).

How it is built (not decided with the user):

- `<Up>`/`<Down>` have priority 1, over the `input` mode's own.
- `<C-p>`/`<C-n>` have priority -1, below completion's (0), whose `when`
  is `active() || promptType(ctx) === undefined`: completion keeps them
  while it runs and outside prompts, and leaves them to the history
  otherwise, whatever order the keysets were enabled in. The history
  module does not import completion (that would make a cycle of modules
  through `temzdf/ff/builtin`, whose commands finder records lines).
- One place in the namespace's lines is kept for both pairs of keys:
  `<Up>`/`<Down>` skip to the next line matching the prefix, `<C-p>`/
  `<C-n>` step to the next line.
- Stage 1 leaves out `q:`/`q/`, the history as completion candidates and
  the searches outside the Vim mode (`runtime/lib/search.ts`).

## Stage 2: kept in the scripts' storage

Decided with the user on 2026-11-28, with the storage itself
(`temzdf/storage`, `doc/design/storage.md`): browsers' `storage.session`
and `storage.local`, the history its first user.

- **Where** **(user)**: `history.options.storage` (the fallback, `"local"`
  by default) and `history.options.namespaces[ns].storage` choose, by
  namespace:
  - `"local"`: on disk (`storage.local`), shared by every session and
    kept across sessions;
  - `"session"`: across configuration reloads, not on disk
    (`storage.session`);
  - `"none"`: in the script host's memory only, as in stage 1.
- **What** **(user)**: the storage namespace `builtin-history`, a key per
  history namespace (`cmdline`, `search`), its value the lines, the newest
  first.
- **Read, merge, write** **(user)**: `add` changes the lines in memory
  first, as in stage 1, so that `<Up>` has the line at once. Then,
  asynchronously, it reads the stored lines (other sessions may have added
  some), adds the line to them alike (to the front, the same line removed,
  cut at `maxCount`), writes them back and takes the result as the lines
  in memory. A session's reads and writes go one after another (a chain
  of Promises).
- **`history.enable()` reads the stored lines** **(user)**; until they
  are in, the history works from memory alone, and the lines added
  meanwhile stay the newest when they come.
- **`set(ns, lines)`** writes the lines to the storage as they are, not
  tidied **(user)**.
- **Failures** (a namespace beyond the storage's limit, a file that
  cannot be written) never stop the history: a message says so once
  **(user)**.

How it is built (not decided with the user):

- The steps run in dispatched tasks (one waiting for each), so the
  session's tests wait for them; the storage's own calls are dispatched
  as well (`doc/design/storage.md`).
- A step's result replaces the lines in memory only when no other step
  is queued after it: a later one had lines added that the earlier result
  lacks, and its own result has them.
- `enable()` schedules the read (`schedule`), so that it runs once the
  configuration has run and `history.options` set there count: the areas
  no namespace uses are not read. Nothing is dispatched while the
  configuration loads.
- Lines added before the stored ones come in are kept in front of them;
  the merge is not written back (each `add` writes its own line).
