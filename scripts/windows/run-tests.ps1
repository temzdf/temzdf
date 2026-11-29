# Runs the Windows gate's tests cross-built on Linux (`cargo xtask
# windows-tests`) as cargo test would: each test program in its package's
# directory, one after another (its tests at once on threads, as libtest
# does), then `temzdf test` on the scripts' tests. scripts/windows-vm.sh
# test unpacks the repository's tree to ROOT and the programs to TESTS
# (bin\, tests.txt, js-tests.txt) and runs this; it exits 1 when anything
# failed.
#
# The programs were built elsewhere: they find the repository, temzdf and
# the test helper through TEMZDF_TEST_ROOT, TEMZDF_TEST_BIN and
# TEMZDF_TESTHELPER, which cargo's build would have told them.
param([Parameter(Mandatory)] [string]$Root, [Parameter(Mandatory)] [string]$Tests)

$bin = Join-Path $Tests 'bin'
$env:TEMZDF_TEST_ROOT = $Root
$env:TEMZDF_TEST_BIN = Join-Path $bin 'temzdf.exe'
$env:TEMZDF_TESTHELPER = Join-Path $bin 'temzdf-testhelper.exe'
# A program's stderr comes back as error records: never stop on them.
$ErrorActionPreference = 'Continue'

$failed = @()
foreach ($line in Get-Content (Join-Path $Tests 'tests.txt')) {
  $dir, $exe = $line -split "`t"
  $pkg = Join-Path $Root $dir
  "     Running $dir ($exe)"
  $env:CARGO_MANIFEST_DIR = $pkg
  Push-Location $pkg
  & (Join-Path $bin $exe) 2>&1 | ForEach-Object { "$_" }
  if ($LASTEXITCODE -ne 0) { $failed += "$dir ($exe): exit $LASTEXITCODE" }
  Pop-Location
}

"     Running the scripts' tests (temzdf test)"
Push-Location $Root
$files = @(Get-Content (Join-Path $Tests 'js-tests.txt'))
& $env:TEMZDF_TEST_BIN test @files 2>&1 | ForEach-Object { "$_" }
if ($LASTEXITCODE -ne 0) { $failed += "temzdf test: exit $LASTEXITCODE" }
Pop-Location

if ($failed.Count -gt 0) {
  'FAILED:'
  $failed | ForEach-Object { "  $_" }
  exit 1
}
exit 0
