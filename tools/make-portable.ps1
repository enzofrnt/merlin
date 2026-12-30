<#
.SYNOPSIS
    Assembles a clean, self-contained MERLIN portable folder from a source build,
    matching the exact layout and first-run auto-configuration experience of the
    official portable ZIP.

.EXAMPLE
    .\tools\make-portable.ps1
    .\tools\make-portable.ps1 -OutDir ..\dist\MERLIN-source-portable -SkipBuild
#>
param(
    [string]$OutDir = "",
    [string]$RuntimeBinDir = "",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$RepoDir = Split-Path -Parent $PSScriptRoot
$WorkspaceRoot = Split-Path -Parent $RepoDir
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $WorkspaceRoot "dist\MERLIN-source-portable"
}
if ([string]::IsNullOrWhiteSpace($RuntimeBinDir)) {
    $candidate = Join-Path $WorkspaceRoot "installed\runner\bin"
    if (Test-Path $candidate) { $RuntimeBinDir = $candidate }
}

$flags = "--edition","2024","-C","opt-level=3","-C","target-cpu=x86-64-v3","-C","strip=symbols","-C","link-arg=/DEBUG:NONE","-D","warnings"
Push-Location $RepoDir
try {
    $ver = (git describe --tags --always --dirty).Trim()
    if (-not $SkipBuild) {
        cargo build --offline --locked --release -p merlin
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        $toolsOut = Join-Path $RepoDir "target\tools"
        New-Item -ItemType Directory -Path $toolsOut -Force | Out-Null
        $rcExe = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin\*\x64\rc.exe" -ErrorAction SilentlyContinue |
            Sort-Object FullName | Select-Object -Last 1 -ExpandProperty FullName
        if (-not $rcExe) { $rcExe = "rc.exe" }
        $resOut = Join-Path $toolsOut "merlin.res"
        & $rcExe /nologo /fo $resOut (Join-Path $RepoDir "assets\merlin.rc")
        if ($LASTEXITCODE -ne 0) { throw "rc.exe failed for assets\merlin.rc" }
        $toolFlags = $flags + @("-C", "link-arg=$resOut")
        foreach ($pair in @(
            @("launcher\main.rs", "launch.exe"),
            @("gamesetup\main.rs", "GameSetup.exe"),
            @("uninstaller\main.rs", "uninstall.exe")
        )) {
            & rustc @toolFlags $pair[0] -o (Join-Path $toolsOut $pair[1])
            if ($LASTEXITCODE -ne 0) { throw "rustc failed for $($pair[0])" }
        }
    }

    if (Test-Path $OutDir) { Remove-Item $OutDir -Recurse -Force }
    $runner = Join-Path $OutDir "runner"
    $bin = Join-Path $runner "bin"
    New-Item -ItemType Directory -Path $bin -Force | Out-Null

    $toolsOut = Join-Path $RepoDir "target\tools"
    $installedFallback = Join-Path $WorkspaceRoot "installed"
    foreach ($exe in @("launch.exe", "GameSetup.exe", "uninstall.exe")) {
        $src = Join-Path $toolsOut $exe
        if (-not (Test-Path $src)) { $src = Join-Path $installedFallback $exe }
        if (Test-Path $src) { Copy-Item $src (Join-Path $OutDir $exe) -Force }
    }
    foreach ($doc in @("README.md", "CHANGELOG.md", "CREDITS.md", "LICENSE")) {
        Copy-Item (Join-Path $RepoDir $doc) (Join-Path $OutDir $doc) -Force
    }

    # Optional external runtime DLLs (D3D12 Agility SDK, FSR, XeSS, SDL3, VC runtime)
    if ($RuntimeBinDir -and (Test-Path $RuntimeBinDir)) {
        Copy-Item (Join-Path $RuntimeBinDir "*") $bin -Recurse -Force
        $legacyPm = Join-Path $bin "presentmon"
        if (Test-Path $legacyPm) { Remove-Item $legacyPm -Recurse -Force }
    }
    Copy-Item (Join-Path $RepoDir "target\release\merlin.exe") (Join-Path $bin "merlin.exe") -Force
    $srDst = Join-Path $bin "shader-replace"
    New-Item -ItemType Directory -Path $srDst -Force | Out-Null
    Copy-Item (Join-Path $RepoDir "target\shader-replace\*") $srDst -Force

    # Config templates (configured is intentionally unset so first launch auto-detects hardware)
    Copy-Item (Join-Path $RepoDir "presets\options.ini") (Join-Path $runner "options.ini") -Force
    Copy-Item (Join-Path $RepoDir "presets\controls.ini") (Join-Path $runner "controls.ini") -Force
    Copy-Item (Join-Path $RepoDir "presets\bindings.ini") (Join-Path $runner "bindings.ini") -Force

    $presetsDst = Join-Path $OutDir "presets"
    Copy-Item (Join-Path $RepoDir "presets") $presetsDst -Recurse -Force

    # Optional external VIrage headless bundle if present in installed\runner\virage
    $installedVirage = Join-Path $installedFallback "runner\virage"
    if (Test-Path $installedVirage) {
        Copy-Item $installedVirage (Join-Path $runner "virage") -Recurse -Force
    }

    $today = (Get-Date).ToString("yyyy-MM-dd")
    @(
        "project: MERLIN"
        "release: $ver"
        "build: MERLIN-$ver (source-portable)"
        "date: $today"
        "license: GPL-3.0-or-later"
    ) | Set-Content -Path (Join-Path $runner "BUILD.txt") -Encoding ascii

    Write-Host "Assembled portable source build: $OutDir ($ver)"
    Write-Host "First launch of launch.exe auto-configures safe RAM/VRAM/Resolution presets."
} finally {
    Pop-Location
}
