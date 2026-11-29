//! Repository tasks, run as `cargo xtask TASK` (the alias is in
//! `.cargo/config.toml`). Portable where shell scripts are not: they need
//! only Cargo (and the tools a task runs, never Nix).

mod check;
mod fonts;
mod mutate;
mod windows_tests;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

pub(crate) const USAGE: &str = "\
usage: cargo xtask TASK [ARGS]

tasks:
  check [--fix] [--miri] [--no-miri] [--all] [--verbose] [--stream] [CARGO TEST ARGS...]
      The pre-commit gate: rustfmt check, Biome (the scripts' formatting
      and lints), the generated declarations (node scripts/ts-types.ts),
      the Node scripts' types (tsc -p scripts, tsc -p tests/e2e) and tests
      (node --test on scripts/**/*.test.ts), shellcheck, references to
      documents (node scripts/check-docs.ts), clippy (warnings are errors),
      the workspace's tests and the scripts' (temzdf test on
      crates/temzdf-script/runtime/**/*.test.ts), then, with --miri, the
      unit tests under Miri (scripts/miri.sh; needs `cargo miri`), with terse
      output: a failed step's main lines, its whole output in
      target/check/.
      shellcheck and Miri are Unix only (SKIP elsewhere).
        --fix      apply rustfmt, Biome's safe fixes and temzdf-all.d.ts
                   instead of only checking
        --miri     also run the unit tests under Miri (about a minute and
                   a half); off by default
        --no-miri  accepted and ignored: Miri is off by default now
        --all      run the tests even when only Markdown under doc/
                   changed (then they and Miri are skipped; a clean tree
                   or cargo test arguments run them; the scripts' tests
                   are skipped with cargo test arguments)
        --verbose  print a failed step's whole output
        --stream   print each step's output as it comes, under a
                   `==> STEP` header (GitHub Actions: a log group)
      The tests see only the fonts in TEMZDF_TEST_FONTCONFIG when it is
      set (the dev shell's, as in CI). scripts/check.sh runs this inside
      the Nix dev shell.
  test [--stream] [--verbose] [CARGO TEST ARGS...]
      The workspace's tests and the scripts' alone, as check runs them.
  mutate [-n] FILE OLD NEW -- COMMAND [ARGS...]
      Mutation check: replace OLD with NEW in FILE (exactly one occurrence,
      counted overlapping, else it refuses), run COMMAND from the
      repository root, and always restore FILE (also on Ctrl-C or failure).
      Before the mutation COMMAND runs once to see it pass (-n skips that).
      FILE is relative to the repository root, e.g.
        cargo xtask mutate crates/termpix/src/input.rs \\
          \"(sgr && b[i] == b'-')\" false -- cargo test -p termpix --lib input
      Exit status: 0 caught (COMMAND failed), 1 survived (COMMAND passed:
      the tests do not notice), 2 usage (OLD not found once, COMMAND failing
      before the mutation), 3 the mutated code did not compile, 4 no test
      ran (a filter matching nothing). cargo's output is looked at only for
      \"could not compile\", \"running N tests\" and \"test result\"; any
      other command is judged by its exit status alone.
      scripts/mutate.sh runs this inside the Nix dev shell.
  fixtures [--force]
      Build the test fixtures: tests/fixtures/*.tex into target/fixtures/
      (PDF and SyncTeX) with latexmk, those missing or older than their
      source (all with --force). Tests build them on first use
      (temzdf_pdfcore::pdf::fixture); scripts/build-fixtures.sh runs this
      inside the Nix dev shell.
  windows-tests OUT
      Cross-build the tests of the Windows gate (in the dev shell
      windows-cross: scripts/windows-cross.sh) into target/windows-cross
      and copy them, temzdf.exe and temzdf-testhelper.exe to OUT/bin with
      their list (OUT/tests.txt, OUT/js-tests.txt), for
      scripts/windows-vm.sh test to run in the VM.
  fetch-fonts [--manifest PATH]
      Download the fonts temzdf-gui embeds (crates/temzdf-gui/fonts.toml)
      into target/fonts/, checking their sha256 and what they are (family
      name, color tables); files already there and right are kept. For
      builds without Nix (Nix fetches them itself).
  update-fonts [--check] [--manifest PATH] [REPO=TAG ...]
      Move the fonts to the latest releases of their GitHub repositories
      (or to TAG for REPO), writing the new tags and sha256 into the list.
      A new release's files are checked against the list (family name,
      color tables) first. A repository moves only when all its fonts
      download and pass; a failing one is skipped, the others are still
      updated, and the command then fails, listing the failures.
      --check only shows what would change.
";

fn main() {
    match run() {
        Ok(status) => std::process::exit(status),
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}

/// The exit status.
fn run() -> Result<i32> {
    let mut args = std::env::args_os().skip(1);
    let task = args.next().map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
    match task.as_str() {
        "check" => return check::check(&check::Options::parse(args, false)),
        "test" => return check::test(&check::Options::parse(args, true)),
        "mutate" => return mutate::mutate(args.map(|a| a.to_string_lossy().into_owned())),
        "fixtures" => return fixtures(args.map(|a| a.to_string_lossy().into_owned())),
        "windows-tests" => return windows_tests::run(args.map(|a| a.to_string_lossy().into_owned())),
        _ => {}
    }
    let mut args = args.map(|a| a.to_string_lossy().into_owned());
    let mut manifest = root().join("crates/temzdf-gui/fonts.toml");
    let mut check = false;
    let mut tags = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--manifest" => manifest = PathBuf::from(args.next().context("--manifest needs a path")?),
            "--check" if task == "update-fonts" => check = true,
            _ if task == "update-fonts" && a.contains('=') => {
                let (repo, tag) = a.split_once('=').unwrap();
                tags.push((repo.to_owned(), tag.to_owned()));
            }
            _ => bail!("unexpected argument {a:?}\n\n{USAGE}"),
        }
    }
    let dir = target_dir().join("fonts");
    match task.as_str() {
        "fetch-fonts" => fonts::fetch(&manifest, &dir)?,
        "update-fonts" => fonts::update(&manifest, &dir, &tags, check)?,
        "" | "help" | "-h" | "--help" => print!("{USAGE}"),
        _ => bail!("unknown task {task:?}\n\n{USAGE}"),
    }
    Ok(0)
}

/// `cargo xtask fixtures [--force]`.
fn fixtures(args: impl Iterator<Item = String>) -> Result<i32> {
    let mut force = false;
    for a in args {
        match a.as_str() {
            "--force" => force = true,
            _ => bail!("unexpected argument {a:?}\n\n{USAGE}"),
        }
    }
    for pdf in temzdf_fixtures::build(&root(), force)? {
        let shown = pdf.strip_prefix(root()).unwrap_or(&pdf);
        println!("built {}", shown.display());
    }
    Ok(0)
}

/// The workspace root: this crate's parent directory.
pub(crate) fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask is inside the workspace").to_path_buf()
}

/// Cargo's target directory: `CARGO_TARGET_DIR` (a relative one from the
/// root, as crates/temzdf-gui/build.rs reads it: a build script cannot know
/// where cargo was run), else `target/` in the root.
fn target_dir() -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) => root().join(d),
        None => root().join("target"),
    }
}
