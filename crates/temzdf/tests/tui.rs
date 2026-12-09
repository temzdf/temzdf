//! temzdf end to end behind a simulated terminal (`tuitest`: Ghostty's
//! terminal emulation, kitty graphics included): sessions, terminal panes,
//! PDF panes, and the session commands. Each test has its own runtime,
//! config, state and log directories, so it never sees the user's sessions.
//! See doc/dev/testing.md.
#![cfg(unix)] // the terminal frontend: Unix only

use std::path::PathBuf;
use std::process::Command;

use tuitest::{Options, Screen, TempDir, Term};

/// temzdf: `TEMZDF_TEST_BIN` where the tests run on another machine than
/// they were built on (scripts/windows-vm.sh test), else cargo's build.
fn bin() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| std::env::var("TEMZDF_TEST_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_temzdf").to_owned()))
}

/// How clients take frames' pixels from the session (`TEMZDF_PIXELS`).
#[derive(Clone, Copy, Debug)]
enum PixelPath {
    /// In shared memory (the default).
    Shared,
    /// Inside the messages on the socket.
    Socket,
}

/// Test body `$f(PixelPath)` run both ways, as `$f::shared` and `$f::socket`
/// (tests whose frames carry pixels: PDF pages, images from programs).
macro_rules! both_pixel_paths {
    ($($f:ident),* $(,)?) => {$(
        mod $f {
            #[test]
            fn shared() {
                super::$f(super::PixelPath::Shared)
            }

            #[test]
            fn socket() {
                super::$f(super::PixelPath::Socket)
            }
        }
    )*};
}

both_pixel_paths!(
    splitting_a_terminal_and_opening_a_pdf_beside_it,
    typed_keys_echo_at_once_while_a_pdf_scrolls,
    a_floating_shell_covers_a_shell_and_a_pdf,
    tabs_switch_by_keys_and_clicks_and_floats_on_all_tabs_follow,
);

/// A test's private environment.
struct Env {
    dir: TempDir,
    pixels: PixelPath,
    /// The temzdf binary [`Env::command`] runs (`bin()`; the `shots` take
    /// another one's).
    bin: String,
}

impl Env {
    fn new(label: &str) -> Self {
        Self::with_pixels(label, PixelPath::Shared)
    }

    /// Clients in it take pixels `pixels`' way.
    fn with_pixels(label: &str, pixels: PixelPath) -> Self {
        let dir = TempDir::new(&format!("{label}-{pixels:?}"));
        for d in ["run", "config", "state", "log", "tmp"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        Self { dir, pixels, bin: bin().into() }
    }

    fn path(&self, sub: &str) -> PathBuf {
        self.dir.path().join(sub)
    }

    fn vars(&self) -> Vec<(String, String)> {
        let d = |s: &str| self.path(s).display().to_string();
        vec![
            ("XDG_RUNTIME_DIR".into(), d("run")),
            ("XDG_CONFIG_HOME".into(), d("config")),
            ("XDG_STATE_HOME".into(), d("state")),
            ("TEMZDF_LOG_DIR".into(), d("log")),
            // Temp-file image transfers go away with the test directory.
            ("TMPDIR".into(), d("tmp")),
            // TEMZDF_TEST_SHELL: another sh, e.g. dash, Ubuntu's (no line
            // editing: typed-ahead input is not shown again after the prompt).
            ("SHELL".into(), std::env::var("TEMZDF_TEST_SHELL").unwrap_or_else(|_| "/bin/sh".into())),
            ("PS1".into(), "$ ".into()),
            // POSIX sh reads this file at startup: no user rc files.
            ("ENV".into(), "/dev/null".into()),
            (
                "TEMZDF_PIXELS".into(),
                match self.pixels {
                    PixelPath::Shared => "shared",
                    PixelPath::Socket => "socket",
                }
                .into(),
            ),
        ]
    }

    fn options(&self) -> Options {
        Options { env: self.vars(), ..Options::default() }
    }

    /// Options whose shell is `script` (run with sh) instead of an interactive sh.
    fn with_shell_script(&self, name: &str, script: &str) -> Options {
        let path = self.path(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut o = self.options();
        o.env.retain(|(k, _)| k != "SHELL");
        o.env.push(("SHELL".into(), path.display().to_string()));
        o
    }

    /// Write the configuration script (`config.ts` or `config.js`).
    fn config(&self, name: &str, text: &str) {
        let dir = self.path("config/temzdf");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
    }

    /// The session server's log (where scripts' `console.log` goes).
    fn log(&self, session: &str) -> String {
        std::fs::read_to_string(self.path(&format!("log/{session}.log"))).unwrap_or_default()
    }

    /// Wait until the session's log satisfies `done`; returns the log.
    fn wait_log(&self, session: &str, what: &str, done: impl Fn(&str) -> bool) -> String {
        let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
        loop {
            let log = self.log(session);
            if done(&log) {
                return log;
            }
            assert!(std::time::Instant::now() < deadline, "waiting for {what} in the log:\n{log}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// The length of the client's log (`temzdf.log`) so far: a mark for
    /// [`Env::wait_complete`].
    fn log_mark(&self) -> usize {
        std::fs::metadata(self.path("log/temzdf.log")).map_or(0, |m| m.len() as usize)
    }

    /// Wait until the client's latest frame is complete (every page in
    /// sight painted) and on the screen, and `done` holds: the client's log
    /// (`temzdf.log`) past `from` bytes (a [`Env::log_mark`]) says so last,
    /// as the e2e harness's `waitComplete` reads it (scripts/e2e/judge.ts). No new line counts
    /// too: the frontend writes one only when a frame shown was incomplete,
    /// before its bytes reach the terminal, so with `done` seeing the new
    /// frame none means it came complete (and frames of text alone never
    /// write one). Images alone do not tell: the Markdown viewer places a
    /// blank stand-in where a strip is not painted yet.
    fn wait_complete(&self, t: &mut Term, from: usize, done: impl Fn(&Screen) -> bool) -> Screen {
        let log = self.path("log/temzdf.log");
        t.wait_for("a complete frame", |s| {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            let last =
                text.get(from..).unwrap_or("").lines().rfind(|l| l.contains("complete frame")).map(str::to_owned);
            done(s) && last.is_none_or(|l| l.contains("complete frame written"))
        });
        // The bytes of the frame logged may still be on their way.
        t.settle(std::time::Duration::from_millis(300))
    }

    /// Do `act` (send keys, run an action), then [`Env::wait_complete`] for
    /// the frames it brings.
    fn complete_after(&self, t: &mut Term, act: impl FnOnce(&mut Term), done: impl Fn(&Screen) -> bool) -> Screen {
        let from = self.log_mark();
        act(t);
        self.wait_complete(t, from, done)
    }

    /// Script output lines (`console.log`) in the session's log.
    fn script_lines(&self, session: &str) -> Vec<String> {
        self.log(session).lines().filter_map(|l| l.strip_prefix("temzdf script [log]: ")).map(str::to_owned).collect()
    }

    /// The temzdf binary with this environment, not inside the session the
    /// tests may run in (`TEMZDF_SESSION_NAME`: temzdf would take that
    /// session for its own), as `tuitest` starts programs.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.envs(self.vars()).env_remove("TEMZDF_SESSION_NAME");
        cmd
    }

    /// `temzdf eval ARGS...` with `stdin`: its stdout, stderr and exit code.
    fn eval(&self, args: &[&str], stdin: &str) -> (String, String, i32) {
        use std::io::Write;
        let mut child = self
            .command()
            .arg("eval")
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (text(&out.stdout), text(&out.stderr), out.status.code().unwrap_or(-1))
    }

    /// The value of `code` in session `session` (`temzdf eval -p`), as JSON.
    fn query(&self, session: &str, code: &str) -> String {
        let (out, err, status) = self.eval(&["-s", session, "-p", "-c", code], "");
        assert_eq!(status, 0, "temzdf eval -c {code:?} failed: {err}");
        out.trim_end().to_owned()
    }

    /// Run a temzdf command (not attached to a terminal) and return its output.
    fn run(&self, args: &[&str]) -> String {
        let out = self.command().args(args).output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "temzdf {args:?} failed: {text}");
        text
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // End whatever server a failed test left running.
        let _ = self.command().args(["kill-all-sessions", "--force"]).output();
    }
}

/// A configuration editing text panes without modes (Notepad), for tests
/// of that editing (the default editor is Vim's).
const NOTEPAD: &str = "import notepad from \"temzdf/edit/notepad\";\nimport vim from \"temzdf/edit/vim\";\nvim.disable();\nnotepad.enable();\n";

fn fixture(name: &str) -> PathBuf {
    temzdf_pdfcore::pdf::fixture(name)
}

/// A shell prompt (`$ `, or `sh-5.3$ ` where PS1 does not get through).
fn is_prompt(line: &str) -> bool {
    // A floating message may cover the rest of the line.
    line.trim_end().ends_with('$') || line.split(' ').next().is_some_and(|w| w.ends_with('$'))
}

/// Whether `row` shows a command's `output`: alone, or right after the
/// prompt when the command was typed before the shell was ready and the
/// shell does not show typed-ahead input again (no line editing: dash,
/// Ubuntu's /bin/sh), so its echo came before the prompt.
fn shows_output(row: &str, output: &str) -> bool {
    row == output || row.strip_prefix("$ ") == Some(output)
}

fn prompt(s: &Screen) -> bool {
    s.lines().iter().any(|l| is_prompt(l))
}

#[test]
fn a_shell_session_runs_commands_and_ends_when_the_shell_exits() {
    let env = Env::new("shell");
    let mut t = Term::spawn(&[bin(), "-s", "t"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("echo hi-$((6*7))\n");
    t.wait_text("hi-42");
    let s = t.screen();
    assert!(s.cursor.is_some(), "the shell's cursor is shown");
    t.type_text("exit\n");
    t.wait_text("[session t ended]");
    assert_eq!(t.wait_exit(), 0);
}

/// The terminal is as before temzdf started: the alternate screen left,
/// mouse reports and the other input modes off, the cursor shown.
fn assert_terminal_put_back(t: &Term) {
    // Alternate screen, any-motion and SGR (pixel) mouse, bracketed paste,
    // focus events.
    for mode in [1049, 1003, 1006, 1016, 2004, 1004] {
        assert!(!t.dec_mode(mode), "mode {mode} still on");
    }
    assert!(t.dec_mode(25), "the cursor is hidden");
}

#[test]
fn sigint_and_sigquit_detach_and_put_the_terminal_back() {
    // Sent from outside (in raw mode Ctrl+C sends none): they end the
    // client as SIGTERM does, which detaches and puts the terminal back.
    for sig in ["INT", "QUIT"] {
        let env = Env::new(&format!("sig{sig}"));
        let mut t = Term::spawn(&[bin(), "-s", "s"], &env.options());
        t.wait_for("the prompt", prompt);
        assert!(t.dec_mode(1049) && t.dec_mode(1003), "the alternate screen and mouse reports are on");
        t.signal(sig);
        let status = t.wait_exit_status();
        assert!(status.signal().is_none() && status.success(), "SIG{sig}: {status:?}");
        assert_terminal_put_back(&t);
        assert!(t.screen().contains("[detached"), "SIG{sig}: detached");
    }
}

#[test]
fn sigterm_while_the_terminal_is_probed_puts_it_back() {
    let env = Env::new("sigprobe");
    let mut t = Term::spawn(&[bin(), "-s", "p"], &env.options());
    // The probe's queries end with DA1. Not interpreted, they get no
    // replies: the client waits for them (up to a second).
    t.wait_raw("the terminal probe", b"\x1b[c");
    t.signal("TERM");
    let status = t.wait_exit_status();
    assert_terminal_put_back(&t);
    // Ended by the signal, as without a handler (not the graceful way out
    // once the client takes input, which would mean the probe was over).
    assert!(status.signal().is_some_and(|s| s.contains("Terminated")), "{status:?}");
}

#[test]
fn ctrl_keys_reach_programs_in_both_keyboard_modes() {
    let env = Env::new("keys");
    // The pane's program shows the bytes it gets: first in legacy mode, then
    // after turning the kitty keyboard protocol on (as fish 4 and neovim do).
    let script = "stty raw -echo; printf 'legacy\\r\\n'; head -c 1 | od -An -c; printf '\\033[>1u'; \
                  printf 'kitty\\r\\n'; head -c 8 | od -An -c; sleep 30";
    let mut t = Term::spawn(&[bin(), "-s", "k"], &env.with_shell_script("keys.sh", script));
    t.wait_text("legacy");
    t.key("C-h");
    t.wait_text("kitty");
    t.key("C-h");
    let s = t.wait_for("the kitty encoding", |s| s.contains("u"));
    let text = s.text();
    assert!(text.contains("\\b"), "legacy C-h is 0x08:\n{text}");
    assert!(text.contains("033   [   1   0   4   ;   5   u"), "kitty C-h is CSI 104;5u:\n{text}");
}

#[test]
fn the_cursor_stays_at_the_prompt_while_a_program_rewrites_the_line_above() {
    // A progress line above a prompt, as a Python script printing
    // "\033[1A\r\033[2Kline 1: N\033[1B\r" every 0.1 s does (user report):
    // the cursor blinked between the end of that line and the prompt.
    let env = Env::new("cursor");
    let script = "printf 'line 1\\ninput> '; i=0; while [ $i -lt 10 ]; do \
                  printf '\\033[1A\\r\\033[2Kline 1: %d\\033[1B\\r' $i; sleep 0.1; i=$((i+1)); done; sleep 30";
    let trace = env.path("trace.bin");
    let mut opts = env.with_shell_script("progress.sh", script);
    opts.env.push(("TERMPIX_TRACE".into(), trace.display().to_string()));
    let mut t = Term::spawn(&[bin(), "-s", "c"], &opts);
    t.wait_text("line 1: 9");
    // Everything temzdf wrote to the terminal, through a terminal that notes
    // where the cursor showed whenever it may have drawn the screen.
    let bytes = std::fs::read(&trace).unwrap();
    let g = termpix::geom::Geometry { cols: 100, rows: 30, cell: termpix::geom::CellSize { width: 10, height: 20 } };
    let mut term = termpix::mock::MockTerminal::new(g, [0, 0, 0, 255]);
    term.feed(&bytes);
    let shown = term.take_shown_cursors();
    // Each rewrite ends at the start of the prompt line ("\r"): from the
    // first time the cursor showed there on, it stays there.
    let from = shown.iter().position(|&c| c == (0, 1)).unwrap_or_else(|| panic!("never at the prompt: {shown:?}"));
    assert_eq!(&shown[from..], [(0, 1)], "the cursor showed elsewhere: {shown:?}");
    env.run(&["kill-session", "c"]);
    t.wait_exit();
}

#[test]
fn eval_runs_code_in_the_session_and_prints_as_node_does() {
    let env = Env::new("eval");
    let mut t = Term::spawn(&[bin(), "-s", "e"], &env.options());
    t.wait_for("the prompt", prompt);
    // A file: TypeScript, imports (relative, "temzdf", a shipped module),
    // top-level await, and its last value with -p.
    std::fs::write(env.path("lib.ts"), "export const twice = (n: number): number => 2 * n;\n").unwrap();
    let code = r#"import { twice } from "./lib.ts";
import { action } from "temzdf";
import * as ff from "temzdf/ff";
const n: number = twice(21);
await new Promise((r) => setTimeout(r, 20));
console.log("panes", action.panes().length, typeof ff.defineSource);
n
"#;
    std::fs::write(env.path("code.ts"), code).unwrap();
    let file = env.path("code.ts").display().to_string();
    let (out, err, status) = env.eval(&["-s", "e", "-p", &file], "");
    assert_eq!((out.as_str(), err.as_str(), status), ("panes 1 function\n42\n", "", 0));
    // Standard input.
    let (out, err, status) = env.eval(&["-p", "-"], "const s: string = 'in';\ns + 'put'\n");
    assert_eq!((out.as_str(), status), ("\"input\"\n", 0), "{err}");
    // Each -c in turn, seeing the declarations before it; a shipped module
    // by `await import`.
    let steps = [
        "const a = 20",
        "let b: number = a + 1",
        "const ff = await import('temzdf/ff'); [b * 2, typeof ff.createList]",
    ];
    let (out, err, status) = env.eval(&["-p", "-c", steps[0], "-c", steps[1], "-c", steps[2]], "");
    assert_eq!((out.as_str(), status), ("[42,\"function\"]\n", 0), "{err}");
    // As Node: console.log and info to stdout, error and warn to stderr;
    // no value without -p. Nothing in the session's log.
    let code = "console.log('o1'); console.error('e1'); console.info('o2', {x: 1}); console.warn('e2'); 7";
    let (out, err, status) = env.eval(&["-c", code], "");
    assert_eq!((out.as_str(), err.as_str(), status), ("o1\no2 {\"x\":1}\n", "e1\ne2\n", 0));
    let log = env.log("e");
    assert!(!log.contains("o1") && !log.contains("e1"), "in the session's log:\n{log}");
    // `temzdf.action` is the task's: it works after an await.
    let code =
        "await new Promise((r) => setTimeout(r, 20)); temzdf.action.split('right'); temzdf.action.panes().length";
    assert_eq!(env.query("e", code), "2");
    t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
    // The rest of the API wants a context: the task's atomic section.
    assert_eq!(env.query("e", "await null; temzdf.atomic(() => temzdf.o.timeoutlen)"), "1000");
    // The first -c that fails stops the rest; stderr says which and
    // where, and the exit code is 1.
    let steps = ["console.log('one')", "\n  throw new Error('boom')", "console.log('three')"];
    let (out, err, status) = env.eval(&["-c", steps[0], "-c", steps[1], "-c", steps[2]], "");
    assert_eq!((out.as_str(), status), ("one\n", 1), "{err}");
    assert!(err.starts_with("-c 2: Error: boom\n") && err.contains("(-c 2:2:"), "{err}");
    // And in a file, the line.
    std::fs::write(env.path("bad.js"), "const a = 1;\nnope(a);\n").unwrap();
    let (_, err, status) = env.eval(&[&env.path("bad.js").display().to_string()], "");
    assert_eq!(status, 1);
    assert!(err.contains("ReferenceError: nope is not defined") && err.contains("bad.js:2:"), "{err}");
    // A FILE or -c, not both.
    let (_, err, status) = env.eval(&["-c", "1", &file], "");
    assert_eq!(status, 2, "a usage error: {err}");
    assert!(err.contains("cannot be used with"), "{err}");
}

#[test]
fn eval_runs_in_the_session_s_names() {
    let env = Env::new("eval-s");
    let mut e = Term::spawn(&[bin(), "-s", "e"], &env.options());
    e.wait_for("the prompt", prompt);
    let mut f = Term::spawn(&[bin(), "-s", "f"], &env.options());
    f.wait_for("the prompt", prompt);
    assert_eq!(env.query("e", "temzdf.action.sessionName()"), "\"e\"");
    assert_eq!(env.query("f", "temzdf.action.sessionName()"), "\"f\"");
    // Two sessions: which one?
    let (_, err, status) = env.eval(&["-c", "1"], "");
    assert_ne!(status, 0, "{err}");
}

#[test]
fn detaching_and_attaching_again_keeps_the_shell() {
    let env = Env::new("detach");
    let mut t = Term::spawn(&[bin(), "-s", "d"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("echo marker-1\n");
    t.wait_text("marker-1");
    t.keys(&["C-b", "d"]);
    t.wait_text("[detached from session d]");
    assert_eq!(t.wait_exit(), 0);

    // Name and state only.
    let ls = env.run(&["ls"]);
    assert_eq!(ls, "d  (detached)\n");
    assert!(!ls.contains("log:"), "the log only with -v: {ls}");
    let ls = env.run(&["ls", "-v"]);
    assert!(ls.contains(&format!("log: {}", env.path("log/d.log").display())), "{ls}");

    let mut t = Term::spawn(&[bin(), "attach", "d"], &env.options());
    t.wait_text("marker-1");
    env.run(&["kill-session", "d"]);
    t.wait_text("[session d was killed]");
    assert_eq!(t.wait_exit(), 0);
}

fn splitting_a_terminal_and_opening_a_pdf_beside_it(pixels: PixelPath) {
    let env = Env::with_pixels("split", pixels);
    let mut t = Term::spawn(&[bin(), "-s", "p"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("echo left-pane\n");
    t.wait_text("left-pane");
    // A new shell on the right half (100 columns: 49 + border + 50).
    t.keys(&["C-b", "%"]);
    t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
    t.type_text("echo right-$((1+1))\n");
    let s = t.wait_for("output in the right pane", |s| s.row_from(1, 50) == "right-2");
    let left: String = s.cells[1][..49].iter().map(|c| if c.text.is_empty() { " " } else { c.text.as_str() }).collect();
    assert_eq!(left.trim_end(), "left-pane", "the left pane keeps its text, and nothing spills into it");

    // A PDF opened from another process goes beside the focused (right) pane.
    let pdf = fixture("sample.pdf");
    env.run(&["action", "-s", "p", "new-pane", &pdf.display().to_string()]);
    let s = t.wait_for("pages of the PDF", |s| s.images.iter().any(|p| p.col >= 75));
    // Elsewhere only the one-cell gaps and borders between the panes.
    let stray: Vec<_> = s.images.iter().filter(|p| p.col < 75 && p.cols > 1).collect();
    assert!(stray.is_empty(), "the PDF is in the rightmost pane: {stray:?}");
    // Its status line is terminal text at the bottom (the shells, by the
    // shipped configuration, have none); the name is cut to fit.
    // (Above the window's status line, the bottom row.)
    let s = t.wait_for("the PDF's status line", |s| s.row_from(28, 75).contains("sample.pd"));
    assert!(s.row_from(28, 75).contains("1 / 3"), "{:?}", s.row_from(28, 75));
    assert_eq!(env.run(&["ls"]), "p  (1 attached)\n", "no panes, buffers or files");
    assert_eq!(env.query("p", "temzdf.action.panes().length"), "3");
    let buffers = env.query("p", "temzdf.action.buffers().map((b) => b.name)");
    assert!(buffers.starts_with('[') && buffers.contains("sample.pdf"), "{buffers}");
}

#[test]
fn the_shell_follows_the_window_size() {
    let env = Env::new("resize");
    let mut t = Term::spawn(&[bin(), "-s", "r"], &env.options());
    t.wait_for("the prompt", prompt);
    // A row less than the window: the window's status line.
    t.type_text("stty size\n");
    t.wait_text("29 100");
    t.resize(120, 40);
    t.type_text("clear; stty size\n");
    t.wait_text("39 120");
}

#[test]
fn typed_keys_echo_at_once_with_composited_frames() {
    // Composited frames sent inline over SSH, whose rate is capped (200 ms;
    // WezTerm on Linux sends inline too, locally). The cap held text too:
    // every key showed up to 200 ms late.
    let env = Env::new("echo");
    let mut opts = env.options();
    opts.env.push(("TERMPIX_BACKEND".into(), "composited".into()));
    opts.env.push(("TERMPIX_MEDIUM".into(), "direct".into()));
    opts.env.push(("SSH_CONNECTION".into(), "192.0.2.1 50000 192.0.2.2 22".into()));
    let mut t = Term::spawn(&[bin(), "-s", "e"], &opts);
    t.wait_for("the prompt", prompt);
    let mut typed = String::from("$ ");
    let mut times = Vec::new();
    for c in "abcdefghij".chars() {
        typed.push(c);
        let start = std::time::Instant::now();
        t.key(&c.to_string());
        while !t.screen().lines().iter().any(|l| l.starts_with(&typed)) {
            assert!(start.elapsed() < tuitest::TIMEOUT, "{c:?} never echoed");
            t.pump(std::time::Duration::from_millis(1));
        }
        times.push(start.elapsed());
    }
    times.sort();
    assert!(times[times.len() / 2] < std::time::Duration::from_millis(100), "echo times: {times:?}");
}

/// Echo times of `n` keys typed into the right pane (a shell, fresh and
/// cleared), from sending a key to seeing it on the screen, sorted.
/// Every 40 keys `C-u` erases the line, untimed.
fn right_pane_echo_times(t: &mut Term, n: usize) -> Vec<std::time::Duration> {
    let mut typed = String::from("$ ");
    let mut times = Vec::new();
    for c in "abcdefghijklmnopqrstuvwxyz".chars().cycle().take(n) {
        // Before the line wraps (50 columns), erase it.
        if typed.len() == 42 {
            t.key("C-u");
            t.wait_for("an empty prompt", |s| s.row_from(0, 50).trim_end() == "$");
            typed.truncate(2);
        }
        typed.push(c);
        let start = std::time::Instant::now();
        t.key(&c.to_string());
        while !t.screen().row_from(0, 50).starts_with(&typed) {
            if start.elapsed() > tuitest::TIMEOUT {
                let s = t.screen();
                t.fail(&format!("{c:?} never echoed (expected {typed:?})"), &s);
            }
            t.pump(std::time::Duration::from_millis(1));
        }
        times.push(start.elapsed());
    }
    times.sort();
    times
}

/// A measurement, not a check (run with `--ignored --nocapture`, release
/// for real numbers): how long a key typed into one shell takes to show
/// while another pane's program writes all the time (`yes`), against the
/// same with the other pane idle. The session parses every pane's output on
/// its main loop, which also handles keys (doc/dev/performance.md).
#[test]
#[ignore = "a measurement: prints echo times"]
fn measure_echo_while_another_pane_floods() {
    for flood in [false, true] {
        let env = Env::new(if flood { "flood" } else { "idle" });
        let mut t = Term::spawn(&[bin(), "-s", "f"], &env.options());
        t.wait_for("the prompt", prompt);
        if flood {
            t.type_text("yes\n");
            t.wait_for("yes writing", |s| s.lines().iter().filter(|l| l.trim_end() == "y").count() > 10);
        }
        // A new shell on the right half (100 columns: 49 + border + 50).
        t.keys(&["C-b", "%"]);
        t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
        t.type_text("clear\n");
        t.wait_for("a clear right pane", |s| s.row_from(0, 50).trim_end() == "$" && s.row_from(1, 50).is_empty());
        t.settle(std::time::Duration::from_millis(300));
        let times = right_pane_echo_times(&mut t, 60);
        let q = |p: f64| times[((times.len() - 1) as f64 * p).round() as usize];
        println!(
            "echo, other pane {}: p50 {:?}, p90 {:?}, max {:?}",
            if flood { "running yes" } else { "idle" },
            q(0.5),
            q(0.9),
            times[times.len() - 1]
        );
        env.run(&["kill-session", "f"]);
        t.wait_exit();
    }
}

/// A measurement, not a check (run with `--ignored --nocapture`, release):
/// how fast a program's output goes through a terminal pane, 100 MB of
/// `yes` written to the pane, against the same written straight to the
/// simulated terminal.
#[test]
#[ignore = "a measurement: prints output rates"]
fn measure_output_throughput() {
    const BYTES: u64 = 100_000_000;
    let command = format!("time -p sh -c 'yes | head -c {BYTES}'");
    let seconds = |s: &Screen| {
        s.lines().iter().find_map(|l| l.trim().strip_prefix("real ").and_then(|v| v.trim().parse::<f64>().ok()))
    };
    let env = Env::new("throughput");
    let mut t = Term::spawn(&[bin(), "-s", "o"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text(&format!("{command}\n"));
    let in_pane = seconds(&t.wait_for("the time", |s| seconds(s).is_some())).unwrap();
    env.run(&["kill-session", "o"]);
    t.wait_exit();
    let mut t = Term::spawn(&["sh", "-c", &format!("{command}; sleep 30")], &env.options());
    let direct = seconds(&t.wait_for("the time", |s| seconds(s).is_some())).unwrap();
    let rate = |s: f64| BYTES as f64 / s / 1e6;
    println!(
        "in a pane: {in_pane:.2} s ({:.0} MB/s); straight: {direct:.2} s ({:.0} MB/s)",
        rate(in_pane),
        rate(direct)
    );
}

fn typed_keys_echo_at_once_while_a_pdf_scrolls(pixels: PixelPath) {
    // Composited frames sent inline over SSH, as above, and a PDF beside the
    // shell scrolled by the wheel: its frames send pixels and are capped; the
    // shell's text must not wait for them.
    let env = Env::with_pixels("echo-scroll", pixels);
    let mut opts = env.options();
    opts.env.push(("TERMPIX_BACKEND".into(), "composited".into()));
    opts.env.push(("TERMPIX_MEDIUM".into(), "direct".into()));
    opts.env.push(("SSH_CONNECTION".into(), "192.0.2.1 50000 192.0.2.2 22".into()));
    let mut t = Term::spawn(&[bin(), "-s", "e"], &opts);
    t.wait_for("the prompt", prompt);
    env.run(&["action", "-s", "e", "new-pane", &fixture("sample.pdf").display().to_string()]);
    // One composited image covers the screen: see the split in the shell.
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while env.query("e", "temzdf.action.panes().length") != "2" {
        assert!(std::time::Instant::now() < deadline, "the PDF pane never opened");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    t.click(10, 10);
    t.type_text("clear; stty size\n");
    t.wait_text("29 49");
    t.settle(std::time::Duration::from_millis(500));
    t.type_text("clear\n");
    // (The left pane: the border's column follows.)
    let left = |l: &String| l.chars().take(49).collect::<String>();
    t.wait_for("a clear screen", |s| s.lines().first().is_some_and(|l| left(l).trim_end() == "$"));
    let mut typed = String::from("$ ");
    let mut times = Vec::new();
    let mut down = true;
    for (i, c) in "abcdefghij".chars().enumerate() {
        typed.push(c);
        let start = std::time::Instant::now();
        t.key(&c.to_string());
        while !t.screen().lines().iter().any(|l| l.starts_with(&typed)) {
            assert!(start.elapsed() < tuitest::TIMEOUT, "{c:?} never echoed");
            t.wheel(75, 10, down);
            t.pump(std::time::Duration::from_millis(5));
        }
        times.push(start.elapsed());
        if i % 3 == 2 {
            down = !down;
        }
        // Keep scrolling between keys.
        for _ in 0..4 {
            t.wheel(75, 10, down);
            t.pump(std::time::Duration::from_millis(10));
        }
    }
    times.sort();
    assert!(times[times.len() / 2] < std::time::Duration::from_millis(100), "echo times: {times:?}");
}

#[test]
fn a_pdf_shows_its_pages() {
    let env = Env::new("pdf");
    let pdf = fixture("sample.pdf");
    let mut t = Term::spawn(&[bin(), "standalone", "pdf", &pdf.display().to_string()], &env.options());
    let s = t.wait_for("pages", |s| !s.images.is_empty());
    assert!(s.images.iter().all(|p| p.col >= 0 && p.row >= 0), "{:?}", s.images);
    t.key("q");
    assert_eq!(t.wait_exit(), 0);
}

/// The standalone PDF viewer's first screen of sample.pdf, rendered
/// (written to `target/tuitest/NAME.png`).
fn pdf_shot(name: &str) -> (Screen, termpix::raster::RgbaImage) {
    let env = Env::new(name);
    let pdf = fixture("sample.pdf");
    let mut t = Term::spawn(&[bin(), "standalone", "pdf", &pdf.display().to_string()], &env.options());
    let s = env.wait_complete(&mut t, 0, |s| !s.images.is_empty() && s.title.contains("1 / 3"));
    let img = s.save_render(name);
    (s, img)
}

/// The Markdown viewer's graphics mode showing a short document, rendered
/// (written to `target/tuitest/NAME.png`).
fn markdown_shot(name: &str) -> (Screen, termpix::raster::RgbaImage) {
    let env = Env::new(name);
    let file = env.path("doc.md");
    std::fs::write(&file, "# Title\n\nSome *text* and $\\alpha^2$.\n\n- one\n- two\n\n```\ncode\n```\n").unwrap();
    env.config("config.ts", &markdown_config(&file));
    let mut t = Term::spawn(&[bin(), "-s", "mr", file.to_str().unwrap()], &env.options());
    t.wait_text("# Title");
    t.key("F5");
    t.wait_text("═════");
    let s = env.complete_after(&mut t, |t| t.key("Tab"), |s| !s.images.is_empty() && s.text().contains("markdown"));
    let img = s.save_render(name);
    (s, img)
}

/// The pixels of `img` that differ from `other`'s (both the same size).
fn differing_pixels(img: &termpix::raster::RgbaImage, other: &termpix::raster::RgbaImage) -> usize {
    assert_eq!((img.width, img.height), (other.width, other.height));
    img.data.as_chunks::<4>().0.iter().zip(other.data.as_chunks::<4>().0).filter(|(a, b)| a != b).count()
}

#[test]
fn a_pdf_screen_renders_to_pixels() {
    let (s, img) = pdf_shot("pdf-render");
    assert_eq!((img.width, img.height), (1000, 600));
    // The page: white above its title, the title dark; beside the page
    // the pane's dark background, the same on both sides.
    assert_eq!(img.pixel(500, 100), [255, 255, 255, 255]);
    let title = (350..650).map(|x| img.pixel(x, 208)).min_by_key(|p| p[0]).unwrap();
    assert!(title[0] < 100, "the title is drawn: {title:?}");
    let left = img.pixel(4, 300);
    assert_eq!(left, img.pixel(995, 300));
    assert!(left[..3].iter().all(|&c| c < 100), "{left:?}");
    // Text only on the status line (rows 28 and 29).
    let mask = s.text_mask();
    let masked = |y0: u32, y1: u32| (y0..y1).any(|y| (0..mask.width).any(|x| mask.pixel(x, y)[3] != 0));
    assert!(!masked(0, 560) && masked(560, 600));
}

#[test]
fn a_markdown_screen_renders_to_pixels() {
    let (s, img) = markdown_shot("markdown-render");
    // The page from the top, white around a dark heading; below it the
    // terminal's default background.
    assert_eq!(img.pixel(500, 20), [255, 255, 255, 255]);
    let heading = (30..110).map(|x| img.pixel(x, 70)).min_by_key(|p| p[0]).unwrap();
    assert!(heading[0] < 100, "the heading is drawn: {heading:?}");
    let page_bottom = s.images.iter().map(|p| p.row * 20 + p.y_offset as i32 + p.pixel_height as i32).max().unwrap();
    let [r, g, b] = s.background;
    assert_eq!(img.pixel(500, page_bottom as u32 + 10), [r, g, b, 255]);
}

#[test]
fn a_markdown_text_screen_renders_to_pixels() {
    // The Markdown viewer's text mode, for people to look at
    // (target/tuitest/markdown-text-render.png).
    let env = Env::new("markdown-text-render");
    let file = env.path("doc.md");
    std::fs::write(
        &file,
        "# Title\n\nSome *text*, **bold** and $\\alpha^2$, a [link](#more).\n\n- one\n- two\n\n\
         ```rust\nfn main() {}\n```\n\n## More\n\n> A quote.\n",
    )
    .unwrap();
    env.config("config.ts", &markdown_config(&file));
    let mut t = Term::spawn(&[bin(), "-s", "mx", file.to_str().unwrap()], &env.options());
    t.wait_text("# Title");
    let s =
        env.complete_after(&mut t, |t| t.key("F5"), |s| s.lines()[1].starts_with("═════") && s.contains("A quote."));
    let img = s.save_render("markdown-text-render");
    // The heading's row has ink of the text's colours; an empty row none.
    let (cw, ch) = s.cell;
    let [r, g, b] = s.background;
    let bg = [r, g, b, 255];
    let row_ink = |row: u32| {
        (row * ch..(row + 1) * ch)
            .flat_map(|y| (0..20 * cw).map(move |x| (x, y)))
            .filter(|&(x, y)| img.pixel(x, y) != bg)
            .count()
    };
    assert!(row_ink(0) > 50, "the heading is drawn");
    assert!(s.lines()[2].trim().is_empty());
    assert_eq!(row_ink(2), 0);
}

#[test]
fn a_pdf_shot_is_the_same_each_time() {
    let (_, a) = pdf_shot("pdf-again-1");
    let (_, b) = pdf_shot("pdf-again-2");
    assert_eq!(differing_pixels(&a, &b), 0, "see target/tuitest/pdf-again-*.png");
}

#[test]
fn a_markdown_shot_is_the_same_each_time() {
    let (_, a) = markdown_shot("markdown-again-1");
    let (_, b) = markdown_shot("markdown-again-2");
    assert_eq!(differing_pixels(&a, &b), 0, "see target/tuitest/markdown-again-*.png");
}

#[test]
fn inside_tmux() {
    if !tuitest::have_tmux() {
        eprintln!("SKIPPED: tmux not found");
        return;
    }
    let env = Env::new("tmux");
    let mut t = Term::inside_tmux(&["env", &format!("SHELL={}", "/bin/sh"), bin(), "-s", "x"], &env.options());
    // Inside tmux no images are drawn, and a message says why.
    t.wait_text("temzdf is a multiplexer itself");
    t.wait_for("the prompt", prompt);
    t.type_text("echo in-$((2*3))\n");
    t.wait_text("in-6");
    assert!(t.capture_pane().contains("in-6"), "tmux sees the same:\n{}", t.capture_pane());
    // The prefix reaches temzdf through tmux.
    t.keys(&["C-b", "%"]);
    t.wait_for("a second pane", |s| is_prompt(&s.row_from(0, 50)));
    let pdf = fixture("sample.pdf");
    env.run(&["action", "-s", "x", "new-pane", &pdf.display().to_string()]);
    let s = t.wait_text("PDF viewer disabled");
    assert!(s.images.is_empty() && s.placeholder_cells().is_empty(), "no images inside tmux: {:?}", s.images);
}

#[test]
fn a_mapping_from_a_typescript_configuration() {
    let env = Env::new("script-map");
    env.config(
        "config.ts",
        r#"import { action, keymap } from "temzdf";
const label: string = "mapped";
keymap.add("normal", "t", (): void => {
  action.split("right");
  action.sendText(`echo ${label}-$((40+2))\n`);
});
"#,
    );
    let mut t = Term::spawn(&[bin(), "-s", "m"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", "t"]);
    t.wait_for("the mapping's command in the new pane", |s| {
        (0..s.cells.len() as u16).any(|r| shows_output(&s.row_from(r, 50), "mapped-42"))
    });
}

/// temzdf/ff's list (crates/temzdf-script/runtime/ff/list.ts) in a float:
/// its selected line coloured by the pane's own highlight groups, matched
/// parts styled. What it writes is tested in runtime/ff/list.test.ts.
#[test]
fn an_ff_list_colours_its_selected_line_and_matches() {
    let env = Env::new("ff-list");
    env.config(
        "config.ts",
        r#"import { action, keymap } from "temzdf";
import { createList, createSession, defineSource } from "temzdf/ff";
import { substring } from "temzdf/ff/builtin";
const source = defineSource(async function* () {
  for (const value of ["xx-alpha", "xx-beta", "xx-gamma"]) yield { id: value, value, detail: {} };
});
keymap.add("normal", "t", () => {
  const session = createSession({ sources: [source], matcher: substring(), query: "a" });
  createList({
    session,
    open: (buffer) =>
      action.openFloat({ buffer }, { col: 4, row: 3, width: 20, height: 3, border: false, focusable: false }),
  });
  session.start();
});
"#,
    );
    let mut t = Term::spawn(&[bin(), "-s", "f"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", "t"]);
    let s = t.wait_for("the list", |s| s.row_from(5, 4).starts_with("xx-gamma"));
    assert!(s.row_from(3, 4).starts_with("xx-alpha"), "{}", s.text());
    let (selected, other) = (s.cell(10, 3), s.cell(10, 4));
    assert_ne!(selected.bg, tuitest::Color::Default, "the selected line is coloured to its end");
    assert_eq!(other.bg, tuitest::Color::Default);
    // "xx-alpha": the first "a" (column 4 + 3) is matched.
    let (plain, matched) = (s.cell(5, 3), s.cell(7, 3));
    assert!(matched.bold && !plain.bold, "FFMatch is bold");
    assert_ne!(matched.fg, plain.fg, "and coloured");
    assert_eq!(matched.bg, selected.bg, "over the selection's colour");
}

#[test]
fn hooks_run_like_vim_autocmds() {
    let env = Env::new("script-hooks");
    env.config(
        "config.js",
        r#"import { action, on, schedule } from "temzdf";
on("SessionReady", () => console.log("ready"));
on("PaneOpened", (id, kind) => console.log(`opened ${id} ${kind}`));
on("PaneClosePre", (id) => {
  console.log(`pre ${id}`);
  try {
    action.split("down");
  } catch (e) {
    console.log(`refused`);
  }
  schedule(() => action.split("down"));
});
on("PaneClosed", (id) => console.log(`closed ${id}`));
"#,
    );
    let mut t = Term::spawn(&[bin(), "-s", "h"], &env.options());
    t.wait_for("the prompt", prompt);
    env.wait_log("h", "ready", |l| l.contains("[log]: ready"));
    t.keys(&["C-b", "%"]);
    // Pane and buffer ids share one counter: the shell's buffer is 2.
    env.wait_log("h", "the second pane", |l| l.contains("opened 3"));
    // Closing it: the "before" hook runs first; it may only read (its own
    // split is refused), and what it schedules runs after the close, at
    // the safe point, as any command (its PaneOpened is heard).
    t.keys(&["C-b", "x"]);
    env.wait_log("h", "the scheduled split", |l| l.contains("opened 5"));
    let lines = env.script_lines("h");
    assert_eq!(
        lines,
        ["opened 1 terminal", "ready", "opened 3 terminal", "pre 3", "refused", "closed 3", "opened 5 terminal"],
        "{lines:?}"
    );
    assert_eq!(env.query("h", "temzdf.action.panes().length"), "2", "the hook's split happened");
}

#[test]
fn ctrl_c_interrupts_a_runaway_mapping() {
    let env = Env::new("script-interrupt");
    env.config(
        "config.js",
        "import { keymap } from \"temzdf\";\nkeymap.add(\"normal\", \"l\", () => { for (;;) {} });\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "i"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", "l"]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    // While it runs, input is held; `temzdf action` waits too and times out.
    t.type_text("echo lost\n");
    let out = env.command().args(["action", "-s", "i", "--timeout", "1", "focus-next-pane"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("within 1.0 s"), "{}", String::from_utf8_lossy(&out.stderr));
    t.key("C-c");
    env.wait_log("i", "the interrupt", |l| l.contains("script error"));
    // The mapping ran in the normal mode (the prefix enters it); back to the shell's.
    t.key("Esc");
    // Typeahead was dropped with the interrupt (as Vim's CTRL-C); input works again.
    t.type_text("echo after-$((1+1))\n");
    let s = t.wait_text("after-2");
    assert!(!s.contains("lost"), "{}", s.text());
}

#[test]
fn a_broken_configuration_still_starts_the_session() {
    for (label, file, text, expect) in [
        ("tla", "config.js", "await new Promise(() => {});\n", "dispatch"),
        ("enum", "config.ts", "const a = 1;\nenum E { A }\n", "config.ts:2:"),
    ] {
        let env = Env::new(label);
        env.config(file, text);
        let mut t = Term::spawn(&[bin(), "-s", "b"], &env.options());
        t.wait_for("the prompt", prompt);
        let log = env.wait_log("b", "the error", |l| l.contains("configuration:"));
        assert!(log.contains(expect), "{log}");
        t.type_text("echo works\n");
        t.wait_text("works");
    }
}

#[test]
fn dispatched_tasks_act_later_through_their_ctx() {
    let env = Env::new("script-task");
    env.config(
        "config.js",
        r#"import { action, dispatch } from "temzdf";
dispatch(async (ctx) => {
  await new Promise((r) => setTimeout(r, 200));
  ctx.action.sendText("echo from-task\n");
  try { action.sendText("x"); } catch (e) { console.log(`refused: ${e.message.split(":")[0]}`); }
});
"#,
    );
    let mut t = Term::spawn(&[bin(), "-s", "d"], &env.options());
    env.wait_log("d", "the refusal", |l| l.contains("refused: no context"));
    t.wait_text("from-task");
}

#[test]
fn reload_config_registers_again_and_the_session_survives_the_host() {
    let env = Env::new("script-reload");
    env.config(
        "config.js",
        "import { action, keymap } from \"temzdf\";\nconsole.log(\"loaded\");\nkeymap.add(\"normal\", \"e\", () => action.sendText(\"echo mapped\\n\"));\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "r"], &env.options());
    t.wait_for("the prompt", prompt);
    env.run(&["action", "-s", "r", "reload-config"]);
    env.wait_log("r", "the second load", |l| l.matches("[log]: loaded").count() == 2);
    t.keys(&["C-b", "e"]);
    t.wait_text("mapped");
    t.key("Esc");
    // Stop the host as if it had failed: the session goes on without scripts.
    env.run(&["action", "-s", "r", "debug-stop-script-host"]);
    env.wait_log("r", "the host's exit", |l| l.contains("the script host exited"));
    // The notice floats at the top right with the keys that still work.
    t.wait_text("<C-b>r restarts");
    t.type_text("clear; echo still-$((2+2))\n");
    t.wait_text("still-4");
    // <C-b>r brings the host (and the mappings) back.
    t.keys(&["C-b", "r"]);
    env.wait_log("r", "the third load", |l| l.matches("[log]: loaded").count() == 3);
    t.wait_for("the notice gone", |s| !s.contains("<C-b>r restarts"));
    t.keys(&["C-b", "e"]);
    t.key("Esc");
    t.wait_for("the mapping again", |s| s.lines().iter().any(|l| l.trim() == "mapped"));
}

#[test]
fn a_click_on_another_pane_only_focuses_it() {
    let env = Env::new("click");
    // The right pane's program tracks the mouse and shows what it gets.
    let script = "printf '\\033[?1000h\\033[?1006h'; stty raw -echo; printf 'tracking\\r\\n'; \
                  head -c 12 | od -An -c; sleep 30";
    let mut t = Term::spawn(&[bin(), "-s", "c"], &env.options());
    t.wait_for("the prompt", prompt);
    let words = vec![
        "action".to_owned(),
        "-s".into(),
        "c".into(),
        "new-pane".into(),
        "--".into(),
        "sh".into(),
        "-c".into(),
        script.into(),
    ];
    let out = env.command().args(&words).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    t.wait_for("the tracking program", |s| s.row_from(0, 50).starts_with("tracking"));
    // Focus back to the shell, then click the program's pane: only focus.
    t.keys(&["C-b", "h"]);
    t.click(70, 10);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!t.screen().row_from(1, 50).contains('['), "the focusing click reached the program");
    // A second click, now that it has the focus, reaches it.
    t.click(70, 10);
    t.wait_for("the program's view of the click", |s| (1..6).any(|r| s.row_from(r, 50).contains('[')));
}

#[test]
fn keys_fed_from_the_command_line_run_at_once() {
    // `temzdf action feedkeys` (tmux's send-keys): the keys are matched
    // and reach the program without waiting for a key typed after them.
    let env = Env::new("cli-feedkeys");
    let mut t = Term::spawn(&[bin(), "-s", "fk"], &env.options());
    t.wait_for("the prompt", prompt);
    env.run(&["action", "-s", "fk", "feedkeys", "echo fed-$((40+2))<CR>"]);
    t.wait_text("fed-42");
}

#[test]
fn modes_mappings_and_options_from_the_configuration() {
    let env = Env::new("script-modes");
    env.config(
        "config.ts",
        r#"import { action, defineMode, feedkeys, keymap, o, on } from "temzdf";
o.timeoutlen = 300;
defineMode("win", { transient: true, keepalive: "always" });
keymap.add("terminal", "<C-x>w", () => { action.switchMode("normal"); action.switchMode("win"); });
keymap.add("win", "v", () => { action.split("right"); action.sendText("echo in-new\n"); });
keymap.add("terminal", "<C-x>e", () => action.sendText(`echo mode-${action.currentMode()}\n`));
keymap.add("terminal", "<C-x>f", () => feedkeys("echo fed<CR>"));
keymap.add("terminal", "<C-x>k", () => action.sendText("echo cond-yes\n"), { when: (ctx) => ctx.paneKind === "terminal" });
keymap.add("terminal", "<C-x>k", () => action.sendText("echo never\n"), { when: (ctx) => ctx.floating });
keymap.add("terminal", "<C-x>s", () => action.sendText("echo side-effect\n"), { when: () => { action.split("right"); return true; } });
keymap.remove("normal", "x", { namespace: "builtin-mode-normal" });
keymap.add(["normal", "pdf"], "Q", () => action.exitMode(), { namespace: "gone" });
keymap.clear({ namespace: "gone" });
console.log(`cleared ${keymap.get({ namespace: "gone" }).length} ${keymap.get({ mode: "pdf", namespace: "builtin-pane-pdf" }).length > 0}`);
keymap.add(["normal", "pdf"], "<C-b>z", () => action.exitMode(), { namespace: "lhs" });
keymap.add("normal", "<C-b>y", () => action.exitMode(), { namespace: "lhs" });
console.log(`by lhs ${keymap.get({ namespace: "lhs", lhs: "<C-b>z" }).map((m) => `${m.mode}:${m.lhs}`).join(",")}`);
try { keymap.clear({ mode: "nope" }); } catch (e) { console.log(`clear refused: ${(e as Error).message}`); }
on("ModeChanged", (a: string, b: string) => console.log(`mode ${a} ${b}`));
try { keymap.add("terminal", "<C-c>x", () => action.exitMode()); } catch (e) { console.log(`refused: ${(e as Error).message}`); }
try { keymap.add("terminal", "<C-x>d", { name: "exit-mode", args: [] } as any); } catch (e) { console.log(`data refused: ${(e as Error).message}`); }
o.scrollstep = 90;
o.linkopener = ["true"];
o.reloadanchor = "text";
console.log(`options ${o.scrollstep} ${JSON.stringify(o.linkopener)} ${o.reloadanchor} ${o.linkpreviewdelay}`);
try { (o as any).nope = 1; } catch (e) { console.log(`option refused: ${(e as Error).message}`); }
"#,
    );
    let mut t = Term::spawn(&[bin(), "-s", "md"], &env.options());
    t.wait_for("the prompt", prompt);
    env.wait_log("md", "the refusal", |l| l.contains("refused:") && l.contains("reserved"));
    env.wait_log("md", "a mapping to data", |l| l.contains("data refused: keymap.add(<C-x>d): expected a function"));
    env.wait_log("md", "the options", |l| l.contains(r#"options 90 ["true"] text 300"#));
    env.wait_log("md", "the unknown option", |l| l.contains("option refused: no option \"nope\""));
    env.wait_log("md", "a namespace cleared", |l| l.contains("cleared 0 true"));
    env.wait_log("md", "mappings by keys", |l| l.contains("by lhs normal:<C-b>z,pdf:<C-b>z"));
    env.wait_log("md", "the unknown mode", |l| l.contains("clear refused: keymap.clear: no mode \"nope\""));
    t.keys(&["C-x", "e"]);
    t.wait_text("mode-terminal");
    t.keys(&["C-x", "f"]);
    t.wait_text("fed");
    // Conditions: the last registered mapping is tried first, and skipped
    // while its condition is false.
    t.keys(&["C-x", "k"]);
    t.wait_text("cond-yes");
    assert!(!t.screen().contains("never"));
    // A condition that tries to change something fails (and is false).
    t.keys(&["C-x", "s"]);
    env.wait_log("md", "the refused command", |l| l.contains("may only read"));
    // <C-x> alone times out and goes to the shell; the next key types on.
    t.key("C-x");
    std::thread::sleep(std::time::Duration::from_millis(500));
    t.type_text("echo after-timeout\n");
    t.wait_text("after-timeout");
    // A submode over normal ("always"): normal's keys work in it, and x,
    // unmapped from normal's defaults, is dropped.
    t.keys(&["C-x", "w"]);
    env.wait_log("md", "the mode change", |l| l.contains("mode normal win"));
    t.key("x");
    t.key("v");
    t.wait_for("the new pane's command", |s| {
        (0..s.cells.len() as u16).any(|r| shows_output(&s.row_from(r, 50), "in-new"))
    });
    let lines = env.script_lines("md");
    assert!(lines.iter().any(|l| l == "mode win terminal"), "the new pane's mode after the split: {lines:?}");
    assert_eq!(env.query("md", "temzdf.action.panes().length"), "2", "x did not close a pane");
}

#[test]
fn errors_float_until_the_next_key() {
    let env = Env::new("notice");
    env.config(
        "config.js",
        "import { action, keymap } from \"temzdf\";\nkeymap.add(\"terminal\", \"<C-x>\", () => action.moveFocus(\"sideways\"));\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "n"], &env.options());
    t.wait_for("the prompt", prompt);
    t.key("C-x");
    let s = t.wait_text("sideways");
    let row = s.find("sideways").unwrap();
    assert!(s.lines()[row].find("sideways").unwrap() > 50, "at the right: {}", s.text());
    assert!(s.text().contains('╭'), "in a box: {}", s.text());
    t.type_text("echo gone\n");
    t.wait_for("the message gone and the key handled", |s| !s.contains("sideways") && s.contains("gone"));
}

#[test]
fn a_closed_shell_stays_hidden_and_shows_again() {
    let env = Env::new("buffers");
    let mut t = Term::spawn(&[bin(), "-s", "b"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("echo marker-left\n");
    t.wait_text("marker-left");
    t.keys(&["C-b", "%"]);
    t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
    // Close the left pane: its shell keeps running, hidden.
    t.keys(&["C-b", "h", "C-b", "x"]);
    t.wait_for("one pane", |s| !s.contains("marker-left"));
    assert_eq!(env.query("b", "[temzdf.action.panes().length, temzdf.action.buffers().length]"), "[1,2]");
    // The first shell's buffer is 2 (the first pane took 1).
    env.run(&["action", "-s", "b", "show-buffer", "2"]);
    t.wait_text("marker-left");
    t.type_text("echo still-$((2+3))\n");
    t.wait_text("still-5");
    // Closing the last pane ends the session, although a shell runs hidden.
    t.keys(&["C-b", "x"]);
    t.wait_text("[session b ended]");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn dragging_in_a_shell_copies_to_the_outer_terminal() {
    let env = Env::new("select");
    let mut t = Term::spawn(&[bin(), "-s", "c"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("clear; echo copy-me please\n");
    let s = t.wait_for("the output", |s| s.lines().iter().any(|l| l == "copy-me please"));
    let row = s.find("copy-me please").unwrap() as u16;
    t.drag((0, row), (6, row));
    let s = t.wait_for("the selection", |s| s.cell(3, row).inverse);
    assert!(!s.cell(8, row).inverse, "only the dragged cells");
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while t.copied().is_empty() && std::time::Instant::now() < deadline {
        t.pump(std::time::Duration::from_millis(50));
    }
    assert_eq!(t.copied(), ["copy-me"]);
    // Typing clears the selection.
    t.type_text("x");
    t.wait_for("no selection", |s| !s.cell(3, row).inverse);
}

/// The mode the window's status line (the bottom row) names.
fn mode_shown(s: &Screen) -> String {
    let line = s.lines().last().cloned().unwrap_or_default();
    line.trim_start().split("  ").next().unwrap_or_default().trim().to_owned()
}

/// The copies (OSC 52) once there are `n` of them.
fn copies(t: &mut Term, n: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while t.copied().len() < n && std::time::Instant::now() < deadline {
        t.pump(std::time::Duration::from_millis(50));
    }
    t.copied()
}

#[test]
fn the_visual_mode_copies_a_shells_output_by_keys() {
    let env = Env::new("visual");
    let mut t = Term::spawn(&[bin(), "-s", "v"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("clear; seq 1 100; echo alpha beta\n");
    t.wait_for("the output", |s| s.lines().iter().any(|l| l == "alpha beta"));
    // <C-b>[ enters it at the prompt below the output; up a row, a word.
    t.keys(&["C-b", "["]);
    t.wait_for("the visual mode", |s| mode_shown(s) == "VISUAL");
    t.type_text("k0wvey");
    assert_eq!(copies(&mut t, 1), ["beta"]);
    t.wait_for("back in the shell", |s| mode_shown(s) == "TERMINAL");
    // Rows from the top of the scrollback (the view goes there and back).
    t.keys(&["C-b", "["]);
    t.type_text("ggV2j");
    let s = t.wait_for("the top", |s| s.lines()[0].starts_with('1') && mode_shown(s) == "VISUAL LINE");
    assert!(s.cell(0, 2).inverse, "rows 1 to 3 selected");
    t.type_text("y");
    assert_eq!(copies(&mut t, 2)[1], "1\n2\n3\n", "rows as lines");
    t.wait_for("the live screen again", |s| s.lines().iter().any(|l| l == "alpha beta"));
    // Search with / (an input line below), then select the match.
    t.keys(&["C-b", "["]);
    t.type_text("gg/alpha");
    // While typed, the match shows (black on yellow).
    let s = t.wait_for("the match previewed", |s| {
        s.find("alpha beta").is_some_and(|r| s.cell(0, r as u16).bg != tuitest::Color::Default)
    });
    let row = s.find("alpha beta").unwrap() as u16;
    assert_eq!(s.cell(0, row).bg, tuitest::Color::Palette(11));
    t.key("Enter");
    t.wait_for("at the match", |s| s.lines().iter().any(|l| l == "alpha beta") && mode_shown(s) == "VISUAL");
    t.type_text("vey");
    assert_eq!(copies(&mut t, 3)[2], "alpha");
    // The mouse selects without copying; y copies.
    t.keys(&["C-b", "["]);
    let s = t.wait_for("the visual mode", |s| mode_shown(s) == "VISUAL");
    let row = s.find("alpha beta").unwrap() as u16;
    t.drag((6, row), (9, row));
    t.wait_for("the selection", |s| s.cell(7, row).inverse);
    t.pump(std::time::Duration::from_millis(300));
    assert_eq!(t.copied().len(), 3, "a drag copies nothing in the visual mode");
    t.type_text("y");
    assert_eq!(copies(&mut t, 4)[3], "beta");
    // Counts on H and L: the third row shown, the second from the bottom.
    t.wait_for("back in the shell", |s| mode_shown(s) == "TERMINAL");
    t.keys(&["C-b", "["]);
    let s = t.wait_for("the visual mode", |s| mode_shown(s) == "VISUAL");
    // Left of the copy notices' box (top right), when it reaches the row.
    let lines = s.lines();
    let row = lines[2].split(|c| ('\u{2500}'..='\u{257f}').contains(&c)).next().unwrap_or_default();
    let third = format!("{}\n", row.trim_end());
    t.type_text("3HY");
    assert_eq!(copies(&mut t, 5)[4], third);
    t.wait_for("back in the shell", |s| mode_shown(s) == "TERMINAL");
    t.keys(&["C-b", "["]);
    t.wait_for("the visual mode", |s| mode_shown(s) == "VISUAL");
    t.type_text("2LY");
    assert_eq!(copies(&mut t, 6)[5], "alpha beta\n");
}

#[test]
fn copies_reach_other_panes_and_the_command_line() {
    // The session keeps what panes copy (doc/design/registers.md): `temzdf
    // paste` prints it, `temzdf copy` adds to it, <C-b>] puts the newest
    // into the focused pane.
    let env = Env::new("copies");
    let mut t = Term::spawn(&[bin(), "-s", "cp"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("clear; echo alpha beta\n");
    t.wait_for("the output", |s| s.lines().iter().any(|l| l == "alpha beta"));
    t.keys(&["C-b", "["]);
    t.wait_for("the visual mode", |s| mode_shown(s) == "VISUAL");
    t.type_text("k0wvey");
    assert_eq!(copies(&mut t, 1), ["beta"]);
    assert_eq!(env.run(&["paste", "-s", "cp"]), "beta");
    let mut copy = env.command().args(["copy", "-s", "cp"]).stdin(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(copy.stdin.as_mut().unwrap(), b"echo from-cli").unwrap();
    drop(copy.stdin.take());
    assert!(copy.wait().unwrap().success());
    assert_eq!(copies(&mut t, 2)[1], "echo from-cli", "to the clipboard too (o.clipboard)");
    assert_eq!(env.run(&["paste", "-s", "cp", "-n", "1"]), "beta");
    t.keys(&["C-b", "]"]);
    t.wait_for("put at the prompt", |s| s.lines().iter().any(|l| is_prompt(l) && l.ends_with("echo from-cli")));
    t.key("Enter");
    t.wait_for("run", |s| s.lines().iter().any(|l| l == "from-cli"));
}

#[test]
fn borders_drag_and_the_shipped_keys_resize_panes() {
    let env = Env::new("resize");
    let mut t = Term::spawn(&[bin(), "-s", "r"], &env.options());
    t.wait_for("the prompt", prompt);
    // 100 columns: 49 + border + 50.
    t.keys(&["C-b", "%"]);
    t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
    t.drag((49, 5), (70, 5));
    t.type_text("clear; stty size\n");
    // `stty size` prints "ROWS COLS".
    let widths = |s: &tuitest::Screen| -> Vec<u16> {
        let lines = s.lines();
        // (Words between blanks and the border's line.)
        let pairs = lines.iter().flat_map(|l| {
            let words: Vec<_> = l
                .split(|c: char| c.is_whitespace() || c == '│')
                .filter(|w| !w.is_empty())
                .map(|w| w.parse::<u16>().ok())
                .collect();
            words.windows(2).filter_map(|w| Some((w[0]?, w[1]?))).collect::<Vec<_>>()
        });
        pairs.map(|(_, cols)| cols).collect()
    };
    t.wait_for("the new size", |s| widths(s).contains(&29));
    // The shipped mappings: the right pane five columns wider (Vim's <C-w>>).
    t.keys(&["C-b", "5", ">", "Esc"]);
    t.type_text("clear; stty size\n");
    t.wait_for("five columns wider", |s| widths(s).contains(&34));
}

#[test]
fn images_from_a_program_show_inside_its_pane() {
    let env = Env::new("graphics");
    let mut t = Term::spawn(&[bin(), "-s", "g"], &env.options());
    t.wait_for("the prompt", prompt);
    // The right half (100 columns: 49 + border + 50).
    t.keys(&["C-b", "%"]);
    t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
    // A 2x2 RGBA image over 4x2 cells, by the kitty graphics protocol.
    t.type_text("clear; printf '\\033_Ga=T,f=32,s=2,v=2,c=4,r=2,q=2;/wAA/wD/AP8AAP///////w==\\033\\\\'; echo\n");
    let s = t.wait_for("the image", |s| s.images.iter().any(|p| p.width == 2 && p.height == 2));
    let p = s.images.iter().find(|p| p.width == 2 && p.height == 2).unwrap();
    assert!(p.col >= 50, "inside the right pane: {p:?}");
    assert_eq!((p.cols, p.rows), (4, 2), "{p:?}");
}

/// Cells of the default float on a 100x30 screen: its frame (centred, 80% by
/// 80%) and its content inside the frame.
const FLOAT_FRAME: (u16, u16, u16, u16) = (10, 3, 80, 23);
const FLOAT_CONTENT: (u16, u16, u16, u16) = (11, 4, 78, 21);

/// Whether anything of a lower pane shows inside the default float: a `0`
/// from the shell below.
/// A shell prompt at the top left of the default float's content (the
/// frame's right edge ends the row).
fn float_prompt(s: &Screen) -> bool {
    let row = s.row_from(FLOAT_CONTENT.1, FLOAT_CONTENT.0);
    row.starts_with('$') || row.starts_with("sh-")
}

fn shows_through(s: &Screen) -> Option<(u16, u16)> {
    let (x0, y0, w, h) = FLOAT_FRAME;
    (y0..y0 + h).flat_map(|y| (x0..x0 + w).map(move |x| (x, y))).find(|&(x, y)| s.cell(x, y).text == "0")
}

fn a_floating_shell_covers_a_shell_and_a_pdf(pixels: PixelPath) {
    let env = Env::with_pixels("floats", pixels);
    let mut t = Term::spawn(&[bin(), "-s", "f"], &env.options());
    t.wait_for("the prompt", prompt);
    // Zeros all over the left half.
    t.type_text("clear; for i in $(seq 28); do printf '%049d\\n' 0; done\n");
    t.wait_for("zeros", |s| s.lines().iter().filter(|l| l.starts_with("0000")).count() >= 25);
    let pdf = fixture("sample.pdf");
    env.run(&["action", "-s", "f", "new-pane", &pdf.display().to_string()]);
    t.wait_for("pages of the PDF", |s| s.images.iter().any(|p| p.col >= 50 && p.cols > 1));
    env.run(&["action", "-s", "f", "open-float"]);
    t.wait_for("a prompt in the float", float_prompt);
    let (cx, cy, cw, ch) = FLOAT_CONTENT;
    t.type_text("echo inside-$((3*4))\n");
    let s = t.wait_text("inside-12");
    assert_eq!(shows_through(&s), None, "the shell below shows through");
    // No image of the PDF inside the float: only its frame's lines are
    // images there, and they stay in the frame's cells.
    let content = |p: &tuitest::Placement| {
        p.col < (cx + cw) as i32
            && p.col + p.cols as i32 > cx as i32
            && p.row < (cy + ch) as i32
            && p.row + p.rows as i32 > cy as i32
    };
    let inside: Vec<_> = s.images.iter().filter(|p| content(p)).collect();
    assert!(inside.is_empty(), "images inside the float: {inside:?}");
    assert!(s.images.iter().any(|p| p.col >= 90 && p.cols > 1), "the PDF beside the float still shows");
}

#[test]
fn a_floating_shell_inside_tmux() {
    if !tuitest::have_tmux() {
        eprintln!("SKIPPED: tmux not found");
        return;
    }
    let env = Env::new("floats-tmux");
    let mut t = Term::inside_tmux(&["env", "SHELL=/bin/sh", bin(), "-s", "ft"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("clear; for i in $(seq 28); do printf '%098d\\n' 0; done\n");
    t.wait_for("zeros", |s| s.lines().iter().filter(|l| l.starts_with("0000")).count() >= 25);
    env.run(&["action", "-s", "ft", "open-float"]);
    t.wait_for("a prompt in the float", float_prompt);
    t.type_text("clear\n");
    let s = t.wait_for("the float cleared", |s| shows_through(s).is_none());
    // Its frame is text; no image (placeholder) is over it or its content.
    assert_eq!(s.cells[(FLOAT_FRAME.1 + 5) as usize][FLOAT_FRAME.0 as usize].text, "│", "the frame's left edge");
    let cells = s.placeholder_cells();
    let (fx, fy, fw, fh) = FLOAT_FRAME;
    assert!(!cells.iter().any(|&(x, y)| x >= fx && x < fx + fw && y >= fy && y < fy + fh), "no image over the float");
}

#[test]
fn a_float_moves_by_its_title_edge_and_a_click_raises_it() {
    let env = Env::new("float-drag");
    let mut t = Term::spawn(&[bin(), "-s", "fd"], &env.options());
    t.wait_for("the prompt", prompt);
    env.run(&["action", "-s", "fd", "open-float"]);
    t.wait_for("a prompt in the float", float_prompt);
    // The title edge from column 30 to 35, row 3 to 5: the float moves 5
    // right and 2 down.
    t.drag((30, FLOAT_FRAME.1), (35, FLOAT_FRAME.1 + 2));
    let (cx, cy) = (FLOAT_CONTENT.0 + 5, FLOAT_CONTENT.1 + 2);
    t.wait_for("the float moved", |s| s.row_from(cy, cx).starts_with('$'));
    t.type_text("stty size\n");
    t.wait_for("its shell's size", |s| s.row_from(cy + 1, cx).starts_with("21 78"));
    // A click on the tiled shell focuses it; typing goes there.
    t.click(2, 1);
    t.type_text("echo tiled-$((1+1))\n");
    t.wait_text("tiled-2");
    // A second float (centred: the focus is not in a float) over the first;
    // a click on the first's right edge, beside the second, raises it.
    env.run(&["action", "-s", "fd", "open-float", "--", "sh", "-c", "echo second; sleep 30"]);
    t.wait_text("second");
    t.click(FLOAT_FRAME.0 + 5 + FLOAT_FRAME.2 - 1, cy + 10);
    t.type_text("echo first-$((2+3))\n");
    t.wait_text("first-5");
}

#[test]
fn a_program_that_stops_reading_does_not_stop_the_session() {
    let env = Env::new("stuck");
    let mut t = Term::spawn(&[bin(), "-s", "st"], &env.options());
    t.wait_for("the prompt", prompt);
    // Raw mode, never reading: its input buffer fills after a few KB.
    t.type_text("stty raw -echo; echo stuck; sleep 100\n");
    t.wait_text("stuck");
    t.paste(&"x".repeat(1 << 20));
    // Writing that blocked the session thread: nothing went on after it.
    t.keys(&["C-b", "%"]);
    t.wait_for("a prompt in the new pane", |s| is_prompt(&s.row_from(0, 50)));
    t.type_text("echo alive-$((1+2))\n");
    t.wait_text("alive-3");
}

#[test]
fn sessions_that_cannot_start_fail_the_command() {
    let env = Env::new("nostart");
    // A missing file: refused before any server starts.
    let out = env.command().args(["-s", "m", "missing.pdf"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no such file"), "{out:?}");
    // A file that is no PDF: the server says why, and the client fails.
    let bad = env.path("bad.pdf");
    std::fs::write(&bad, "not a PDF %%EOF").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "b", &bad.display().to_string()], &env.options());
    // It fails at once: as the attached client, or from the server's log
    // when it went before the client attached.
    t.wait_for("the reason", |s| s.contains("[session b:") || s.contains("the session server exited"));
    assert_ne!(t.wait_exit(), 0);
}

#[test]
fn inside_a_session_temzdf_means_that_session() {
    let env = Env::new("inside");
    let mut t = Term::spawn(&[bin(), "-s", "in"], &env.options());
    t.wait_for("the prompt", prompt);
    // Attaching to the session from its own pane is refused.
    t.type_text(&format!("{bin} attach in; echo status=$?\n", bin = bin()));
    t.wait_text("status=1");
    assert!(t.screen().contains("inside itself"), "{}", t.screen().text());
    // Actions without -s go to the session the pane is in.
    t.type_text(&format!("clear; {bin} action message hello-$((4*5))\n", bin = bin()));
    t.wait_text("hello-20");
}

#[test]
fn a_session_shown_in_another_does_not_show_that_one() {
    let env = Env::new("nested");
    let mut t = Term::spawn(&[bin(), "-s", "outer"], &env.options());
    t.wait_for("the prompt", prompt);
    // A session nested in outer's pane, by design.
    t.type_text(&format!("{bin} -s inner\n", bin = bin()));
    t.wait_for("inner's prompt", |s| prompt(s) && !s.contains("-s inner"));
    // Keys reach it once its client took the terminal: until a command runs.
    for _ in 0..30 {
        t.type_text("echo in-$((6*7))\n");
        if t.settle(std::time::Duration::from_millis(300)).contains("in-42") {
            break;
        }
    }
    t.type_text("clear\n");
    // From inner's pane, outer (which shows inner) is refused.
    t.type_text(&format!("{bin} attach outer; echo status=$?\n", bin = bin()));
    t.wait_text("status=1");
    assert!(t.screen().contains("which \"outer\" shows"), "{}", t.screen().text());
}

#[test]
fn unhandled_promise_rejections_are_logged() {
    let env = Env::new("reject");
    env.config(
        "config.js",
        "setTimeout(() => { Promise.reject(new Error(\"boom-in-a-timer\")); }, 0);\nasync function f() { throw \"plain-reason\"; }\nf();\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "rj"], &env.options());
    t.wait_for("the prompt", prompt);
    let log = env.wait_log("rj", "the rejections", |l| l.contains("boom-in-a-timer") && l.contains("plain-reason"));
    assert!(log.contains("unhandled promise rejection"), "{log}");
}

#[test]
fn action_detach_detaches_the_operating_client_only() {
    let env = Env::new("detach-one");
    let mut first = Term::spawn(&[bin(), "-s", "d1"], &env.options());
    first.wait_for("the prompt", prompt);
    let mut second = Term::spawn(&[bin(), "attach", "d1"], &env.options());
    second.wait_for("the prompt", prompt);
    second.type_text("echo second-typed\n");
    second.wait_text("second-typed");
    env.run(&["action", "-s", "d1", "detach"]);
    second.wait_text("[detached from session d1]");
    // The other one is still attached and works.
    first.type_text("echo first-$((2+2))\n");
    first.wait_text("first-4");
}

#[test]
fn a_server_nobody_is_attached_to_listens_again_until_another_server_answers_there() {
    let env = Env::new("orphan");
    // Killed however the test ends; its output kept out of the test's.
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        env.command()
            .args(["server", "o", "--clean", "--"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = env.path("run/temzdf/sessions/o.sock");
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while !socket.exists() {
        assert!(std::time::Instant::now() < deadline, "the server never listened");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Removed (a cleaner, a client that took it for stale): made again.
    let first = temzdf_protocol::file_id(&socket);
    std::fs::remove_file(&socket).unwrap();
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while temzdf_protocol::file_id(&socket).is_none_or(|id| Some(id) == first) {
        assert!(std::time::Instant::now() < deadline, "never listening again");
        assert!(server.0.try_wait().unwrap().is_none(), "the server ended");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Replaced by another server's: the name is that one's now, and
    // nobody can reach this session.
    std::fs::remove_file(&socket).unwrap();
    let _other = temzdf_protocol::Listener::bind(&socket).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if server.0.try_wait().unwrap().is_some() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the server lives on");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The tab line's first row starts with " 1 ".
fn tab_line(s: &Screen) -> bool {
    s.lines().first().is_some_and(|l| l.starts_with(" 1 "))
}

fn tabs_switch_by_keys_and_clicks_and_floats_on_all_tabs_follow(pixels: PixelPath) {
    let env = Env::with_pixels("tabs", pixels);
    env.config(
        "config.js",
        "import { action, keymap } from \"temzdf\";\nkeymap.add(\"normal\", \"F\", () => action.openFloat(null, { tabpage: -1 }));\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "tb"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("echo first-$((1+1))\n");
    t.wait_text("first-2");
    let pdf = fixture("sample.pdf");
    env.run(&["action", "-s", "tb", "new-tab", &pdf.display().to_string()]);
    let s = t.wait_for("the tab line and the PDF", |s| tab_line(s) && s.images.iter().any(|p| p.cols > 1));
    assert!(s.lines()[0].contains(" 2 sample.pdf"), "{}", s.lines()[0]);
    assert!(!s.text().contains("first-2"), "the first tab's shell does not show");
    assert_eq!(env.query("tb", "[temzdf.action.tabs().length, temzdf.action.panes().length]"), "[2,2]");
    // gt: the first tab again, without the PDF's images.
    t.keys(&["C-b", "g", "t"]);
    t.wait_for("the shell's tab", |s| s.text().contains("first-2") && s.images.is_empty());
    // The shell is one row lower and a row shorter.
    t.type_text("stty size\n");
    t.wait_for("its size", |s| s.lines().iter().any(|l| l.starts_with("28 100")));
    // A click on the second tab's label.
    let col = t.screen().lines()[0].find(" 2 ").unwrap() as u16 + 1;
    t.click(col, 0);
    t.wait_for("the PDF's tab", |s| s.images.iter().any(|p| p.cols > 1) && !s.text().contains("first-2"));
    // A float on all tabs shows on both.
    t.keys(&["C-b", "F"]);
    t.wait_for("a prompt in the float", |s| s.row_from(FLOAT_CONTENT.1 + 1, FLOAT_CONTENT.0).starts_with('$'));
    t.type_text("echo everywhere-$((2*3))\n");
    t.wait_text("everywhere-6");
    t.keys(&["C-b", "1", "g", "t"]);
    t.wait_for("the float over the first tab", |s| {
        s.text().contains("everywhere-6") && s.images.iter().all(|p| p.cols <= 1 || p.row > 2)
    });
}

#[test]
fn tabs_inside_tmux() {
    if !tuitest::have_tmux() {
        eprintln!("SKIPPED: tmux not found");
        return;
    }
    let env = Env::new("tabs-tmux");
    let mut t = Term::inside_tmux(&["env", "SHELL=/bin/sh", bin(), "-s", "tt"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text("echo first-$((1+1))\n");
    t.wait_text("first-2");
    env.run(&["action", "-s", "tt", "new-tab", "--", "sh", "-c", "echo second-$((2+2)); sleep 30"]);
    let s = t.wait_for("the second tab", |s| tab_line(s) && s.text().contains("second-4"));
    assert!(!s.text().contains("first-2"));
    t.keys(&["C-b", "g", "T"]);
    t.wait_for("the first tab", |s| tab_line(s) && s.text().contains("first-2") && !s.text().contains("second-4"));
}

#[test]
fn the_terminals_focus_reaches_a_program_in_a_session() {
    let env = Env::new("focus");
    let mut t = Term::spawn(&[bin(), "-s", "fo"], &env.options());
    t.wait_for("the prompt", prompt);
    t.type_text(
        "printf '\\033[?1004h'; stty raw -echo; printf ready; dd bs=1 count=6 2>/dev/null | od -An -c | tr -s ' '\n",
    );
    t.wait_text("ready");
    t.focus(false);
    t.focus(true);
    t.wait_text("033 [ O 033 [ I");
}

#[test]
fn hovering_over_another_client_keeps_the_session_size() {
    use temzdf_protocol::{ClientMsg, ServerMsg};
    let env = Env::new("hover");
    let mut t = Term::spawn(&[bin(), "-s", "hv"], &env.options());
    t.wait_for("the prompt", prompt);
    // A second client, as a GUI would attach, narrower than the terminal: the
    // latest client, so the session takes its size.
    let sock = env.path("run/temzdf/sessions/hv.sock");
    let mut s = temzdf_protocol::Stream::connect(&sock).unwrap();
    let geometry =
        termpix::geom::Geometry { cols: 60, rows: 20, cell: termpix::geom::CellSize { width: 10, height: 20 } };
    let hello = ClientMsg::Hello {
        version: temzdf_protocol::VERSION,
        geometry,
        hints: Default::default(),
        inside: None,
        shared_memory: false,
    };
    temzdf_protocol::send(&mut s, &hello).unwrap();
    let mut r = temzdf_protocol::shared::FdReader::new(s.try_clone().unwrap());
    // The width of the next frame (acknowledged), None when none comes.
    let mut next_width = |s: &mut temzdf_protocol::Stream, wait| {
        s.set_read_timeout(Some(std::time::Duration::from_millis(wait))).unwrap();
        loop {
            match temzdf_protocol::recv_server(&mut r) {
                Ok(Some((ServerMsg::Frame { seq, frame, .. }, _))) => {
                    temzdf_protocol::send(&mut *s, &ClientMsg::FrameAck(seq)).unwrap();
                    return frame.text.iter().map(|g| g.col + g.width()).max();
                }
                Ok(Some(_)) => {}
                _ => return None,
            }
        }
    };
    while next_width(&mut s, 10_000).expect("frames for the second client") != 60 {}
    // The pointer passes over the terminal's window, which is not in use.
    for col in 10..20 {
        t.hover(col, 5);
    }
    while let Some(w) = next_width(&mut s, 1_000) {
        assert_eq!(w, 60, "hovering made the terminal the latest client");
    }
    // Clicking is using it: its size applies.
    t.click(10, 5);
    while next_width(&mut s, 10_000).expect("a frame at the terminal's size") != 100 {}
}

#[test]
fn clients_of_one_session_take_pixels_each_their_own_way() {
    use temzdf_protocol::shared::FdReader;
    use temzdf_protocol::{ClientMsg, ServerMsg};
    use temzdf_scene::ImageUpdate;
    let env = Env::new("pixel-paths");
    let pdf = fixture("sample.pdf");
    let mut t = Term::spawn(&[bin(), "-s", "px", &pdf.display().to_string()], &env.options());
    t.wait_for("the page", |s| !s.images.is_empty());
    let sock = env.path("run/temzdf/sessions/px.sock");
    let geometry =
        termpix::geom::Geometry { cols: 100, rows: 30, cell: termpix::geom::CellSize { width: 10, height: 20 } };
    // Each client gets every image when it attaches: the first frame with
    // pixels, and how many descriptors (images in shared memory) came.
    let first_frame = |shared_memory: bool| {
        let s = temzdf_protocol::Stream::connect(&sock).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let hello = ClientMsg::Hello {
            version: temzdf_protocol::VERSION,
            geometry,
            hints: Default::default(),
            inside: None,
            shared_memory,
        };
        temzdf_protocol::send(&mut &s, &hello).unwrap();
        let mut r = FdReader::new(s.try_clone().unwrap());
        loop {
            match temzdf_protocol::recv_server(&mut r).unwrap().expect("a frame").0 {
                ServerMsg::Frame { updates, .. } if !updates.is_empty() => {
                    let mut images: Vec<_> = updates
                        .into_iter()
                        .filter_map(|u| match u {
                            ImageUpdate::Set(k, i) => Some((k, i)),
                            ImageUpdate::Remove(_) => None,
                        })
                        .collect();
                    images.sort_by_key(|x| x.0);
                    return (images, r.fds_received());
                }
                ServerMsg::Frame { seq, .. } => temzdf_protocol::send(&mut &s, &ClientMsg::FrameAck(seq)).unwrap(),
                _ => {}
            }
        }
    };
    let (by_socket, no_fds) = first_frame(false);
    let (by_memory, fds) = first_frame(true);
    assert_eq!(no_fds, 0, "the socket client gets every image through the socket");
    assert!(fds > 0, "the other gets large images in shared memory");
    // The same images either way, pixels included.
    assert_eq!(by_socket, by_memory);
}

#[test]
fn an_attaching_client_is_told_how_to_look() {
    use temzdf_protocol::{ClientMsg, ServerMsg};
    let env = Env::new("appearance");
    env.config(
        "config.js",
        "import { o } from \"temzdf\";\no.background = \"#102030\";\no.guifont = [{ font: \"Mono\", size: 11 }];\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "ap"], &env.options());
    t.wait_for("the prompt", prompt);
    // A second client, as a GUI would attach.
    let sock = env.path("run/temzdf/sessions/ap.sock");
    let mut s = temzdf_protocol::Stream::connect(&sock).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let geometry =
        termpix::geom::Geometry { cols: 80, rows: 24, cell: termpix::geom::CellSize { width: 10, height: 20 } };
    let hello = ClientMsg::Hello {
        version: temzdf_protocol::VERSION,
        geometry,
        hints: Default::default(),
        inside: None,
        shared_memory: false,
    };
    temzdf_protocol::send(&mut s, &hello).unwrap();
    let looks = loop {
        match temzdf_protocol::recv::<ServerMsg>(&mut s).unwrap().unwrap() {
            ServerMsg::Appearance(a) => break a,
            ServerMsg::Frame { .. } => panic!("a frame before the appearance"),
            _ => {}
        }
    };
    let font = temzdf_scene::FontEntry { family: "Mono".into(), size: Some(11.0) };
    assert_eq!((looks.background, looks.font), (Some([0x10, 0x20, 0x30]), vec![font]));
}

/// The names `temzdf ls` lists.
fn session_names(env: &Env) -> Vec<String> {
    env.run(&["ls"]).lines().filter_map(|l| l.split_whitespace().next()).map(str::to_owned).collect()
}

#[test]
fn a_file_named_like_an_option_gets_a_session() {
    let env = Env::new("dash");
    std::fs::copy(fixture("sample.pdf"), env.path("-draft.pdf")).unwrap();
    let opts = Options { cwd: Some(env.path("")), ..env.options() };
    let mut t = Term::spawn(&[bin(), "-s", "./-draft.pdf"], &opts);
    t.wait_for("pages", |s| !s.images.is_empty());
    assert_eq!(session_names(&env), ["draft"]);
}

#[test]
fn a_log_directory_that_is_not_utf8_is_refused_at_once() {
    let env = Env::new("logdir");
    // Options take UTF-8 only: the shell makes the name.
    let script =
        format!("TEMZDF_LOG_DIR=\"{}/l$(printf '\\377')\" exec {bin} -s u", env.path("log").display(), bin = bin());
    let start = std::time::Instant::now();
    let mut t = Term::spawn(&["sh", "-c", &script], &env.options());
    let s = t.wait_for("the error", |s| s.lines().iter().any(|l| l.contains("UTF-8")));
    assert!(s.lines().iter().any(|l| l.contains("TEMZDF_LOG_DIR")), "{:?}", s.lines());
    assert!(start.elapsed() < std::time::Duration::from_secs(4), "no wait for a server");
    assert!(!session_names(&env).contains(&"u".to_owned()));
}

#[test]
fn a_session_name_that_is_also_a_file_name() {
    let env = Env::new("namefile");
    std::fs::write(env.path("build"), "#!/bin/sh\n").unwrap();
    let opts = Options { cwd: Some(env.path("")), ..env.options() };
    let mut t = Term::spawn(&[bin(), "-s", "build"], &opts);
    t.wait_for("the prompt", prompt);
    assert_eq!(session_names(&env), ["build"]);
}

#[test]
fn temzdf_alone_starts_a_session_named_for_it() {
    let env = Env::new("unnamed");
    let mut shell = Term::spawn(&[bin()], &env.options());
    shell.wait_for("the prompt", prompt);
    let pdf = fixture("sample.pdf");
    let mut viewer = Term::spawn(&[bin(), &pdf.display().to_string()], &env.options());
    viewer.wait_for("pages", |s| !s.images.is_empty());
    assert_eq!(session_names(&env), ["alfa", "bravo"]);
    // From a session's pane: one more session, nested.
    shell.type_text(&format!("{bin}\n", bin = bin()));
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while session_names(&env).len() < 3 {
        assert!(std::time::Instant::now() < deadline, "no nested session: {}", shell.screen().text());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(session_names(&env)[2], "charlie");
    shell.type_text("echo nested-$((3*3))\n");
    shell.wait_text("nested-9");
    // `ls` marks the session it runs in; from outside, none.
    shell.type_text(&format!("clear; {bin} ls\n", bin = bin()));
    let s = shell.wait_text("(current)");
    let marked: Vec<String> = s.lines().into_iter().filter(|l| l.contains("(current)")).collect();
    assert!(marked.len() == 1 && marked[0].starts_with("charlie "), "{marked:?}");
    assert!(!env.run(&["ls"]).contains("(current)"));
}

#[test]
fn forward_search_goes_to_the_session_showing_the_pdf_or_starts_one() {
    let env = Env::new("forward");
    let pdf = fixture("sample.pdf").display().to_string();
    // Line 44 is on the last page.
    let on_page_3 = |s: &Screen| s.title.contains("3 / 3");
    // Nothing shows it: a new session does, at the place.
    let mut t = Term::spawn(&[bin(), "--forward", "44:sample.tex", &pdf], &env.options());
    let s = t.wait_for("page 3", on_page_3);
    assert!(!s.images.is_empty());
    assert_eq!(session_names(&env), ["alfa"]);
    // Back to the first page; a second search goes to that session.
    t.key("g");
    t.key("g");
    t.wait_for("page 1", |s| s.title.contains("1 / 3"));
    env.run(&["--forward", "44:sample.tex", &pdf]);
    t.wait_for("page 3 again", on_page_3);
    assert_eq!(session_names(&env), ["alfa"]);
}

#[test]
fn an_action_searches_the_focused_pdf() {
    let env = Env::new("search-for");
    let pdf = fixture("sample.pdf").display().to_string();
    let mut t = Term::spawn(&[bin(), "-s", "sf", &pdf], &env.options());
    t.wait_for("page 1", |s| s.title.contains("1 / 3"));
    // Its only hit is on page 2: the view goes there.
    env.run(&["action", "-s", "sf", "search-for", "Back to Section"]);
    t.wait_for("the hit on page 2", |s| s.title.contains("2 / 3"));
}

#[test]
fn slash_searches_through_an_input_line_below_the_pdf() {
    let env = Env::new("search-input");
    let pdf = fixture("sample.pdf").display().to_string();
    let mut t = Term::spawn(&[bin(), "-s", "si", &pdf], &env.options());
    t.wait_for("page 1", |s| s.title.contains("1 / 3"));
    // The input line is above the window's status line (30 rows: the PDF
    // pane, its status line, the border, the input, the window's status
    // line), with the cursor after the text.
    t.key("/");
    t.type_text("Back to");
    let s = t.wait_for("the query typed", |s| s.row_from(28, 0) == "/Back to");
    assert_eq!(s.cursor, Some((8, 28)), "{:?}", s.cursor);
    // Each change shows the first hit: its only one is on page 2 (the PDF
    // pane's status line says; the window title is the input's).
    t.wait_for("the hit on page 2", |s| s.row_from(26, 0).contains("1/1   2 / 3"));
    t.key("Enter");
    let s = t.wait_for("the search done", |s| s.row_from(28, 0).contains("/Back to 1/1"));
    assert!(s.lines().iter().all(|l| !l.starts_with("/Back to")), "the input is gone");
    // The input buffer went with it: the document is the only buffer.
    assert_eq!(env.query("si", "temzdf.action.buffers({ all: true }).length"), "1");
    // Esc cancels: back to where it began.
    t.key("g");
    t.wait_for("page 1 again", |s| s.title.contains("1 / 3"));
    t.key("/");
    t.type_text("Back");
    t.wait_for("the hit on page 2", |s| s.row_from(26, 0).contains("2 / 3"));
    t.key("Esc");
    let s = t.wait_for("back on page 1", |s| s.title.contains("1 / 3") && s.row_from(28, 0).contains("1 / 3"));
    assert!(!s.row_from(28, 0).contains("/Back"), "no search left: {:?}", s.row_from(28, 0));
}

/// Options for a terminal without the kitty graphics protocol.
fn no_graphics(env: &Env) -> tuitest::Options {
    let mut opts = env.options();
    opts.env.push(("TERMPIX_GRAPHICS".into(), "off".into()));
    opts
}

#[test]
fn a_terminal_without_graphics_shows_pdf_panes_as_a_line_and_says_why() {
    let env = Env::new("no-graphics");
    let pdf = fixture("sample.pdf").display().to_string();
    let mut t = Term::spawn(&[bin(), "-s", "ng", &pdf], &no_graphics(&env));
    let s = t.wait_for("the PDF pane's line", |s| {
        s.text().contains("PDF viewer disabled (no kitty graphics protocol support)")
    });
    assert!(s.images.is_empty(), "no images: {:?}", s.images);
    assert!(s.text().contains("graphics are turned off (TERMPIX_GRAPHICS=off)"), "why, at the start");
    assert!(s.row_from(28, 0).contains("sample.pdf"), "the status line is text: {:?}", s.row_from(28, 0));
    // A key takes the message away (and does what it does).
    t.key("j");
    t.wait_for("the message gone", |s| !s.text().contains("TERMPIX_GRAPHICS=off"));
    // Another client, with graphics, sees the pages.
    let mut other = Term::spawn(&[bin(), "attach", "ng"], &env.options());
    let s = other.wait_for("the pages", |s| !s.images.is_empty());
    assert!(!s.text().contains("PDF viewer disabled"), "only for terminals without images");
    other.key("C-b");
    other.key("d");
    other.wait_exit();
    t.wait_for("still text only", |s| s.images.is_empty() && s.text().contains("PDF viewer disabled"));
}

#[test]
fn a_program_s_images_without_graphics_are_said() {
    let env = Env::new("no-graphics-img");
    let mut t = Term::spawn(&["env", "SHELL=/bin/sh", bin(), "-s", "ni"], &no_graphics(&env));
    t.wait_for("the prompt", prompt);
    t.key("Enter");
    t.wait_for("the message gone", |s| !s.text().contains("TERMPIX_GRAPHICS=off"));
    // A 2x2 RGBA image over 4x2 cells, by the kitty graphics protocol.
    let image = "printf '\\033_Ga=T,f=32,s=2,v=2,c=4,r=2,q=2;/wAA/wD/AP8AAP///////w==\\033\\\\'; echo\n";
    t.type_text(&format!("clear; {image}"));
    // (The message wraps: its first words.)
    let said = "Images in pane 1 are not shown";
    let s = t.wait_for("the message", |s| s.text().contains(said));
    assert!(s.images.is_empty(), "{:?}", s.images);
}

#[test]
fn the_standalone_viewer_runs_without_graphics() {
    let env = Env::new("no-graphics-standalone");
    let pdf = fixture("sample.pdf").display().to_string();
    let mut t = Term::spawn(&[bin(), "standalone", "pdf", &pdf], &no_graphics(&env));
    let s = t.wait_for("the line", |s| s.text().contains("PDF viewer disabled"));
    assert!(s.images.is_empty());
    t.key("q");
    assert_eq!(t.wait_exit(), 0);
}

#[test]
fn ls_fonts_shows_the_configured_fonts_or_a_sessions() {
    let env = Env::new("ls-fonts");
    env.config(
        "config.js",
        "import { o } from \"temzdf\";\no.guifont = [{ font: \"No Such Font\", size: 12 }, { font: \"Other\" }];\no.guifontwide = [{ font: \"Wide\" }];\n",
    );
    // A stand-in for temzdf-gui: what it was asked.
    let gui = env.path("gui.sh");
    std::fs::write(&gui, "#!/bin/sh\nprintf '%s|' \"$@\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gui, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let out = env.command().args(args).env("TEMZDF_GUI", &gui).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let configured = "ls-fonts|--font|No Such Font:12|--font|Other|--font-wide|Wide|";
    assert_eq!(run(&["ls-fonts"]), configured, "the configuration's");
    assert_eq!(run(&["ls-fonts", "--text", "a"]), format!("{configured}--text|a|"));
    assert_eq!(run(&["ls-fonts", "--font", "X:9"]), "ls-fonts|--font|X:9|", "given");
    // A session's, as changed there.
    let mut t = Term::spawn(&[bin(), "-s", "lf"], &env.options());
    t.wait_for("the prompt", prompt);
    env.run(&["action", "-s", "lf", "font-size", "20"]);
    assert_eq!(run(&["ls-fonts", "-s", "lf"]), "ls-fonts|--font|No Such Font:20|--font|Other|--font-wide|Wide|");
}

/// A session in use whose socket (`whole_dir`: the whole directory, the lock
/// too) a cleaner removed listens again once the server's check (every 2 s)
/// has run: polled for, not slept.
fn removed_socket_is_rebound(name: &str, whole_dir: bool) {
    let env = Env::new(name);
    let mut t = Term::spawn(&[bin(), "-s", name], &env.options());
    t.wait_for("the prompt", prompt);
    let dir = env.path("run/temzdf/sessions");
    if whole_dir {
        std::fs::remove_dir_all(&dir).unwrap();
    } else {
        std::fs::remove_file(dir.join(format!("{name}.sock"))).unwrap();
    }
    // While the socket is gone `ls` does not list the session.
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while !session_names(&env).contains(&name.to_owned()) {
        assert!(std::time::Instant::now() < deadline, "never listening again");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    t.type_text("echo alive-$((1 + 1))\n");
    t.wait_text("alive-2");
}

#[test]
fn a_session_in_use_outlives_a_removed_socket() {
    removed_socket_is_rebound("sock-gone", false);
}

#[test]
fn a_session_in_use_outlives_a_removed_session_directory() {
    removed_socket_is_rebound("dir-gone", true);
}

#[test]
fn sessions_started_at_once_get_names_of_their_own() {
    let env = Env::new("race");
    let (a, b) = (env.path("a.pdf"), env.path("b.pdf"));
    std::fs::copy(fixture("sample.pdf"), &a).unwrap();
    std::fs::copy(fixture("sample.pdf"), &b).unwrap();
    // Started together: both see no session yet and want "alfa".
    let mut ta = Term::spawn(&[bin(), &a.display().to_string()], &env.options());
    let mut tb = Term::spawn(&[bin(), &b.display().to_string()], &env.options());
    // Both pumped at once: waiting on a alone leaves b's capability probe
    // unanswered, and on a loaded machine past its timeout.
    let [sa, sb]: [Screen; 2] =
        Term::wait_for_all(&mut [&mut ta, &mut tb], "the pages", |s| !s.images.is_empty() && s.title.contains(".pdf"))
            .try_into()
            .unwrap();
    // Each client shows its own file, in its own session.
    assert!(sa.title.starts_with("a.pdf"), "{}", sa.title);
    assert!(sb.title.starts_with("b.pdf"), "{}", sb.title);
    let mut names = session_names(&env);
    names.sort();
    assert_eq!(names, ["alfa", "bravo"]);
}

/// A session socket that answers like a server of another temzdf version
/// (a message this version cannot decode).
fn other_version_session(env: &Env, name: &str) {
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    let dir = env.path("run/temzdf/sessions");
    std::fs::create_dir_all(&dir).unwrap();
    for d in [env.path("run/temzdf"), dir.clone()] {
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listener = std::os::unix::net::UnixListener::bind(dir.join(format!("{name}.sock"))).unwrap();
    std::thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf);
            let _ = s.write_all(&[3, 0, 0, 0, 0xff, 0xff, 0xff]);
        }
    });
}

#[test]
fn sessions_of_another_version_keep_their_names() {
    let env = Env::new("otherver");
    other_version_session(&env, "alfa");
    assert!(env.run(&["ls"]).contains("alfa  (another temzdf version"));
    let mut t = Term::spawn(&[bin()], &env.options());
    t.wait_for("the prompt", prompt);
    assert_eq!(session_names(&env), ["bravo", "alfa"], "bravo listed first, then the other version");
    // kill-all-sessions fails on alfa but still ends bravo.
    let out = env.command().arg("kill-all-sessions").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("alfa:"), "{out:?}");
    t.wait_text("[session bravo was killed]");
}

#[test]
fn starting_a_session_without_a_terminal_leaves_nothing_behind() {
    use std::os::unix::process::CommandExt;
    let env = Env::new("notty");
    let pdf = fixture("sample.pdf").display().to_string();
    for args in [vec![pdf.as_str()], vec!["--forward", "44:sample.tex", &pdf], vec!["attach", "-c", "x"]] {
        let mut cmd = env.command();
        cmd.args(&args).stdin(std::process::Stdio::null());
        // SAFETY: setsid is async-signal-safe; nothing else runs in the child.
        // A new session: no controlling terminal, as in an editor's job.
        unsafe { cmd.pre_exec(|| rustix::process::setsid().map(drop).map_err(Into::into)) };
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("no terminal"), "{out:?}");
        assert_eq!(env.run(&["ls"]).trim(), "no sessions", "{args:?}");
    }
}

#[test]
fn closing_a_tab_page_runs_the_close_hooks_of_its_panes() {
    let env = Env::new("tabclose");
    env.config(
        "config.js",
        "import { on } from \"temzdf\";\non(\"PaneClosePre\", (id) => console.log(`closing ${id}`));\n",
    );
    let mut t = Term::spawn(&[bin(), "-s", "tc"], &env.options());
    t.wait_for("the prompt", prompt);
    env.run(&["action", "-s", "tc", "new-tab", "--", "sleep", "30"]);
    env.run(&["action", "-s", "tc", "split", "right"]);
    env.run(&["action", "-s", "tc", "close-tab"]);
    let lines = env.wait_log("tc", "the hooks", |l| l.matches("closing ").count() >= 2);
    assert_eq!(lines.matches("closing ").count(), 2, "{lines}");
    assert_eq!(env.query("tc", "temzdf.action.panes().length"), "1", "the tab page went");
}

#[test]
fn options_a_command_does_not_use_are_named() {
    let env = Env::new("unused-opts");
    let out = env.command().args(["ls", "--clean"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("--clean is not used by list-sessions"), "{out:?}");
    let png = env.path("x.png").display().to_string();
    let pdf = fixture("sample.pdf").display().to_string();
    let args = ["standalone", "pdf", &pdf, "--render-frame", &png, "--forward", "1:x.tex", "--clean"];
    let out = env.command().args(args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--forward is not used by --render-frame"), "{err}");
    assert!(err.contains("--clean is not used by --render-frame"), "{err}");
}

/// Wait until `path` holds `want` (a write by the session).
fn wait_file(path: &std::path::Path, want: &str) {
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    loop {
        let now = std::fs::read_to_string(path).unwrap_or_default();
        if now == want {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{}: {now:?}, waiting for {want:?}", path.display());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn text_panes_edit_as_vim_without_a_configuration() {
    let env = Env::new("text-default");
    let file = env.path("d.txt");
    std::fs::write(&file, "one\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "td", file.to_str().unwrap()], &env.options());
    t.wait_text("one");
    t.wait_text("vim/normal");
}

/// The swap files of `file` in `env`'s state directory, by name.
fn swap_files(env: &Env, file: &std::path::Path) -> Vec<PathBuf> {
    let canonical = std::fs::canonicalize(file).unwrap();
    let base = canonical.to_string_lossy().replace('/', "%");
    let dir = env.path("state/temzdf/swap");
    let mut v: Vec<PathBuf> =
        std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    v.retain(|p| {
        p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&base) && !n.to_string_lossy().ends_with(".tmp"))
    });
    v.sort();
    v
}

#[test]
fn a_crashed_sessions_swap_file_is_asked_about_and_recovers() {
    let env = Env::new("swap-crash");
    env.config("config.ts", &format!("{NOTEPAD}import {{ o }} from \"temzdf\";\no.updatetime = 100;\n"));
    let file = env.path("s.txt");
    std::fs::write(&file, "base\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "s1", file.to_str().unwrap()], &env.options());
    t.wait_text("base");
    t.type_text("lost ");
    t.wait_text("lost base");
    // Written o.updatetime after the last change.
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    let swap = loop {
        let found = swap_files(&env, &file)
            .into_iter()
            .find(|p| std::fs::read_to_string(p).is_ok_and(|s| s.contains("lost base")));
        if let Some(p) = found {
            break p;
        }
        assert!(std::time::Instant::now() < deadline, "no swap file with the change: {:?}", swap_files(&env, &file));
        t.pump(std::time::Duration::from_millis(50));
    };
    assert!(swap.to_string_lossy().ends_with(".swp"));
    // The server killed (a crash): its swap file stays.
    let json = std::fs::read_to_string(&swap).unwrap();
    let pid = json.split("\"pid\":").nth(1).unwrap().split([',', '}']).next().unwrap().to_owned();
    assert!(std::process::Command::new("kill").args(["-9", &pid]).status().unwrap().success());
    t.pump(std::time::Duration::from_millis(300));
    assert!(swap.exists());
    // Opened again: Neovim's ATTENTION, and R recovers.
    let mut t = Term::spawn(&[bin(), "-s", "s2", file.to_str().unwrap()], &env.options());
    t.wait_text("E325: ATTENTION");
    t.wait_text("(R)ecover");
    t.type_text("r");
    t.wait_text("lost base");
    t.wait_text("s.txt [+]");
    t.wait_text("Recovery completed");
    let names = swap_files(&env, &file);
    assert_eq!(names.len(), 2, "the old one and its own (.swo): {names:?}");
    assert!(names.iter().any(|p| p.to_string_lossy().ends_with(".swo")));
}

#[test]
fn a_running_sessions_swap_file_is_passed_over() {
    let env = Env::new("swap-running");
    env.config("config.ts", NOTEPAD);
    let file = env.path("r.txt");
    std::fs::write(&file, "shared\n").unwrap();
    let mut a = Term::spawn(&[bin(), "-s", "ra", file.to_str().unwrap()], &env.options());
    a.wait_text("shared");
    let mut b = Term::spawn(&[bin(), "-s", "rb", file.to_str().unwrap()], &env.options());
    b.wait_text("Ignoring the swap file of session ra");
    let s = b.wait_text("shared");
    assert!(!s.text().contains("E325"), "not asked");
    let names = swap_files(&env, &file);
    assert!(
        names.iter().any(|p| p.to_string_lossy().ends_with(".swp"))
            && names.iter().any(|p| p.to_string_lossy().ends_with(".swo")),
        "{names:?}"
    );
    // A normal end: the session's swap file goes, the other's stays.
    env.run(&["kill-session", "rb"]);
    b.wait_text("[session rb was killed]");
    let names = swap_files(&env, &file);
    assert!(names.len() == 1 && names[0].to_string_lossy().ends_with(".swp"), "{names:?}");
    drop(a);
}

#[test]
fn undo_goes_back_past_a_restart_with_undo_files() {
    // Saving and ending through actions (commands will be the user's own).
    let env = Env::new("undofile");
    env.config(
        "config.ts",
        r#"import { action, keymap, o } from "temzdf";
import notepad from "temzdf/edit/notepad";
import vim from "temzdf/edit/vim";
vim.disable();
notepad.enable();
o.undofile = true;
keymap.add("edit", "<F5>", () => action.write());
keymap.add("edit", "<F6>", () => action.text.undo());
keymap.add("edit", "<F7>", () => action.killSession());
"#,
    );
    let file = env.path("u.txt");
    std::fs::write(&file, "base\n").unwrap();
    let args = [bin(), "-s", "u", file.to_str().unwrap()];
    let mut t = Term::spawn(&args, &env.options());
    t.wait_text("base");
    t.type_text("new ");
    t.wait_text("new base");
    t.key("F5");
    wait_file(&file, "new base\n");
    t.key("F7");
    t.wait_text("[session u was killed]");
    // Again: the undo tree came back with the file.
    let mut t = Term::spawn(&args, &env.options());
    t.wait_text("new base");
    t.key("F6");
    t.wait_for("undone", |s| s.lines().iter().any(|l| l.trim_end() == "base"));
}

/// Write a `w` x `h` PNG of one colour at `path`.
fn write_png(path: &std::path::Path, w: u32, h: u32) {
    let file = std::fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().unwrap();
    writer.write_image_data(&vec![200; (w * h * 4) as usize]).unwrap();
}

/// A configuration that edits without modes and, on <F5>, decorates the
/// buffer with `decoration` (JavaScript, `id` the image read from `png`).
fn image_config(png: &std::path::Path, decoration: &str) -> String {
    format!(
        "{NOTEPAD}import {{ action, keymap }} from \"temzdf\";\n\
         keymap.add(\"edit\", \"<F5>\", () => {{ const id = action.loadImage({png:?}); {decoration} }});\n"
    )
}

#[test]
fn an_inline_image_is_placed_in_its_cells_or_its_alt_text_shown() {
    let png = |env: &Env| {
        let p = env.path("pic.png");
        // tuitest's cells are 10x20 pixels: four columns one row high.
        write_png(&p, 40, 20);
        p
    };
    let deco = "action.buffer.addDecoration({ start: { line: 0, character: 1 }, end: { line: 0, character: 1 } }, \
                { virtImage: { image: id, alt: \"pic\" }, virtTextPos: \"inline\" });";
    let env = Env::new("text-image");
    env.config("config.ts", &image_config(&png(&env), deco));
    let file = env.path("i.txt");
    std::fs::write(&file, "abc\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "ti", file.to_str().unwrap()], &env.options());
    t.wait_text("abc");
    t.key("F5");
    let s = t.wait_for("the image", |s| s.images.iter().any(|p| p.width == 40));
    let p = s.images.iter().find(|p| p.width == 40).unwrap();
    assert_eq!((p.col, p.row, p.cols, p.rows), (1, 0, 4, 1), "{p:?}");
    assert!(s.lines()[0].starts_with("a    bc"), "{:?}", s.lines()[0]);
    // Without images: the alt text there.
    let env = Env::new("text-image-off");
    env.config("config.ts", &image_config(&png(&env), deco));
    let file = env.path("i.txt");
    std::fs::write(&file, "abc\n").unwrap();
    let mut opts = env.options();
    opts.env.push(("TERMPIX_GRAPHICS".into(), "off".into()));
    let mut t = Term::spawn(&[bin(), "-s", "to", file.to_str().unwrap()], &opts);
    t.wait_text("abc");
    t.key("F5");
    t.wait_for("the alt text", |s| s.lines()[0].starts_with("apic bc"));
}

#[test]
fn a_concealed_range_shows_its_image_off_the_cursor_line() {
    let env = Env::new("text-conceal");
    let png = env.path("pic.png");
    write_png(&png, 20, 20);
    let deco = "action.buffer.addDecoration({ start: { line: 1, character: 1 }, end: { line: 1, character: 5 } }, \
                { conceal: { image: { image: id, alt: \"P\" } } });\
                action.buffer.addDecoration({ start: { line: 0, character: 0 }, end: { line: 0, character: 2 } }, \
                { conceal: { text: \"=\" } });";
    env.config("config.ts", &image_config(&png, deco));
    let file = env.path("c.txt");
    std::fs::write(&file, "<-a\nx\\picy\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "tc", file.to_str().unwrap()], &env.options());
    t.wait_text("picy");
    t.key("F5");
    // The cursor on the first line: that one as it is, the second
    // concealed by the image (two columns).
    let s = t.wait_for("the image", |s| s.images.iter().any(|p| p.width == 20));
    let p = s.images.iter().find(|p| p.width == 20).unwrap();
    assert_eq!((p.col, p.row, p.cols, p.rows), (1, 1, 2, 1), "{p:?}");
    assert!(s.lines()[0].starts_with("<-a") && s.lines()[1].starts_with("x  y"), "{:?}", s.lines());
    // Down: the first concealed, the second as it is.
    t.key("Down");
    t.wait_for("the other line", |s| {
        s.lines()[0].starts_with("=a") && s.lines()[1].starts_with("x\\picy") && s.images.is_empty()
    });
}

#[test]
fn virtual_lines_show_text_and_an_image_between_the_lines() {
    let deco = "action.buffer.addDecoration({ start: { line: 0, character: 0 }, end: { line: 0, character: 0 } }, \
                { virtLines: { image: { image: id, alt: \"P\" } } });\
                action.buffer.addDecoration({ start: { line: 1, character: 0 }, end: { line: 1, character: 0 } }, \
                { virtLines: { text: [\"-- up --\"], above: true } });";
    for graphics in [true, false] {
        let env = Env::new(if graphics { "text-vlines" } else { "text-vlines-off" });
        let png = env.path("pic.png");
        // tuitest's cells are 10x20 pixels: two columns, two rows.
        write_png(&png, 20, 40);
        env.config("config.ts", &image_config(&png, deco));
        let file = env.path("v.txt");
        std::fs::write(&file, "ab\ncd\n").unwrap();
        let mut opts = env.options();
        if !graphics {
            opts.env.push(("TERMPIX_GRAPHICS".into(), "off".into()));
        }
        let mut t = Term::spawn(&[bin(), "-s", "tv", file.to_str().unwrap()], &opts);
        t.wait_text("cd");
        t.key("F5");
        let s = t.wait_for("the lines", |s| s.lines()[4].starts_with("cd"));
        let l = s.lines();
        assert!(l[0].starts_with("ab") && l[3].starts_with("-- up --"), "{l:?}");
        if graphics {
            let p = s.images.iter().find(|p| p.width == 20).expect("the image");
            assert_eq!((p.col, p.row, p.cols, p.rows), (0, 1, 2, 2), "{p:?}");
        } else {
            assert!(l[1].starts_with("P ") && l[2].chars().take(10).all(|c| c == ' '), "{l:?}");
        }
        // The cursor goes from ab to cd.
        t.key("Down");
        t.wait_for("the cursor on cd", |s| s.cursor.is_some_and(|c| c.1 == 4));
    }
}

/// A configuration where <F5> shows the focused text pane's file in the
/// Markdown viewer.
fn markdown_config(file: &std::path::Path) -> String {
    format!(
        "import {{ action, keymap }} from \"temzdf\";\n\
         keymap.add(\"vim/normal\", \"<F5>\", () => {{ action.markdown.open({file:?}, {{ pane: action.focusedPane() ?? undefined }}); }});\n"
    )
}

#[test]
fn the_markdown_viewer_copies_follows_links_and_lists_its_headings() {
    let env = Env::new("markdown-text");
    let file = env.path("doc.md");
    std::fs::write(&file, "# Title\n\nSome *text* and $\\alpha^2$.\n\nSee [far](#far).\n\n## Far\n\nThe end.\n")
        .unwrap();
    env.config("config.ts", &markdown_config(&file));
    let mut t = Term::spawn(&[bin(), "-s", "mt", file.to_str().unwrap()], &env.options());
    t.wait_text("# Title");
    t.key("F5");
    let s = t.wait_for("the viewer", |s| s.lines()[1].starts_with("═════"));
    assert!(s.lines()[2].trim().is_empty() && s.lines()[3].starts_with("Some text and α²."), "{:?}", s.lines());
    // Vim's keys select and copy what is shown.
    t.type_text("jjjVy");
    assert_eq!(copies(&mut t, 1)[0], "Some text and α².\n");
    // <CR> on the link goes to its heading; elsewhere it moves down.
    t.type_text("jjw");
    t.key("Enter");
    t.wait_for("the heading", |s| s.cursor.is_some_and(|c| s.lines()[c.1 as usize].starts_with("Far")));
    // gO lists the headings; <CR> goes to the one chosen.
    t.type_text("gO");
    t.wait_text("Outline");
    t.key("Enter");
    t.wait_for("the first heading", |s| s.cursor.is_some_and(|c| c.1 == 0) && !s.text().contains("Outline"));
    // A text pane to the Ex commands on text (its kind is markdown).
    t.type_text(":4");
    t.key("Enter");
    t.wait_for("line 4", |s| s.cursor.is_some_and(|c| c.1 == 3));
}

#[test]
fn the_markdown_viewers_graphics_mode_is_pixels_or_says_why_not() {
    for graphics in [true, false] {
        let env = Env::new(if graphics { "markdown-graphics" } else { "markdown-graphics-off" });
        let file = env.path("doc.md");
        std::fs::write(&file, "# Title\n\nText.\n").unwrap();
        env.config("config.ts", &markdown_config(&file));
        let mut opts = env.options();
        if !graphics {
            opts.env.push(("TERMPIX_GRAPHICS".into(), "off".into()));
        }
        let mut t = Term::spawn(&[bin(), "-s", "mg", file.to_str().unwrap()], &opts);
        t.wait_text("# Title");
        t.key("F5");
        t.wait_text("═════");
        // <Tab>: the graphics mode, and back.
        t.key("Tab");
        if graphics {
            let s = t.wait_for("the page", |s| !s.images.is_empty() && s.text().contains("markdown"));
            assert!(s.images.iter().all(|p| p.col == 0), "{:?}", s.images);
        } else {
            t.wait_text("Markdown graphics mode disabled");
        }
        t.key("Tab");
        t.wait_for("the text mode", |s| s.lines()[1].starts_with("═════") && s.images.is_empty());
    }
}

#[test]
fn a_drag_in_the_markdown_graphics_mode_copies_its_text() {
    let env = Env::new("markdown-select");
    let file = env.path("doc.md");
    // Paragraphs of words all down the page: a press anywhere left lands
    // on text.
    let para: Vec<String> = (0..40).map(|i| format!("word{i}")).collect();
    std::fs::write(&file, format!("{}\n\n", para.join(" ")).repeat(8)).unwrap();
    env.config("config.ts", &markdown_config(&file));
    let mut t = Term::spawn(&[bin(), "-s", "ms", file.to_str().unwrap()], &env.options());
    t.wait_text("word0 word1");
    t.key("F5");
    t.wait_text("word0 word1");
    t.key("Tab");
    t.wait_for("the page", |s| !s.images.is_empty() && s.text().contains("markdown"));
    t.drag((10, 4), (60, 7));
    assert_eq!(copies(&mut t, 1).len(), 1, "to the clipboard");
    let copied = t.copied()[0].clone();
    assert!(copied.contains("word") && copied.len() > 20, "{copied:?}");
    assert_eq!(env.run(&["paste", "-s", "ms"]), copied);
}

#[test]
fn a_text_file_is_edited_without_modes_and_written() {
    let env = Env::new("text-edit");
    env.config("config.ts", NOTEPAD);
    let file = env.path("notes.txt");
    std::fs::write(&file, "hello world\nsecond\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "e", file.to_str().unwrap()], &env.options());
    t.wait_text("hello world");
    // Typing goes in at the cursor; the status line shows the change.
    t.type_text("abc ");
    t.wait_text("abc hello world");
    t.wait_text("notes.txt [+]");
    // Shift with arrows selects; typing replaces the selection.
    t.keys(&["End", "S-C-Left"]);
    t.type_text("there");
    t.wait_text("abc hello there");
    // A new line, a word deleted, then <C-s> writes it.
    t.keys(&["Down", "End", "Enter"]);
    t.type_text("third");
    t.wait_for("the new line", |s| s.text().contains("second\nthird"));
    t.keys(&["C-s"]);
    wait_file(&file, "abc hello there\nsecond\nthird\n");
    t.wait_for("not modified", |s| !s.text().contains("[+]"));
    // Undo takes back the typing (one step) and the line break.
    t.keys(&["C-z", "C-z"]);
    t.wait_for("the undo", |s| s.text().contains("second\n") && !s.text().contains("third"));
    t.wait_text("notes.txt [+]");
    // <C-b> reaches the normal mode as from other panes.
    t.keys(&["C-b", "q"]);
}

#[test]
fn a_mode_with_a_fallback_function_reads_one_key() {
    let env = Env::new("text-fallback");
    env.config(
        "config.ts",
        r#"import notepad from "temzdf/edit/notepad";
import vim from "temzdf/edit/vim";
vim.disable();
notepad.enable();
import { action, defineMode, keymap } from "temzdf";
// f{char}: the next key goes to a function, then the mode is left.
defineMode("find", {
  transient: true,
  fallback: (_ctx, key) => {
    const line = action.text.line(action.text.cursor().line);
    const at = line.indexOf(key.text ?? "", action.text.cursor().character + 1);
    if (at >= 0) action.text.setCursor({ line: action.text.cursor().line, character: at });
    console.log(`found ${key.keys} at ${at}`);
    action.exitMode();
  },
});
keymap.add("edit", "<C-f>", () => action.switchMode("find"));
"#,
    );
    let file = env.path("f.txt");
    std::fs::write(&file, "abcdef\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "f", file.to_str().unwrap()], &env.options());
    t.wait_text("abcdef");
    t.keys(&["C-f", "d"]);
    env.wait_log("f", "the fallback", |l| l.contains("found d at 3"));
    // Back in the edit mode, at the d: typing goes in there.
    t.type_text("X");
    t.wait_text("abcXdef");
}

#[test]
fn a_file_that_does_not_exist_opens_as_a_new_text_file() {
    let env = Env::new("text-new");
    env.config("config.ts", NOTEPAD);
    let file = env.path("new.txt");
    let mut t = Term::spawn(&[bin(), "-s", "n", file.to_str().unwrap()], &env.options());
    t.wait_text("new.txt");
    t.type_text("first line");
    t.keys(&["C-s"]);
    wait_file(&file, "first line");
    // A missing PDF is still an error, before any session starts.
    let out = env.command().arg(env.path("missing.pdf")).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no such file"));
}

#[test]
fn unsaved_changes_stop_the_session_ending_until_forced() {
    let env = Env::new("text-unsaved");
    let file = env.path("draft.txt");
    std::fs::write(&file, "x\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "u", file.to_str().unwrap()], &env.options());
    t.wait_text("draft.txt");
    t.type_text("more ");
    t.wait_text("draft.txt [+]");
    // temzdf kill-session: refused, with the reason.
    let out = env.command().args(["kill-session", "u"]).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unsaved changes in draft.txt") && err.contains("--force"), "{err}");
    // Closing the last pane by keys: refused, said in a message.
    t.keys(&["C-b", "x"]);
    t.wait_text("unsaved changes in draft.txt");
    // Deleting the buffer from the command line: refused too.
    let out = env.command().args(["action", "-s", "u", "delete-buffer"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("draft.txt has unsaved changes"), "{out:?}");
    // Forced, it ends.
    env.run(&["kill-session", "--force", "u"]);
    t.wait_text("[session u was killed]");
}

#[test]
fn a_cancelling_hook_makes_the_scripts_command_fail_and_kill_session_still_ends_a_clean_session() {
    let env = Env::new("hook-cancel");
    env.config(
        "config.ts",
        r#"import { action, keymap, on } from "temzdf";
on("PaneClosePre", () => ({ cancel: true, reason: "kept by a hook" }));
keymap.add("normal", "c", () => {
  try {
    action.closePane();
  } catch (e) {
    console.log(`closePane: ${(e as Error).message}`);
  }
});
"#,
    );
    let mut t = Term::spawn(&[bin(), "-s", "h"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", "c"]);
    env.wait_log("h", "the refusal", |l| l.contains("closePane: kept by a hook"));
    // Nothing unsaved: kill-session ends it as before.
    env.run(&["kill-session", "h"]);
    t.wait_text("[session h was killed]");
}

#[test]
fn invocations_text_changes_typed_keys_and_scheduled_functions_are_heard_in_order() {
    let env = Env::new("text-events");
    env.config(
        "config.ts",
        r#"import notepad from "temzdf/edit/notepad";
import vim from "temzdf/edit/vim";
vim.disable();
notepad.enable();
import { action, keymap, on, schedule } from "temzdf";
import type { InvokeTarget } from "temzdf";
const log = (s: string) => console.log(s);
const what = (t: InvokeTarget) =>
  typeof t === "number" ? "func" : Array.isArray(t) ? t.map((a) => `${a.name}(${a.args.join(",")})`).join() : `text ${t.textInput}`;
on("InvokePre", (i) => log(`pre ${i.seq} ${what(i.target)} ${i.keys} ${i.source}`));
on("InvokePost", (i) => log(`post ${i.seq} ${i.cursor?.character}`));
on("TextChanged", (_b, c) =>
  log(`changed ${c.cause} ${c.invocation} ${c.changes.map((x) => `${x.range.start.character}-${x.range.end.character}/${x.rangeLength}+${x.text}`)}`));
on("KeyTyped", (k) => log(`key ${k.keys} ${k.source}`));
keymap.add("edit", "<C-t>", () => {
  schedule(() => log("first"));
  schedule(() => log("second"));
  action.text.insert("T");
  log("mapped");
});
"#,
    );
    let file = env.path("e.txt");
    std::fs::write(&file, "ab").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "ev", file.to_str().unwrap()], &env.options());
    t.wait_text("ab");
    t.type_text("x");
    t.wait_text("xab");
    t.keys(&["C-t"]);
    t.wait_text("xTab");
    env.run(&["action", "-s", "ev", "text.type", "Z"]);
    t.wait_text("xTZab");
    env.wait_log("ev", "the action's InvokePost", |l| l.contains("post 3 3"));
    assert_eq!(
        env.script_lines("ev"),
        [
            // Typed text: heard before it is matched, then one invocation
            // with its change.
            "key x typed",
            "pre 1 text x x key",
            "changed typing 1 0-0/0+x",
            "post 1 1",
            // A mapped function: its change is heard before action.text.insert
            // returns; the scheduled functions run after it, in order, then
            // InvokePost.
            "key <C-t> typed",
            "pre 2 func <C-t> key",
            "changed script 2 1-1/0+T",
            "mapped",
            "first",
            "second",
            "post 2 2",
            // A temzdf action.
            "pre 3 text.type(Z)  cli",
            "changed typing 3 2-2/0+Z",
            "post 3 3",
        ]
    );
}

#[test]
fn a_text_file_changed_elsewhere_is_read_again_unless_it_has_changes() {
    let env = Env::new("text-disk");
    env.config("config.ts", NOTEPAD);
    let file = env.path("d.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "dk", file.to_str().unwrap()], &env.options());
    t.wait_text("two");
    // No unsaved changes: read again by itself (the shipped defaults).
    std::fs::write(&file, "one\nTWO\n").unwrap();
    t.wait_text("TWO");
    t.wait_for("not modified", |s| !s.text().contains("[+]"));
    // With changes: said, and writing over it is refused.
    t.keys(&["C-End"]);
    t.type_text("mine");
    t.wait_text("d.txt [+]");
    std::fs::write(&file, "one\nTWO\nthree\n").unwrap();
    t.wait_text("changed on disk");
    t.keys(&["C-s"]);
    t.wait_text("changed on disk since it was read");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\nTWO\nthree\n");
    // reload() takes the file's text; undo brings the changes back.
    env.run(&["action", "-s", "dk", "reload"]);
    t.wait_text("three");
    t.wait_for("not modified", |s| !s.text().contains("[+]"));
    env.run(&["action", "-s", "dk", "text.undo"]);
    t.wait_text("mine");
}

#[test]
fn a_text_file_saved_elsewhere_by_renaming_is_read_again() {
    // Editors that write a temporary file and rename it over the old one
    // (Vim's backupcopy=no, most GUI editors): the file is another one each
    // time, and the watcher still sees the next save.
    let env = Env::new("text-rename");
    let file = env.path("r.txt");
    std::fs::write(&file, "first\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "rn", file.to_str().unwrap()], &env.options());
    t.wait_text("first");
    for text in ["second", "third"] {
        let tmp = env.path("r.txt.tmp");
        std::fs::write(&tmp, format!("{text}\n")).unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        t.wait_text(text);
    }
}

#[test]
fn the_vim_mode_edits_and_writes_a_file() {
    let env = Env::new("vim");
    env.config("config.ts", "import vim from \"temzdf/edit/vim\";\nvim.enable();\n");
    let file = env.path("v.txt");
    std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "vi", file.to_str().unwrap()], &env.options());
    t.wait_text("three");
    t.wait_text("vim/normal");
    // Normal-mode keys do not type; i does, Esc goes back.
    t.type_text("jdd");
    t.wait_for("the line deleted", |s| !s.text().contains("two"));
    t.type_text("ONEW");
    t.wait_text("vim/insert");
    t.key("Esc");
    t.wait_text("vim/normal");
    // :w writes, through the command line below the pane.
    t.type_text(":w\n");
    wait_file(&file, "one\nNEW\nthree\n");
    // :q with the only pane ends the session (nothing unsaved).
    t.type_text(":q\n");
    t.wait_text("[session vi was killed]");
}

#[test]
fn the_vim_mode_runs_macros_and_splits_panes() {
    let env = Env::new("vim-macro");
    env.config("config.ts", "import vim from \"temzdf/edit/vim\";\nvim.enable();\n");
    let file = env.path("m.txt");
    std::fs::write(&file, "a1\na2\na3\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "vm", file.to_str().unwrap()], &env.options());
    t.wait_text("a3");
    t.wait_text("vim/normal");
    // A macro, run until j fails at the last line.
    t.type_text("qaA!");
    t.key("Esc");
    t.type_text("jq9@a");
    t.wait_for("every line", |s| ["a1!", "a2!", "a3!"].iter().all(|l| s.lines().iter().any(|x| x.starts_with(l))));
    t.pump(std::time::Duration::from_millis(300));
    assert!(!t.screen().text().contains("a3!!"), "it stopped at the last line");
    // :vnew beside it, :bn shows m.txt there too, :only leaves one pane.
    t.type_text(":vnew\n");
    t.wait_for("two panes", |s| {
        s.lines().iter().filter(|l| l.contains("a1!")).count() == 1 && s.text().contains("[No Name]")
    });
    t.type_text(":bn\n");
    t.wait_for("m.txt in both", |s| s.lines().iter().any(|l| l.matches("a1!").count() == 2));
    t.type_text(":only\n");
    t.wait_for("one pane", |s| s.lines().iter().all(|l| l.matches("a1!").count() <= 1) && s.text().contains("a1!"));
    t.type_text(":wq\n");
    wait_file(&file, "a1!\na2!\na3!\n");
}

#[test]
fn ex_commands_complete_in_the_command_line() {
    // <Tab> in Vim's command line shows the commands named so far in a
    // popup at the name, above the command line at the bottom; <Tab>
    // again puts the first in, <CR> runs it (rendered for people to look
    // at: target/tuitest/cmdline-completion.png).
    let env = Env::new("cmdline-completion");
    let file = env.path("c.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "cc", file.to_str().unwrap()], &env.options());
    t.wait_text("vim/normal");
    t.type_text(":tabn");
    t.wait_for("the command line", |s| s.lines().iter().any(|l| l.starts_with(":tabn")));
    t.key("Tab");
    let s = t.wait_for("the popup", |s| s.contains("tabnext  command"));
    let lines = s.lines();
    let row = |p: &dyn Fn(&str) -> bool| lines.iter().position(|l| p(l)).unwrap_or_else(|| t.fail("a row", &s));
    let cmdline = row(&|l| l.starts_with(":tabn"));
    let first = row(&|l| l.contains("tabnew   command"));
    let second = row(&|l| l.contains("tabnext  command"));
    assert_eq!((first, second), (cmdline - 2, cmdline - 1), "right above the command line:\n{}", s.text());
    // At the name, after the prompt's ":" (in cells: the split's border
    // beside it takes more than a byte).
    let col = |l: &str, word: &str| l.find(word).map(|b| l[..b].chars().count());
    assert_eq!(col(&lines[first], "tabnew"), Some(1), "{}", s.text());
    assert_eq!(col(&lines[second], "tabnext"), Some(1), "{}", s.text());
    s.save_render("cmdline-completion");
    t.key("Tab");
    t.wait_for("the first one in", |s| s.lines().iter().any(|l| l.trim_end() == ":tabnew"));
    t.key("Enter");
    t.wait_for("a new tab", tab_line);
}

#[test]
fn cmdline_completion_popup_stays_in_every_frame_while_typing() {
    // After <Tab> in the <C-b>: command line, typing on narrows the popup
    // in place: every frame shows either the candidates before the key or
    // those after it, never no popup (the session published "no match"
    // for the new query before matching it: the popup closed and opened
    // again, a flicker on every key) nor a mix of the two (the new size
    // with the old lines); erased back to nothing, the popup grows to all
    // its rows again (not three lines written, as many as rows it had).
    // Frames wait for the script updating the list for up to a second
    // (`FRAME_HOLD` in crates/temzdf-server/src/session/script.rs); past
    // that (a loaded machine) the session draws the list half updated, as
    // designed: frames read a second or more after the key are not judged
    // (read no earlier than drawn, and the update starts no earlier than
    // the key, so no such frame is one the session should have held).
    const HOLD: std::time::Duration = std::time::Duration::from_secs(1);
    let env = Env::new("cmdline-completion-frames");
    let file = env.path("c.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "cf", file.to_str().unwrap()], &env.options());
    t.wait_text("vim/normal");
    t.keys(&["C-b", ":"]);
    t.key("Tab");
    // The popup's names: the word before each "  command" (their kind).
    let names = |s: &Screen| -> Vec<String> {
        s.lines()
            .iter()
            .filter_map(|l| {
                let at = l.find("  command")?;
                let mut words = l[..at].split(|c: char| c.is_whitespace() || c == '~' || c == '\u{2500}');
                words.rfind(|w| !w.is_empty()).map(str::to_owned)
            })
            .collect()
    };
    let s = t.wait_for("the popup", |s| names(s).len() == 10);
    let all = names(&s);
    let mut before = all.clone();
    let cmdline = |s: &Screen, typed: &str| s.lines().iter().any(|l| l.trim_end() == format!(":{typed}"));
    let e = vec!["edit".to_owned(), "enew".into(), "exit".into()];
    let enew = vec!["enew".to_owned()];
    // Typed and erased again, a few times: how frames fall is timing.
    let mut steps = Vec::new();
    for _ in 0..3 {
        steps.extend([("e", "e", &e), ("n", "en", &enew), ("e", "ene", &enew), ("w", "enew", &enew)]);
        steps.extend([("BS", "ene", &enew), ("BS", "en", &enew), ("BS", "e", &e)]);
        steps.push(("BS", "", &all));
    }
    for (key, typed, after) in steps {
        let sent = std::time::Instant::now();
        t.key(key);
        let read = std::cell::RefCell::new(Vec::new());
        let frames = t.frames_until(&format!(":{typed} and {after:?}"), |s| {
            read.borrow_mut().push(std::time::Instant::now());
            cmdline(s, typed) && names(s) == *after
        });
        for (f, at) in frames.iter().zip(read.borrow().iter()) {
            if at.duration_since(sent) >= HOLD {
                continue;
            }
            let n = names(f);
            if n != before && n != *after {
                t.fail(&format!("at {typed:?}: a frame with {n:?}, neither {before:?} nor {after:?}"), f);
            }
        }
        before.clone_from(after);
    }
}

#[test]
fn a_fuzzy_finder_shows_its_prompt_above_its_list_in_a_frame() {
    // :FF lines opens a finder centred on the screen: a frame titled with
    // its name and counts, the prompt on its first row, a rule, then the
    // matches; typing narrows them and <CR> jumps to the line (rendered for
    // people to look at: target/tuitest/ff-finder.png).
    let env = Env::new("ff-finder");
    let file = env.path("f.txt");
    std::fs::write(&file, "apple pie\nbanana bread\ncherry tart\napricot jam\n").unwrap();
    let mut t = Term::spawn(&[bin(), "-s", "ff", file.to_str().unwrap()], &env.options());
    t.wait_text("vim/normal");
    t.type_text(":FF lines\n");
    t.type_text("ap");
    let s = t.wait_for("the finder narrowed", |s| s.contains("lines  2/4") && !s.contains("2  banana"));
    let lines = s.lines();
    let row = |p: &dyn Fn(&str) -> bool| lines.iter().position(|l| p(l)).unwrap_or_else(|| t.fail("a row", &s));
    let title = row(&|l| l.contains("lines  2/4"));
    let prompt = row(&|l| l.contains("> ap"));
    let first = row(&|l| l.contains("1  apple pie"));
    let second = row(&|l| l.contains("4  apricot jam"));
    assert_eq!((prompt, first, second), (title + 1, title + 3, title + 4), "{}", s.text());
    assert!(lines[title + 2].contains("──────────"), "a rule under the prompt:\n{}", s.text());
    // Inside the frame, one column in from its left edge.
    let col = |l: &str, word: &str| l.find(word).map(|b| l[..b].chars().count());
    let edge = col(&lines[title], "\u{256d}").unwrap_or_else(|| t.fail("the frame's corner", &s));
    assert_eq!(col(&lines[prompt], ">"), Some(edge + 1), "{}", s.text());
    assert_eq!(col(&lines[first], "1  apple"), Some(edge + 1), "{}", s.text());
    s.save_render("ff-finder");
    t.key("Down");
    t.key("Enter");
    t.wait_for("closed", |s| !s.contains("lines  2/4"));
    t.type_text("x");
    t.wait_for("the cursor on the line jumped to", |s| s.contains("pricot jam") && !s.contains("apricot jam"));
}

#[test]
fn a_pdfs_selection_goes_into_the_copy_history() {
    // What a PDF pane copies is in the session's copy history, as a
    // terminal's copy (doc/design/registers.md).
    let env = Env::new("pdf-copy");
    let pdf = fixture("sample.pdf").display().to_string();
    let mut t = Term::spawn(&[bin(), "-s", "pc", &pdf], &env.options());
    t.wait_for("page 1", |s| s.title.contains("1 / 3"));
    // From the start of the title (sample.tex: "temzdf sample document").
    t.drag((35, 10), (60, 11));
    assert_eq!(copies(&mut t, 1).len(), 1, "to the clipboard");
    let copied = t.copied()[0].clone();
    assert!(copied.starts_with("temzdf sample"), "{copied:?}");
    assert_eq!(env.run(&["paste", "-s", "pc"]), copied);
}

/// Named screens rendered to pixels for `scripts/frames.sh`, which renders
/// them with two builds and compares them (for refactorings): not a check
/// of its own, so ignored unless asked for.
///
/// `TEMZDF_SHOTS_DIR=DIR` (required) is where each scene's `NAME.png` goes;
/// `TEMZDF_SHOTS_BIN=TEMZDF` runs that temzdf instead of this build's (an
/// older revision's, with these scenes). Run with the tests' fonts:
/// `FONTCONFIG_FILE=$TEMZDF_TEST_FONTCONFIG cargo test -p temzdf --test tui
/// shots -- --ignored`. A scene the binary cannot show (an action it does
/// not know) is named and the others still rendered; the test fails at the
/// end.
///
/// Scenes have to come out the same each time: no temporary paths or PIDs
/// on the screen (fixed file names, opened from the environment's
/// directory), the shell's prompt `$ `, no clocks or notices that time out.
mod shots {
    use super::*;

    /// The binary under test.
    fn bin() -> String {
        std::env::var("TEMZDF_SHOTS_BIN").unwrap_or_else(|_| super::bin().to_owned())
    }

    /// An environment running [`bin`], its programs started in its directory.
    fn env(name: &str) -> (Env, Options) {
        let mut env = Env::new(&format!("shot-{name}"));
        env.bin = bin();
        let mut opts = env.options();
        opts.cwd = Some(env.path(""));
        (env, opts)
    }

    fn spawn(env: &Env, opts: &Options, args: &[&str]) -> Term {
        let mut argv = vec![env.bin.as_str()];
        argv.extend_from_slice(args);
        Term::spawn(&argv, opts)
    }

    /// The pages of a PDF are in sight, complete.
    fn pages(s: &Screen) -> bool {
        s.images.iter().any(|p| p.cols > 1)
    }

    fn session_pdf() -> Screen {
        let (env, opts) = env("session-pdf");
        let pdf = fixture("sample.pdf");
        let mut t = spawn(&env, &opts, &["-s", "shots", pdf.to_str().unwrap()]);
        env.wait_complete(&mut t, 0, |s| pages(s) && s.title.contains("1 / 3"))
    }

    fn outline() -> Screen {
        let (env, opts) = env("outline");
        let pdf = fixture("sample.pdf");
        let mut t = spawn(&env, &opts, &["-s", "shots", pdf.to_str().unwrap()]);
        let before = env.wait_complete(&mut t, 0, |s| pages(s) && s.title.contains("1 / 3"));
        // The sidebar is pixels too: placements elsewhere.
        let places = |s: &Screen| s.images.iter().map(|p| (p.col, p.row, p.cols, p.rows)).collect::<Vec<_>>();
        env.complete_after(&mut t, |t| t.key("Tab"), |s| pages(s) && places(s) != places(&before))
    }

    fn command_line() -> Screen {
        let (env, opts) = env("command-line");
        let pdf = fixture("sample.pdf");
        let mut t = spawn(&env, &opts, &["-s", "shots", pdf.to_str().unwrap()]);
        env.wait_complete(&mut t, 0, |s| pages(s) && s.title.contains("1 / 3"));
        env.complete_after(
            &mut t,
            |t| {
                t.keys(&["C-b", ":"]);
                t.type_text("vsplit");
            },
            |s| pages(s) && s.lines().iter().any(|l| l.starts_with(":vsplit")),
        )
    }

    /// A short document in the Markdown viewer's text mode (`F5` from its
    /// text pane).
    fn markdown(env: &Env, opts: &Options) -> Term {
        std::fs::write(
            env.path("doc.md"),
            "# Title\n\nSome *text*, **bold** and $\\alpha^2$, a [link](#more).\n\n- one\n- two\n\n\
             ```rust\nfn main() {}\n```\n\n## More\n\n> A quote.\n",
        )
        .unwrap();
        env.config("config.ts", &markdown_config(std::path::Path::new("doc.md")));
        let mut t = spawn(env, opts, &["-s", "shots", "doc.md"]);
        t.wait_text("# Title");
        env.complete_after(&mut t, |t| t.key("F5"), |s| s.lines()[1].starts_with("═════") && s.contains("A quote."));
        t
    }

    fn markdown_text() -> Screen {
        let (env, opts) = env("markdown-text");
        // Text alone: the frame waited for is the scene.
        markdown(&env, &opts).screen()
    }

    fn markdown_graphics() -> Screen {
        let (env, opts) = env("markdown-graphics");
        let mut t = markdown(&env, &opts);
        env.complete_after(&mut t, |t| t.key("Tab"), |s| !s.images.is_empty() && s.text().contains("markdown"))
    }

    /// A shell that said `echo left-pane`.
    fn shell(env: &Env, opts: &Options) -> Term {
        let mut t = spawn(env, opts, &["-s", "shots"]);
        t.wait_for("the prompt", prompt);
        t.type_text("echo left-pane\n");
        t.wait_for("the output and the prompt", |s| {
            s.lines().iter().any(|l| shows_output(l, "left-pane"))
                && s.lines().iter().filter(|l| is_prompt(l)).count() >= 2
        });
        t
    }

    fn split() -> Screen {
        let (env, opts) = env("split");
        let mut t = shell(&env, &opts);
        t.keys(&["C-b", "%"]);
        t.wait_for("a prompt in the right pane", |s| is_prompt(&s.row_from(0, 50)));
        let pdf = fixture("sample.pdf");
        env.complete_after(
            &mut t,
            |_| _ = env.run(&["action", "-s", "shots", "new-pane", pdf.to_str().unwrap()]),
            |s| s.images.iter().any(|p| p.col >= 75 && p.cols > 1) && s.row_from(28, 75).contains("1 / 3"),
        )
    }

    fn float() -> Screen {
        let (env, opts) = env("float");
        let mut t = shell(&env, &opts);
        let pdf = fixture("sample.pdf");
        env.complete_after(
            &mut t,
            |_| _ = env.run(&["action", "-s", "shots", "new-pane", pdf.to_str().unwrap()]),
            |s| s.images.iter().any(|p| p.col >= 50 && p.cols > 1),
        );
        env.run(&["action", "-s", "shots", "open-float"]);
        t.wait_for("a prompt in the float", float_prompt);
        t.type_text("echo inside-float\n");
        env.wait_complete(&mut t, 0, |s| {
            s.contains("inside-float")
                && is_prompt(&s.row_from(FLOAT_CONTENT.1 + 2, FLOAT_CONTENT.0))
                && s.images.iter().any(|p| p.col >= 90 && p.cols > 1)
        })
    }

    fn tabs() -> Screen {
        let (env, opts) = env("tabs");
        let mut t = shell(&env, &opts);
        let pdf = fixture("sample.pdf");
        env.complete_after(
            &mut t,
            |_| _ = env.run(&["action", "-s", "shots", "new-tab", pdf.to_str().unwrap()]),
            |s| tab_line(s) && pages(s) && s.lines()[0].contains(" 2 sample.pdf"),
        )
    }

    /// A scene: the name of its file and what shows it.
    type Scene = (&'static str, fn() -> Screen);

    /// The scenes.
    const SCENES: &[Scene] = &[
        ("session-pdf", session_pdf),
        ("outline", outline),
        ("command-line", command_line),
        ("markdown-text", markdown_text),
        ("markdown-graphics", markdown_graphics),
        ("split", split),
        ("float", float),
        ("tabs", tabs),
    ];

    #[test]
    #[ignore = "renders the scenes for scripts/frames.sh (TEMZDF_SHOTS_DIR)"]
    fn shots() {
        let Some(dir) = std::env::var_os("TEMZDF_SHOTS_DIR").map(PathBuf::from) else {
            panic!(
                "set TEMZDF_SHOTS_DIR to the directory for the scenes' PNGs (and TEMZDF_SHOTS_BIN to \
                 another temzdf to run); scripts/frames.sh render does"
            );
        };
        std::fs::create_dir_all(&dir).unwrap();
        let mut failed = Vec::new();
        for (name, scene) in SCENES {
            match std::panic::catch_unwind(scene) {
                Ok(s) => s.render().save_png(&dir.join(format!("{name}.png"))).unwrap(),
                Err(_) => {
                    eprintln!("shots: scene {name} failed (see above)");
                    failed.push(*name);
                }
            }
        }
        assert!(failed.is_empty(), "scenes not rendered: {failed:?}");
    }
}

#[test]
fn the_prompt_history_is_kept_on_disk_for_the_next_session() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new("history-disk");
    env.config("config.js", "import { command } from \"temzdf/command\";\ncommand.add(\"Noop\", () => {});\n");
    let mut t = Term::spawn(&[bin(), "-s", "h1"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", ":"]);
    t.type_text("Noop one\n");
    let file = env.path("state/temzdf/storage/builtin-history.json");
    // Pretty.
    wait_file(&file, "{\n  \"cmdline\": [\n    \"Noop one\"\n  ]\n}\n");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    env.run(&["kill-session", "h1"]);
    drop(t);
    // The next session has it on <Up>.
    let mut t = Term::spawn(&[bin(), "-s", "h2"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", ":"]);
    t.key("Up");
    t.wait_text("Noop one");
    t.key("Esc");
    env.run(&["kill-session", "h2"]);
}

#[test]
fn clean_keeps_the_prompt_history_off_the_disk() {
    let env = Env::new("history-clean");
    let mut t = Term::spawn(&[bin(), "--clean", "-s", "c"], &env.options());
    t.wait_for("the prompt", prompt);
    t.keys(&["C-b", ":"]);
    // No such command: an error, but the line is kept all the same.
    t.type_text("NoSuchCommand\n");
    let get = "(await import(\"temzdf/storage\")).default.local.namespace(\"builtin-history\").get()";
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while !env.query("c", get).contains("NoSuchCommand") {
        assert!(std::time::Instant::now() < deadline, "the line never reached storage.local");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!env.path("state/temzdf/storage").exists(), "nothing on disk");
    env.run(&["kill-session", "c"]);
}

/// A process the test started: killed and reaped if the test leaves it
/// running (a failed assertion).
struct Started(std::process::Child);

impl Drop for Started {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn sigterm_ends_the_session_as_kill_session_force_does() {
    let env = Env::new("sigterm");
    let file = env.path("draft.txt");
    std::fs::write(&file, "x\n").unwrap();
    // The server started here, so its pid is the test's to signal and wait for.
    let log = std::fs::File::create(env.path("log/g.log")).unwrap();
    let mut server = Started(
        env.command()
            .args(["server", "g", "--"])
            .arg(&file)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let socket = env.path("run/temzdf/sessions/g.sock");
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    while !env.run(&["ls"]).starts_with("g ") {
        assert!(std::time::Instant::now() < deadline, "the server does not start: {}", env.log("g"));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(socket.exists(), "{}", socket.display());
    let mut t = Term::spawn(&[bin(), "attach", "g"], &env.options());
    t.wait_text("draft.txt");
    // Unsaved changes (Vim's keys, the default).
    t.type_text("imore ");
    t.wait_text("draft.txt [+]");
    let pid = rustix::process::Pid::from_raw(server.0.id() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    t.wait_text("[session g was killed]");
    assert_eq!(t.wait_exit(), 0);
    let deadline = std::time::Instant::now() + tuitest::TIMEOUT;
    let status = loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            break status;
        }
        assert!(std::time::Instant::now() < deadline, "the server does not end: {}", env.log("g"));
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(status.success(), "ended cleanly, not by the signal: {status}\n{}", env.log("g"));
    assert!(!socket.exists(), "its socket is removed");
    assert!(env.log("g").contains("signal 15: ending session g"), "{}", env.log("g"));
    // Their swap file stays, with them (as Vim's on a deadly signal).
    let swaps: Vec<PathBuf> =
        std::fs::read_dir(env.path("state/temzdf/swap")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(swaps.len(), 1, "{swaps:?}");
    let swap = std::fs::read_to_string(&swaps[0]).unwrap();
    assert!(swap.contains("more x"), "{swap}");
}
