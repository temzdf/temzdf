# Prompt history

The prompts' line history: the lines run in the Vim mode's `:`, `/` and
`?`, `<C-b>:` and the commands finder's `edit`, brought back with
`<Up>`/`<Down>` and `<C-p>`/`<C-n>`. Decided with the user on 2026-11-28;
**(user)** marks the user's decisions. Built in stage 1
(`crates/temzdf-script/runtime/history.ts`, the module `temzdf/history`);
stage 2 is in `todo.md`.

## Stage 1: in the script host's memory

- The history is **a script module** (`temzdf/history`), kept in the
  script host's memory only **(user)**: reloading the configuration or
  restarting the script host starts it empty. Vim loses its history too
  when it is killed or crashes before writing viminfo; keeping it in the
  scripts kept the server unchanged, and stage 2 makes it last.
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

## Stage 2: kept by the server

Not built (`todo.md`). The server keeps a store by namespace, as a
browser's `storage.session` and `storage.local` **(user)**: the module
writes to it as the history changes and reads it when the script host
starts, so the history lasts across configuration reloads; the server
writes it to a file under `state_dir()` to keep it across sessions. A
store as browsers have suits JavaScript, and writing as it changes is more
certain than asking the script host for its state before it stops.
