// temzdf/panes: which pane to go back to, decided from what the session
// records (doc/design/working-directories.md, "The previous pane"). The
// session keeps only the facts, each pane's `useTime` in panes() (when
// it last got the focus, as Emacs' window use time); what counts as the
// previous pane is decided here, so a configuration can decide otherwise.
import { action, isPrompt, promptOrigin } from "temzdf";
import * as z from "zod/mini";
import { check } from "./lib/validate";

/** The pane variable that keeps a pane out of prevPane() (a popup, a
 * finder's list): `action.setVar("pane", "skipFocusBack", true, pane)`. */
const SKIP_FOCUS_BACK = "skipFocusBack";

/** The pane focused last in tab page `tab` (counted from 1; the current
 * one by default), but the focused pane, prompts, panes whose variable
 * `skipFocusBack` is `true` and panes never focused; undefined when there
 * is none. Vim's `winnr("#")`, by the panes' useTime. */
export function prevPane(tab?: number): number | undefined {
  check("prevPane", z.optional(z.number()), tab, "tab");
  const tabs = action.tabs();
  const page = tab === undefined ? tabs.find((t) => t.current) : tabs.find((t) => t.index === tab);
  if (page === undefined) throw new Error(`prevPane: no tab page ${tab}`);
  const inTab = new Set(page.panes);
  let best: { id: number; useTime: number } | undefined;
  for (const p of action.panes()) {
    if (!inTab.has(p.id) || p.focused || p.useTime === undefined) continue;
    if (best !== undefined && p.useTime < best.useTime) continue;
    if (isPrompt(p.buffer) || action.getVar("pane", SKIP_FOCUS_BACK, p.id) === true) continue;
    best = { id: p.id, useTime: p.useTime };
  }
  return best?.id;
}

/** The pane the user works in: the focused pane, or while a prompt is
 * focused the pane it was opened from (`promptOrigin()`, when it is still
 * there); undefined when there is none. What the `action.*` defaults act
 * on is the focused pane; code run from a prompt (completing a file name)
 * passes this instead. Vim's `prevwin_curwin()`. */
export function contextPane(): number | undefined {
  const focused = action.focusedPane();
  if (focused === undefined || !isPrompt()) return focused;
  const origin = promptOrigin();
  return origin !== undefined && action.panes().some((p) => p.id === origin) ? origin : undefined;
}
