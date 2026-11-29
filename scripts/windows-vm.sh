#!/usr/bin/env bash
# One disposable Windows 11 VM (QEMU/KVM, through vitro) for the Windows port,
# so that the ConPTY experiments and later the Windows e2e runs need no
# Windows machine. A thin wrapper over vitro (https://github.com/lambdalisue/vitro,
# pinned below). See "End-to-end tests in a VM" in doc/survey/windows-port.md
# and "Windows in a VM" in doc/dev/testing.md.
#
# Usage: scripts/windows-vm.sh COMMAND [ARGS...]
#
# The VMs are shared by every worktree of the host, one at a time: a hand-held
# lock (scripts/lib/vm-lease.sh; no expiry, never released by itself) says who
# uses them. Every command that touches the VM (all but tools, status, lock,
# unlock, hold) is refused (status 3) unless this worktree holds the lock:
#   lock --as NAME --why TEXT [--wait]   take it (--wait: until it is free);
#                    NAME and TEXT are shown to whoever finds it taken
#   unlock [--force] release it; --force removes another worktree's, a
#                    leftover one a person has checked
#   hold --as NAME --why TEXT [--wait] -- CMD...   take it, run CMD, release
#                    it (also on INT and TERM); CMD runs in the repository's
#                    top directory (the script changes there), and a lock this
#                    worktree held already stays held
# The commands:
#   tools            build vitro and the OVMF firmware (pinned; nix build) into
#                    the state directory, and write vitro's config; the other
#                    commands do this themselves when it is missing
#   start            start the VM from the golden image (a fresh disposable
#                    overlay) and wait until it answers and has a desktop;
#                    a VM it starts gets Defender exclusions for the builds
#                    and no search indexer (`tune`)
#   stop             shut the VM down and delete its overlay (the same as
#                    destroy: the overlay is the VM)
#   destroy          the same
#   reset            destroy the VM and start a fresh one from the golden image
#   run CMD...       run CMD (PowerShell text; the words are joined with
#                    spaces) in the guest, output as UTF-8, exiting with the
#                    status of the last native program CMD ran
#   cp-in HOST GUEST   copy a file or directory to the guest (a relative GUEST
#                    starts in the account's home)
#   cp-out GUEST HOST  copy one back
#   screenshot [PATH]  the guest's screen as a PNG
#                    (default target/windows-vm/screen-TIME.png)
#   status           the lock's holder, the VM, the golden image, the tools
#   ssh-config       an ssh_config block for the running VM (its host name
#                    first), as vitro prints it; for scripts/e2e.sh -d windows
#   qmp-socket       the path of the VM's second QMP socket, which is
#                    scripts/e2e.sh's (vitro keeps the first)
#   cursor hidden|default  make the mouse pointer on the guest's desktop
#                    transparent, or bring the usual pointers back (until the
#                    next logon; scripts/windows/cursor.ps1), for e2e runs
#                    whose screenshots should not show it
#   build [ISO]      build a new golden image from a Windows 11 ISO (default
#                    $TEMZDF_WINDOWS_ISO; English, x64) with vitro's unattended
#                    install, plus scripts/windows/build-prepare.ps1; the
#                    image lands beside the others in vitro's golden
#                    directory, the older ones are kept
#   provision        start a fresh VM, run scripts/windows/provision.ps1 in
#                    it (Git, Node, Zig, Python, MSYS2's UCRT64 with Rust,
#                    GCC, Clang, the WASI toolchain and libghostty-vt, Biome,
#                    esbuild; no sleep or screen lock; UTC),
#                    restart it and keep it as the next golden image
#                    (vitro promote); the versions go to
#                    target/windows-vm/provision-versions.txt
#   check [--fresh] [REV] [-- ARGS...]  check out REV (default HEAD; only
#                    committed files, through a git bundle) in the guest's
#                    C:\t, npm ci when its lock changed, and run
#                    `cargo xtask check --no-miri ARGS` there in UCRT64's
#                    login shell (as the CI's `shell: msys2`: MSYS2's
#                    usr/bin, with make for mupdf-sys, on PATH). The running
#                    VM and its C:\t/target are reused (started if none is
#                    running); --fresh starts a new VM and builds from
#                    nothing. The output goes to target/windows-vm/check.log,
#                    exits with its status; the VM is left running
#   test             the gate's tests (and the scripts') without building
#                    in the guest: `cargo xtask windows-tests` cross-builds
#                    them here (scripts/windows-cross.sh), the working
#                    tree as it is (`git ls-files -co --exclude-standard`,
#                    uncommitted changes too) goes to the guest's C:\tc
#                    (emptied first), and of the programs only those it
#                    has not got already (by their SHA-256), and
#                    scripts/windows/run-tests.ps1 runs them there as cargo
#                    test would. Quicker than check, above all in a fresh
#                    VM; it does not try MSYS2's native build (check and CI
#                    do). The output goes to target/windows-vm/test.log,
#                    exits 1 when a test failed
#
# Environment: TEMZDF_WINDOWS_VM (the VM's name, default temzdf-windows),
# TEMZDF_WINDOWS_GOLDEN (the golden image, default the newest
# windows-*.qcow2 in vitro's golden directory), TEMZDF_WINDOWS_STATE (the
# state directory, default ${XDG_STATE_HOME:-~/.local/state}/temzdf/windows-vm),
# TEMZDF_WINDOWS_CPUS (default 4; the memory is 8 GiB).
#
# The state directory holds the nix build links (vitro, OVMF) and a config
# for vitro of this script's own, one per VM name and written again on every
# call (so that TEMZDF_WINDOWS_GOLDEN always applies and two VMs of other
# names do not change each other's). They live outside the work tree and
# target/ so that `cargo clean` or moving a worktree cannot break them. vitro
# reads only ~/.config/vitro/config.toml (or $XDG_CONFIG_HOME/vitro/config.toml);
# the script points XDG_CONFIG_HOME into the state directory, so the user's
# own config is neither read nor changed (the SSH key, the golden directory
# and vitro's VM records stay where they are).
#
# Known problems of the pinned vitro, and what to do:
#  - x86-64 q35 cannot use vitro's `firmware` setting (its 64 MiB variable
#    store is refused by QEMU). The generated config gives OVMF as a ROM
#    (`-bios`) through extra_args instead.
#  - The unattended install is fixed to en-US: with a Japanese ISO it stops at
#    the language and keyboard pages (send alt-n over QMP), so prefer an
#    English ISO.
#  - `vitro exec` does not pass a native program's exit code (PowerShell 5.1
#    makes it 1): `run` appends `; exit $LASTEXITCODE`.
#  - `build` (and `promote`) wait 180 s at most for the guest's shutdown,
#    which "updates are in progress" can exceed: the finished image is then
#    thrown away. scripts/windows/build-prepare.ps1 turns automatic updates
#    off before that shutdown; `build` passes --keep-failed, so a failed
#    build's disk stays in vitro's builds directory for a look.
#  - Windows reads QEMU's clock (UTC) as local time: provision.ps1 sets the
#    time zone to UTC. A Japanese guest writes Shift_JIS, so `run` switches
#    the console to UTF-8.
# Requires /dev/kvm, QEMU and OpenSSH on PATH (in the dev shell) and nix.
set -euo pipefail
cd "$(dirname "$(dirname "${BASH_SOURCE[0]}")")"
# shellcheck source=SCRIPTDIR/lib/vm-lease.sh
source scripts/lib/vm-lease.sh

vm=${TEMZDF_WINDOWS_VM:-temzdf-windows}
image=windows
state=${TEMZDF_WINDOWS_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/temzdf/windows-vm}
out=target/windows-vm
# Pinned: vitro 0.6.3-3-ga87071b; OVMF is nixpkgs' (this repository's
# flake.lock decides which).
vitro_rev=a87071b
vitro_flake=github:lambdalisue/vitro/$vitro_rev
ssh_user=dev
ssh_key=${HOME}/.config/vitro/id_ed25519
golden_dir=${XDG_DATA_HOME:-$HOME/.local/share}/vitro/golden
# nix names the link after the output: ovmf-fd.
ovmf=$state/ovmf-fd/FV/OVMF.fd
config=$state/config-$vm
# A second QMP socket for scripts/e2e.sh (input, screenshots), beside the
# one vitro keeps for itself. Short: a Unix socket's path has room for about
# 108 bytes.
qmp=$state/$vm.qmp
configured=
# The ISO for `build` (set there); empty: a config for running the VM.
iso=
virtio_iso=https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/stable-virtio/virtio-win.iso

usage() { sed -n '2,${ /^set -euo/q; p; }' "${BASH_SOURCE[0]}"; exit 2; }
die() { echo "windows-vm.sh: $*" >&2; exit 1; }

golden() {
  local g=${TEMZDF_WINDOWS_GOLDEN:-}
  # shellcheck disable=SC2012
  [[ -n $g ]] || g=$(ls -1t "$golden_dir"/windows-*.qcow2 2>/dev/null | head -n1 || true)
  [[ -n $g && -e $g ]] || die "no golden image (windows-*.qcow2 in $golden_dir; scripts/windows-vm.sh build makes one)"
  echo "$g"
}

tools() {
  mkdir -p "$config/vitro"
  # Never `builtins.getFlake` on the repository: nixpkgs comes from this
  # flake's lock through --inputs-from.
  [[ -e $state/vitro/bin/vitro ]] || nix build "$vitro_flake" -o "$state/vitro"
  [[ -e $ovmf ]] || nix build nixpkgs#OVMF.fd --inputs-from . -o "$state/ovmf"
  [[ -e $ovmf ]] || die "$ovmf is not there after building OVMF"
  [[ -e $ssh_key ]] || die "no SSH key $ssh_key (the golden image carries it; vitro keygen makes one for new images)"
  local g='' build='' qmp_arg=''
  if [[ -n $iso ]]; then
    # Without `golden`, vitro takes the newest image it built.
    build="
[images.$image.build]
kind = \"unattended-install\"
source = \"$iso\"
virtio_iso = \"$virtio_iso\"
disk_size = \"120G\"
build_timeout = \"90m\"
provision = \"$PWD/scripts/windows/build-prepare.ps1\""
  else
    g="golden = \"$(golden)\""
    # Not for a build: its VM would take the socket of a running one.
    qmp_arg=", \"-qmp\", \"unix:$qmp,server=on,wait=off\""
  fi
  cat >"$config/vitro/config.toml" <<TOML
# Written by scripts/windows-vm.sh on every call; do not edit.
[defaults]
ssh_user = "$ssh_user"
ssh_key = "$ssh_key"

[images.$image]
guest = "windows"
$g
cpus = ${TEMZDF_WINDOWS_CPUS:-4}
memory = "8G"
extra_args = ["-bios", "$ovmf", "-vga", "none"$qmp_arg]
$build
TOML
}

vitro() {
  [[ -n $configured ]] || { tools; configured=1; }
  XDG_CONFIG_HOME=$config "$state/vitro/bin/vitro" "$@"
}

running() { vitro ls 2>/dev/null | awk -v n="$vm" '$1 == n && $3 == "running" { f = 1 } END { exit !f }'; }

start() {
  mkdir -p "$out"
  if ! running; then
    # A stopped record of the same name would refuse the new VM.
    vitro destroy "$vm" >/dev/null 2>&1 || true
    vitro run --name "$vm" "$image" >>"$out/run.log" 2>&1 || die "vitro run failed (see $out/run.log)"
    vitro wait --desktop --timeout 180s "$vm"
    tune
  else
    vitro wait --desktop --timeout 180s "$vm"
  fi
}

# Builds in a VM just started: Defender scans what the build writes and
# runs, and the search indexer reads it too. Before these, during a build
# MsMpEng had used about 480 s of CPU and the indexer 140 s, against 40 s
# of cargo and rustc (2026-11-23). Set on each start, not in the golden
# image, which is also used by hand.
tune() {
  vitro exec "$vm" "Add-MpPreference -ExclusionPath C:\\t, C:\\msys64, \"\$env:USERPROFILE\\.cargo\", \$env:TEMP; \
    Add-MpPreference -ExclusionProcess cargo.exe, rustc.exe, clippy-driver.exe, ld.lld.exe, gcc.exe, cc1.exe, clang.exe, as.exe, ar.exe; \
    Stop-Service WSearch -Force -ErrorAction SilentlyContinue; Set-Service WSearch -StartupType Disabled" >/dev/null
}

destroy() { vitro destroy "$vm" 2>/dev/null || true; }

# PowerShell text in the guest: UTF-8 output, the native exit code passed on.
run() {
  (($# > 0)) || usage
  start
  vitro exec "$vm" "chcp 65001 > \$null; [Console]::OutputEncoding=[Text.Encoding]::UTF8; $*; exit \$LASTEXITCODE"
}

cmd=${1:-}
[[ -n $cmd ]] || usage
shift
# Before anything calls vitro or builds the tools.
case $cmd in
  tools | status | lock | unlock | hold | -h | --help | help) ;;
  *) lease_require ;;
esac
case $cmd in
  tools) tools ;;
  lock | unlock | hold) lease_cli "$cmd" "$@" ;;
  start) start ;;
  stop | destroy) destroy ;;
  reset)
    destroy
    start
    ;;
  run) run "$@" ;;
  cp-in)
    (($# == 2)) || usage
    start
    vitro cp "$1" "$vm:$2"
    ;;
  cp-out)
    (($# == 2)) || usage
    start
    vitro cp "$vm:$1" "$2"
    ;;
  screenshot)
    mkdir -p "$out"
    start
    vitro screenshot "$vm" --out "${1:-$out/screen-$(date +%Y%m%d-%H%M%S).png}"
    ;;
  build)
    (($# <= 1)) || usage
    iso=${1:-${TEMZDF_WINDOWS_ISO:-}}
    [[ -n $iso ]] || die "build needs an ISO (an argument or TEMZDF_WINDOWS_ISO)"
    [[ -f $iso ]] || die "no ISO $iso"
    iso=$(realpath "$iso")
    mkdir -p "$out"
    # About 40 minutes. The output goes to the terminal and $out/build.log.
    vitro build --keep-failed "$image" 2>&1 | tee -a "$out/build.log"
    ;;
  provision)
    (($# == 0)) || usage
    mkdir -p "$out"
    # A fresh overlay: what is promoted is the golden image plus the script.
    destroy
    start
    vitro exec --script scripts/windows/provision.ps1 "$vm" 2>&1 | tee "$out/provision.log"
    # Installers can leave a reboot pending, and promote waits
    # 180 s at most for the shutdown: get it over with first.
    vitro restart --desktop --timeout 15m "$vm"
    # PATH as a new logon sees it.
    vitro exec "$vm" "chcp 65001 > \$null; [Console]::OutputEncoding=[Text.Encoding]::UTF8; \
      git --version; node --version; npm --version; zig version; python --version; biome --version; esbuild --version; \
      C:/msys64/usr/bin/pacman.exe -Q mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-rust-wasm mingw-w64-ucrt-x86_64-gcc \
        mingw-w64-ucrt-x86_64-clang mingw-w64-ucrt-x86_64-pkgconf make \
        mingw-w64-ucrt-x86_64-wasi-libc mingw-w64-ucrt-x86_64-wasi-compiler-rt mingw-w64-ucrt-x86_64-lld mingw-w64-ucrt-x86_64-llvm; \
      C:/msys64/ucrt64/bin/pkg-config.exe --modversion libghostty-vt-static; \
      rustc -vV; cargo -vV | Select-Object -First 1; gcc --version | Select-Object -First 1; clang --version | Select-Object -First 1; \
      Get-ChildItem \"\$(rustc --print sysroot)/lib/rustlib\" -Directory | ForEach-Object Name; \
      Get-Command cargo, rustc, gcc, clang, python, git -ErrorAction SilentlyContinue | ForEach-Object Source; \
      if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) { 'no rustup' }; \
      \"LIBCLANG_PATH=\$env:LIBCLANG_PATH\"; \"WASI_SDK=\$env:WASI_SDK\"; \
      Get-TimeZone | Select-Object -ExpandProperty Id; Get-Date -Format o" 2>&1 | tee "$out/provision-versions.txt"
    vitro promote "$vm"
    ;;
  test)
    (($# == 0)) || usage
    mkdir -p "$out"
    # Cross-built in the dev shell windows-cross (this one, if any, left).
    env -u IN_NIX_SHELL scripts/windows-cross.sh cargo xtask windows-tests "$out/tests"
    (cd "$out/tests/bin" && sha256sum -- *) | sort > "$out/tests/bin.sha256"
    git ls-files -z -co --exclude-standard | tar --null -T - -cf "$out/tree.tar"
    start
    # Only the programs the guest does not have already: the first start of
    # a program Defender has not seen takes it 1 to 10 s (its cloud lookup,
    # whatever the size; all of them 98 s, 0.6 s again), and so does that
    # of one written again with the same bytes (2026-11-29). The guest's
    # C:/tc/target/tests/bin.sha256 says what it has.
    run "\$f = 'C:/tc/target/tests/bin.sha256'; if (Test-Path \$f) { Get-Content \$f | \
      Where-Object { Test-Path (Join-Path C:/tc/target/tests/bin (\$_ -split '  ', 2)[1]) } }" |
      tr -d '\r' | sort > "$out/guest-bin.sha256" || : > "$out/guest-bin.sha256"
    mapfile -t send < <(comm -23 "$out/tests/bin.sha256" "$out/guest-bin.sha256" | awk '{ print "tests/bin/" $2 }')
    echo "windows-vm.sh: sending ${#send[@]} of $(wc -l < "$out/tests/bin.sha256") programs"
    # The list last: a copy that fails halfway leaves the guest's old one.
    tar -C "$out" -cf "$out/tests.tar" tests/tests.txt tests/js-tests.txt "${send[@]}" tests/bin.sha256
    vitro cp "$out/tree.tar" "$vm:tree.tar"
    vitro cp "$out/tests.tar" "$vm:tests.tar"
    echo "windows-vm.sh: running the cross-built tests in the guest's C:/tc" | tee "$out/test.log"
    set +e
    run "New-Item -ItemType Directory -Force C:/tc/target/tests/bin > \$null; \
      Get-ChildItem C:/tc -Exclude target | Remove-Item -Recurse -Force; \
      tar -xf \$HOME/tree.tar -C C:/tc; if (\$LASTEXITCODE -ne 0) { exit \$LASTEXITCODE }; \
      tar -xf \$HOME/tests.tar -C C:/tc/target; if (\$LASTEXITCODE -ne 0) { exit \$LASTEXITCODE }; \
      \$keep = Get-Content C:/tc/target/tests/bin.sha256 | ForEach-Object { (\$_ -split '  ', 2)[1] }; \
      Get-ChildItem C:/tc/target/tests/bin | Where-Object { \$keep -notcontains \$_.Name } | Remove-Item -Force; \
      & C:/tc/scripts/windows/run-tests.ps1 -Root C:/tc -Tests C:/tc/target/tests" 2>&1 | tee -a "$out/test.log"
    status=${PIPESTATUS[0]}
    set -e
    passed=$(grep -oE '(test result: [a-zA-Z]+\. |tests: )[0-9]+' "$out/test.log" | awk '{ n += $NF + 0 } END { print n + 0 }' || true)
    grep -E '^(FAILED:|  .*: exit )|\.\.\. FAILED|panicked at|^not ok ' "$out/test.log" | head -40 || true
    echo "windows-vm.sh test: exit $status${passed:+, $passed passed}"
    exit "$status"
    ;;
  check)
    fresh=
    if [[ ${1:-} == --fresh ]]; then fresh=1; shift; fi
    rev=HEAD
    if (($# > 0)) && [[ $1 != -- ]]; then rev=$1; shift; fi
    [[ ${1:-} != -- ]] || shift
    sha=$(git rev-parse --verify "$rev^{commit}")
    mkdir -p "$out"
    # A bundle, checked out over the last check's tree: only the files
    # that changed get new times, so cargo rebuilds only what they touch
    # (an archive unpacked anew would rebuild every crate of ours).
    # (A bundle takes refs, not commits: one for the moment.)
    rm -f "$out/check.bundle"
    git update-ref refs/windows-vm/check "$sha"
    git bundle create -q "$out/check.bundle" refs/windows-vm/check
    git update-ref -d refs/windows-vm/check
    [[ -z $fresh ]] || destroy
    start
    vitro cp "$out/check.bundle" "$vm:check.bundle"
    echo "windows-vm.sh: checking $sha in the guest's C:/t" | tee "$out/check.log"
    lock=crates/temzdf-script/runtime/package-lock.json
    set +e
    # npm ci only when the lock changed: it remakes node_modules, which
    # makes temzdf-script's build script build the script guest again.
    # The files as committed (LF), whatever Git for Windows' autocrlf says.
    run "if (-not (Test-Path C:/t/.git)) { git init -q C:/t }; Set-Location C:/t; git config core.autocrlf false; \
      \$old = git rev-parse -q --verify HEAD 2>\$null; \
      git fetch -q \$HOME/check.bundle refs/windows-vm/check; if (\$LASTEXITCODE -ne 0) { exit \$LASTEXITCODE }; \
      git checkout -q -f --detach $sha; if (\$LASTEXITCODE -ne 0) { exit \$LASTEXITCODE }; \
      git clean -q -fd; \
      if (-not (Test-Path crates/temzdf-script/runtime/node_modules) -or -not \$old -or (git diff --name-only \$old $sha -- $lock)) { \
        npm ci --prefix crates/temzdf-script/runtime --no-audit --no-fund; \
        if (\$LASTEXITCODE -ne 0) { exit \$LASTEXITCODE } }; \
      \$env:MSYSTEM='UCRT64'; \$env:MSYS2_PATH_TYPE='inherit'; \$env:CHERE_INVOKING='1'; \
      C:/msys64/usr/bin/bash.exe -lc 'cargo xtask check --stream --no-miri $*'" 2>&1 | tee -a "$out/check.log"
    status=${PIPESTATUS[0]}
    set -e
    # The gate's own logs (target/check/ in the guest).
    vitro cp "$vm:C:/t/target/check" "$out/check" >/dev/null 2>&1 || true
    exit "$status"
    ;;
  ssh-config)
    (($# == 0)) || usage
    running || die "the VM $vm is not running (start)"
    vitro ssh-config "$vm"
    ;;
  qmp-socket)
    (($# == 0)) || usage
    echo "$qmp"
    ;;
  cursor)
    (($# == 1)) && [[ $1 == hidden || $1 == default ]] || usage
    start
    vitro cp scripts/windows/cursor.ps1 "$vm:cursor.ps1"
    # On the desktop (the pointers are its), without a console window.
    run "\$d = Join-Path \$HOME cursor.done; Remove-Item \$d -ErrorAction SilentlyContinue; \
      schtasks /create /tn temzdf-cursor /tr \"conhost.exe --headless powershell.exe -NoProfile -ExecutionPolicy Bypass \
        -File \$(Join-Path \$HOME cursor.ps1) $1 \$d\" /sc once /st 00:00 /it /f > \$null 2>&1; \
      schtasks /run /tn temzdf-cursor > \$null; \
      for (\$i = 0; \$i -lt 100 -and -not (Test-Path \$d); \$i++) { Start-Sleep -Milliseconds 100 }; \
      schtasks /delete /tn temzdf-cursor /f > \$null; \
      if (-not (Test-Path \$d)) { Write-Error 'cursor.ps1 did not finish'; cmd /c exit 1 }"
    ;;
  status)
    lease_status
    echo "state directory: $state"
    echo "vitro: $([[ -e $state/vitro/bin/vitro ]] && echo "$vitro_rev built" || echo "not built (tools)")"
    echo "ovmf: $([[ -e $ovmf ]] && echo built || echo "not built (tools)")"
    echo "golden: $(golden 2>&1 || true)"
    if [[ -e $state/vitro/bin/vitro ]]; then
      echo "vm $vm: $(running && echo running || echo "not running")"
      vitro ls
    fi
    ;;
  *) usage ;;
esac
