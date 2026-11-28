# Workspaces

A workspace is a bundle of tab pages. Decided with the user on
2026-11-28; **(user)** marks the user's decisions. So far only the
core's data structures are ready for it: there is one workspace, and
scripts see nothing of it but its variables.

## The model

- Session > workspace > tab page > pane **(user)**, and buffers are
  shared by every workspace **(user)**: the same shape as herdr's and
  WezTerm's workspaces, which were looked at.
- A workspace is a container **(user)**:
  `Workspace { id, name, tabs, tab, floats }`
  (`crates/temzdf-server/src/session/workspaces.rs`), held as
  `Session { workspaces, workspace, .. }`. WezTerm makes a workspace a
  label on its windows instead; a container keeps each workspace's current
  tab page and floats with it, so switching workspaces needs no search for
  what belongs to which.
- The session has exactly one workspace for now (the default one), holding
  every tab page **(user)**. Nothing creates, switches, lists or names
  workspaces yet **(user)**.
- Every tab page keeps its own layout, focus, tiled focus and whether its
  floats are hidden in its `Tab`, the current one included **(user)**.
  Before, the current tab page's state lived in the session's fields and
  the others' in `Tab.saved`, swapped on switching (as Vim keeps the
  current tab page's windows in globals). Another level above it would
  have meant swapping workspaces too, and every function that works on a
  tab page that is not current had to swap it in first (closing a pane of
  another tab page, a document opening into the tab page that asked for
  it); now they work on that tab page directly.
- The floats belong to a workspace **(user)**: one stack per workspace,
  and a float on every tab page (`tabpage: -1`) is on every tab page of
  its workspace.
- The current workspace is the session's, the same for every client, as
  the current tab page is **(user)**. WezTerm gives each client (window)
  its own. Code reaches it only through `cur_ws()` and `cur_ws_mut()`
  (and the current tab page through `cur_tab()` and `cur_tab_mut()`), so
  that making it each client's later changes those functions only
  **(user)**.
- Ids: tab page ids (`TabId`) stay numbered across the whole session, so
  tab page variables (`VarOwner::Tab`) keep working; workspace ids
  (`WorkspaceId`) are numbered the same way **(user)**. Panes, their ids,
  buffers, the mouse state, `visual`, options, registers, storage, the
  script host, modes and highlights stay the session's **(user)**.
- A workspace has variables, as buffers, panes and tab pages do
  (`getVar("workspace", name)`, `VarOwner::Workspace`; decided with the
  user on 2026-11-28, for the working directories of `:cd`). Only the current workspace's are
  reached: `id` is refused until something names workspaces.
- What counts every pane counts every workspace's: a terminal's size (the
  largest pane showing it), whether a pane is shown anywhere, laying out
  the panes and the floats. What answers in tab page numbers (`tabs()`,
  `focusPane`, `break-pane`, `toggleFloating`, the tab line, closing a
  pane of another tab page) looks at the current workspace only: a pane of
  another workspace has no tab page number there.

## Not decided yet

- How to switch workspaces, and the actions that create, close, rename and
  list them.
- How scripts count tab pages: within the current workspace (as now), or
  across all of them.
- Whether each client gets its own current workspace.
- Floats shown on every workspace.
- How the tab line shows the workspace.
- What happens to a pane of another workspace closed by id (today it is
  looked for in the current workspace only), and to a document still
  opening for a tab page of a workspace that is no longer current.
