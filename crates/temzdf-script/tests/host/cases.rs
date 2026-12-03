//! The script host against a scripted fake session: configuration loading,
//! synchronous calls both ways, nested hooks, interrupts, dispatched tasks,
//! atomic sections and context tokens. Shared by the native host's tests
//! (crates/temzdf-script/tests/host.rs) and the WebAssembly guest's
//! (crates/temzdf-script-runner/tests/guest.rs): each starts the host its own
//! way (`crate::spawn_host`), over a pair of connected sockets (Unix domain
//! sockets on Windows too, `temzdf_protocol::Stream`).

use std::io::BufReader;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use temzdf_protocol::Stream;
use temzdf_protocol::script::{
    Code, CodeResult, CodeStep, FromHost, HostEnv, HostOp, PathStyle, Platform, Printed, ScriptValue, StdPaths, ToHost,
    Token,
};

pub(crate) struct Session {
    to_host: Stream,
    from_host: BufReader<Stream>,
    dir: PathBuf,
}

impl Session {
    fn start(files: &[(&str, &str)]) -> Self {
        Self::start_with_limit(files, temzdf_script::UNATTENDED_LIMIT)
    }

    /// With another limit for timers and promise jobs.
    fn start_with_limit(files: &[(&str, &str)], limit: Duration) -> Self {
        Self::start_with(files, |host_in, host_out| crate::spawn_host(host_in, host_out, limit))
    }

    /// With the host started by `spawn` (given its input and output).
    pub(crate) fn start_with(files: &[(&str, &str)], spawn: impl FnOnce(Stream, Stream)) -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("temzdf-script-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let (server_in, host_out) = Stream::pair().unwrap();
        let (host_in, server_out) = Stream::pair().unwrap();
        spawn(host_in, host_out);
        server_in.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Self { to_host: server_out, from_host: BufReader::new(server_in), dir }
    }

    pub(crate) fn send(&mut self, msg: ToHost) {
        temzdf_protocol::send(&mut self.to_host, &msg).unwrap();
    }

    fn recv(&mut self) -> FromHost {
        temzdf_protocol::recv(&mut self.from_host).unwrap().expect("the host hung up")
    }

    pub(crate) fn load(&mut self, file: &str) {
        self.load_as(file, PathStyle::native());
    }

    /// As a session whose OS writes paths in `paths`' style.
    fn load_as(&mut self, file: &str, paths: PathStyle) {
        let config = Some(self.dir.join(file));
        let commands = command_names().into_iter().collect();
        self.send(ToHost::Load { config, commands, paths, env: Box::new(test_env()) });
    }

    /// Answer requests with `null` until the host sends something else.
    pub(crate) fn serve(&mut self, log: &mut Vec<String>) -> FromHost {
        loop {
            match self.recv() {
                FromHost::Request { req, token, op } => {
                    let d = describe(token, &op);
                    if !d.is_empty() {
                        log.push(d);
                    }
                    self.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
                }
                other => return other,
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = temzdf_protocol::send(&mut self.to_host, &ToHost::Shutdown);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The commands the tests use, and those the shipped defaults use (every
/// `action.fooBar(` in runtime/defaults.ts as `foo-bar`, `action.ns.fooBar(`
/// as `ns.foo-bar`).
pub(crate) fn command_names() -> Vec<String> {
    let mut names: Vec<String> =
        ["split", "new-pane", "message", "panes", "text.erase", "text.get-text", "read-clipboard"]
            .iter()
            .map(|s| s.to_string())
            .collect();
    // The shipped modules the defaults enable (their mappings name actions).
    let shipped = [
        include_str!("../../runtime/defaults.ts"),
        include_str!("../../runtime/pane/pdf.ts"),
        include_str!("../../runtime/pane/terminal.ts"),
        include_str!("../../runtime/pane/markdown.ts"),
        include_str!("../../runtime/mode/normal.ts"),
        include_str!("../../runtime/mode/input.ts"),
        include_str!("../../runtime/edit/notepad.ts"),
        include_str!("../../runtime/buffers.ts"),
    ]
    .concat();
    for part in shipped.split("action.").skip(1) {
        let camel: String = part.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.').collect();
        let kebab: String = camel
            .chars()
            .map(|c| if c.is_ascii_uppercase() { format!("-{}", c.to_ascii_lowercase()) } else { c.to_string() })
            .collect();
        if !names.contains(&kebab) {
            names.push(kebab);
        }
    }
    names
}

/// How many function ids the shipped defaults take (loaded before every
/// configuration): found by loading an empty one.
fn base() -> u32 {
    static BASE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BASE.get_or_init(|| {
        let mut s = Session::start(&[("config.js", "")]);
        s.load("config.js");
        let mut most = None;
        loop {
            match s.recv() {
                FromHost::Request { req, op, .. } => {
                    let f = match op {
                        HostOp::On { func, .. } | HostOp::Map { func, .. } | HostOp::Schedule { func } => Some(func),
                        _ => None,
                    };
                    most = most.max(f);
                    s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
                }
                FromHost::Ready(r) => {
                    r.unwrap();
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        most.map_or(0, |m| m + 1)
    })
}

/// The id of the configuration's function number `n` (from 0, in the
/// order registered; the defaults' come first).
pub(crate) fn user(n: u32) -> u32 {
    base() + n
}

/// A request as a log line; the configuration's functions numbered from 0
/// (as [`user`]), the defaults' left out.
fn describe(token: Token, op: &HostOp) -> String {
    let t = match token {
        Token::Call(id) => format!("call{id}"),
        Token::Task(id) => format!("task{id}"),
        Token::Load => "load".into(),
    };
    match op {
        HostOp::Command { name, args } => {
            let args: Vec<String> = args
                .iter()
                .map(|a| match a {
                    ScriptValue::Str(s) => s.clone(),
                    other => format!("{other:?}"),
                })
                .collect();
            format!("{t} {name}({})", args.join(","))
        }
        HostOp::On { func, .. } | HostOp::Map { func, .. } | HostOp::Schedule { func } if *func < base() => {
            String::new()
        }
        HostOp::On { event, func, nested } => format!("{t} on {event} f{} nested={nested}", func - base()),
        HostOp::Map { modes, keys, func: f, .. } => {
            format!("{t} map {} {keys} f{}", modes.join(","), f - base())
        }
        // And they enable the Vim mode (its modes and base mode) and the
        // Markdown viewer's keys (its outline's mode).
        HostOp::DefineMode { name, .. } if name.starts_with("vim/") || name.starts_with("markdown/") => String::new(),
        // Modes the defaults define with their own functions (swap-choice).
        HostOp::DefineMode { fallback: Some(temzdf_protocol::script::Fallback::Func(f)), .. } if *f < base() => {
            String::new()
        }
        HostOp::GetOption { name } | HostOp::SetOption { name, .. } if name == "basemode" => String::new(),
        other => format!("{t} {other:?}"),
    }
}

pub(crate) fn ready_ok(msg: FromHost) {
    match msg {
        FromHost::Ready(Ok(())) => {}
        other => panic!("expected Ready(Ok), got {other:?}"),
    }
}

#[test]
fn a_typescript_configuration_registers_and_runs_commands() {
    let config = r#"
import { action, keymap, on } from "temzdf";
import { greeting } from "./lib.ts";
const n: number = 2;
on("PaneOpened", (pane: number) => action.message(`opened ${pane}`));
keymap.add("normal", "t", () => { action.split("right"); action.newPane(); });
action.message(greeting(n));
keymap.clear({ namespace: "default" });
keymap.clear();
"#;
    let lib = "export function greeting(n: number): string { return `hello ${n}`; }\n";
    let mut s = Session::start(&[("config.ts", config), ("lib.ts", lib)]);
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(
        log,
        [
            "load on PaneOpened f0 nested=false",
            "load map normal t f1",
            "load message(hello 2)",
            "load ClearMappings { mode: None, namespace: Some(\"default\") }",
            "load ClearMappings { mode: None, namespace: None }",
        ]
    );

    // The prefix mapping: its commands carry its call's token.
    log.clear();
    s.send(ToHost::Call { id: 5, func: user(1), args: vec![], nested: false });
    match s.serve(&mut log) {
        FromHost::Done { id: 5, result: Ok(ScriptValue::Null) } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(log, ["call5 split(right)", "call5 new-pane()"]);

    // A hook gets its arguments.
    log.clear();
    s.send(ToHost::Call { id: 6, func: user(0), args: vec![ScriptValue::Num(3.0)], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 6, result: Ok(ScriptValue::Null) }));
    assert_eq!(log, ["call6 message(opened 3)"]);
}

#[test]
fn malformed_mappings_are_refused() {
    let config = r#"
import { action, keymap } from "temzdf";
const tries: [string, () => void][] = [
  ["priority", () => keymap.add("normal", "a", () => {}, { priority: 1.5 })],
  ["large priority", () => keymap.add("normal", "a", () => {}, { priority: 2 ** 40 })],
  ["modes", () => keymap.add(42 as any, "b", () => {})],
  ["mode list", () => keymap.add(["normal", 1] as any, "c", () => {})],
];
for (const [what, f] of tries) {
  try { f(); action.message(`${what} taken`); } catch (e) { action.message(`${what} refused: ${(e as Error).message}`); }
}
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(
        log,
        [
            "load message(priority refused: keymap.add(a): options.priority: Invalid input: expected int, received number)",
            "load message(large priority refused: keymap.add(a): options.priority: Too big: expected number to be <=2147483647)",
            "load message(modes refused: keymap.add(b): mode: Invalid input)",
            "load message(mode list refused: keymap.add(c): mode: Invalid input)",
        ]
    );
}

#[test]
fn namespaced_commands_are_objects_of_their_own() {
    let config = r#"
import { action, keymap } from "temzdf";
keymap.add("input", "<C-w>", () => action.text.getText());
action.message(typeof action.text + " " + Object.isFrozen(action.text) + " " + typeof action.text.getText);
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert!(log.contains(&"load message(object true function)".to_owned()), "{log:?}");
    let f: u32 = log
        .iter()
        .find_map(|l| l.strip_prefix("load map input <C-w> f"))
        .expect("the function mapping")
        .parse()
        .unwrap();
    log.clear();
    s.send(ToHost::Call { id: 1, func: user(f), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 1, result: Ok(ScriptValue::Null) }));
    assert_eq!(log, ["call1 text.get-text()"], "the command's whole name");
}

#[test]
fn hooks_run_nested_inside_the_command_that_caused_them() {
    let config = r#"
import { action, keymap, on } from "temzdf";
on("PaneOpened", () => action.message("hook"));
keymap.add("normal", "s", () => { action.split("right"); action.message("after split"); });
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    ready_ok(s.serve(&mut Vec::new()));
    s.send(ToHost::Call { id: 1, func: user(1), args: vec![], nested: false });
    // The split: before answering it, the session runs the hook.
    let FromHost::Request { req: split, token: Token::Call(1), .. } = s.recv() else { panic!() };
    s.send(ToHost::Call { id: 2, func: user(0), args: vec![], nested: true });
    let FromHost::Request { req, token: Token::Call(2), op } = s.recv() else { panic!() };
    assert_eq!(describe(Token::Call(2), &op), "call2 message(hook)");
    s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
    assert!(matches!(s.recv(), FromHost::Done { id: 2, result: Ok(ScriptValue::Null) }));
    s.send(ToHost::Reply { req: split, result: Ok(ScriptValue::Null) });
    let mut log = Vec::new();
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 1, result: Ok(ScriptValue::Null) }));
    assert_eq!(log, ["call1 message(after split)"]);
}

#[test]
fn mapped_functions_must_be_synchronous_and_errors_carry_positions() {
    let config = r#"import { action, keymap } from "temzdf";
keymap.add("normal", "a", async () => {});
keymap.add("normal", "b", () => { throw new Error("boom"); });
keymap.add("normal", "c", () => action.message(String(1)));
keymap.add("normal", "d", () => { try { action.message("x"); } catch (e) { throw new Error(`caught ${(e as Error).message}`); } });
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    ready_ok(s.serve(&mut Vec::new()));
    s.send(ToHost::Call { id: 1, func: user(0), args: vec![], nested: false });
    let FromHost::Done { result: Err(e), .. } = s.serve(&mut Vec::new()) else { panic!() };
    assert!(e.message.contains("synchronous"), "{e}");
    s.send(ToHost::Call { id: 2, func: user(1), args: vec![], nested: false });
    let FromHost::Done { result: Err(e), .. } = s.serve(&mut Vec::new()) else { panic!() };
    assert_eq!(e.message, "Error: boom");
    assert!(e.stack.as_deref().unwrap_or_default().contains("config.ts:3"), "{e}");
    // A failed command (the session refused it) is an exception too.
    s.send(ToHost::Call { id: 3, func: user(2), args: vec![], nested: false });
    let FromHost::Request { req, .. } = s.recv() else { panic!() };
    s.send(ToHost::Reply { req, result: Err("no such pane".into()) });
    let FromHost::Done { result: Err(e), .. } = s.recv() else { panic!() };
    // Uncaught, it is the command's message, shown as it would be without a
    // script.
    assert_eq!((e.message.as_str(), e.stack.as_deref(), e.command), ("no such pane", None, true));
    // Caught, it is an ordinary Error, and what is thrown then is the
    // script's.
    s.send(ToHost::Call { id: 4, func: user(3), args: vec![], nested: false });
    let FromHost::Request { req, .. } = s.recv() else { panic!() };
    s.send(ToHost::Reply { req, result: Err("no such pane".into()) });
    let FromHost::Done { result: Err(e), .. } = s.recv() else { panic!() };
    assert_eq!((e.message.as_str(), e.command), ("Error: caught no such pane", false));
}

#[test]
fn an_endless_function_is_interrupted_even_if_it_catches() {
    let config = r#"import { action, keymap } from "temzdf";
keymap.add("normal", "l", () => { for (;;) { try { for (;;) {} } catch (e) {} } });
keymap.add("normal", "w", () => { try { action.message("waits"); } catch (e) {} for (;;) {} });
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    ready_ok(s.serve(&mut Vec::new()));
    s.send(ToHost::Call { id: 1, func: user(0), args: vec![], nested: false });
    std::thread::sleep(Duration::from_millis(100));
    s.send(ToHost::Interrupt);
    assert!(matches!(s.recv(), FromHost::Done { id: 1, result: Err(_) }));
    // Blocked in a command the session does not answer: the interrupt ends
    // the wait, and the catch cannot keep it running.
    s.send(ToHost::Call { id: 2, func: user(1), args: vec![], nested: false });
    let FromHost::Request { .. } = s.recv() else { panic!() };
    s.send(ToHost::Interrupt);
    assert!(matches!(s.recv(), FromHost::Done { id: 2, result: Err(_) }));
    // The host still works afterwards.
    s.send(ToHost::Call { id: 3, func: 1_000_000, args: vec![], nested: false });
    assert!(matches!(s.recv(), FromHost::Done { id: 3, result: Err(_) }));
}

#[test]
fn top_level_await_and_syntax_errors_fail_the_load() {
    let mut s = Session::start(&[
        ("wait.js", "await new Promise(() => {});\n"),
        ("quick.js", "await Promise.resolve(1);\n"),
        ("enum.ts", "const a = 1;\nenum E { A }\n"),
        ("bare.js", "import x from \"lodash\";\n"),
    ]);
    s.load("wait.js");
    let FromHost::Ready(Err(e)) = s.serve(&mut Vec::new()) else { panic!() };
    assert!(e.message.contains("dispatch"), "{e}");
    s.load("quick.js");
    ready_ok(s.serve(&mut Vec::new()));
    s.load("enum.ts");
    let FromHost::Ready(Err(e)) = s.serve(&mut Vec::new()) else { panic!() };
    assert!(e.message.contains("enum.ts:2:"), "{e}");
    s.load("bare.js");
    let FromHost::Ready(Err(e)) = s.serve(&mut Vec::new()) else { panic!() };
    let e = e.to_string();
    assert!(
        e.contains("cannot import \"lodash\"") && e.contains("\"temzdf/edit/vim\"") && e.contains("relative paths"),
        "{e}"
    );
}

#[test]
fn dispatched_tasks_use_their_ctx_and_stray_commands_are_refused() {
    let config = r#"import { action, dispatch } from "temzdf";
dispatch(async (ctx) => {
  await new Promise((r) => setTimeout(r, 30));
  ctx.action.message("late");
  try { action.message("global"); } catch (e) { ctx.action.message(String(e.message).split(":")[0]); }
  ctx.atomic(() => { ctx.action.message("in atomic"); });
});
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut log = Vec::new();
    let mut events = Vec::new();
    loop {
        match s.serve(&mut log) {
            FromHost::Ready(r) => {
                assert!(r.is_ok());
                events.push("ready".to_owned());
            }
            FromHost::TaskStart(t) => events.push(format!("start{t}")),
            FromHost::AtomicBegin(t) => log.push(format!("begin {t:?}")),
            FromHost::AtomicEnd(t) => log.push(format!("end {t:?}")),
            FromHost::TaskDone { task, result } => {
                assert!(result.is_ok(), "{result:?}");
                events.push(format!("done{task}"));
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(events, ["start1", "ready", "done1"]);
    assert_eq!(
        log,
        [
            "task1 message(late)",
            "task1 message(no context)",
            "begin Task(1)",
            "task1 message(in atomic)",
            "end Task(1)"
        ]
    );
}

/// temzdf/fs reads on the host's threads while scripts go on; the results
/// settle once nothing runs, after the promise jobs queued before them
/// (not in any order with timers: when a result comes depends on the
/// thread).
#[test]
fn temzdf_fs_reads_files_asynchronously() {
    let config = r#"import { dispatch } from "temzdf";
import { errors, exists, readDir, readFile, readTextFile, stat } from "temzdf/fs";
import { join } from "temzdf/path";
const dir = DIR;
dispatch(async (ctx) => {
  const order = [];
  const read = readTextFile(join(dir, "a.txt")).then((t) => order.push(`read ${t}`));
  Promise.resolve().then(() => order.push("job"));
  order.push("sync");
  await read;
  ctx.action.message(order.join(", "));
  const bytes = await readFile(join(dir, "a.txt"));
  ctx.action.message(`${bytes.constructor.name} ${Array.from(bytes).join(" ")}`);
  const names = [];
  for await (const e of readDir(dir)) names.push(`${e.name}:${e.isFile ? "f" : e.isDirectory ? "d" : "l"}`);
  ctx.action.message(names.sort().join(" "));
  const i = await stat(join(dir, "a.txt"));
  ctx.action.message(`${i.isFile} ${i.size} ${i.mtime instanceof Date} ${i.isSymlink}`);
  ctx.action.message(`${await exists(join(dir, "sub"), { isDirectory: true })} ${await exists(join(dir, "none"))}`);
  try { await readTextFile(join(dir, "sub")); } catch (e) { ctx.action.message(`${e instanceof errors.IsADirectory}`); }
  // More than run at once (the rest wait their turn), all settled, in order.
  const many = await Promise.all(Array.from({ length: 20 }, (_, i) => readTextFile(join(dir, i % 2 ? "a.txt" : "b.txt"))));
  ctx.action.message(many.join(""));
});
"#;
    let mut s = Session::start(&[("a.txt", "hi"), ("b.txt", "b")]);
    std::fs::create_dir(s.dir.join("sub")).unwrap();
    let log = run_dispatched(&mut s, config);
    assert_eq!(
        log,
        [
            "task1 message(sync, job, read hi)",
            "task1 message(Uint8Array 104 105)",
            "task1 message(a.txt:f b.txt:f config.js:f sub:d)",
            "task1 message(true 2 true false)",
            "task1 message(true false)",
            "task1 message(true)",
            "task1 message(bhibhibhibhibhibhibhibhibhibhi)",
        ]
    );
}

/// Symbolic links through temzdf/fs: `stat` follows them, `lstat` and
/// `readDir` do not, `realPath` resolves them. Unix only: making one on
/// Windows needs an administrator or developer mode.
#[cfg(unix)]
#[test]
fn temzdf_fs_sees_symbolic_links() {
    let config = r#"import { dispatch } from "temzdf";
import { lstat, readDir, realPath, stat } from "temzdf/fs";
import { join } from "temzdf/path";
const dir = DIR;
dispatch(async (ctx) => {
  const names = [];
  for await (const e of readDir(dir)) names.push(`${e.name}:${e.isFile ? "f" : e.isSymlink ? "l" : "?"}`);
  ctx.action.message(names.sort().join(" "));
  const i = await stat(join(dir, "link"));
  const l = await lstat(join(dir, "link"));
  ctx.action.message(`${i.isFile} ${i.size} ${l.isSymlink}`);
  ctx.action.message(String((await realPath(join(dir, "link"))) === (await realPath(join(dir, "a.txt")))));
});
"#;
    let mut s = Session::start(&[("a.txt", "hi")]);
    std::os::unix::fs::symlink(s.dir.join("a.txt"), s.dir.join("link")).unwrap();
    let log = run_dispatched(&mut s, config);
    assert_eq!(log, ["task1 message(a.txt:f config.js:f link:l)", "task1 message(true 2 true)", "task1 message(true)"]);
}

/// Load `config` as `config.js` in the session's directory (`DIR` in it
/// replaced by that directory, as a string literal) and serve it until its
/// one dispatched task is done: what it did.
fn run_dispatched(s: &mut Session, config: &str) -> Vec<String> {
    let config = config.replace("DIR", &format!("{:?}", s.dir.display().to_string()));
    std::fs::write(s.dir.join("config.js"), config).unwrap();
    s.load("config.js");
    let mut log = Vec::new();
    loop {
        match s.serve(&mut log) {
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(_) => {}
            FromHost::TaskDone { result, .. } => {
                assert!(result.is_ok(), "{result:?}");
                return log;
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn commands_answering_later_give_promises_and_atomic_lends_action_the_task() {
    // A command answering `{ $promise: n }` is a Promise, settled by
    // ToHost::Resolve; inside ctx.atomic the plain action issues as the task.
    let config = r#"import { action, dispatch } from "temzdf";
dispatch(async (ctx) => {
  const v = await ctx.action.readClipboard();
  ctx.atomic(() => action.message(`got ${v}`));
  try { await ctx.action.readClipboard(); } catch (e) { ctx.action.message(`failed ${e.message}`); }
});
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut log = Vec::new();
    let mut promise = 6;
    loop {
        match s.recv() {
            FromHost::Request { req, token, op } => {
                let reading = matches!(&op, HostOp::Command { name, .. } if name == "read-clipboard");
                let d = describe(token, &op);
                if !d.is_empty() {
                    log.push(d);
                }
                if reading {
                    promise += 1;
                    let p = ScriptValue::map([("$promise", ScriptValue::Num(promise as f64))]);
                    s.send(ToHost::Reply { req, result: Ok(p) });
                    let result = if promise == 7 { Ok(ScriptValue::Str("clip".into())) } else { Err("nope".into()) };
                    s.send(ToHost::Resolve { promise, result });
                } else {
                    s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
                }
            }
            FromHost::Ready(r) => assert!(r.is_ok()),
            FromHost::TaskStart(_) | FromHost::AtomicBegin(_) | FromHost::AtomicEnd(_) => {}
            FromHost::TaskDone { result, .. } => {
                assert!(result.is_ok(), "{result:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(
        log,
        ["task1 read-clipboard()", "task1 message(got clip)", "task1 read-clipboard()", "task1 message(failed nope)"]
    );
}

#[test]
fn paths_resolve_relative_to_the_importing_module() {
    let mut s = Session::start(&[(
        "config.js",
        "import { v } from \"./sub/m.js\";\nimport { action } from \"temzdf\";\naction.message(v);\n",
    )]);
    std::fs::create_dir_all(s.dir.join("sub")).unwrap();
    std::fs::write(s.dir.join("sub/m.js"), "export { v } from \"../n.js\";\n").unwrap();
    std::fs::write(s.dir.join("n.js"), "export const v = \"from n\";\n").unwrap();
    s.load("config.js");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log, ["load message(from n)"]);
}

#[test]
fn timers_take_any_delay() {
    // Infinity, huge and odd delays once panicked the host.
    let config = r#"import { action } from "temzdf";
const a = setTimeout(() => {}, Infinity);
const b = setTimeout(() => {}, 1e300);
setTimeout(() => {}, NaN);
setTimeout(() => {}, -5);
setTimeout(() => {}, "x");
clearTimeout(a);
clearTimeout(b);
clearTimeout(undefined);
clearTimeout(null);
clearTimeout("x");
action.message("ok");
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log, ["load message(ok)"]);
}

#[test]
fn abort_controllers_come_from_the_polyfills() {
    // AbortController (an npm polyfill, runtime/polyfills.ts): abort with a
    // reason, its event, throwIfAborted, and AbortSignal.timeout firing
    // through the host's timers inside a dispatched task.
    let config = r#"import { action, dispatch } from "temzdf";
const c = new AbortController();
let heard = "";
c.signal.addEventListener("abort", () => { heard = String(c.signal.reason); });
c.abort("why");
let thrown = "";
try { c.signal.throwIfAborted(); } catch (e) { thrown = String(e); }
action.message(`${c.signal.aborted} ${heard} ${thrown}`);
dispatch(async (ctx) => {
  const t = AbortSignal.timeout(5);
  await new Promise<void>((resolve) => t.addEventListener("abort", () => resolve()));
  ctx.atomic(() => ctx.action.message(`timeout ${(t.reason as Error).name}`));
});
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut log = Vec::new();
    let (mut ready, mut done) = (false, false);
    while !(ready && done) {
        match s.serve(&mut log) {
            FromHost::Ready(r) => {
                ready_ok(FromHost::Ready(r));
                ready = true;
            }
            FromHost::TaskDone { .. } => done = true,
            FromHost::TaskStart(_) | FromHost::AtomicBegin(_) | FromHost::AtomicEnd(_) => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(log[0], "load message(true why why)");
    assert!(log.iter().any(|l| l.ends_with("message(timeout TimeoutError)")), "{log:?}");
}

#[test]
fn urls_come_from_the_polyfills() {
    // URL and URLSearchParams (core-js, runtime/polyfills.ts): an
    // internationalised host, dot segments, the query, and a refusal.
    let config = r#"import { action } from "temzdf";
const u = new URL("https://例え.jp:8080/a/../b?x=1&y=two#h");
const p = new URLSearchParams("a=1");
p.append("b", "2 3");
let refused = "";
try { new URL("not a url"); } catch (e) { refused = (e as Error).name; }
action.message(`${u.href} ${u.searchParams.get("y")} ${p} ${refused} ${URL.canParse("x:")}`);
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log, ["load message(https://xn--r8jz45g.jp:8080/b?x=1&y=two#h two a=1&b=2+3 TypeError true)"]);
}

#[test]
fn a_runaway_timer_is_stopped_and_the_call_behind_it_runs() {
    let config = r#"import { action, keymap } from "temzdf";
setTimeout(() => { for (;;) {} }, 0);
keymap.add("normal", "x", () => action.message("ran"));
"#;
    // The user's <C-c>: it stops the timer; the call waiting behind it then
    // runs (it used to fail as "interrupted").
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    std::thread::sleep(Duration::from_millis(100));
    s.send(ToHost::Call { id: 1, func: user(0), args: vec![], nested: false });
    s.send(ToHost::Interrupt);
    log.clear();
    match s.serve(&mut log) {
        FromHost::Done { id: 1, result: Ok(ScriptValue::Null) } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(log, ["call1 message(ran)"]);
    // Nobody pressing <C-c>: the timer is stopped at the limit.
    let mut s = Session::start_with_limit(&[("config.js", config)], Duration::from_millis(200));
    s.load("config.js");
    ready_ok(s.serve(&mut Vec::new()));
    s.send(ToHost::Call { id: 2, func: user(0), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut Vec::new()), FromHost::Done { id: 2, result: Ok(ScriptValue::Null) }));
}

/// As home-manager links configurations into ~/.config. WASI's sandbox
/// refused links to absolute paths; files are read natively now. Unix
/// only, as `temzdf_fs_sees_symbolic_links`.
#[cfg(unix)]
#[test]
fn a_configuration_linked_to_an_absolute_path_loads_with_its_imports() {
    let config = "import { v } from \"./lib.ts\";\nimport { action } from \"temzdf\";\naction.message(v);\n";
    let mut s = Session::start(&[("lib.ts", "export const v: string = \"linked\";\n")]);
    let store = s.dir.join("store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("config.ts"), config).unwrap();
    // Imports start from where the link is, as the path was given.
    std::os::unix::fs::symlink(store.join("config.ts"), s.dir.join("config.ts")).unwrap();
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log, ["load message(linked)"]);
}

/// Where the fake session says it is (`ToHost::Load`'s `env`).
fn test_env() -> HostEnv {
    HostEnv {
        start_dir: "/start".into(),
        stdpath: StdPaths {
            config: Some("/c/temzdf".into()),
            state: Some("/s/temzdf".into()),
            home: Some("/home/me".into()),
            ..StdPaths::default()
        },
        platform: Platform { os: "plan9".into(), arch: "mips".into(), family: "unix".into() },
    }
}

/// `startDir`, `stdpath()` and `platform` are what the session sent with `Load`.
#[test]
fn start_dir_stdpath_and_platform_come_from_the_session() {
    let config = r#"import { action, platform, startDir, stdpath } from "temzdf";
import * as temzdf from "temzdf";
action.message(`${startDir} ${temzdf.startDir} ${stdpath("config")} ${stdpath("state")} ${stdpath("home")} ${stdpath("cache")} ${platform.os}/${platform.arch}/${platform.family} ${Object.isFrozen(temzdf.platform)}`);
try { stdpath("runtime" as never); } catch (e) { action.message(String(e)); }
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(log[0], "load message(/start /start /c/temzdf /s/temzdf /home/me undefined plan9/mips/unix true)");
    assert!(log[1].starts_with("load message(TypeError: stdpath"), "{log:?}");
}

/// The session names its style; temzdf/path follows it (the configuration
/// itself is read natively, whatever the style).
#[test]
fn temzdf_path_takes_the_sessions_style() {
    let config = r#"import { action } from "temzdf";
import { join, SEPARATOR } from "temzdf/path";
action.message(`${SEPARATOR} ${join("C:\\a", "..\\b", "c")}`);
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load_as("config.js", PathStyle::Windows);
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log, [r"load message(\ C:\b\c)"]);
}

#[test]
fn imports_find_typescript_files_as_tsc_does() {
    let config = r#"import { action } from "temzdf";
import { a } from "./lib/a";
import { b } from "./lib/b.js";
import { c } from "./lib";
action.message(a + b + c);
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    std::fs::create_dir_all(s.dir.join("lib")).unwrap();
    std::fs::write(s.dir.join("lib/a.ts"), "export const a: string = \"a\";\n").unwrap();
    std::fs::write(s.dir.join("lib/b.ts"), "export const b: string = \"b\";\n").unwrap();
    std::fs::write(s.dir.join("lib/index.ts"), "export const c: string = \"c\";\n").unwrap();
    s.load("config.ts");
    let mut log = Vec::new();
    ready_ok(s.serve(&mut log));
    assert_eq!(log, ["load message(abc)"]);
}

#[test]
fn the_sessions_nulls_reach_scripts_as_undefined() {
    // Absent values are undefined in the script API: the prelude turns the
    // session's nulls into undefined in answers (in arrays too, without
    // holes) and in what mapped functions get; an option set to undefined
    // reaches it as null (unset).
    let config = r#"import { action, keymap, o } from "temzdf";
const pane = action.focusedPane();
const list = action.panes() as unknown as unknown[];
action.message(`${pane === undefined} ${list.length} ${list[1] === undefined} ${1 in list}`);
o.foreground = undefined;
keymap.add("normal", "a", (ctx) => action.message(`${ctx.count === undefined} ${ctx.paneKind === undefined}`));
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    #[derive(Default)]
    struct Seen {
        messages: Vec<ScriptValue>,
        set: Option<ScriptValue>,
        func: Option<u32>,
    }
    let serve = |s: &mut Session, seen: &mut Seen| loop {
        match s.recv() {
            FromHost::Request { req, op, .. } => {
                let result = match op {
                    HostOp::Command { name, .. } if name == "panes" => {
                        ScriptValue::List(vec![ScriptValue::Num(1.0), ScriptValue::Null])
                    }
                    HostOp::Command { name, args } if name == "message" => {
                        seen.messages.push(args[0].clone());
                        ScriptValue::Null
                    }
                    HostOp::SetOption { name, value } if name == "foreground" => {
                        seen.set = Some(value);
                        ScriptValue::Null
                    }
                    HostOp::Map { keys, func, .. } if keys == "a" => {
                        seen.func = Some(func);
                        ScriptValue::Null
                    }
                    _ => ScriptValue::Null,
                };
                s.send(ToHost::Reply { req, result: Ok(result) });
            }
            other => break other,
        }
    };
    let mut seen = Seen::default();
    ready_ok(serve(&mut s, &mut seen));
    let ctx = ScriptValue::map([("count", ScriptValue::Null), ("paneKind", ScriptValue::Null)]);
    s.send(ToHost::Call { id: 7, func: seen.func.expect("mapped"), args: vec![ctx], nested: false });
    match serve(&mut s, &mut seen) {
        FromHost::Done { id: 7, result } => {
            result.unwrap();
        }
        other => panic!("{other:?}"),
    }
    let str = |s: &str| ScriptValue::Str(s.into());
    assert_eq!(seen.messages, [str("true 2 true true"), str("true true")]);
    assert_eq!(seen.set, Some(ScriptValue::Null));
}

#[test]
fn options_left_out_get_their_defaults_and_wrong_ones_are_refused() {
    // The prelude's schemas (runtime/lib/validate.ts): what keymap.add and
    // defineMode send for options left out, and a TypeError naming the call
    // and the option for a wrong one (accepted silently before).
    let config = r#"import { action, defineMode, keymap } from "temzdf";
keymap.add("normal", "x", () => {});
defineMode("m");
const refused = (f: () => void) => { try { f(); return "accepted"; } catch (e) { return (e as Error).message; } };
action.message(refused(() => keymap.add("normal", "y", () => {}, { priority: "high" as never })));
action.message(refused(() => defineMode("n", { fallback: "eat" as never })));
action.message(refused(() => keymap.add(["normal", 1 as never], "z", () => {})));
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let (mut map, mut mode, mut messages) = (None, None, Vec::new());
    let ready = loop {
        match s.recv() {
            FromHost::Request { req, op, .. } => {
                match op {
                    HostOp::Map { keys, nowait, desc, when, namespace, priority, .. } if keys == "x" => {
                        map = Some((nowait, desc, when, namespace, priority));
                    }
                    HostOp::DefineMode { name, fallback, count, transient, keepalive, timeout } if name == "m" => {
                        mode = Some((fallback.is_none(), count, transient, keepalive.is_none(), timeout));
                    }
                    HostOp::Command { name, args } if name == "message" => messages.push(args[0].clone()),
                    _ => {}
                }
                s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
            }
            other => break other,
        }
    };
    ready_ok(ready);
    assert_eq!(map, Some((false, None, None, None, 0)));
    assert_eq!(mode, Some((true, None, None, true, None)));
    let str = |s: &str| ScriptValue::Str(s.into());
    assert_eq!(
        messages,
        [
            str("keymap.add(y): options.priority: Invalid input: expected number, received string"),
            str(r#"defineMode(n): properties.fallback: Invalid input"#),
            str("keymap.add(z): mode: Invalid input"),
        ]
    );
}

#[test]
fn misspelled_option_keys_are_refused_naming_them() {
    // Options are strict objects (options() in runtime/lib/validate.ts): a
    // key the API does not have throws instead of being dropped, and a
    // removed name says what replaced it.
    let config = r#"import { action, defineMode, keymap, on } from "temzdf";
import { command } from "temzdf/command";
const refused = (f: () => void) => { try { f(); return "accepted"; } catch (e) { return (e as Error).message; } };
action.message(refused(() => keymap.add("normal", "y", () => {}, { nowiat: true } as never)));
action.message(refused(() => on("ModeChanged", () => {}, { nestd: true } as never)));
action.message(refused(() => command.add("w", () => {}, { namspace: "x" } as never)));
action.message(refused(() => defineMode("n", { inherit: "normal" } as never)));
action.message(refused(() => defineMode("n", { unmapped: "drop", count: true } as never)));
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut messages = Vec::new();
    let ready = loop {
        match s.recv() {
            FromHost::Request { req, op, .. } => {
                if let HostOp::Command { name, args } = op
                    && name == "message"
                {
                    messages.push(args[0].clone());
                }
                s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
            }
            other => break other,
        }
    };
    ready_ok(ready);
    let str = |s: &str| ScriptValue::Str(s.into());
    assert_eq!(
        messages,
        [
            str(r#"keymap.add(y): options: Unrecognized key: "nowiat""#),
            str(r#"on(ModeChanged): options: Unrecognized key: "nestd""#),
            str(r#"command.add(w): opts: Unrecognized key: "namspace""#),
            str(concat!(
                r#"defineMode(n): properties: Unrecognized key: "inherit" (inherit is gone; "#,
                "a transient mode with keepalive takes the keys of the mode below)"
            )),
            str(r#"defineMode(n): properties: Unrecognized key: "unmapped" (unmapped is now fallback)"#),
        ]
    );
}

#[test]
fn conditions_answer_booleans_and_get_mappings_gives_the_functions_back() {
    let config = r#"
import { action, keymap } from "temzdf";
keymap.add("normal", "t", () => action.message("t"), { when: (ctx) => ctx.paneKind === "terminal", namespace: "mine" });
keymap.add("normal", "u", () => action.split("right"), { when: () => { throw new Error("bad"); } });
keymap.add("normal", "v", () => action.split("right"), { when: (async () => true) as any });
keymap.add("normal", "w", () => {
  for (const m of keymap.get({ mode: "normal", namespace: "mine", lhs: "t" })) keymap.add("copy", m.lhs, m.rhs, { when: m.when });
});
"#;
    let mut s = Session::start(&[("config.ts", config)]);
    s.load("config.ts");
    let mut maps = Vec::new();
    let ready = loop {
        match s.recv() {
            FromHost::Request { req, op, .. } => {
                // (Not the shipped modules' mappings.)
                if let HostOp::Map { keys, func, when, namespace, .. } = &op
                    && !namespace.as_deref().is_some_and(|n| n.starts_with("builtin-"))
                {
                    maps.push((keys.clone(), *func, *when, namespace.clone()));
                }
                s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
            }
            other => break other,
        }
    };
    ready_ok(ready);
    // Each condition is registered once, before the mapped function.
    assert_eq!(maps[0], ("t".into(), user(1), Some(user(0)), Some("mine".into())));
    let (when_u, when_v) = (maps[1].2.unwrap(), maps[2].2.unwrap());

    // Values in order: true, an exception, a Promise (refused).
    let ctx = ScriptValue::map([("paneKind", ScriptValue::Str("terminal".into()))]);
    s.send(ToHost::Eval { id: 9, funcs: vec![user(0), when_u, when_v], args: vec![ctx], nested: false });
    match s.recv() {
        FromHost::Values { id: 9, results } => {
            assert_eq!(results[0], Ok(true));
            assert!(results[1].as_ref().is_err_and(|e| e.message.contains("bad")), "{results:?}");
            assert!(results[2].as_ref().is_err_and(|e| e.message.contains("synchronous")), "{results:?}");
        }
        other => panic!("{other:?}"),
    }

    // keymap.get gives the functions back: mapping them again reuses
    // their ids.
    let w = maps[3].1;
    s.send(ToHost::Call { id: 10, func: w, args: vec![], nested: false });
    let mut copied = None;
    loop {
        match s.recv() {
            FromHost::Request { req, op: HostOp::GetMappings { mode, namespace, keys }, .. } => {
                assert_eq!(
                    (mode.as_deref(), namespace.as_deref(), keys.as_deref()),
                    (Some("normal"), Some("mine"), Some("t"))
                );
                let func = |f: u32| ScriptValue::map([("func", ScriptValue::Num(f as f64))]);
                let m = ScriptValue::map([
                    ("mode", ScriptValue::Str("normal".into())),
                    ("lhs", ScriptValue::Str("t".into())),
                    ("rhs", func(user(1))),
                    ("when", func(user(0))),
                    ("nowait", ScriptValue::Bool(false)),
                    ("desc", ScriptValue::Null),
                    ("namespace", ScriptValue::Str("mine".into())),
                    ("priority", ScriptValue::Num(0.0)),
                ]);
                s.send(ToHost::Reply { req, result: Ok(ScriptValue::List(vec![m])) });
            }
            FromHost::Request { req, op: HostOp::Map { modes, func, when, .. }, .. } => {
                copied = Some((modes, func, when));
                s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
            }
            FromHost::Done { id: 10, result } => {
                result.unwrap();
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(copied, Some((vec!["copy".to_owned()], user(1), Some(user(0)))));
}

/// What the host says about task 1 until it is done.
fn task_story(s: &mut Session) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        match s.serve(&mut Vec::new()) {
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(_) => {}
            FromHost::AtomicBegin(t) => seen.push(format!("begin {t:?}")),
            FromHost::AtomicEnd(t) => seen.push(format!("end {t:?}")),
            FromHost::TaskDone { task, result } => {
                seen.push(format!("done{task} failed={}", result.is_err()));
                return seen;
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn an_interrupted_atomic_section_still_ends() {
    // The interrupt skips `finally` (QuickJS: uncatchable): the session
    // would stay in the atomic section, holding all input, for good.
    let config = r#"import { dispatch } from "temzdf";
dispatch(async (ctx) => {
  await new Promise((r) => setTimeout(r, 30));
  ctx.atomic(() => { for (;;) {} });
});
"#;
    // At the limit, nobody pressing <C-c>.
    let mut s = Session::start_with_limit(&[("config.js", config)], Duration::from_millis(200));
    s.load("config.js");
    assert_eq!(task_story(&mut s), ["begin Task(1)", "end Task(1)", "done1 failed=true"]);
    // The user's <C-c> (the session sends it: an atomic section makes it busy).
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut begun = false;
    while !begun {
        match s.serve(&mut Vec::new()) {
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(_) => {}
            FromHost::AtomicBegin(Token::Task(1)) => begun = true,
            other => panic!("{other:?}"),
        }
    }
    s.send(ToHost::Interrupt);
    assert_eq!(task_story(&mut s), ["end Task(1)", "done1 failed=true"]);
}

#[test]
fn an_interrupt_a_task_took_is_not_taken_again() {
    let config = r#"import { action, dispatch, keymap } from "temzdf";
keymap.add("normal", "x", () => { action.message("x"); });
dispatch(async (ctx) => {
  await new Promise((r) => setTimeout(r, 30));
  try { ctx.action.message("wait"); } catch (e) {}
});
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    // Up to the task's command, left unanswered; <C-c> ends its wait.
    loop {
        match s.recv() {
            FromHost::Request { token: Token::Task(1), .. } => break,
            FromHost::Request { req, .. } => s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) }),
            _ => {}
        }
    }
    s.send(ToHost::Interrupt);
    assert!(matches!(s.serve(&mut Vec::new()), FromHost::TaskDone { task: 1, .. }));
    // A call waiting in a command: the user's next <C-c> must end it.
    s.send(ToHost::Call { id: 7, func: user(0), args: vec![], nested: false });
    let FromHost::Request { token: Token::Call(7), .. } = s.recv() else { panic!() };
    s.send(ToHost::Interrupt);
    assert!(matches!(s.recv(), FromHost::Done { id: 7, result: Err(_) }));
}

#[test]
fn a_call_inside_a_tasks_wait_gets_its_own_time() {
    let config = r#"import { dispatch, keymap } from "temzdf";
keymap.add("normal", "x", () => { const t = Date.now(); while (Date.now() - t < 100) {} });
dispatch(async (ctx) => { await new Promise((r) => setTimeout(r, 30)); ctx.action.message("wait"); });
"#;
    let mut s = Session::start_with_limit(&[("config.js", config)], Duration::from_millis(300));
    s.load("config.js");
    let req = loop {
        match s.recv() {
            FromHost::Request { req, token: Token::Task(1), .. } => break req,
            FromHost::Request { req, .. } => s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) }),
            _ => {}
        }
    };
    // The task has waited past the limit when a call runs (one the
    // session sent while answering, as for a deferred close's hooks).
    std::thread::sleep(Duration::from_millis(400));
    s.send(ToHost::Call { id: 9, func: user(0), args: vec![], nested: true });
    assert!(matches!(s.recv(), FromHost::Done { id: 9, result: Ok(ScriptValue::Null) }));
    s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
    assert!(matches!(s.serve(&mut Vec::new()), FromHost::TaskDone { task: 1, result: Ok(()) }));
}

#[test]
fn answers_taken_by_a_nested_wait_reach_their_request_and_promise() {
    // A task's request waits; a call the session runs meanwhile (a hook
    // the request caused) waits for its own, and the task's answer and the
    // Promise's settling come during that inner wait. Neither may be lost,
    // and the Promise settles without another message to wake the host.
    let config = r#"import { action, dispatch, keymap } from "temzdf";
keymap.add("normal", "a", () => dispatch(async (ctx) => {
  const v = await ctx.action.readClipboard();
  ctx.action.message(`got ${v}`);
}));
keymap.add("normal", "b", () => action.message("inner"));
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    ready_ok(s.serve(&mut Vec::new()));
    s.send(ToHost::Call { id: 1, func: user(0), args: vec![], nested: false });
    let task_req = loop {
        match s.recv() {
            FromHost::TaskStart(_) | FromHost::Done { id: 1, .. } => {}
            FromHost::Request { req, token: Token::Task(_), .. } => break req,
            other => panic!("{other:?}"),
        }
    };
    // Before answering, another call runs; while it waits, the answers come.
    s.send(ToHost::Call { id: 2, func: user(1), args: vec![], nested: true });
    let FromHost::Request { req: inner, token: Token::Call(2), .. } = s.recv() else { panic!() };
    let promise = ScriptValue::map([("$promise", ScriptValue::Num(9.0))]);
    s.send(ToHost::Reply { req: task_req, result: Ok(promise) });
    s.send(ToHost::Resolve { promise: 9, result: Ok(ScriptValue::Str("clip".into())) });
    s.send(ToHost::Reply { req: inner, result: Ok(ScriptValue::Null) });
    assert!(matches!(s.recv(), FromHost::Done { id: 2, result: Ok(_) }));
    let FromHost::Request { req, token, op } = s.recv() else { panic!() };
    assert_eq!(describe(token, &op), "task1 message(got clip)");
    s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
    assert!(matches!(s.recv(), FromHost::TaskDone { result: Ok(()), .. }));
}

#[test]
fn a_call_crossing_a_tasks_atomic_section_runs_after_it() {
    // The session sent a key's call before it saw the task's atomic section
    // begin: run inside the section's command wait, the call would change
    // what the section saw between its two commands.
    let config = r#"import { action, dispatch, keymap } from "temzdf";
keymap.add("normal", "x", () => action.message("key"));
dispatch(async (ctx) => {
  await new Promise((r) => setTimeout(r, 30));
  ctx.atomic(() => { action.message("one"); action.message("two"); });
});
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut log = Vec::new();
    let first = loop {
        match s.recv() {
            FromHost::Request { req, token: Token::Task(1), op } => {
                log.push(describe(Token::Task(1), &op));
                break req;
            }
            FromHost::Request { req, .. } => s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) }),
            FromHost::AtomicBegin(t) => log.push(format!("begin {t:?}")),
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(_) => {}
            other => panic!("{other:?}"),
        }
    };
    s.send(ToHost::Call { id: 5, func: user(0), args: vec![], nested: false });
    s.send(ToHost::Reply { req: first, result: Ok(ScriptValue::Null) });
    let mut done = (false, false);
    while done != (true, true) {
        match s.serve(&mut log) {
            FromHost::AtomicEnd(t) => log.push(format!("end {t:?}")),
            FromHost::Done { id: 5, result } => {
                result.unwrap();
                log.push("done5".into());
                done.0 = true;
            }
            FromHost::TaskDone { task: 1, result } => {
                result.unwrap();
                done.1 = true;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(
        log,
        ["begin Task(1)", "task1 message(one)", "task1 message(two)", "end Task(1)", "call5 message(key)", "done5"]
    );
}

/// Run `temzdf eval`'s steps (named `-c 1`, ...) as request `id`; the
/// commands it issued and how it ended.
fn eval_code(s: &mut Session, id: u64, steps: &[&str], print: bool) -> (Vec<String>, CodeResult) {
    let steps = steps
        .iter()
        .enumerate()
        .map(|(i, code)| CodeStep { name: format!("-c {}", i + 1), code: (*code).to_owned() })
        .collect();
    s.send(ToHost::RunCode { id, code: Code { steps, base: s.dir.clone(), print } });
    let mut log = Vec::new();
    let mut task = None;
    let mut done = None;
    loop {
        match s.serve(&mut log) {
            FromHost::TaskStart(t) => task = Some(t),
            FromHost::CodeDone { id: i, result } => {
                assert_eq!(i, id);
                done = Some(result);
            }
            FromHost::TaskDone { task: t, result } => {
                assert_eq!(Some(t), task);
                // Its errors are the caller's, not the session's.
                assert!(result.is_ok(), "{result:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    (log, done.expect("CodeDone before TaskDone"))
}

/// Code that came while other code waited for an answer runs after it; a
/// Shutdown that comes while that code waits for its own answer ends the
/// host, rather than leaving it waiting for the next message (none comes:
/// CI saw test sessions hang so as they were dropped).
#[test]
fn a_shutdown_while_code_run_later_waits_ends_the_host() {
    let mut s = Session::start(&[("config.js", "")]);
    s.load("config.js");
    ready_ok(s.serve(&mut Vec::new()));
    let code = |id: u64, text: &str| ToHost::RunCode {
        id,
        code: Code {
            steps: vec![CodeStep { name: "-c 1".into(), code: format!("temzdf.action.message({text:?})") }],
            base: s.dir.clone(),
            print: false,
        },
    };
    let (first, second) = (code(1, "first"), code(2, "second"));
    // The next message request (other messages, as a task starting, pass).
    let message = |s: &mut Session| loop {
        match s.recv() {
            FromHost::Request { req, op: HostOp::Command { name, .. }, .. } if name == "message" => return req,
            FromHost::Request { req, .. } => s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) }),
            _ => {}
        }
    };
    s.send(first);
    let req = message(&mut s);
    // Comes while the first waits: run once it is done.
    s.send(second);
    s.send(ToHost::Reply { req, result: Ok(ScriptValue::Null) });
    message(&mut s);
    s.send(ToHost::Shutdown);
    // The host ends: its side of the socket closes (not the 10 s read timeout).
    let start = Instant::now();
    loop {
        match temzdf_protocol::recv::<FromHost>(&mut s.from_host) {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(e) => panic!("the host did not end: {e} after {:?}", start.elapsed()),
        }
    }
}

#[test]
fn eval_steps_share_their_declarations_print_to_the_caller_and_stop_at_a_failure() {
    let mut s = Session::start(&[("config.js", ""), ("m.ts", "export const twice = (n: number): number => 2 * n;\n")]);
    s.load("config.js");
    ready_ok(s.serve(&mut Vec::new()));
    let steps = [
        "const a: number = 19; let [b] = [1]; function f() { return a + b; }",
        "b += 1; console.log('out', {a}); console.error('err');",
        r#"import { twice } from "./m.ts"; class C { v = twice(f()) }; await null; new C().v"#,
    ];
    let (log, r) = eval_code(&mut s, 1, &steps, true);
    assert!(log.is_empty(), "{log:?}");
    assert_eq!(r.printed, [Printed::Out(r#"out {"a":19}"#.into()), Printed::Err("err".into())]);
    assert_eq!(r.result, Ok(Some("42".into())));
    // Again: nothing was left behind (no redeclaration), and nothing in
    // the globals.
    let (_, r) = eval_code(&mut s, 2, &[steps[0], "typeof globalThis.a + typeof a"], true);
    assert_eq!(r.result, Ok(Some(r#""undefinednumber""#.into())));
    // `temzdf` is the eval's: its `action` the task's, after an await too;
    // without -p, no value.
    let (log, r) = eval_code(&mut s, 3, &["await null; temzdf.action.message('hi'); 5"], false);
    assert_eq!(log, ["task3 message(hi)"]);
    assert_eq!(r.result, Ok(None));
    let (log, _) =
        eval_code(&mut s, 4, &[r#"import { action } from "temzdf"; await null; action.split("down")"#], false);
    assert_eq!(log, ["task4 split(down)"]);
    // The second step fails: the third never runs, and the error says
    // which step and where (the column its own, not its wrapper's).
    let (log, r) = eval_code(&mut s, 5, &["console.log(1)", "  nope()", "temzdf.action.message('never')"], true);
    assert!(log.is_empty(), "{log:?}");
    assert_eq!(r.printed, [Printed::Out("1".into())]);
    let e = r.result.unwrap_err();
    assert!(e.starts_with("-c 2: ReferenceError: nope is not defined"), "{e}");
    assert!(e.contains("(-c 2:1:3)"), "{e}");
    assert!(!e.contains("eval_script"), "not the prelude's frames: {e}");
    // A syntax error says where; the steps before it ran.
    let (_, r) = eval_code(&mut s, 6, &["console.log('ran')", "let = ;"], false);
    assert_eq!(r.printed, [Printed::Out("ran".into())]);
    let e = r.result.unwrap_err();
    assert!(e.starts_with("SyntaxError: -c 2:1:"), "{e}");
    // The session's log keeps the rest of the scripts' console.
    let (_, r) = eval_code(&mut s, 7, &["undefined"], true);
    assert_eq!(r.result, Ok(Some("undefined".into())));
}

/// What the host says about task 1 until it is done, with its commands.
fn wait_story(s: &mut Session) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        let mut log = Vec::new();
        let msg = s.serve(&mut log);
        seen.extend(log);
        match msg {
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(t) => seen.push(format!("start{t}")),
            FromHost::Waiting(t) => seen.push(format!("waiting{t}")),
            FromHost::TaskDone { task, result } => {
                seen.push(format!("done{task} failed={}", result.is_err()));
                return seen;
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn an_interrupt_aborts_the_signal_of_the_task_the_input_waits_for() {
    let config = r#"import { waitResolved } from "temzdf";
waitResolved(async (ctx) => {
  await new Promise((r) => ctx.signal.addEventListener("abort", () => r()));
  try { ctx.action.message(`aborted ${ctx.signal.aborted}`); } catch {}
});
"#;
    let mut s = Session::start(&[("config.js", config)]);
    s.load("config.js");
    let mut seen = Vec::new();
    while !seen.iter().any(|e| e == "waiting1") {
        match s.serve(&mut Vec::new()) {
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(t) => seen.push(format!("start{t}")),
            FromHost::Waiting(t) => seen.push(format!("waiting{t}")),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(seen, ["start1", "waiting1"], "it says so as it starts");
    // Nothing runs: the session's <C-c> still reaches the task.
    s.send(ToHost::Interrupt);
    assert_eq!(wait_story(&mut s), ["task1 message(aborted true)", "done1 failed=false"]);
}

#[test]
fn code_the_input_waits_for_has_no_time_limit() {
    let config = r#"import { waitResolved } from "temzdf";
waitResolved(async (ctx) => {
  await new Promise((r) => setTimeout(r, 10));
  const t = Date.now();
  while (Date.now() - t < 400) {}
  ctx.action.message("ran on");
});
"#;
    let mut s = Session::start_with_limit(&[("config.js", config)], Duration::from_millis(150));
    s.load("config.js");
    assert_eq!(wait_story(&mut s), ["start1", "waiting1", "task1 message(ran on)", "done1 failed=false"]);
}

#[test]
fn the_time_limit_comes_back_once_nothing_is_waited_for() {
    // (In an atomic section: one the limit stops still reports its end.)
    let config = r#"import { dispatch, waitResolved } from "temzdf";
waitResolved(async (ctx) => { ctx.action.message("waited"); });
dispatch(async (ctx) => {
  await new Promise((r) => setTimeout(r, 50));
  ctx.atomic(() => {
    const t = Date.now();
    while (Date.now() - t < 2000) {}
  });
  ctx.action.message("ran on");
});
"#;
    let mut s = Session::start_with_limit(&[("config.js", config)], Duration::from_millis(150));
    s.load("config.js");
    let mut seen = Vec::new();
    while !seen.iter().any(|e: &String| e.starts_with("done2")) {
        let mut log = Vec::new();
        let msg = s.serve(&mut log);
        seen.extend(log);
        match msg {
            FromHost::Ready(r) => assert!(r.is_ok(), "{r:?}"),
            FromHost::TaskStart(_) | FromHost::Waiting(_) | FromHost::AtomicBegin(_) | FromHost::AtomicEnd(_) => {}
            FromHost::TaskDone { task, result } => seen.push(format!("done{task} failed={}", result.is_err())),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(seen, ["task1 message(waited)", "done1 failed=false", "done2 failed=true"], "the runaway is stopped");
}

/// temzdf/internal's plugin() on files (runtime/internal.test.ts has the
/// rest): a bare name resolved to a file, a file's source rewritten, the
/// host's own rules through build.resolve; the configuration's own static
/// imports resolved before the plugin was there.
#[test]
fn plugins_resolve_names_to_files_and_rewrite_them() {
    let config = r#"import { dispatch } from "temzdf";
import { plugin } from "temzdf/internal";
import { join } from "temzdf/path";
import { v as before } from "./plain.js";
const dir = DIR;
let resolved;
plugin({
  name: "files",
  setup(build) {
    build.onResolve({ filter: /^lib$/ }, () => ({ path: join(dir, "lib", "main.js") }));
    build.onLoad({ filter: /plain\.js$/ }, () => ({ contents: "export const v = 'rewritten';" }));
    build.onLoad({ filter: /\.txt$/ }, () => undefined);
    resolved = build.resolve("./lib/main.js", { importer: join(dir, "config.js") });
  },
});
dispatch(async (ctx) => {
  ctx.action.message(`static ${before}`);
  ctx.action.message(`lib ${(await import("lib")).v}`);
  ctx.action.message(`other ${(await import("./sub/plain.js")).v}`);
  ctx.action.message(`resolve ${resolved.namespace} ${resolved.path === join(dir, "lib", "main.js")}`);
});
"#;
    let mut s = Session::start(&[("plain.js", "export const v = 'as written';")]);
    std::fs::create_dir_all(s.dir.join("lib")).unwrap();
    std::fs::create_dir_all(s.dir.join("sub")).unwrap();
    std::fs::write(s.dir.join("lib/main.js"), "export { w as v } from \"./util.js\";\n").unwrap();
    std::fs::write(s.dir.join("lib/util.js"), "export const w = 'from lib';\n").unwrap();
    std::fs::write(s.dir.join("sub/plain.js"), "export const v = 'as written';\n").unwrap();
    let log = run_dispatched(&mut s, config);
    assert_eq!(
        log,
        [
            "task1 message(static as written)",
            "task1 message(lib from lib)",
            "task1 message(other rewritten)",
            "task1 message(resolve file true)",
        ]
    );
}

/// The functions registered here and in the host, as the configuration's
/// mapping `l` reports them (`registered ids host`).
fn live_functions(s: &mut Session, l: u32, id: u64) -> String {
    let mut log = Vec::new();
    s.send(ToHost::Call { id, func: user(l), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { result: Ok(ScriptValue::Null), .. }), "{log:?}");
    let [line] = &log[..] else { panic!("{log:?}") };
    line.strip_prefix(&format!("call{id} message(")).and_then(|l| l.strip_suffix(')')).expect("the count").to_owned()
}

const LIVE_FUNCTIONS: &str = r#"
const live = () => {
  const n = (globalThis as any).__temzdfLiveFunctions();
  return `${n.registered} ${n.ids} ${n.host}`;
};
keymap.add("normal", "l", () => action.message(live()));
"#;

#[test]
fn a_hook_taken_off_lets_its_function_go() {
    let config = format!(
        r#"import {{ action, keymap, on }} from "temzdf";
{LIVE_FUNCTIONS}
let stop = () => {{}};
keymap.add("normal", "a", () => {{ stop = on("PaneOpened", () => action.message("hook")); }});
keymap.add("normal", "b", () => stop());
"#
    );
    let mut s = Session::start(&[("config.ts", &config)]);
    s.load("config.ts");
    ready_ok(s.serve(&mut Vec::new()));
    let before = live_functions(&mut s, 0, 1);
    let mut log = Vec::new();
    s.send(ToHost::Call { id: 2, func: user(1), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 2, result: Ok(ScriptValue::Null) }));
    assert_eq!(log, ["call2 on PaneOpened f3 nested=false"]);
    assert_ne!(live_functions(&mut s, 0, 3), before, "the hook is registered");
    log.clear();
    s.send(ToHost::Call { id: 4, func: user(2), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 4, result: Ok(ScriptValue::Null) }));
    assert_eq!(log, [format!("call4 Off {{ event: \"PaneOpened\", func: {} }}", user(3))]);
    assert_eq!(live_functions(&mut s, 0, 5), before, "the hook's function is let go");
    // An event queued before it went off: nothing runs, and no error.
    log.clear();
    s.send(ToHost::Call { id: 6, func: user(3), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 6, result: Ok(ScriptValue::Null) }));
    assert!(log.is_empty(), "{log:?}");
    // A function never registered is still an error.
    s.send(ToHost::Call { id: 7, func: user(1000), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 7, result: Err(_) }));
}

#[test]
fn scheduled_functions_are_let_go_once_they_ran() {
    let config = format!(
        r#"import {{ action, keymap, schedule }} from "temzdf";
{LIVE_FUNCTIONS}
const mapped = () => action.message("mapped");
keymap.add("normal", "m", mapped);
keymap.add("normal", "s", () => {{
  for (let i = 0; i < 1000; i++) schedule(() => action.message(`ran ${{i}}`));
}});
keymap.add("normal", "k", () => schedule(mapped));
"#
    );
    let mut s = Session::start(&[("config.ts", &config)]);
    s.load("config.ts");
    ready_ok(s.serve(&mut Vec::new()));
    let before = live_functions(&mut s, 0, 1);
    let scheduled = |log: &[String], call: u64| -> Vec<u32> {
        log.iter()
            .map(|l| {
                l.strip_prefix(&format!("call{call} Schedule {{ func: "))
                    .and_then(|l| l.strip_suffix(" }"))
                    .unwrap_or_else(|| panic!("{l}"))
                    .parse()
                    .unwrap()
            })
            .collect()
    };
    let mut log = Vec::new();
    s.send(ToHost::Call { id: 2, func: user(2), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 2, result: Ok(ScriptValue::Null) }));
    let funcs = scheduled(&log, 2);
    assert_eq!(funcs.len(), 1000);
    assert_ne!(live_functions(&mut s, 0, 3), before, "the scheduled functions are registered");
    for (i, &f) in funcs.iter().enumerate() {
        let id = 10 + i as u64;
        log.clear();
        s.send(ToHost::Call { id, func: f, args: vec![], nested: false });
        assert!(matches!(s.serve(&mut log), FromHost::Done { result: Ok(ScriptValue::Null), .. }));
        assert_eq!(log, [format!("call{id} message(ran {i})")]);
    }
    assert_eq!(live_functions(&mut s, 0, 4), before, "each was let go once it ran");
    // Called again: nothing runs, and no error.
    log.clear();
    s.send(ToHost::Call { id: 5, func: funcs[0], args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 5, result: Ok(ScriptValue::Null) }));
    assert!(log.is_empty(), "{log:?}");

    // A mapped function scheduled runs as itself, and stays.
    log.clear();
    s.send(ToHost::Call { id: 6, func: user(3), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 6, result: Ok(ScriptValue::Null) }));
    assert_eq!(scheduled(&log, 6), [user(1)]);
    log.clear();
    s.send(ToHost::Call { id: 7, func: user(1), args: vec![], nested: false });
    assert!(matches!(s.serve(&mut log), FromHost::Done { id: 7, result: Ok(ScriptValue::Null) }));
    assert_eq!(log, ["call7 message(mapped)"]);
    assert_eq!(live_functions(&mut s, 0, 8), before);
}
