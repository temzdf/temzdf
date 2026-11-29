#!/usr/bin/env bash
# Runs COMMAND in the dev shell that cross-builds for Windows
# (x86_64-pc-windows-gnu with MinGW-w64, `.#windows-cross` in flake.nix),
# from the repository's top directory. From inside another dev shell:
# `env -u IN_NIX_SHELL scripts/windows-cross.sh COMMAND...`, as for
# scripts/miri.sh. scripts/windows-vm.sh test runs `cargo xtask
# windows-tests` here ("Windows in a VM" in doc/dev/testing.md).
#
# Usage: scripts/windows-cross.sh COMMAND [ARGS...]
set -euo pipefail
# shellcheck source=SCRIPTDIR/lib/devshell.sh
source "$(dirname "$(realpath "${BASH_SOURCE[0]}")")/lib/devshell.sh" .#windows-cross "$@"

if (($# == 0)); then
  echo "usage: scripts/windows-cross.sh COMMAND [ARGS...]" >&2
  exit 2
fi
if [[ -z ${CC_x86_64_pc_windows_gnu:-} ]]; then
  echo "windows-cross.sh: not in the windows-cross dev shell (run it with env -u IN_NIX_SHELL)" >&2
  exit 2
fi
exec "$@"
