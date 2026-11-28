// :preview FILE (namespace builtin-preview): a PDF or a Markdown file in
// its viewer, in the focused pane instead of what it shows, as :edit (what
// it showed stays, hidden). A Markdown file opens in the viewer
// (markdown.open, in o.markdownmode), not in the text editor as :edit FILE
// would. Defined when enabled: `import preview from "temzdf/preview";
// preview.enable();` (defaults.ts does).
import { action } from "temzdf";
import { keyset } from "temzdf/keyset";
import pwd from "temzdf/pwd";
import { focusedPaneInfo } from "./lib/panes";

/** The viewer FILE opens in, by its extension; undefined for neither. */
export function previewKind(file: string): "pdf" | "markdown" | undefined {
  const ext = /\.([^./\\]+)$/.exec(file)?.[1]?.toLowerCase();
  if (ext === "pdf") return "pdf";
  if (ext === "md" || ext === "markdown") return "markdown";
  return undefined;
}

/** FILE in its viewer, in the focused pane. */
function preview(name: string): void {
  if (name === "") throw new Error("E32: No file name");
  // Relative to the working directory in effect (temzdf/pwd).
  const file = pwd.resolve(name);
  const kind = previewKind(file);
  if (kind === undefined) throw new Error(`preview: ${file} is neither a PDF nor Markdown`);
  const pane = focusedPaneInfo(action);
  if (pane === undefined) throw new Error("preview: no pane");
  if (kind === "markdown") action.markdown.open(file, { pane: pane.id });
  else action.edit(file);
}

/** `:preview FILE`: a PDF or Markdown file in its viewer, in the focused pane as :edit (namespace builtin-preview). */
export default keyset("builtin-preview", (d) => {
  d.command("preview", (c) => preview(c.args.trim()), {
    desc: "open a PDF or Markdown file in its viewer in this pane",
  });
});
