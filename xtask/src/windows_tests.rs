//! `cargo xtask windows-tests OUT`: the Windows gate's tests, cross-built
//! here (in the dev shell `.#windows-cross`: scripts/windows-cross.sh) for
//! scripts/windows-vm.sh test to run in the VM, which then builds nothing.
//! The tests of the crates the gate on Windows runs (`WINDOWS_CRATES` and
//! `WINDOWS_ONLY_CRATES`), into `target/windows-cross` (so that the gate's
//! builds and these do not undo each other), copied to OUT:
//!
//! - `OUT/bin/`: the test programs, `temzdf.exe` and `temzdf-testhelper.exe`;
//! - `OUT/tests.txt`: a line per test program, its package's directory
//!   (relative to the repository's root, where cargo test would run it)
//!   and the program's name, separated by a tab;
//! - `OUT/js-tests.txt`: the scripts' tests (`temzdf test` on them), a
//!   path relative to the root a line.
//!
//! The programs find what cargo would have told them at build time through
//! variables the runner sets (`scripts/windows/run-tests.ps1`):
//! `TEMZDF_TEST_ROOT`, `TEMZDF_TEST_BIN`, `TEMZDF_TESTHELPER`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};

use crate::check::{
    RUNTIME, WINDOWS_CRATES, WINDOWS_ONLY_CRATES, WINDOWS_TARGET, bin_executable, command, js_test_files,
};

/// Builds and copies; the exit status.
pub fn run(mut args: impl Iterator<Item = String>) -> Result<i32> {
    let (Some(out), None) = (args.next(), args.next()) else {
        bail!("usage: cargo xtask windows-tests OUT");
    };
    if std::env::var_os(format!("CC_{}", WINDOWS_TARGET.replace('-', "_"))).is_none() {
        bail!(
            "no cross-compiler for {WINDOWS_TARGET}: run this in the dev shell windows-cross \
             (env -u IN_NIX_SHELL scripts/windows-cross.sh cargo xtask windows-tests OUT)"
        );
    }
    let root = crate::root();
    std::env::set_current_dir(&root).context("cannot enter the workspace root")?;
    let out = root.join(out);
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let cargo_json = |args: &[&str]| -> Result<String> {
        let mut cmd = command(&cargo);
        cmd.args(args).args(["--target", WINDOWS_TARGET, "--message-format=json"]);
        // Apart from the gate's builds (target/): the variables of this
        // shell would make each rebuild the other's.
        cmd.env("CARGO_TARGET_DIR", root.join("target/windows-cross"));
        // Line tables only, as CI builds: less to strip below.
        cmd.env("CARGO_PROFILE_DEV_DEBUG", "line-tables-only");
        let o = cmd
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("cannot run {cmd:?}"))?;
        if !o.status.success() {
            bail!("{cmd:?} failed");
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };

    let mut test_args = vec!["test", "--no-run"];
    for p in WINDOWS_CRATES.iter().chain(WINDOWS_ONLY_CRATES) {
        test_args.extend(["-p", p]);
    }
    let tests = test_programs(&cargo_json(&test_args)?, &root);
    let bins = cargo_json(&[
        "build",
        "-p",
        "temzdf",
        "--bin",
        "temzdf",
        "-p",
        "temzdf-testhelper",
        "--bin",
        "temzdf-testhelper",
    ])?;
    let temzdf = bin_executable(&bins, "temzdf").context("cargo built no temzdf")?;
    let helper = bin_executable(&bins, "temzdf-testhelper").context("cargo built no temzdf-testhelper")?;

    // Copied without their debug information (MinGW's strip): the VM gets
    // them on every run, and with it they were 6.7 GB (2.9 GB with line
    // tables only). A panic still says where (its location is not debug
    // information); a backtrace has no lines.
    let cc = std::env::var(format!("CC_{}", WINDOWS_TARGET.replace('-', "_")))?;
    let strip = format!("{}strip", cc.strip_suffix("cc").context("the cross-compiler's name does not end in cc")?);
    let copy = |from: &Path, to: &Path| -> Result<()> {
        let mut cmd = command(&strip);
        cmd.arg("--strip-debug").arg("-o").arg(to).arg(from);
        let st = cmd.status().with_context(|| format!("cannot run {cmd:?}"))?;
        if !st.success() {
            bail!("{cmd:?} failed");
        }
        Ok(())
    };
    let _ = fs::remove_dir_all(&out);
    let bin = out.join("bin");
    fs::create_dir_all(&bin).with_context(|| format!("cannot create {}", bin.display()))?;
    let mut list = String::new();
    for (dir, exe) in &tests {
        let name = file_name(exe)?;
        copy(exe, &bin.join(&name))?;
        list.push_str(&format!("{dir}\t{name}\n"));
    }
    copy(&temzdf, &bin.join("temzdf.exe"))?;
    copy(&helper, &bin.join("temzdf-testhelper.exe"))?;
    fs::write(out.join("tests.txt"), list)?;
    let js: String = js_test_files(Path::new(RUNTIME))
        .iter()
        .map(|p| format!("{}\n", p.to_string_lossy().replace('\\', "/")))
        .collect();
    fs::write(out.join("js-tests.txt"), js)?;
    println!("windows-tests: {} test programs in {}", tests.len(), out.display());
    Ok(0)
}

/// The test programs in cargo's JSON messages, with their package's
/// directory relative to ROOT (with `/`), in cargo's order.
fn test_programs(messages: &str, root: &Path) -> Vec<(String, PathBuf)> {
    messages
        .lines()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            if v.get("reason")? != "compiler-artifact" || v.get("profile")?.get("test")? != true {
                return None;
            }
            let exe = PathBuf::from(v.get("executable")?.as_str()?);
            let manifest = Path::new(v.get("manifest_path")?.as_str()?);
            let dir = manifest.parent()?.strip_prefix(root).ok()?;
            Some((dir.to_string_lossy().replace('\\', "/"), exe))
        })
        .collect()
}

fn file_name(p: &Path) -> Result<String> {
    Ok(p.file_name().with_context(|| format!("no file name: {}", p.display()))?.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_test_programs_and_their_packages() {
        let messages = r#"{"reason":"compiler-artifact","target":{"name":"a","kind":["lib"]},"profile":{"test":true},"manifest_path":"/r/crates/a/Cargo.toml","executable":"/t/a-1.exe"}
{"reason":"compiler-artifact","target":{"name":"a","kind":["lib"]},"profile":{"test":false},"manifest_path":"/r/crates/a/Cargo.toml","executable":null}
{"reason":"compiler-artifact","target":{"name":"t","kind":["bin"]},"profile":{"test":false},"manifest_path":"/r/crates/t/Cargo.toml","executable":"/t/t.exe"}
{"reason":"build-finished","success":true}"#;
        assert_eq!(
            test_programs(messages, Path::new("/r")),
            vec![("crates/a".to_owned(), PathBuf::from("/t/a-1.exe"))]
        );
    }
}
