# One-command release build with the stale-ffmpeg-sys guard.
#
# Usage:
#   powershell scripts/build-app.ps1            # build release + deploy to build-local
#   powershell scripts/build-app.ps1 -Test      # also run unit tests (debug)
#   powershell scripts/build-app.ps1 -NoDeploy  # build only
#
# Why the guard: cargo caches the ffmpeg-sys rlib across profiles and does NOT
# notice when the prebuilt FFmpeg .a files change (FFMPEG_DIR contents). The
# app then silently links the OLD FFmpeg while fresh test binaries link the
# new one - exactly the "fix works in tests but not in the app" trap that cost
# hours of debugging. We stamp a hash of the .a files and nuke the cached
# ffmpeg-sys artifacts whenever they change.
param(
    [switch]$Test,
    [switch]$NoDeploy
)
$ErrorActionPreference = "Stop"

$Root = Split-Path $PSScriptRoot -Parent
$FfmpegLib = Join-Path $Root "ffmpeg-7.1.2\ffmpeg-windows-x64\lib"
$StampFile = Join-Path $Root "target\ffmpeg-lib-hash.txt"

if (-not (Test-Path $FfmpegLib)) {
    throw "FFmpeg libs not found at $FfmpegLib. Run scripts/build-ffmpeg.ps1 first."
}

# --- stale ffmpeg-sys guard -----------------------------------------------
$libs = Get-ChildItem $FfmpegLib -Filter *.a | Sort-Object Name
$hash = ($libs | Get-FileHash -Algorithm SHA256 | ForEach-Object { $_.Hash }) -join "`n"
$changed = $true
if (Test-Path $StampFile) {
    $changed = ((Get-Content $StampFile -Raw) -ne $hash + "`n")
}
if ($changed) {
    Write-Host "[build-app] FFmpeg libs changed - purging cached ffmpeg-sys artifacts"
    foreach ($profile in "debug", "release") {
        Remove-Item -Recurse -Force -ErrorAction SilentlyContinue `
            "$Root\target\$profile\.fingerprint\ffmpeg-sys-next-*",
            "$Root\target\$profile\deps\libffmpeg_sys_next*",
            "$Root\target\$profile\build\ffmpeg-sys-next-*"
    }
    New-Item -ItemType Directory -Force "$Root\target" | Out-Null
    Set-Content -Path $StampFile -Value ($hash + "`n") -NoNewline
} else {
    Write-Host "[build-app] FFmpeg libs unchanged - incremental build"
}

# --- environment -----------------------------------------------------------
$env:FFMPEG_DIR = Join-Path $Root "ffmpeg-7.1.2\ffmpeg-windows-x64"
$env:PKG_CONFIG_PATH = Join-Path $env:FFMPEG_DIR "lib\pkgconfig"

# --- build -----------------------------------------------------------------
if ($Test) {
    Write-Host "[build-app] running unit tests (debug)..."
    & cargo test --lib --manifest-path (Join-Path $Root "Cargo.toml")
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }
}

$sw = [System.Diagnostics.Stopwatch]::StartNew()
& cargo build --release --manifest-path (Join-Path $Root "Cargo.toml")
if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
$sw.Stop()
Write-Host ("[build-app] release build: " + [int][Math]::Floor($sw.Elapsed.TotalMinutes) + " min " + $sw.Elapsed.Seconds + " s")

# --- deploy ----------------------------------------------------------------
if (-not $NoDeploy) {
    $Dest = Join-Path $Root "build-local\scrcpy-mask.exe"
    Get-Process scrcpy-mask -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep 2
    New-Item -ItemType Directory -Force (Split-Path $Dest -Parent) | Out-Null
    Copy-Item (Join-Path $Root "target\release\scrcpy-mask.exe") $Dest -Force
    # keep assets in sync (icons/shaders/web/locales)
    Copy-Item (Join-Path $Root "assets\*") (Join-Path $Root "build-local\assets\") -Recurse -Force
    Write-Host "[build-app] deployed to $Dest"
}
