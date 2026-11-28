# Scripts' storage

A key-value store any script module can use (`temzdf/storage`,
`crates/temzdf-script/runtime/storage.ts`, the server's half in
`crates/temzdf-server/src/session/storage.rs`), shaped as browsers'
extension `storage` API. The prompt history (`doc/design/prompt-history.md`)
is its first user. Decided with the user on 2026-11-28; **(user)** marks
the user's decisions.

## The API

- **Shaped as browsers' `storage` API** **(user)**: `storage.session` and
  `storage.local`, each a set of namespaces whose `StorageArea` has
  `get`, `set`, `remove` and `clear`, every method returning a Promise.
  The configuration language is JavaScript, so the browsers' shape is the
  one script authors know; the extension API is asynchronous, unlike Web
  Storage (`localStorage`), which is synchronous and stops the page while
  it reads.
- **Two areas** **(user)**:
  - `session`: the server's memory. It outlives configuration reloads and
    script host restarts, and goes with the session.
  - `local`: on disk, kept across sessions.
- **Namespaces are required** **(user)**:
  `storage.local.namespace("builtin-history")` returns a `StorageArea`
  synchronously and reads nothing yet. Names are ASCII letters, digits,
  `-`, `_` and `.`; anything else throws. Any module may read any
  namespace: namespaces keep modules from colliding, they do not isolate
  them.
- **The methods take and give what browsers' do** **(user)**:
  - `get(keys?)`: one key, a list of keys, an object of keys and their
    defaults, or nothing (everything); an object back, without the keys
    not there;
  - `set(items)`, `remove(keys)` (one key or a list), `clear()` (that
    namespace only).
- **Values are what JSON holds** **(user)**: strings, finite numbers,
  booleans, null, arrays and plain objects. `undefined`, functions,
  `Date`, `Map` and the like are refused (the Promise is rejected), as are
  `NaN`, the infinities, holes in arrays and cycles.
- **Left out** **(user)**: `onChanged`, `getBytesInUse` and the browsers'
  other methods, `storage.sync`, a command line to look at or clear what
  is stored, a setting for the limit, and moving the existing modules'
  state onto it.

## `storage.local`

- **One store shared by every running session** **(user)**:
  - `get` reads the file every time;
  - a write (`set`, `remove`, `clear`) takes the namespace's lock, reads
    the file, changes only the keys it names and writes it back. Sessions
    writing different keys keep each other's; for one key, the last write
    wins.
- **Where**: `state_dir()/storage/NAMESPACE.json` (`state_dir` in
  `crates/temzdf-protocol/src/session.rs`) **(user)**.
- **The user's alone** **(user)**: the files 0600, the directory 0700, the
  temporary file 0600 from its creation, all written by the session's
  `write_private` (`crates/temzdf-server/src/session/files.rs`, which swap
  and undo files use too): the directory made, the bytes written to
  `PATH.tmp`, synced and renamed over the file.
- **The lock** is a file of its own, `NAMESPACE.json.lock` (0600), locked
  exclusively with the standard library's `File::lock`. The data file
  cannot hold it, since a write replaces it by renaming. Writes happen
  under the lock, so the fixed name `PATH.tmp` is never written by two
  sessions at once.
- **Pretty** **(user)**: written with two-space indents
  (`serde_json::to_string_pretty`), not on one line, so that a person can
  read and edit it.
- **At most 10 MB per namespace** **(user)**, counted on the pretty
  text (built as 10 MiB, 10 485 760 bytes): a `set` that would go beyond
  is rejected and nothing is written. `storage.session` has the same
  limit.
- **A broken file** **(user)** (not JSON, or JSON that is not an object)
  is moved to `NAMESPACE.json.broken` (`.broken.1`, `.broken.2`, ... when
  taken), the namespace goes on empty, and a message (as
  `action.message` shows one) says where it went.
- **`--clean`** **(user)**: `storage.local` neither reads nor writes the
  disk and is kept in the server's memory as `storage.session` is, as
  Neovim's `--clean` leaves ShaDa alone.

How it is built (not decided with the user):

- The scripts call the actions `storage.get`, `storage.set`,
  `storage.remove` and `storage.clear` (`{ area, namespace, ... }`,
  declared in `crates/temzdf-script/ts-types/temzdf-actions.d.ts`), each
  from a dispatched task of its own. So the API works anywhere, also after
  an `await` where the plain `action` has no context, and the session's
  tests (`t.keys`, `t.settle`) wait for the calls under way.
- Items, keys and `get`'s answer cross the action as JSON text: the
  session's answers otherwise reach scripts with their nulls as
  `undefined`, and a stored `null` must come back as `null`. The server
  keeps `serde_json` values, so whole numbers are written as `1`, not
  `1.0`; object keys are written sorted.
- `storage.session` answers at once. `storage.local`'s files are read and
  written on one thread per session, in the order asked, so that the
  server does not wait for the disk; the answer is a Promise
  (`{ "$promise": n }`) settled when the thread's result comes back as a
  session event. A result for a script host replaced meanwhile is
  dropped.
- A `get` without a file makes nothing (no directory, no lock file).
- `storage.local` is also kept in memory where no state directory exists
  and in the server's unit tests (which set their own directory), and in
  frames rendered headless (`--render-frame`), which keep nothing.
