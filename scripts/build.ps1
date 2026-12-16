# Astral Hub release builder for windows (and linux), generic x86-64 baseline.
#
# produces a single self-contained executable:
#   windows -> dist\windows-standard\AstralHub.exe  (self-extracting installer)
#   linux   -> dist\linux-standard\AstralHub
#
# usage:
#   powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Os windows
#   powershell -ExecutionPolicy Bypass -File scripts\build.ps1 -Os linux
param(
    [ValidateSet("windows", "linux")][string]$Os,
    [switch]$Dev,
    [switch]$Debug
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$Dist = Join-Path $Root "dist"

# release builds always target the production worker; -Dev disables donations.
$ProdDonateUrl = ""
$DonateUrl = if ($Dev) { "" } else { $ProdDonateUrl }

function Get-Bun([string]$os) {
    if ($env:ASTRAL_EMBED_BUN) { return $env:ASTRAL_EMBED_BUN }
    $exe = if ($os -eq "windows") { "bun.exe" } else { "bun" }
    $candidate = Join-Path $env:USERPROFILE ".bun\bin\$exe"
    if (Test-Path $candidate) { return $candidate }
    return ""
}

function Build-One([string]$os) {
    $rustTarget = if ($os -eq "windows") { "x86_64-pc-windows-msvc" } else { "x86_64-unknown-linux-gnu" }
    $exeName = if ($os -eq "windows") { "AstralHub.exe" } else { "AstralHub" }
    $outDir = Join-Path $Dist "$os-standard"

    $bun = Get-Bun $os
    if ($bun) {
        $env:ASTRAL_EMBEDDED_BUN = $bun
        Write-Host "[build] $os - embedding bun: $bun"
    } else {
        Write-Host "[build] $os - no bun to embed (OpenCode bridge needs Bun on PATH)"
    }

    $profile = @("--release")
    if ($Debug) { $profile = @() }
    $profileName = if ($Debug) { "debug" } else { "release" }

    Write-Host "[build] $os - rustflags: (baseline)"
    Write-Host "[build] $os - donate url: $(if ($DonateUrl) { $DonateUrl } else { 'disabled' })"
    $env:ASTRAL_DONATE_API_URL = $DonateUrl
    & cargo build @profile --target $rustTarget -p astrald
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($os)" }

    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    $src = Join-Path $Root "target\$rustTarget\$profileName\astral-hub.exe"
    if ($os -eq "linux") { $src = $src -replace "\.exe$", "" }
    Copy-Item $src (Join-Path $outDir $exeName) -Force
    Write-Host "[build] -> $outDir\$exeName"
}

if ($Os) {
    Build-One $Os
} else {
    Write-Host "usage: build.ps1 -Os windows|linux [-Debug]"
    exit 2
}
