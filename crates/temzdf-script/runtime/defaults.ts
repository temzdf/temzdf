// temzdf's default configuration. The script host loads it before the user's
// configuration (`--clean` loads only this). It only enables the shipped
// modules; each defines its mappings (in a namespace of its own) and hooks
// when enabled, and takes them away when disabled, so a configuration
// changes the defaults with `import vim from "temzdf/edit/vim";
// vim.disable();` (or maps over them: its mappings come later and are
// tried first). Built-in modes: `normal` (operating), `terminal`
// (pass-through, terminal panes), `pdf` (PDF panes), `markdown` (Markdown
// viewers' graphics mode), `webview` (web pages), `input` (prompts) and
// `edit` (text panes: typed characters go in), `visual` (a terminal's
// visual mode).
import buffers from "temzdf/buffers";
import preview from "temzdf/preview";
import vim from "temzdf/edit/vim";
import input from "temzdf/mode/input";
import normal from "temzdf/mode/normal";
import pdf from "temzdf/pane/pdf";
import markdown from "temzdf/pane/markdown";
import webview from "temzdf/pane/webview";
import terminal from "temzdf/pane/terminal";
import { commandLine as cmdlineCompletion, keys as completionKeys } from "temzdf/ff/completion";
import { finderCommand, finderKeys } from "temzdf/ff";
import history from "temzdf/history";
import pwd from "temzdf/pwd";

pdf.enable();
terminal.enable();
normal.enable();
input.enable();
buffers.enable();
// Text panes edit as Vim does (temzdf/edit/notepad: without modes).
vim.enable();
// After vim: its text-mode keys (<CR> on a link) are tried first.
markdown.enable();
// Web pages (a prototype): :browser URL, the mode `webview`.
webview.enable();
// :preview FILE: a PDF or Markdown file in its viewer, in the focused pane.
preview.enable();
// Completion's keys in the modes where text is typed: <C-n>/<C-p> select
// (starting a completion, but in prompts with a promptType), <C-y>
// accepts, <C-e> cancels; <Tab>/<S-Tab> in the command line.
completionKeys.enable();
// Ex command names and arguments completed in the command line.
cmdlineCompletion.enable();
// Fuzzy finders: :FF NAME (buffers, lines, commands), and their keys in
// the finder's prompt.
finderCommand.enable();
finderKeys.enable();
// The prompts' history (kept in storage.local): the lines run in :,
// <C-b>: (cmdline) and / ? (search), brought back with <Up>/<Down> (those
// starting as the line) and <C-p>/<C-n> (all) while no completion runs.
history.enable();
// Working directories (:cd, :tcd, :lcd): a pane's own goes to the panes
// split from it.
pwd.enable();
