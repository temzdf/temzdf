# Documents

Every document under `doc/`, by kind. Start with
[architecture.md](architecture.md). `scripts/check-docs.ts` (run by
`cargo xtask check`) checks that each one is listed here and that paths to
documents written anywhere in the repository exist.

- [architecture.md](architecture.md): overall design, crates, threads, data
  flow, invariants.
- [config.md](config.md): the configuration (JavaScript/TypeScript), for
  users: modes, key notation, default mappings, options, commands,
  environment variables. Keep it in sync with
  `crates/temzdf-script/runtime/defaults.ts` and the command registry in
  `crates/temzdf-server/src/session/commands.rs`.

## Design (`design/`)

How the parts that exist are built, and what was decided with the user on
the way, with the reasons.

- [design/session-server.md](design/session-server.md): the session server
  (tmux-like; terminal, PDF and later web panes), clients, the scene
  protocol, shared documents, the crate layout, tab pages.
- [design/workspaces.md](design/workspaces.md): workspaces, bundles of tab
  pages: the model decided so far (one workspace; the core's data
  structures) and what is still open.
- [design/scripting.md](design/scripting.md): the scripting and
  configuration design: where scripts run, the execution model, commands,
  modes, hooks, buffers, layout.
- [design/script-host.md](design/script-host.md): the script host
  (QuickJS in WebAssembly, run in the server): the sandbox, its protocol
  and API.
- [design/keymaps.md](design/keymaps.md): the key mapping system: modes,
  conditions on mappings (`when`), namespaces, transient modes (submodes).
- [design/completion.md](design/completion.md): completion and fuzzy
  finding for scripts, a draft (nothing built): the skeleton shared with
  fuzzy finders (items, the pipeline, the list buffer, actions, modules
  `temzdf/ff`), completion sources (`findContext`, the anchor), how
  sources mix (groups), matching speed in the script host.
- [design/floating-panes.md](design/floating-panes.md): floating panes,
  and bars on panes and the window.
- [design/tui-panes.md](design/tui-panes.md): script-made TUI panes, a
  draft (nothing built): styled text, a minimal layout, keyed updates,
  which libraries were looked at.
- [design/text-editor.md](design/text-editor.md): the text editor
  framework's specification (built in part, `crates/temzdf-texteditor`):
  positions, cursor and
  selection, primitives, search, decorations, undo, events, what hooks may
  do, key input, base modes, files, drawing; editors such as Vim are
  scripts.
- [design/vim-mode.md](design/vim-mode.md): the Vim mode for text panes,
  a script on the text editor framework (`temzdf/edit/vim`): how it is
  built, its differences from Vim, its tests.
- [design/ex-commands.md](design/ex-commands.md): Ex commands scripts
  define (`command.add`, `command.execute`): matching, ranges, `|`.
- [design/webview.md](design/webview.md): webview panes, a prototype
  (`:browser URL`): a headless Chromium of the user's over the DevTools
  protocol through a pipe, its frames as images.
- [design/markdown-viewer.md](design/markdown-viewer.md): the Markdown
  viewer: its text and graphics modes, the shared document, math as text.
- [design/registers.md](design/registers.md): registers and the copy
  history kept by the session (every pane's copies, Vim's registers as
  queries of it, the system clipboard read asynchronously, `temzdf
  copy`/`paste`).
- [design/prompt-history.md](design/prompt-history.md): the prompts'
  line history (`temzdf/history`): namespaces, the API, recording in
  `onLine`, `promptType`, the keys, and stage 2 kept by the server.
- [design/working-directories.md](design/working-directories.md): the
  previous pane (`useTime`, `temzdf/panes`), the pane a new pane came
  from (`PaneOpened`'s `from`), `startDir` and `stdpath()`, and the
  working directories of `:cd`, `:tcd` and `:lcd` (`temzdf/pwd`).
- [design/storage.md](design/storage.md): the scripts' key-value
  storage (`temzdf/storage`): browsers' `storage` API, `storage.session`
  and `storage.local` shared by every session, the files, the limit, broken
  files, `--clean`.
- [design/dot-repeat.md](design/dot-repeat.md): Vim's `.` for the text
  editor, an earlier draft superseded in part (`.` is built in the Vim
  script, `repeatLast`): recorded as actions, units, `repeat.set`, nesting.
- [design/gui-client.md](design/gui-client.md): the native GUI client
  (`temzdf-gui`): the design, the decisions and how it was built.
- [design/reload.md](design/reload.md): auto-reload (learned from Skim and
  Okular).
- [design/synctex.md](design/synctex.md): SyncTeX forward and inverse
  search, editor setup, the vendored parser.

## Terminals and platforms (`terminals/`)

What terminals and operating systems do, and what we rely on.

- [terminals/terminal-compat.md](terminals/terminal-compat.md):
  per-terminal support matrix and known bugs (record new findings here).
- [terminals/kitty-protocol.md](terminals/kitty-protocol.md): the parts of
  the kitty graphics protocol we rely on.
- [terminals/input.md](terminals/input.md): mouse and keyboard reporting
  modes, smooth scrolling.
- [terminals/macos.md](terminals/macos.md): macOS specifics, verification
  results, and how to drive GUI terminals there.
- [terminals/conpty.md](terminals/conpty.md): what Windows' pseudoconsole
  (ConPTY) passes, drops or answers itself (`experiments/conpty/`).

## Development (`dev/`)

How to work on temzdf and where it stands.

- [dev/testing.md](dev/testing.md): how to verify changes without a human
  (unit, simulated terminal, e2e in real terminals, Miri).
- [dev/environment.md](dev/environment.md): the Nix dev shell and its
  variants, the shipped scripts' npm packages, script development (Biome,
  the TypeScript declarations), running Miri.
- [dev/debugging.md](dev/debugging.md): tools for terminal problems
  (probing, input logs, log files, byte traces, overriding detection).
- [dev/building.md](dev/building.md): builds without Nix, the fonts
  `temzdf-gui` embeds, `nix build` and CI.
- [dev/performance.md](dev/performance.md): measurements (raster pool,
  display lists, transfer, the session socket) and the benchmarks to rerun.
- [dev/known-issues.md](dev/known-issues.md): problems known and left in
  place, why, and what a fix would take. Planned work is in `todo.md`.

## Surveys (`survey/`)

Research done before deciding (libraries, prior art, experiments), as of
when it was written; most of it came from the former `research/notes`
branch (design notes and research lived there until it was merged in on
2026-10-27). The decisions taken from it are in the design documents.

- [survey/research.md](survey/research.md): the library survey and why
  each dependency was chosen.
- [survey/windows-port.md](survey/windows-port.md): porting to Windows:
  what does not work there and what could replace it, the tests and
  tooling, Windows end-to-end tests in a VM (vitro).
- [survey/multiplexer.md](survey/multiplexer.md): what a terminal
  multiplexer can reuse (tmux, zellij, libraries).
- [survey/gui-stack.md](survey/gui-stack.md): GUI toolkits for the GUI
  client.
- [survey/config-language.md](survey/config-language.md): configuration
  languages (its Lua pick was superseded by JavaScript/TypeScript,
  `doc/design/scripting.md`).
- [survey/markdown-viewer.md](survey/markdown-viewer.md) and
  [survey/webview-viewer.md](survey/webview-viewer.md): previewers on
  `termpix` (Markdown, web pages); the Blitz spike for the Markdown
  viewer's graphics mode (`experiments/blitz-md/`).
- [survey/text-editor.md](survey/text-editor.md): an embedded text editor:
  text and decorations (VS Code, Neovim, Zed), Vim's undo tree, undo files,
  swap files and regular expressions, syntax highlighting and Tree-sitter
  grammars, the editor buffer as a base for script-made panes.
- [survey/script-host-transport.md](survey/script-host-transport.md):
  round trips between scripts and the server, measured for the script host
  over pipes, rquickjs in process, QuickJS in wasmtime and boa, also on one
  core and under a CPU quota (`experiments/script-host-bench/`); boa
  compared with QuickJS in wasmtime for size and containment.
- [survey/script-runtime-apis.md](survey/script-runtime-apis.md): Web
  and Node APIs for the script host: rquickjs crates (`llrt_modules`,
  `wasm-rquickjs`, ...), JavaScript polyfills, what the WASI sandbox
  rules out.
- [survey/tui-renderers.md](survey/tui-renderers.md): renderers for
  script-made TUI panes (Ink, OpenTUI, Silvery, ratatui, termwiz,
  iocraft, ...): getting cells and colours out, images, why temzdf draws
  them itself.
- [survey/plugin-rpc.md](survey/plugin-rpc.md): RPC for plugins in
  other runtimes (Neovim's msgpack-rpc, denops, LSP, Cap'n Proto and
  Cap'n Web, VS Code's extension host, Erlang): closures by id or
  reference, a peer that dies or hangs.
- [survey/pixel-panes.md](survey/pixel-panes.md): panes drawn by other
  processes (plugins, any GUI application): passing GPU buffers and
  reading them back per OS, wgpu's interop, embedded compositors
  (Smithay, blit, term.everything).
- [survey/terminal-queries.md](survey/terminal-queries.md): the queries
  Vim's `term.c` sends to learn about the terminal (ambiguous width,
  colours, DA2, garbage detection) and which would help temzdf.
- [survey/gpu.md](survey/gpu.md): the GPU rasterisation experiment
  (`experiments/gpu-raster/`): why not, and the `vello_cpu` lead.
- [survey/concurrency-checking.md](survey/concurrency-checking.md):
  tools for concurrency bugs (loom, shuttle, Miri and its GenMC mode,
  Kani, static analysers, trace validation) and deterministic simulation
  for the tile schedule's worker pool.
- [survey/lsp-client.md](survey/lsp-client.md): an LSP client on VS
  Code's npm libraries (`vscode-jsonrpc`,
  `vscode-languageserver-protocol`), where its parts would live (Rust or
  scripts), checked against the script host and the editor framework.
- [survey/colour-schemes.md](survey/colour-schemes.md): how editors,
  multiplexers and TUI libraries name styles (highlight groups, faces,
  scopes, colour ids), inherit them, let plugins give defaults, and load,
  switch and override colour schemes, against temzdf's `highlight()`.
