import { action, openPrompt } from "temzdf";
import { PROMPT_TYPE_VAR, command } from "temzdf/command";
import history from "temzdf/history";

// An Ex command line in any pane (<C-b>: from the normal mode): a prompt
// (openPrompt) one row high below the pane, marked as one (PROMPT_TYPE_VAR
// "cmdline"); <CR> keeps its line in the history (temzdf/history) and runs
// it with command.execute once the focus is back on the pane, so the
// commands' `when` sees that pane. Errors are shown as the mapping's.
export function openCommandLine(): void {
  const p = openPrompt({
    prompt: ":",
    onLine: (line) => {
      history.add("cmdline", line);
      command.execute(line);
    },
  });
  if (p !== undefined) action.setVar("buffer", PROMPT_TYPE_VAR, "cmdline", p.buffer);
}
