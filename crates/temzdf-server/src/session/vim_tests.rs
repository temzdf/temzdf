//! The Vim mode (crates/temzdf-script/runtime/vim/, `import "temzdf/vim"`)
//! against hand-written cases (runtime/vim/test/*.cases): a session with
//! the real script host (the WebAssembly guest, in process), keys typed,
//! the text, cursor and mode compared.
//!
//! A case:
//!
//! ```text
//! === name
//! text:
//! hello |world
//! keys: dw
//! want:
//! hello |
//! mode: vim/normal        (optional)
//! ```
//!
//! Optional too: `copy: KIND TEXT` (a copy recorded before the keys, as a
//! terminal pane's: `\n` in TEXT is a line break), `clipboard: TEXT` (what
//! the client's clipboard holds, same escapes), `error: yes`.
//!
//! `|` is the cursor (Vim's cursor is on the character after it). Text and
//! expectation end with a line break (as files do), which is not written.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use temzdf_protocol::script::ScriptValue;

use super::host_tests::{GEOMETRY, config_session, errors, settle, type_keys};
use super::*;
use crate::keymap::notation;
use temzdf_scene::sink::channel_sink;

struct Case {
    name: String,
    file: String,
    text: String,
    keys: String,
    want: String,
    mode: Option<String>,
    /// An error message is expected (`error: yes`).
    want_error: bool,
    /// Copies recorded before the keys: (kind, text).
    copies: Vec<(String, String)>,
    /// What the client's clipboard holds.
    clipboard: Option<String>,
}

/// The cases (of `TEMZDF_TEST_ROOT` where the tests run on another machine
/// than they were built on, scripts/windows-vm.sh test).
fn cases_dir() -> PathBuf {
    std::env::var_os("TEMZDF_TEST_ROOT")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."), PathBuf::from)
        .join("crates/temzdf-script/runtime/vim/test")
}

fn parse(file: &str, src: &str) -> Vec<Case> {
    let mut out = Vec::new();
    for block in format!("\n{src}").split("\n=== ").skip(1) {
        let block = block.strip_prefix("=== ").unwrap_or(block);
        let Some((name, rest)) = block.split_once('\n') else { continue };
        if name.trim().is_empty() || name.starts_with('#') || !rest.contains("keys:") {
            continue;
        }
        let text = section(rest, "text:", "keys:");
        let text = text
            .lines()
            .filter(|l| !l.starts_with("copy:") && !l.starts_with("clipboard:"))
            .map(|l| format!("{l}\n"))
            .collect();
        let keys = rest.lines().find_map(|l| l.strip_prefix("keys:")).unwrap_or("").trim().to_owned();
        let after_keys = &rest[rest.find("keys:").unwrap()..];
        let want = section(after_keys, "want:", "mode:");
        let meta = ["error:", "copy:", "clipboard:"];
        let want = want
            .lines()
            .take_while(|l| !meta.iter().any(|m| l.starts_with(m)))
            .map(|l| format!("{l}\n"))
            .collect::<String>();
        let mode = rest.lines().find_map(|l| l.strip_prefix("mode:")).map(|m| m.trim().to_owned());
        let want_error = rest.lines().any(|l| l.trim() == "error: yes");
        let unescape = |s: &str| s.replace("\\n", "\n");
        let copies = rest
            .lines()
            .filter_map(|l| l.strip_prefix("copy: "))
            .filter_map(|l| l.split_once(' '))
            .map(|(k, t)| (k.to_owned(), unescape(t)))
            .collect();
        let clipboard = rest.lines().find_map(|l| l.strip_prefix("clipboard: ")).map(unescape);
        out.push(Case {
            name: name.trim().to_owned(),
            file: file.to_owned(),
            text,
            keys,
            want,
            mode,
            want_error,
            copies,
            clipboard,
        });
    }
    out
}

/// The lines after `start` up to `end` (or the end), each ending with a
/// line break; comment lines (`#`) at the end of a block left out.
fn section(s: &str, start: &str, end: &str) -> String {
    let Some(i) = s.find(start) else { return String::new() };
    let body = &s[i + start.len()..];
    let body = body.strip_prefix('\n').unwrap_or(body);
    let body = match body.find(&format!("\n{end}")) {
        Some(j) => &body[..j + 1],
        None => body,
    };
    let lines: Vec<&str> = body.lines().take_while(|l| !l.starts_with("===")).collect();
    let mut lines = lines;
    while lines.last().is_some_and(|l| l.trim().is_empty() || l.starts_with('#')) {
        lines.pop();
    }
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// The text without the cursor mark, and the cursor as (line, UTF-16
/// column).
fn split_cursor(marked: &str) -> (String, (usize, usize)) {
    let i = marked.find('|').expect("a cursor mark |");
    let (before, after) = marked.split_at(i);
    let line = before.matches('\n').count();
    let col = before.rsplit('\n').next().unwrap_or("").encode_utf16().count();
    (format!("{before}{}", &after[1..]), (line, col))
}

fn mark(text: &str, (line, col): (usize, usize)) -> String {
    let mut out = String::new();
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i == line {
            let units: Vec<u16> = l.encode_utf16().collect();
            let col = col.min(units.len());
            out.push_str(&String::from_utf16_lossy(&units[..col]));
            out.push('|');
            out.push_str(&String::from_utf16_lossy(&units[col..]));
        } else {
            out.push_str(l);
        }
    }
    if text.split_inclusive('\n').count() <= line {
        out.push('|');
    }
    out
}

/// The configuration the cases run with: the Vim mode enabled explicitly
/// (not relying on the default editor).
const VIM_CONFIG: &str = "import vim from \"temzdf/edit/vim\";\nvim.enable();\n";

/// A session editing `text` in the Vim mode.
fn vim_session(dir: &Path, text: &str) -> Result<(Session, Receiver<SessionEvent>), String> {
    let (s, rx) = config_session(dir, text, Some(VIM_CONFIG))?;
    if s.history.current() != "vim/normal" {
        return Err(format!("the Vim mode did not load: mode {}; {:?}", s.history.current(), errors(&s)));
    }
    Ok((s, rx))
}

fn run(case: &Case, dir: &Path) -> Result<(), String> {
    let (text, cursor) = split_cursor(&case.text);
    let (mut s, rx) = vim_session(dir, &text)?;
    let pos = ScriptValue::map([
        ("line", ScriptValue::Num(cursor.0 as f64)),
        ("character", ScriptValue::Num(cursor.1 as f64)),
    ]);
    s.run_command("text.set-cursor", &[pos], Instant::now())?;
    for (kind, text) in &case.copies {
        let opts = ScriptValue::map([("kind", ScriptValue::Str(kind.clone()))]);
        s.run_command("copy-text", &[ScriptValue::Str(text.clone()), opts], Instant::now())?;
    }
    let text_pane = s.focus();
    let mut seen = errors(&s);
    seen.extend(type_keys(&mut s, &rx, &case.keys, case.clipboard.as_deref())?);
    // The text pane the case began in (a command line may be open below).
    let opts = ScriptValue::map([("pane", ScriptValue::Num(text_pane as f64))]);
    let got_text = s.run_command("text.get-text", &[ScriptValue::Null, opts.clone()], Instant::now())?.0;
    let c = s.run_command("text.cursor", &[opts], Instant::now())?.0;
    let n = |k: &str| c.get(k).and_then(ScriptValue::as_num).unwrap_or(0.0) as usize;
    let got = mark(got_text.as_str().unwrap_or(""), (n("line"), n("character")));
    let mut errors = Vec::new();
    if got != case.want {
        errors.push(format!("want:\n{}got:\n{}", case.want, got));
    }
    if let Some(m) = &case.mode
        && s.history.current() != m
    {
        errors.push(format!("mode {} (want {m})", s.history.current()));
    }
    seen.dedup();
    if !seen.is_empty() && !case.want_error {
        errors.push(format!("errors: {seen:?}"));
    }
    if seen.is_empty() && case.want_error {
        errors.push("no error shown (want one)".to_owned());
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("\n")) }
}

/// Run the cases of `runtime/vim/test/NAME.cases` (only those whose name
/// contains `$VIM_CASE`, if set).
fn run_file(name: &str) {
    let file = format!("{name}.cases");
    let only = std::env::var("VIM_CASE").ok();
    let dir = std::env::temp_dir().join(format!("temzdf-vim-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut failed = Vec::new();
    let mut count = 0;
    for case in parse(&file, &std::fs::read_to_string(cases_dir().join(&file)).unwrap()) {
        if only.as_ref().is_some_and(|o| !case.name.contains(o.as_str())) {
            continue;
        }
        count += 1;
        if let Err(e) = run(&case, &dir) {
            failed.push(format!("--- {}: {} (keys {})\n{e}", case.file, case.name, case.keys));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(count > 0 || only.is_some(), "no cases in {file}");
    assert!(failed.is_empty(), "{} of {count} cases failed:\n{}", failed.len(), failed.join("\n"));
}

/// A test per case file, so that they run in parallel.
macro_rules! case_files {
    ($($name:ident),* $(,)?) => {
        const CASE_FILES: &[&str] = &[$(stringify!($name)),*];
        mod vim_cases {
            $(
                #[test]
                #[cfg_attr(miri, ignore = "the script host (WebAssembly)")]
                fn $name() {
                    super::run_file(stringify!($name));
                }
            )*
        }
    };
}
case_files!(confirm, ex, insert, macros, marks, motions, operators, registers, search, visual);

#[test]
fn every_case_file_has_a_test() {
    let mut files: Vec<String> = std::fs::read_dir(cases_dir())
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".cases").map(str::to_owned))
        .collect();
    files.sort();
    assert_eq!(files, CASE_FILES, "add new case files to case_files!");
}

#[test]
fn cases_parse_and_cursors_mark() {
    let src = "# a comment\n=== one\ntext:\nab|c\nkeys: x\nwant:\nab|\nmode: vim/normal\n=== two\ntext:\n|x\ny\nkeys: dd\nwant:\n|y\n";
    let cases = parse("t.cases", src);
    assert_eq!(cases.len(), 2);
    let with = parse("t.cases", "=== c\ntext:\n|x\ncopy: line a\\nb\nkeys: p\nwant:\nx\n|a\nclipboard: c\\n\n");
    assert_eq!((with[0].text.as_str(), with[0].want.as_str()), ("|x\n", "x\n|a\n"));
    assert_eq!(with[0].copies, [("line".to_owned(), "a\nb".to_owned())]);
    assert_eq!(with[0].clipboard.as_deref(), Some("c\n"));
    assert_eq!(
        (cases[0].text.as_str(), cases[0].want.as_str(), cases[0].mode.as_deref()),
        ("ab|c\n", "ab|\n", Some("vim/normal"))
    );
    assert_eq!((cases[1].text.as_str(), cases[1].keys.as_str(), cases[1].want.as_str()), ("|x\ny\n", "dd", "|y\n"));
    assert_eq!(split_cursor("ab\nc|d\n"), ("ab\ncd\n".to_owned(), (1, 1)));
    assert_eq!(mark("ab\ncd\n", (1, 1)), "ab\nc|d\n");
}

#[test]
#[cfg_attr(miri, ignore = "the script host (WebAssembly)")]
fn recording_a_macro_hooks_keys_only_while_it_records() {
    let dir = std::env::temp_dir().join(format!("temzdf-vim-rec-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mut s, rx) = vim_session(&dir, "x\n").unwrap();
    assert!(!s.script.hooks_on("KeyTyped"));
    type_keys(&mut s, &rx, "qa", None).unwrap();
    assert!(s.script.hooks_on("KeyTyped"), "recording");
    type_keys(&mut s, &rx, "lq", None).unwrap();
    assert!(!s.script.hooks_on("KeyTyped"), "keys are not held after it");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg_attr(miri, ignore = "the script host (WebAssembly)")]
fn the_recursion_guard_counts_how_deep_mappings_feed_keys() {
    let config = r#"import { action, defineMode, feedkeys, keymap } from "temzdf";
import vim from "temzdf/edit/vim";
vim.enable();
let runs = 0;
keymap.add("vim/normal", "<F6>", () => action.setVar("pane", "runs", ++runs));
keymap.add("vim/normal", "<F7>", () => feedkeys("<F6>".repeat(1100)));
let deep = 0;
keymap.add("vim/normal", "<F8>", () => { action.setVar("pane", "deep", ++deep); feedkeys("<F8>"); });
defineMode("bounce", { fallback: (_c, k) => feedkeys(k.keys) });
keymap.add("vim/normal", "<F10>", () => action.switchMode("bounce"));
"#;
    let dir = std::env::temp_dir().join(format!("temzdf-map-depth-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mut s, rx) = config_session(&dir, "x\n", Some(config)).unwrap();
    let recursive = |s: &Session| s.notices.iter().any(|n| n.text.contains("recursive mapping"));
    // Many keys fed at once, none of them fed by what they run: all run.
    let seen = type_keys(&mut s, &rx, "<F7>", None).unwrap();
    assert!(seen.is_empty(), "{seen:?}");
    let args = [ScriptValue::Str("pane".into()), ScriptValue::Str("runs".into())];
    assert_eq!(s.run_command("get-var", &args, Instant::now()).unwrap().0, ScriptValue::Num(1100.0));
    // A mapping feeding itself stops after 1001 runs (typed 0 deep, then
    // fed 1 to 1000 deep), though keys are typed all the while (typed keys
    // held meanwhile dismiss the error when they come: count the runs).
    let deep = |s: &mut Session| {
        let args = [ScriptValue::Str("pane".into()), ScriptValue::Str("deep".into())];
        s.run_command("get-var", &args, Instant::now()).unwrap().0.as_num().unwrap_or(0.0)
    };
    s.key(&notation::parse("<F8>").unwrap()[0].event(), Instant::now());
    let deadline = Instant::now() + Duration::from_secs(20);
    while deep(&mut s) < 1001.0 {
        assert!(Instant::now() < deadline, "too slow");
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(20)) {
            s.handle(ev, Instant::now());
        }
        s.key(&notation::parse("<F9>").unwrap()[0].event(), Instant::now());
    }
    settle(&mut s, &rx, true, None);
    assert_eq!(deep(&mut s), 1001.0);
    s.notices.clear();
    // So does a fallback function feeding the key it got back.
    type_keys(&mut s, &rx, "<F10>z", None).unwrap();
    assert!(recursive(&s), "{:?}", s.notices.iter().map(|n| &n.text).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg_attr(miri, ignore = "the script host (WebAssembly)")]
fn invoking_a_command_target_again_answers_as_the_command_does() {
    let config = r#"import { action, keymap } from "temzdf";
import vim from "temzdf/edit/vim";
vim.enable();
keymap.add("vim/normal", "<F6>", () => {
  const got: string[] = [];
  got.push(String(action.invoke([{ name: "current-mode", args: [] }])));
  for (const target of [[{ name: "no-such", args: [] }], [{ name: "current-mode" }, { name: "current-mode" }]]) {
    try { action.invoke(target); got.push("no error"); } catch (e) { got.push("threw"); }
  }
  action.setVar("pane", "got", got.join(" "));
});
"#;
    let dir = std::env::temp_dir().join(format!("temzdf-invoke-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (mut s, rx) = config_session(&dir, "x\n", Some(config)).unwrap();
    let seen = type_keys(&mut s, &rx, "<F6>", None).unwrap();
    assert!(seen.is_empty(), "{seen:?}");
    let args = [ScriptValue::Str("pane".into()), ScriptValue::Str("got".into())];
    let got = s.run_command("get-var", &args, Instant::now()).unwrap().0;
    assert_eq!(got, ScriptValue::Str("vim/normal threw threw".into()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg_attr(miri, ignore = "the script host (WebAssembly)")]
fn text_panes_edit_as_vim_by_default() {
    let dir = std::env::temp_dir().join(format!("temzdf-vim-default-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (s, _rx) = config_session(&dir, "x\n", None).unwrap();
    assert_eq!(s.history.current(), "vim/normal", "{:?}", errors(&s));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[cfg_attr(miri, ignore = "the script host (WebAssembly)")]
fn a_gone_sessions_swap_file_is_asked_about_as_neovim_does() {
    let dir = std::env::temp_dir().join(format!("temzdf-swap-ask-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("case.txt");
    std::fs::write(&file, "base\n").unwrap();
    let swaps = dir.join("swap");
    let canonical = crate::paths::canonical(&file);
    let names = super::swap::candidates(&swaps, &canonical);
    let gone = super::swap::SwapFile {
        version: 1,
        path: canonical.to_string_lossy().into_owned(),
        session: "gone".into(),
        pid: 1,
        host: String::new(),
        time: 0,
        modified: true,
        encoding: "utf-8".into(),
        line_ending: "lf".into(),
        text: "lost base\n".into(),
    };
    super::swap::write(&names[0], &gone).unwrap();
    let (tx, rx) = mpsc::channel();
    let sink: EventSink = channel_sink(tx, |e| e);
    let settings = Settings { serve_forward: false, script: Some(ScriptSettings { config: None, clean: false }) };
    let mut s = Session::new("asks".into(), GEOMETRY, Hints::default(), settings, sink);
    s.swap_dir = Some(swaps.clone());
    s.start(PaneSpec::File(file.clone()), None).unwrap();
    settle(&mut s, &rx, true, None);
    let texts: Vec<String> = s.notices.iter().map(|n| n.text.clone()).collect();
    assert!(
        texts.iter().any(|t| t.contains("E325: ATTENTION") && t.contains("(R)ecover")),
        "{texts:?} {:?}",
        errors(&s)
    );
    assert_eq!(s.history.current(), "swap-choice");
    // R: the text not saved comes back, and its own swap file is the next name.
    type_keys(&mut s, &rx, "r", None).unwrap();
    let text = s.run_command("text.get-text", &[], Instant::now()).unwrap().0;
    assert_eq!(text, ScriptValue::Str("lost base\n".into()));
    assert!(names[1].exists(), "its own swap file");
    assert!(names[0].exists(), "the old one stays until deleted");
    let _ = std::fs::remove_dir_all(&dir);
}
