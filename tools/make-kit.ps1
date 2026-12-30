# Collects what the test machine needs into one small folder (a handful of files instead of
# the whole source tree with its 700+ MB build folder):
#   dist\ImageRescue-<commit>\  ImageRescue.exe, cimg.exe, BOOT-TEST.md, WIM-TEST.md, MACRIUM-IMPORT.md, CLONE-BROWSE-TEST.md, NEW-HARDWARE-TEST.md, PARITY-TEST.md, BATCH1-TEST.md, BATCH2-TEST.md, MRIMG-WRITE-TEST.md, UI-TEST.md, SAFETY-BATCH-TEST.md, VERSION.txt, rescue ISOs (if built)
# Copies the release build as is; nothing is rebuilt or changed.
# Usage (from the repo): powershell -ExecutionPolicy Bypass -File tools\make-kit.ps1 [-IsoDir <folder with ImageRescue-*.iso>]
param([string]$IsoDir = "")

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$rel = Join-Path $repo 'target\release'
foreach ($f in 'ImageRescue.exe', 'cimg.exe') {
    if (-not (Test-Path (Join-Path $rel $f))) { throw "$f not found in $rel. Build first: cargo build --release" }
}
$commit = (git -C $repo rev-parse --short HEAD).Trim()
# The same files as in crates\wincore\build.rs, which puts "commit=<id>" into the programs, with a "+"
# when they were built from uncommitted changes.
$changed = @(git -C $repo status --porcelain -- crates Cargo.toml Cargo.lock .cargo)
if ($LASTEXITCODE -ne 0) { throw "git status failed" }
$dirty = if ($changed) { '-modified' } else { '' }
$plus = if ($changed) { '+' } else { '' }
foreach ($f in 'ImageRescue.exe', 'cimg.exe') {
    $t = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes((Join-Path $rel $f)))
    if ($t -cnotmatch "commit=$commit(\+?)") { throw "$f was not built from $commit. Build first: cargo build --release" }
    if ($Matches[1] -ne $plus) {
        $why = if ($plus) { 'before the uncommitted changes that are there now' } else { 'from uncommitted changes that are gone now' }
        throw "$f was built $why. Build first: cargo build --release"
    }
}
$built = (Get-Item (Join-Path $rel 'ImageRescue.exe')).LastWriteTime
$isos = @(if ($IsoDir) { Get-ChildItem $IsoDir -Filter 'ImageRescue-*.iso' })
if ($IsoDir -and -not $isos) { throw "no ImageRescue-*.iso in $IsoDir" }
foreach ($i in $isos) {
    if ($i.LastWriteTime -lt $built) { throw "$($i.Name) is older than ImageRescue.exe, so it holds an older program. Create the rescue ISO again." }
}
$kit = Join-Path $repo "dist\ImageRescue-$commit$dirty"
# Made again: only the files of a kit are replaced. Logs of a test (ImageRescue-logs) and anything else stay.
if (Test-Path $kit) {
    Get-ChildItem $kit -File | Where-Object { $_.Extension -in '.exe', '.md' -or $_.Name -eq 'VERSION.txt' -or $_.Name -like 'ImageRescue-*.iso' } | Remove-Item -Force
}
New-Item -ItemType Directory -Force $kit | Out-Null

Copy-Item (Join-Path $rel 'ImageRescue.exe'), (Join-Path $rel 'cimg.exe') $kit
$docs = 'BOOT-TEST.md', 'WIM-TEST.md', 'MACRIUM-IMPORT.md', 'CLONE-BROWSE-TEST.md', 'NEW-HARDWARE-TEST.md', 'PARITY-TEST.md',
    'BATCH1-TEST.md', 'BATCH2-TEST.md', 'MRIMG-WRITE-TEST.md', 'UI-TEST.md', 'SAFETY-BATCH-TEST.md'
foreach ($d in $docs) { Copy-Item (Join-Path $repo "docs\$d") $kit }
if ($isos) { $isos | Copy-Item -Destination $kit }
$exe = Get-Item (Join-Path $kit 'ImageRescue.exe')
@"
Image Rescue test kit
commit:  $commit$dirty
built:   $($exe.LastWriteTime.ToString('yyyy-MM-dd HH:mm'))
sha256 ImageRescue.exe: $((Get-FileHash $exe.FullName).Hash)

Start: double-click ImageRescue.exe (accept the administrator prompt).
Logs: folder ImageRescue-logs next to ImageRescue.exe, and on the rescue stick. Hand over the whole folder.
Rescue USB: in ImageRescue.exe open "Rescue USB stick" and click "Create or update rescue USB..." (it picks ImageRescue-rescue.iso from this folder; the -2023 one is for PCs that only trust the 2023 CA). Rufus also still works.
Test steps: SAFETY-BATCH-TEST.md part B (new: safer backups, bad sectors), UI-TEST.md (new names: where each button is now; the older sheets use the old names), MRIMG-WRITE-TEST.md ("Back up disk..." to a Macrium Reflect .mrimg, then Reflect verify/browse/restore/boot), BATCH2-TEST.md (new: stick update, WinRE-based stick, shrink for clone, MBR WinRE, Secure Boot check, BitLocker unlock), BATCH1-TEST.md (backup checks, image list, faster restore, resume, network drops, drivers on the stick), NEW-HARDWARE-TEST.md, CLONE-BROWSE-TEST.md (clone, browse, repair boot, rescue USB), MACRIUM-IMPORT.md (A0: restore .mrimg directly), BOOT-TEST.md, WIM-TEST.md
"@ | Set-Content -Encoding utf8 (Join-Path $kit 'VERSION.txt')

$files = Get-ChildItem $kit -File
"kit: $kit"
$files | ForEach-Object { "  {0,-24} {1,8:N1} MB" -f $_.Name, ($_.Length / 1MB) }
