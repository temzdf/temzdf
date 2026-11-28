//! The pre-commit gate (`cargo xtask check`) and the tests alone
//! (`cargo xtask test`): rustfmt, Biome, the generated declarations
//! (`node scripts/ts-types.ts`), the Node scripts' types (`tsc -p
//! scripts`, `tsc -p tests/e2e`) and tests (`node --test` on
//! `scripts/**/*.test.ts`), shellcheck, references to documents (`node
//! scripts/check-docs.ts`), clippy, the workspace's tests and the scripts'
//! (`temzdf test` on `runtime/**/*.test.ts`), a cross-check of the crates
//! that build for Windows (on Unix), then the unit tests under
//! Miri (`scripts/miri.sh`), with terse output: a failed step's main
//! lines, its whole output in `target/check/`.
//!
//! No Nix assumed: the tools are found on PATH (Biome and shellcheck also
//! in the npm packages' `.bin`). shellcheck and Miri are Unix-only steps
//! and say `SKIP` where they cannot run. `scripts/check.sh` enters the Nix
//! dev shell first and runs this.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::{root, target_dir};

/// The shipped scripts' npm packages (`npm ci` there).
const NODE_MODULES: &str = "crates/temzdf-script/runtime/node_modules";
/// The shipped scripts, beside their tests (`*.test.ts`).
pub(crate) const RUNTIME: &str = "crates/temzdf-script/runtime";
/// The crates that build and test on Windows so far, and the gate runs
/// there (`windows-latest` in CI): these and WINDOWS_ONLY_CRATES. On Unix
/// these are also checked for `x86_64-pc-windows-gnu` ("windows" step;
/// Windows builds with MSYS2's UCRT64), where the standard library for it
/// is installed. temzdf-gui's GPU and font tests skip on Windows (no
/// `TEMZDF_TEST_FONTS`, no built-in fonts).
pub(crate) const WINDOWS_CRATES: &[&str] = &[
    "temzdf-client",
    "temzdf-fixtures",
    "temzdf-gui",
    "temzdf-markdown",
    "temzdf-mdview",
    "temzdf-paths",
    "temzdf-protocol",
    "temzdf-scene",
    "temzdf-texteditor",
    "temzdf-tty",
    "temzdf-watchfs",
    "temzdf-webview",
    "temzdf-testhelper",
    "termpix",
    "termpix-core",
    "termpix-ui",
    "wlinput",
];
/// The crates the gate on Windows also covers but the "windows" step does
/// not: they build C for the target (temzdf-server through libtexprintf, mupdf-sys, wasmtime's
/// helpers, QuickJS, xtask's `ring`; libghostty-vt through pkg-config,
/// which finds the Linux one), and the dev shell has no MinGW compiler.
/// Windows itself checks them. Their tests that read the PDF fixtures
/// (built with TeX), or that need what the in-box ConPTY does not pass to
/// programs in terminal panes, are ignored there
/// (`cfg_attr(not(unix), ignore = ...)`). Left out of both
/// lists, and why (`todo.md`, "The Windows port"): temzdf-pdfcore's tests
/// need the fixtures, built with TeX; temzdf-script-guest is empty off
/// wasm. (termpix's `Tty`, the real terminal, is Unix only so far.)
pub(crate) const WINDOWS_ONLY_CRATES: &[&str] = &[
    "temzdf",
    "temzdf-pdfview",
    "temzdf-script",
    "temzdf-script-runner",
    "temzdf-server",
    "temzdf-term",
    "tuitest",
    "xtask",
];
/// The target of the cross-check ("windows" step).
pub(crate) const WINDOWS_TARGET: &str = "x86_64-pc-windows-gnu";
/// The generated declarations, committed.
const DECLARATIONS: &str = "crates/temzdf-script/ts-types/temzdf-all.d.ts";

/// `cargo xtask check`'s options.
#[derive(Default)]
pub struct Options {
    /// Apply rustfmt's formatting, Biome's safe fixes and the generated
    /// declarations instead of only checking them.
    pub fix: bool,
    pub miri: bool,
    /// Run the tests even when only Markdown under doc/ changed.
    pub all: bool,
    /// Print a failed step's whole output, not its main lines.
    pub verbose: bool,
    /// Print each step's output as it comes, under a header.
    pub stream: bool,
    /// Passed to `cargo test`.
    pub test_args: Vec<OsString>,
}

impl Options {
    /// Reads leading options until the first other argument; that one and
    /// the rest are cargo test's. `test` takes only `--stream` and
    /// `--verbose`.
    pub fn parse(args: impl Iterator<Item = OsString>, test: bool) -> Self {
        let mut o = Options::default();
        let mut args = args.peekable();
        while let Some(a) = args.peek() {
            match a.to_str() {
                Some("--fix") if !test => o.fix = true,
                Some("--miri") if !test => o.miri = true,
                Some("--no-miri") if !test => o.miri = false, // the default; kept for old habits
                Some("--all") if !test => o.all = true,
                Some("--verbose") => o.verbose = true,
                Some("--stream") => o.stream = true,
                _ => break,
            }
            args.next();
        }
        o.test_args = args.collect();
        o
    }
}

/// `cargo xtask check`: the exit status.
pub fn check(o: &Options) -> Result<i32> {
    let root = root();
    std::env::set_current_dir(&root).context("cannot enter the workspace root")?;
    let mut miri = o.miri;

    // Tests are skipped when every path changed since the last commit is
    // Markdown under doc/ (and there is at least one).
    let mut tests = true;
    if !o.all && o.test_args.is_empty() {
        let mut changed = output(command("git").args(["diff", "--name-only", "--no-renames", "HEAD"]))?;
        changed += &output(command("git").args(["ls-files", "--others", "--exclude-standard"]))?;
        let mut paths = changed.lines().filter(|l| !l.is_empty()).peekable();
        if paths.peek().is_some()
            && paths.all(|p| {
                p.strip_prefix("doc/").and_then(|p| p.strip_suffix(".md")).is_some_and(|stem| !stem.is_empty())
            })
        {
            tests = false;
            miri = false;
        }
    }

    // The shipped scripts' npm packages, for tsc (the scripts' types and
    // crates/temzdf/tests/types.rs) and esbuild; build.rs refuses them when
    // they no longer match the lock.
    if !Path::new(NODE_MODULES).is_dir() {
        println!("FAIL npm (no {NODE_MODULES}: run `npm ci` there)");
        return Ok(1);
    }
    let tools = Tools::find()?;
    let mut gate = Gate::new(o)?;
    let mut ran = Vec::new();

    gate.header("fmt");
    if o.fix {
        let st = tools.cargo().args(["fmt", "--all"]).status().context("cannot run cargo fmt")?;
        if !st.success() {
            println!("FAIL fmt (cargo fmt --all failed)");
            gate.status = 1;
        }
    } else {
        let st = tools
            .cargo()
            .args(["fmt", "--all", "--check"])
            .stdout(Stdio::null())
            .status()
            .context("cannot run cargo fmt")?;
        if !st.success() {
            gate.end();
            println!("FAIL fmt (run cargo xtask check --fix)");
            gate.status = 1;
        }
    }
    gate.end();
    ran.push("fmt");

    // Biome's safe fixes with --fix; what is left (lints to fix by hand) fails.
    gate.header("biome");
    if o.fix {
        gate.run(command(&tools.biome).args(["check", "--write", "--colors=off", "."]), "biome")?;
    }
    if !gate.run(command(&tools.biome).args(["check", "--colors=off", "."]), "biome")? {
        gate.failed(
            "biome (cargo xtask check --fix formats)",
            "biome",
            |l| l.contains("━━") || l.trim_start_matches(' ').starts_with('×'),
            20,
        );
    }
    gate.end();
    ran.push("biome");

    // temzdf-all.d.ts as scripts/ts-types.ts writes it from the declarations
    // by hand and the shipped modules.
    gate.header("ts-types");
    if o.fix {
        gate.run(tools.node().arg("scripts/ts-types.ts"), "ts-types")?;
    }
    let written = gate.dir.join("temzdf-all.d.ts");
    if !gate.run(tools.node().arg("scripts/ts-types.ts").arg(&written), "ts-types")? {
        gate.failed("ts-types", "ts-types", |_| true, 20);
    } else if fs::read(&written).ok() != fs::read(DECLARATIONS).ok() {
        gate.end();
        println!("FAIL ts-types ({DECLARATIONS} is not what scripts/ts-types.ts writes; run cargo xtask check --fix)");
        gate.status = 1;
    }
    gate.end();
    ran.push("ts-types");

    // The Node scripts' types (scripts/tsconfig.json): Node only strips
    // them. The TypeScript of the npm packages (the lock's version).
    gate.header("scripts");
    let tsc = format!("{NODE_MODULES}/typescript/bin/tsc");
    // Also the e2e scenarios (tests/e2e/tsconfig.json), Node code on the
    // harness in scripts/e2e/.
    for (project, log) in [("scripts", "scripts"), ("tests/e2e", "scripts-e2e")] {
        if !gate.run(tools.node().args([tsc.as_str(), "-p", project, "--pretty", "false"]), log)? {
            gate.failed("scripts", log, |l| l.contains("error"), 40);
        }
    }
    gate.end();
    ran.push("scripts");

    // The Node scripts' own tests (scripts/**/*.test.ts, node:test): what
    // the e2e harness computes without a terminal.
    let node_test_files = node_tests(Path::new("scripts"));
    if !node_test_files.is_empty() {
        gate.header("script tests");
        if !gate.run(tools.node().arg("--test").args(&node_test_files), "script-tests")? {
            gate.failed("script tests", "script-tests", |l| l.starts_with('✖') || l.contains("Error"), 40);
        }
        gate.end();
        ran.push("script tests");
    }

    match &tools.shellcheck {
        Some(shellcheck) => {
            gate.header("shellcheck");
            let mut files = Vec::new();
            for (dir, depth) in [("scripts", 0), ("scripts", 1), ("tests", 1)] {
                files.extend(shell_scripts(Path::new(dir), depth));
            }
            let mut cmd = command(shellcheck);
            cmd.args(["-x", "--color=never", "--format=gcc"]).args(&files);
            if !gate.run(&mut cmd, "shellcheck")? {
                gate.failed("shellcheck", "shellcheck", |_| true, 100);
            }
            gate.end();
            ran.push("shellcheck");
        }
        None if cfg!(unix) => println!("SKIP shellcheck (not found on PATH)"),
        None => println!("SKIP shellcheck (Unix only)"),
    }

    gate.header("docs");
    if !gate.run(tools.node().arg("scripts/check-docs.ts"), "docs")? {
        gate.failed("docs", "docs", |_| true, 40);
    }
    gate.end();
    ran.push("docs");

    gate.clippy(&tools, "clippy", &[])?;
    gate.end();
    ran.push("clippy");

    if cfg!(windows) {
        // Native: the clippy step above is the Windows build.
    } else if !windows_std_installed() {
        println!("SKIP windows (no {WINDOWS_TARGET} standard library)");
    } else {
        gate.clippy(&tools, "windows", &["--target", WINDOWS_TARGET])?;
        gate.end();
        ran.push("windows");
    }

    let summary = if tests {
        let (rust, how) = gate.tests(&tools, &o.test_args)?;
        format!("tests ({rust} passed{how}), {}", gate.js_tests(&tools, &o.test_args)?)
    } else {
        "tests and js tests skipped (only Markdown under doc/ changed; --all runs them)".to_owned()
    };

    if gate.status == 0 {
        println!("OK {}, {summary}", ran.join(", "));
    }

    if miri {
        gate.miri()?;
    }
    Ok(gate.status)
}

/// `cargo xtask test`: the exit status.
pub fn test(o: &Options) -> Result<i32> {
    std::env::set_current_dir(root()).context("cannot enter the workspace root")?;
    let tools = Tools::find_cargo();
    let mut gate = Gate::new(o)?;
    let (passed, how) = gate.tests(&tools, &o.test_args)?;
    let js = gate.js_tests(&tools, &o.test_args)?;
    if gate.status == 0 {
        println!("OK tests ({passed} passed{how}), {js}");
    }
    Ok(gate.status)
}

/// The tools the gate runs.
struct Tools {
    cargo: OsString,
    node: PathBuf,
    biome: PathBuf,
    shellcheck: Option<PathBuf>,
}

impl Tools {
    /// Fails, saying what to install, when a tool the gate needs is missing.
    fn find() -> Result<Self> {
        let Some(node) = find_tool("node", false) else {
            bail!("no node on PATH: install Node.js 22.18 or later (https://nodejs.org; the Nix dev shell has it)");
        };
        let Some(biome) = find_tool("biome", true) else {
            bail!("no biome on PATH: install Biome (https://biomejs.dev; the Nix dev shell has it)");
        };
        let shellcheck = if cfg!(unix) { find_tool("shellcheck", true) } else { None };
        Ok(Tools { cargo: cargo(), node, biome, shellcheck })
    }

    /// Only cargo, for the tests alone.
    fn find_cargo() -> Self {
        Tools { cargo: cargo(), node: PathBuf::new(), biome: PathBuf::new(), shellcheck: None }
    }

    fn cargo(&self) -> Command {
        command(&self.cargo)
    }

    fn node(&self) -> Command {
        command(&self.node)
    }
}

/// A command for PROGRAM without the variables `cargo run` set for us
/// (`CARGO_PKG_NAME`, `CARGO_MANIFEST_DIR`, ...): the cargo it runs would
/// see them as changed since a build from a shell (ring's build script
/// reruns on `CARGO_PKG_*`, `env!("CARGO_MANIFEST_DIR")` is tracked), and
/// rebuild crates each time one or the other ran.
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    for (name, _) in std::env::vars_os() {
        let Some(name) = name.to_str() else { continue };
        if name.starts_with("CARGO_PKG_")
            || name.starts_with("CARGO_MANIFEST_")
            || matches!(name, "CARGO_CRATE_NAME" | "CARGO_BIN_NAME" | "CARGO_PRIMARY_PACKAGE")
        {
            cmd.env_remove(name);
        }
    }
    cmd
}

/// The cargo running us (`cargo run` sets CARGO), else the one on PATH.
fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

/// NAME in the npm packages' `.bin` (with NPM_BIN), in Nix's
/// (`$TEMZDF_NODE_MODULES`), else on PATH; with the extensions Windows
/// runs.
fn find_tool(name: &str, npm_bin: bool) -> Option<PathBuf> {
    let mut dirs = Vec::new();
    if npm_bin {
        dirs.push(root().join(NODE_MODULES).join(".bin"));
        if let Some(nix) = std::env::var_os("TEMZDF_NODE_MODULES") {
            dirs.push(PathBuf::from(nix).join(".bin"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    let names: Vec<String> = if cfg!(windows) {
        [".exe", ".cmd", ".bat"].iter().map(|ext| format!("{name}{ext}")).collect()
    } else {
        vec![name.to_owned()]
    };
    dirs.iter().flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

/// The `*.sh` files in DIR (DEPTH 0) or in its subdirectories (DEPTH 1), as
/// `./DIR/*.sh` and `./DIR/*/*.sh` expand, sorted.
fn shell_scripts(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut dirs = vec![Path::new(".").join(dir)];
    for _ in 0..depth {
        dirs = dirs.iter().flat_map(|d| sorted_entries(d).into_iter().filter(|p| p.is_dir())).collect();
    }
    dirs.iter()
        .flat_map(|d| sorted_entries(d).into_iter().filter(|p| p.is_file() && p.extension() == Some(OsStr::new("sh"))))
        .collect()
}

/// The Node scripts' tests under DIR (`*.test.ts`, at any depth).
fn node_tests(dir: &Path) -> Vec<PathBuf> {
    sorted_entries(&Path::new(".").join(dir))
        .into_iter()
        .flat_map(|p| {
            if p.is_dir() {
                node_tests(&p)
            } else if p.to_string_lossy().ends_with(".test.ts") {
                vec![p]
            } else {
                vec![]
            }
        })
        .collect()
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    v.sort();
    v
}

/// A command's stdout; it must succeed.
fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.stderr(Stdio::inherit()).output().with_context(|| format!("cannot run {cmd:?}"))?;
    if !out.status.success() {
        bail!("{cmd:?} failed ({})", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The steps' shared state: options, the log directory, the exit status.
struct Gate<'a> {
    o: &'a Options,
    /// `target/check/`.
    dir: PathBuf,
    status: i32,
    /// GitHub Actions' log groups instead of `==>` headers.
    groups: bool,
    /// A header was printed and its group is not closed yet.
    open: bool,
    /// Held until the run ends: one run of the gate per checkout at a time.
    _lock: File,
}

/// The line printed when another run holds the lock.
fn wait_message(pid: Option<u32>) -> String {
    match pid {
        Some(pid) => format!("waiting for another run of the gate (PID {pid}) to finish"),
        None => "waiting for another run of the gate to finish".to_owned(),
    }
}

/// Opens the lock file at PATH without truncating it (it holds the
/// holder's PID for others to read).
fn open_lock(path: &Path) -> Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))
}

/// Takes the exclusive lock on PATH, waiting (after saying so) while
/// another process holds it, then writes our PID into it. The operating
/// system drops the lock when the process ends, however it ends.
fn acquire_lock(path: &Path) -> Result<File> {
    let mut file = open_lock(path)?;
    if file.try_lock().is_err() {
        let pid = fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok());
        println!("{}", wait_message(pid));
        let _ = io::stdout().flush();
        file.lock().with_context(|| format!("cannot lock {}", path.display()))?;
    }
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    file.flush()?;
    Ok(file)
}

impl<'a> Gate<'a> {
    fn new(o: &'a Options) -> Result<Self> {
        let dir = target_dir().join("check");
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let groups = std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true");
        let _lock = acquire_lock(&dir.join("lock"))?;
        Ok(Gate { o, dir, status: 0, groups, open: false, _lock })
    }

    /// With --stream, the header of step NAME.
    fn header(&mut self, name: &str) {
        if !self.o.stream {
            return;
        }
        if self.groups {
            println!("::group::{name}");
        } else {
            println!("==> {name}");
        }
        self.open = true;
    }

    /// Closes the step's group (before its FAIL line, outside the group).
    fn end(&mut self) {
        if self.open && self.groups {
            println!("::endgroup::");
        }
        self.open = false;
    }

    /// `target/check/NAME.log`.
    fn log(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.log"))
    }

    /// The log's path as written in messages: from the root when inside it.
    fn shown(&self, name: &str) -> String {
        let log = self.log(name);
        log.strip_prefix(root()).unwrap_or(&log).display().to_string()
    }

    /// Runs CMD with its stdout and stderr in `target/check/LOG.log` (and,
    /// with --stream, on our stdout too); whether it succeeded.
    fn run(&mut self, cmd: &mut Command, log: &str) -> Result<bool> {
        let path = self.log(log);
        let mut file = File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
        cmd.stdin(Stdio::null());
        let status = if self.o.stream {
            // One pipe for both, as `>LOG 2>&1` keeps their order.
            let (mut reader, writer) = io::pipe()?;
            cmd.stdout(writer.try_clone()?).stderr(writer);
            let mut child = cmd.spawn().with_context(|| format!("cannot run {cmd:?}"))?;
            // Our copies of the pipe's write end must go for EOF to come.
            drop(std::mem::replace(cmd, Command::new("")));
            let mut buf = [0; 8192];
            let mut out = io::stdout();
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                };
                file.write_all(&buf[..n])?;
                out.write_all(&buf[..n])?;
                out.flush()?;
            }
            child.wait()?
        } else {
            cmd.stdout(file.try_clone()?).stderr(file);
            cmd.status().with_context(|| format!("cannot run {cmd:?}"))?
        };
        Ok(status.success())
    }

    /// A failed step: its main lines (those MAIN keeps, at most N), or all
    /// of it with --verbose (not again with --stream); the whole output is
    /// in the log either way.
    fn failed(&mut self, what: &str, log: &str, main: impl Fn(&str) -> bool, n: usize) {
        self.failed_with(what, log, |text| text.lines().filter(|l| main(l)).take(n).collect());
    }

    /// As [`Gate::failed`], the main lines picked by MAIN from the output.
    fn failed_with(&mut self, what: &str, log: &str, main: impl FnOnce(&str) -> Vec<&str>) {
        self.end();
        self.status = 1;
        println!("FAIL {what} (all of it: {})", self.shown(log));
        let text = fs::read(self.log(log)).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        if self.o.verbose && !self.o.stream {
            print!("{text}");
        } else {
            for line in main(&text) {
                println!("{line}");
            }
        }
    }

    /// Clippy as the step NAME (header included), with EXTRA arguments
    /// before the package selection; `-D warnings`.
    fn clippy(&mut self, tools: &Tools, name: &str, extra: &[&str]) -> Result<()> {
        self.header(name);
        let mut cmd = tools.cargo();
        cmd.arg("clippy").args(extra);
        // Cross-checking: only what is known to build for the target.
        if extra.is_empty() {
            select_packages(&mut cmd);
        } else {
            for p in WINDOWS_CRATES {
                cmd.args(["-p", p]);
            }
        }
        cmd.args(["--all-targets", "--color", "never", "--", "-D", "warnings"]);
        if !self.run(&mut cmd, name)? {
            self.failed(name, name, |l| l.starts_with("error") || l.starts_with("warning") || l.contains("-->"), 40);
        }
        Ok(())
    }

    /// The workspace's tests: how many passed, and a note on how they ran
    /// (empty on cargo-nextest, or with ARGS, which are cargo test's).
    ///
    /// On cargo-nextest when it is installed and no ARGS pick tests: each
    /// test in a process of its own and, as they mostly wait, more of them
    /// at once than there are CPUs (`.config/nextest.toml` holds back the
    /// ones that keep a CPU busy); the doc tests, which nextest does not
    /// run, after them with cargo test. Not on Windows: no quicker there
    /// (4 CPUs: 59 s against 61) and a ConPTY test failed on it ("The
    /// gate" in doc/dev/testing.md).
    fn tests(&mut self, tools: &Tools, args: &[OsString]) -> Result<(u64, &'static str)> {
        self.header("tests");
        let nextest = args.is_empty() && !cfg!(windows) && has_nextest(tools);
        let mut logs = vec!["test"];
        let ok = if nextest {
            logs.push("test-doc");
            self.nextest(tools)? && {
                let mut doc = cargo_test(tools);
                doc.arg("--doc");
                self.run(&mut doc, "test-doc")?
            }
        } else {
            let mut cmd = cargo_test(tools);
            cmd.args(args);
            self.run(&mut cmd, "test")?
        };
        if !ok {
            let log = if nextest && fs::metadata(self.log("test-doc")).is_ok() { "test-doc" } else { "test" };
            self.failed("tests", log, is_test_failure_line, 60);
        }
        self.end();
        let passed = logs
            .iter()
            .map(|l| count_passed(&String::from_utf8_lossy(&fs::read(self.log(l)).unwrap_or_default())))
            .sum();
        let note = if args.is_empty() && !nextest && !cfg!(windows) { ", on cargo test: no cargo-nextest" } else { "" };
        Ok((passed, note))
    }

    /// The tests on cargo-nextest (into the log `test`): whether they passed.
    /// `temzdf-testhelper` is built first and named in TEMZDF_TESTHELPER, so
    /// that the tests' processes do not each build it.
    fn nextest(&mut self, tools: &Tools) -> Result<bool> {
        let _ = fs::remove_file(self.log("test-doc"));
        let mut build = tools.cargo();
        build.args(["build", "-p", "temzdf-testhelper", "--bin", "temzdf-testhelper", "--message-format=json"]);
        let out = build.stdin(Stdio::null()).stderr(Stdio::piped()).output().context("cannot run cargo build")?;
        let Some(helper) = out
            .status
            .success()
            .then(|| bin_executable(&String::from_utf8_lossy(&out.stdout), "temzdf-testhelper"))
            .flatten()
        else {
            let path = self.log("test");
            fs::write(&path, &out.stderr).with_context(|| format!("cannot write {}", path.display()))?;
            return Ok(false);
        };
        let mut cmd = tools.cargo();
        cmd.args(["nextest", "run"]);
        select_packages(&mut cmd);
        cmd.args(["--no-fail-fast", "--color", "never"]);
        // NEXTEST_TEST_THREADS, when set, says how many instead (CI's).
        if std::env::var_os("NEXTEST_TEST_THREADS").is_none() {
            let threads = std::thread::available_parallelism().map_or(1, usize::from).max(NEXTEST_THREADS);
            cmd.args(["--test-threads", &threads.to_string()]);
        }
        cmd.env("TEMZDF_TESTHELPER", helper);
        test_fonts(&mut cmd);
        self.run(&mut cmd, "test")
    }

    /// The scripts' tests (`temzdf test` on `runtime/**/*.test.ts`), with
    /// the temzdf the tests built: what the OK line says of them.
    fn js_tests(&mut self, tools: &Tools, args: &[OsString]) -> Result<String> {
        // The arguments pick Rust tests: the binary may not be built.
        if !args.is_empty() {
            return Ok("js tests skipped (cargo test arguments given)".to_owned());
        }
        let files = js_test_files(Path::new(RUNTIME));
        if files.is_empty() {
            return Ok(format!("js tests skipped (no {RUNTIME}/**/*.test.ts)"));
        }
        self.header("js tests");
        // Built by the tests already (the same features): cargo only says
        // where.
        let mut build = cargo_test(tools);
        build.args(["--no-run", "--message-format=json"]);
        let out = build.stdin(Stdio::null()).stderr(Stdio::piped()).output().context("cannot run cargo test")?;
        let path = self.log("js-build");
        fs::write(&path, &out.stderr).with_context(|| format!("cannot write {}", path.display()))?;
        let Some(temzdf) =
            out.status.success().then(|| temzdf_executable(&String::from_utf8_lossy(&out.stdout))).flatten()
        else {
            self.failed("js tests (building temzdf failed)", "js-build", |l| l.starts_with("error"), 40);
            return Ok(String::new());
        };
        let mut cmd = command(temzdf);
        cmd.arg("test").args(&files);
        if !self.run(&mut cmd, "js-tests")? {
            self.failed_with("js tests", "js-tests", |text| failed_files(text).into_iter().take(80).collect());
        }
        self.end();
        let log = fs::read(self.log("js-tests")).unwrap_or_default();
        Ok(format!("js tests ({} passed)", js_passed(&String::from_utf8_lossy(&log))))
    }

    /// The unit tests under Miri (`scripts/miri.sh`, Unix only); its output
    /// goes on as it comes, and into `target/check/miri.log`.
    fn miri(&mut self) -> Result<()> {
        if !cfg!(unix) {
            println!("SKIP miri (Unix only)");
            return Ok(());
        }
        let path = self.log("miri");
        let mut file = File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
        let mut child =
            command("scripts/miri.sh").stdout(Stdio::piped()).spawn().context("cannot run scripts/miri.sh")?;
        let mut reader = child.stdout.take().expect("piped");
        let mut buf = [0; 8192];
        let mut out = io::stdout();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            file.write_all(&buf[..n])?;
            out.write_all(&buf[..n])?;
            out.flush()?;
        }
        let st = child.wait()?;
        // Each failed test's own log (named on its FAIL line).
        if self.o.verbose {
            let text = fs::read_to_string(&path).unwrap_or_default();
            for log in miri_logs(&text) {
                println!("--- {log}");
                print!("{}", fs::read_to_string(&log).unwrap_or_default());
            }
        }
        // 2: no Miri here (e.g. the CI shell); it said so.
        if !matches!(st.code(), Some(0 | 2)) {
            self.status = 1;
        }
        Ok(())
    }
}

/// The packages cargo works on: the workspace, but only WINDOWS_CRATES and
/// WINDOWS_ONLY_CRATES on Windows (the others do not build or pass there
/// yet).
fn select_packages(cmd: &mut Command) {
    if cfg!(windows) {
        for p in WINDOWS_CRATES.iter().chain(WINDOWS_ONLY_CRATES) {
            cmd.args(["-p", p]);
        }
    } else {
        cmd.arg("--workspace");
    }
}

/// Whether the Rust toolchain has the standard library for WINDOWS_TARGET
/// (the Nix dev shells do; rustup needs `rustup target add`).
fn windows_std_installed() -> bool {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let Ok(sysroot) = output(command(rustc).args(["--print", "sysroot"])) else { return false };
    Path::new(sysroot.trim()).join("lib/rustlib").join(WINDOWS_TARGET).is_dir()
}

/// `cargo test --workspace`, as the tests run: text is drawn with the
/// fonts the dev shell fixes for tests (flake.nix, testFontConfig), not
/// the host's, so that it is drawn as in CI.
fn cargo_test(tools: &Tools) -> Command {
    let mut cmd = tools.cargo();
    cmd.arg("test");
    select_packages(&mut cmd);
    cmd.args(["--color", "never"]);
    test_fonts(&mut cmd);
    cmd
}

/// The fonts the dev shell fixes for tests (see [`cargo_test`]).
fn test_fonts(cmd: &mut Command) {
    if let Some(fc) = std::env::var_os("TEMZDF_TEST_FONTCONFIG").filter(|v| !v.is_empty()) {
        cmd.env("FONTCONFIG_FILE", fc);
    }
}

/// Tests at once on cargo-nextest, at least (or one per CPU, when more):
/// the tests mostly wait, so even a desktop's 4 CPUs take this many (116 s
/// with cargo test's 4 at a time, 56 s with 16 on nextest, 2026-11-29).
/// Not CI's runner, slower: there the tests that wait on time missed their
/// deadlines, and it sets `NEXTEST_TEST_THREADS` (`.github/workflows/ci.yml`).
const NEXTEST_THREADS: usize = 16;

/// Whether `cargo nextest` runs.
fn has_nextest(tools: &Tools) -> bool {
    tools.cargo().args(["nextest", "--version"]).stdin(Stdio::null()).output().is_ok_and(|o| o.status.success())
}

/// The lines of a failed test run worth showing: cargo test's and
/// cargo-nextest's failures, panics, compiler errors.
fn is_test_failure_line(l: &str) -> bool {
    l.starts_with("error")
        || ["-->", "FAILED", "panicked", "left:", "right:", "FAIL [", "TIMEOUT [", "SIGSEGV", "SIGABRT"]
            .iter()
            .any(|p| l.contains(p))
}

/// The `*.test.ts` files under DIR (not in node_modules), sorted.
pub(crate) fn js_test_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for p in sorted_entries(dir) {
        if p.is_dir() {
            if p.file_name() != Some(OsStr::new("node_modules")) {
                files.extend(js_test_files(&p));
            }
        } else if p.to_str().is_some_and(|s| s.ends_with(".test.ts")) {
            files.push(p);
        }
    }
    files
}

/// The temzdf executable in cargo's JSON messages.
fn temzdf_executable(messages: &str) -> Option<PathBuf> {
    bin_executable(messages, "temzdf")
}

/// The executable of the binary NAME in cargo's JSON messages.
pub(crate) fn bin_executable(messages: &str, name: &str) -> Option<PathBuf> {
    messages.lines().find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        let target = v.get("target")?;
        let bin = target.get("kind")?.as_array()?.iter().any(|k| k == "bin");
        // Not the binary's own unit tests (a "bin" too, built as a test).
        let tests = v.get("profile")?.get("test")? == true;
        (v.get("reason")? == "compiler-artifact" && target.get("name")? == name && bin && !tests)
            .then(|| v.get("executable")?.as_str().map(PathBuf::from))
            .flatten()
    })
}

/// The lines of `temzdf test`'s output for the files that failed, and its
/// totals.
fn failed_files(text: &str) -> Vec<&str> {
    /// BLOCK (one file's) goes into LINES when the file failed.
    fn keep<'a>(block: &mut Vec<&'a str>, lines: &mut Vec<&'a str>) {
        if block.iter().any(|l| l.starts_with("not ok ") || l.starts_with("Bail out!")) {
            lines.append(block);
        }
        block.clear();
    }
    let mut lines = Vec::new();
    let mut block = Vec::new();
    for l in text.lines() {
        if l.starts_with("# FILE: ") {
            keep(&mut block, &mut lines);
        }
        block.push(l);
    }
    // The totals come last.
    let totals = block.pop();
    keep(&mut block, &mut lines);
    lines.extend(totals);
    lines
}

/// How many tests passed, from `temzdf test`'s totals (its last line).
fn js_passed(log: &str) -> u64 {
    log.lines().rev().find(|l| l.starts_with("# ") && l.contains(" tests: ")).map_or(0, count_passed)
}

/// The sum of every `N passed` in cargo test's output.
fn count_passed(log: &str) -> u64 {
    let mut sum = 0;
    for (i, _) in log.match_indices(" passed") {
        let digits = log[..i].bytes().rev().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            sum += log[i - digits..i].parse::<u64>().unwrap_or(0);
        }
    }
    sum
}

/// The `target/miri-logs/....log` paths in miri.sh's output.
fn miri_logs(text: &str) -> Vec<String> {
    let mut logs = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("target/miri-logs/") {
        let tail = &rest[i..];
        let end = tail.find([' ', ')', '\n']).unwrap_or(tail.len());
        // The longest prefix ending in `.log`, as `[^ )]+\.log` matches.
        let candidate = &tail[..end];
        if let Some(j) = candidate.rfind(".log")
            && j > "target/miri-logs/".len()
        {
            logs.push(candidate[..j + ".log".len()].to_owned());
        }
        rest = &tail[end.max(1)..];
    }
    logs
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, SeekFrom};

    use super::*;

    #[test]
    fn second_lock_waits_until_the_first_is_dropped() {
        let dir = std::env::temp_dir().join(format!("xtask-lock-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lock");
        let mut first = acquire_lock(&path).unwrap();
        // Read through the handle that holds the lock: Windows does not let
        // another handle read a locked file.
        let mut held = String::new();
        first.seek(SeekFrom::Start(0)).unwrap();
        first.read_to_string(&mut held).unwrap();
        assert_eq!(held, std::process::id().to_string());
        let second = open_lock(&path).unwrap();
        assert!(matches!(second.try_lock(), Err(fs::TryLockError::WouldBlock)));
        drop(first);
        assert!(second.try_lock().is_ok());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn says_whom_it_waits_for() {
        assert_eq!(wait_message(Some(42)), "waiting for another run of the gate (PID 42) to finish");
        assert_eq!(wait_message(None), "waiting for another run of the gate to finish");
    }

    #[test]
    fn counts_every_passed() {
        let log = "test result: ok. 12 passed; 0 failed\nrunning\ntest result: ok. 3 passed; 1 failed\n0 passed\n";
        assert_eq!(count_passed(log), 15);
        assert_eq!(count_passed("no tests passed"), 0);
    }

    #[test]
    fn reads_temzdf_test_output() {
        let out = "\
# FILE: a.test.ts
ok 1 x passed
# FILE: b.test.ts
not ok 1 y
  ---
# FILE: c.test.ts
Bail out! stuck
# 3 files (2 failed), 2 tests: 1 passed, 1 failed
";
        assert_eq!(
            failed_files(out),
            [
                "# FILE: b.test.ts",
                "not ok 1 y",
                "  ---",
                "# FILE: c.test.ts",
                "Bail out! stuck",
                "# 3 files (2 failed), 2 tests: 1 passed, 1 failed"
            ]
        );
        assert_eq!(js_passed(out), 1);
    }

    #[test]
    fn finds_the_temzdf_executable() {
        // The binary's unit tests are a "bin" too, and may come first.
        let messages = r#"{"reason":"compiler-artifact","target":{"name":"temzdf","kind":["lib"]},"profile":{"test":false},"executable":null}
{"reason":"compiler-artifact","target":{"name":"temzdf","kind":["test"]},"profile":{"test":true},"executable":"/t/deps/temzdf-1"}
{"reason":"compiler-artifact","target":{"name":"temzdf","kind":["bin"]},"profile":{"test":true},"executable":"/t/deps/temzdf-2"}
{"reason":"compiler-artifact","target":{"name":"temzdf","kind":["bin"]},"profile":{"test":false},"executable":"/t/temzdf"}
{"reason":"build-finished","success":true}"#;
        assert_eq!(temzdf_executable(messages), Some(PathBuf::from("/t/temzdf")));
    }

    #[test]
    fn finds_miri_logs() {
        let text = "FAIL foo (target/miri-logs/a-b.log)\nFAIL bar target/miri-logs/c.log more\n";
        assert_eq!(miri_logs(text), ["target/miri-logs/a-b.log", "target/miri-logs/c.log"]);
    }

    #[test]
    fn parses_leading_options() {
        let args = ["--fix", "--miri", "--no-miri", "--stream", "-p", "xtask", "--all"].map(OsString::from);
        let o = Options::parse(args.into_iter(), false);
        assert!(o.fix && !o.miri && o.stream && !o.all && !o.verbose);
        assert_eq!(o.test_args, ["-p", "xtask", "--all"]);
        assert!(!Options::parse(std::iter::empty(), false).miri);
        assert!(Options::parse(["--miri"].map(OsString::from).into_iter(), false).miri);
        assert!(!Options::parse(["--miri", "--no-miri"].map(OsString::from).into_iter(), false).miri);
        let o = Options::parse(["--stream", "--fix"].map(OsString::from).into_iter(), true);
        assert!(o.stream && !o.fix);
        assert_eq!(o.test_args, ["--fix"]);
    }
}
