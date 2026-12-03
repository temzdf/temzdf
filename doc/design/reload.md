# Auto-reload

LaTeX rebuilds rewrite the PDF repeatedly. The viewer must reload automatically
and keep the reader where they were. The design borrows ideas (not code) from
Skim (BSD-3, `SKFileUpdateChecker.m`, `SKMainDocument.m`,
`SKMainWindowController.m`) and Okular (GPL-2.0+, `part/part.cpp`,
`core/document.h`), whose behaviour is the reference for "correct".

## What they do

| Aspect | Skim | Okular |
|---|---|---|
| Watcher | GCD vnode source on the file (DELETE/RENAME/WRITE); after delete, polls the path every 2 s and re-arms | `KDirWatch` on the file (and symlink target); parent-dir events detect recreation; re-arms the watch |
| Debounce | none | trailing 750 ms single-shot timer |
| Completeness | `%%EOF` within the last 1024 bytes | none, just try to open |
| Failure | do nothing; next write event retries | retry every 750 ms, unbounded; no error box while reloading |
| Swap | parse new document first, old one stays visible | close, then open ("Reloading..." and a blank view in between) |
| Position | top-left of the visible area as a point in page coordinates | page nearest the centre + centre in normalized page coords (`DocumentViewport::rePos`) |
| Page count shrinks | clamp to last page, drop the point | clamp to last page, keep normalized offset |
| Other state | keeps outline expansion, snapshots; clears search results and history | keeps rotation, sidebar, TOC expansion; clears search text |

## Our design

1. **Watch path, not inode.** Use `notify` on the file and its parent directory.
   On delete, create, or rename-over (latexmk), re-arm by path. Also watch the
   symlink target if the path is a symlink.
2. **Debounce + pre-check + retry.** Trailing debounce (default ~200 ms,
   configurable). Before opening, require `%%EOF` in the last 1024 bytes. If
   opening still fails, retry with a timer; never show an error popup while
   retrying, only a "Reloading..." status.
3. **Open, then swap.** The new `Document` is opened on the doc thread while the
   old one stays on screen. Swap only after success.
4. **Open a snapshot.** MuPDF reads pages lazily, so a document opened from
   the file reads it again for every page loaded later; while TeX rewrites
   the file, those pages came from a mix of two versions ("found object X
   instead of Y", or another page after xref repair). The file is read whole
   and opened from memory (`pdf::open`): an open document never touches the
   file again. It costs the PDF's size in memory, twice: the document
   thread's MuPDF copy, and the bytes kept for the search thread until it
   opens its own MuPDF copy from them (MuPDF copies the bytes it opens; the
   `mupdf` crate cannot open a document on a shared buffer). An idle search
   thread lets go of a version a reload replaced. While a reload opens the
   new version, the old one is held as well.
5. **Viewport.** Save page index + normalized (0..1) top-left of the viewport within
   that page + zoom + horizontal offset. Restore using the *new* page geometry so
   small page-size changes still land correctly. If the page count shrinks, clamp
   to the last page and keep the normalized offset.
6. **Other state.** Keep sidebar visibility/selection, outline expansion (matched
   by title path) and navigation history (clamped). Keep the search query and
   re-run it on the new document. Clear the text selection.
7. **No SyncTeX anchoring.** Planned as an option (inverse-search the viewport
   before the reload, forward-search the result after it) and tried on
   2026-10-25 with a real latexmk rebuild. It was dropped. When text is inserted
   above the anchor, which is exactly when position-based restore drifts, the
   recorded line number points at different text in the edited source. Also,
   pdfTeX finishes the PDF before it writes `.synctex.gz`, so the reload can see
   stale SyncTeX data. Editor-driven forward search after each successful
   compile (e.g. a vimtex compiler callback running `temzdf --forward`) solves
   the real problem, because the editor knows the cursor in the *new* source.
8. **Text anchoring (opt-in, `o.reloadanchor = "text"`).** Before the swap,
   remember the line nearest a third of the way down the screen (at least 8
   alphanumeric characters), its neighbouring lines, its doc y and its screen y.
   The position-based restore happens first. Once the pages within two of the
   old page have loaded (or after 2 s), look for lines with exactly that text,
   prefer the one whose neighbours also match, then the one nearest the old doc
   y, and scroll so it is back at its old screen y. No match keeps the
   position-based restore. Any key, click or scroll before that cancels it, so
   the view never jumps after the reader moved on. Not the default, because
   Skim and Okular restore by position and a changed line silently falls back.

## Tests to keep

Truncated PDF (no `%%EOF`), rename-over, delete-then-recreate, page count
shrinking. Each must keep the viewport and never show an empty view.

## Implementation

| Piece | Where |
|---|---|
| Watcher (parent dir + symlink target, filtered by file name) | `workers::spawn_watcher` |
| `%%EOF` pre-check | `pdf::looks_complete` |
| Debounce 200 ms, retry every 300 ms, give up after 100 attempts until the next change | `ReloadState` in `crates/temzdf-pdfview/src/host.rs` |
| `reload()` (the Vim mode's `:e`): a new watcher replaces the old one (made first), then a reload with no debounce through the same path, whether the file changed or not | `DocumentHost::reload_now` |
| Open-then-swap on the document thread (`DocCmd::Reload` -> `Reloaded` / `ReloadFailed`) | `workers::spawn_document` |
| Position restore (page + fraction of page height, clamp to last page, keep zoom/fit mode/horizontal scroll) | `Viewer::document_replaced` |
| Outline collapse state by title path, selected entry by title, search re-run (current hit restored), selection dropped, history clamped | `PdfPane::before_reload` / `after_reload` |

Generations: the document thread and the viewer both count successful
reloads. Display lists, links and tiles carry the generation they belong to
(`TileKey::generation`, `DocEvent::PageLoaded`), so results computed from the
old file can never be shown after a swap. The search worker opens the bytes
the document thread opened (`workers::Snapshot`, by generation) rather than
the file, so it searches the version the viewer shows (reading the file
itself, it could get a newer one with another page count, and the search
would never complete); requests for another generation are stale and dropped.
The SyncTeX worker reads the `.synctex.gz` again whenever its modification
time or size changed (pdfTeX writes it after the PDF).

Tests: unit tests in `crates/temzdf-pdfview/src/pane.rs` (`reload_*`) and the end-to-end scenario
`tests/e2e/reload.ts` (in-place truncation, rename-over with fewer pages,
delete and recreate).
