<#
.SYNOPSIS
  Remove Locust scratch and test leftovers and keep the shared cargo target small.

.DESCRIPTION
  Scratch roots are named locust-<cycle>-<role> (for example locust-c113-unity-audit).
  A folder is removed when it is older than -MinAgeHours and has no ".keep" file inside.
  Also removes aged entries in <Repo>\.test-tmp (except .gitignore) and legacy
  %TEMP%\locust_* test folders ending in a UUID or numeric suffix, never locust_bak.
  The shared cargo target (see -SharedTarget) is deleted when it exceeds -TargetCapGB.
  The checkout's target is deleted when it exceeds -RepoTargetCapGB (default 30 GB).
  Direct target-* folders with CACHEDIR.TAG are removed after -MinAgeHours; links
  are skipped. All cargo target cleanup is skipped while cargo or rustc is running.
  Aged game locks in %LOCALAPPDATA%\locust-patch-locks-v1 are removed too: each test
  run leaves thousands. They are empty, Windows refuses to delete one that is in use,
  and Locust creates it again when the game is next patched.
  Dry run by default; pass -Apply to delete. Ends with `git worktree prune --dry-run --verbose`
  in preview mode, or `git worktree prune` with -Apply.

.EXAMPLE
  powershell -NoProfile -File tools/cleanup-scratch.ps1            # report only
  powershell -NoProfile -File tools/cleanup-scratch.ps1 -Apply     # delete
  powershell -NoProfile -File tools/cleanup-scratch.ps1 -Apply -MinAgeHours 0 -Prefix locust-c113-
#>
param(
  [switch]$Apply,
  [double]$MinAgeHours = 2,
  [string]$Prefix = 'locust-',
  [string]$SharedTarget = (Join-Path $env:LOCALAPPDATA 'locust-shared-target'),
  [double]$TargetCapGB = 15,
  [double]$RepoTargetCapGB = 30,
  [string]$Repo = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = 'Continue'

function Get-DirGB([string]$Path) {
  $sum = (Get-ChildItem -LiteralPath $Path -Recurse -Force -File -ErrorAction SilentlyContinue |
    Measure-Object Length -Sum).Sum
  if ($null -eq $sum) { return 0 }
  return [math]::Round($sum / 1GB, 2)
}

function Remove-TestEntry($Entry, [string]$Root, [switch]$CargoTarget) {
  # Only direct children of the named root are eligible for recursive removal.
  $rootPath = [IO.Path]::GetFullPath($Root).TrimEnd('\', '/')
  $entryPath = [IO.Path]::GetFullPath($Entry.FullName)
  if ((Split-Path -Parent $entryPath) -ne $rootPath) { throw "Outside cleanup root: $entryPath" }
  if ($Entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { "skip (link): $entryPath"; return }
  if ($Entry.LastWriteTime -gt $cutoff) { "skip (recent): $entryPath"; return }
  $gb = Get-DirGB $entryPath
  if ($Apply) {
    if ($CargoTarget -and (Get-Process -Name cargo, rustc -ErrorAction SilentlyContinue)) {
      'skip targets (cargo running)'; return
    }
    Remove-Item -LiteralPath $entryPath -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $entryPath) { "LEFT (in use?): $entryPath $gb GB" }
    else { "removed: $entryPath $gb GB"; $script:freed += $gb }
  } else {
    "would remove: $entryPath $gb GB"; $script:freed += $gb
  }
}

$cutoff = (Get-Date).AddHours(-$MinAgeHours)
$freed = 0.0
$legacySuffix = '^locust_(?:.*_)?(?:[0-9]+|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$'

Get-ChildItem -LiteralPath $env:TEMP -Directory -Filter "$Prefix*" -ErrorAction SilentlyContinue | ForEach-Object {
  $dir = $_
  if ($dir.Name -eq 'locust_bak') { "keep (legacy backup root): $($dir.Name)"; return }
  if ($dir.Name -like 'locust_*' -and $dir.Name -notmatch $legacySuffix) { "keep (no test suffix): $($dir.Name)"; return }
  if (Test-Path -LiteralPath (Join-Path $dir.FullName '.keep')) { "keep (marker): $($dir.Name)"; return }
  if ($dir.LastWriteTime -gt $cutoff) { "skip (recent): $($dir.Name)"; return }
  $gb = Get-DirGB $dir.FullName
  if ($Apply) {
    Remove-Item -LiteralPath $dir.FullName -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $dir.FullName) { "LEFT (in use?): $($dir.Name) $gb GB" }
    else { "removed: $($dir.Name) $gb GB"; $freed += $gb }
  } else {
    "would remove: $($dir.Name) $gb GB"; $freed += $gb
  }
}

$testTemp = Join-Path $Repo '.test-tmp'
Get-ChildItem -LiteralPath $testTemp -Force -ErrorAction SilentlyContinue |
  Where-Object { $_.Name -ne '.gitignore' } |
  ForEach-Object { Remove-TestEntry $_ $testTemp }

Get-ChildItem -LiteralPath $env:TEMP -Directory -Filter 'locust_*' -ErrorAction SilentlyContinue |
  Where-Object { $_.Name -ne 'locust_bak' -and $_.Name -match $legacySuffix -and $_.Name -notlike "$Prefix*" } |
  ForEach-Object { Remove-TestEntry $_ $env:TEMP }

$locks = Join-Path $env:LOCALAPPDATA 'locust-patch-locks-v1'
$lockFolder = Get-Item -LiteralPath $locks -Force -ErrorAction SilentlyContinue
if ($lockFolder -and -not ($lockFolder.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
  'checking game locks (a first run may take minutes)'
  $aged = 0; $kept = 0
  foreach ($lock in ([IO.DirectoryInfo]$locks).EnumerateFiles('*.lock')) {
    if ($lock.Name -notmatch '^[0-9a-f]{64}\.lock$' -or $lock.Length -ne 0 -or $lock.LastWriteTime -gt $cutoff) { $kept++; continue }
    if ($Apply) {
      try { $lock.Delete() } catch { $kept++; continue }
    }
    $aged++
  }
  "game locks: $(if ($Apply) { 'removed' } else { 'would remove' }) $aged, kept $kept"
}

if (Get-Process -Name cargo, rustc -ErrorAction SilentlyContinue) {
  'skip targets (cargo running)'
} else {
  if (Test-Path -LiteralPath $SharedTarget) {
    $tgb = Get-DirGB $SharedTarget
    if ($tgb -gt $TargetCapGB) {
      if ($Apply) {
        if (Get-Process -Name cargo, rustc -ErrorAction SilentlyContinue) {
          'skip targets (cargo running)'
        } else {
          $targetPath = [IO.Path]::GetFullPath($SharedTarget)
          Remove-Item -LiteralPath $targetPath -Recurse -Force -ErrorAction SilentlyContinue
          "shared target over cap ($tgb GB > $TargetCapGB GB): removed"; $freed += $tgb
        }
      } else { "shared target over cap ($tgb GB > $TargetCapGB GB): would remove" }
    } else { "shared target ok: $tgb GB (cap $TargetCapGB GB)" }
  }

  $repoPath = [IO.Path]::GetFullPath($Repo).TrimEnd('\', '/')
  $repoTarget = [IO.Path]::GetFullPath((Join-Path $repoPath 'target'))
  if ((Split-Path -Parent $repoTarget) -ne $repoPath) { throw "Outside cleanup root: $repoTarget" }
  if (Test-Path -LiteralPath $repoTarget) {
    $tgb = Get-DirGB $repoTarget
    if ($tgb -gt $RepoTargetCapGB) {
      if ($Apply) {
        if (Get-Process -Name cargo, rustc -ErrorAction SilentlyContinue) {
          'skip targets (cargo running)'
        } else {
          Remove-Item -LiteralPath $repoTarget -Recurse -Force -ErrorAction SilentlyContinue
          if (Test-Path -LiteralPath $repoTarget) { "LEFT (in use?): $repoTarget $tgb GB" }
          else { "repo target over cap ($tgb GB > $RepoTargetCapGB GB): removed"; $freed += $tgb }
        }
      } else { "repo target over cap ($tgb GB > $RepoTargetCapGB GB): would remove"; $freed += $tgb }
    } else { "repo target ok: $tgb GB (cap $RepoTargetCapGB GB)" }
  }

  Get-ChildItem -LiteralPath $repoPath -Directory -Force -Filter 'target-*' -ErrorAction SilentlyContinue |
    Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'CACHEDIR.TAG') -PathType Leaf } |
    ForEach-Object { Remove-TestEntry $_ $repoPath -CargoTarget }
}

if (Test-Path -LiteralPath (Join-Path $Repo '.git')) {
  if ($Apply) {
    git -C $Repo worktree prune
  } else {
    'preview: git worktree prune --dry-run --verbose'
    git -C $Repo worktree prune --dry-run --verbose
  }
}
"freed GB: $([math]::Round($freed, 2)) | free on C: $([math]::Round((Get-PSDrive C).Free / 1GB, 1)) GB"
