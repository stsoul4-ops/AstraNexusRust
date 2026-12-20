<#
.SYNOPSIS
    Builds and packages the production Windows x86_64-pc-windows-msvc release of Astra Nexus (Rust + GPUI + LiveKit).
.DESCRIPTION
    Compiles all 16 Direct3D 11 HLSL shaders via Windows SDK fxc.exe, builds astra-desktop.exe in --release
    with thin LTO and stripped symbols, packages AstraNexus-Portable-<Version>.exe, and generates
    SHA-256 / SHA-512 checksums plus latest.yml & astra-nexus-version.json for the 3-stage Anti-TSPU updater.
#>

[CmdletBinding()]
param(
    [string]$Version = "2.0.1",
    [string]$Target = "x86_64-pc-windows-msvc",
    [string]$Ed25519KeyPath = $env:ASTRA_UPDATE_SIGNING_KEY,
    [switch]$SkipTests,
    [switch]$SkipChecks
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
$PrevEncodedRustflags = $env:CARGO_ENCODED_RUSTFLAGS
$PrevCflags = $env:CFLAGS
$PrevCxxflags = $env:CXXFLAGS
Push-Location $RepoRoot

try {
    Write-Host "=== Astra Nexus Rust — Windows Release Build (v$Version) ===" -ForegroundColor Cyan

    # Verify required tools (MSVC + Windows SDK fxc.exe + cmake + protoc for livekit/webrtc-sys)
    foreach ($tool in @("cargo", "rustc", "cmake", "protoc")) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            throw "Required build tool '$tool' not found in PATH."
        }
    }

    rustup target add $Target | Out-Null

    if (-not $SkipTests -and -not $SkipChecks) {
        Write-Host ">>> Running workspace clippy & unit tests..." -ForegroundColor Yellow
        cargo clippy --workspace --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { throw "cargo clippy failed with exit code $LASTEXITCODE" }
        cargo test --workspace
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed with exit code $LASTEXITCODE" }
    }

    Write-Host ">>> Building astra-desktop.exe (--release --target $Target)..." -ForegroundColor Yellow
    $RustFlags = [System.Collections.Generic.List[string]]::new()
    if (-not [string]::IsNullOrEmpty($PrevEncodedRustflags)) {
        foreach ($f in ($PrevEncodedRustflags -split [string][char]0x1f)) {
            if (-not [string]::IsNullOrEmpty($f)) { $RustFlags.Add($f) }
        }
    } else {
        $RustFlags.Add("-C")
        $RustFlags.Add("target-feature=+crt-static")
    }
    $CargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE ".cargo" } else { $null }
    $RustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } elseif ($env:USERPROFILE) { Join-Path $env:USERPROFILE ".rustup" } else { $null }
    if ($env:USERPROFILE) { $RustFlags.Add("--remap-path-prefix=$($env:USERPROFILE)=/user") }
    if ($CargoHome) { $RustFlags.Add("--remap-path-prefix=$CargoHome=/cargo") }
    if ($RustupHome) { $RustFlags.Add("--remap-path-prefix=$RustupHome=/rustup") }
    $RustFlags.Add("--remap-path-prefix=$RepoRoot=/astra")
    $env:CARGO_ENCODED_RUSTFLAGS = ($RustFlags -join [string][char]0x1f)

    $TrimDirs = @($CargoHome, $env:USERPROFILE, $RepoRoot) |
        Where-Object { -not [string]::IsNullOrWhiteSpace($_) } |
        ForEach-Object { $_.TrimEnd('\', '/') + '\' } |
        Select-Object -Unique
    $MsvcTrimFlags = @(
        foreach ($dir in $TrimDirs) {
            if ($dir -notmatch '\s') {
                "/d1trimfile:$dir"
            }
        }
    )
    if ($MsvcTrimFlags.Count -gt 0) {
        $MsvcTrimJoined = $MsvcTrimFlags -join " "
        $env:CFLAGS = if ([string]::IsNullOrWhiteSpace($PrevCflags)) { $MsvcTrimJoined } else { "$PrevCflags $MsvcTrimJoined" }
        $env:CXXFLAGS = if ([string]::IsNullOrWhiteSpace($PrevCxxflags)) { $MsvcTrimJoined } else { "$PrevCxxflags $MsvcTrimJoined" }
    }

    cargo build --release -p astra-desktop --target $Target
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }

    $BuiltExe = Join-Path $RepoRoot "target\$Target\release\astra-desktop.exe"
    if (-not (Test-Path $BuiltExe)) {
        throw "Release binary not found at $BuiltExe"
    }

    $DistDir = Join-Path $RepoRoot "dist\windows"
    New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

    $PortableName = "AstraNexus-Portable-$Version.exe"
    $PortablePath = Join-Path $DistDir $PortableName
    Copy-Item -Force $BuiltExe $PortablePath

    # Compute SHA-256 (hex lowercase) and SHA-512 (base64, electron-updater / latest.yml format)
    $Sha256 = (Get-FileHash -Algorithm SHA256 -Path $PortablePath).Hash.ToLowerInvariant()
    $Sha512Alg = [System.Security.Cryptography.SHA512]::Create()
    try {
        $Stream = [System.IO.File]::OpenRead($PortablePath)
        try {
            $Sha512Bytes = $Sha512Alg.ComputeHash($Stream)
            $Sha512B64 = [Convert]::ToBase64String($Sha512Bytes)
        } finally {
            $Stream.Dispose()
        }
    } finally {
        $Sha512Alg.Dispose()
    }
    $SizeBytes = (Get-Item $PortablePath).Length
    $ReleaseDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ss.fffZ")

    # Emit latest.yml with LF line endings (UTF-8 without BOM), compatible with
    # both GitHub Releases (`/releases/latest/download/latest.yml`) and server mirrors.
    $LatestYml = @"
version: $Version
files:
  - url: $PortableName
    sha512: $Sha512B64
    size: $SizeBytes
path: $PortableName
sha512: $Sha512B64
sha256: $Sha256
portableSha256: $Sha256
releaseDate: '$ReleaseDate'
"@
    $LatestYml = ($LatestYml -replace "`r`n", "`n").TrimEnd("`n") + "`n"
    $LatestYmlPath = Join-Path $DistDir "latest.yml"
    [System.IO.File]::WriteAllText($LatestYmlPath, $LatestYml, [System.Text.UTF8Encoding]::new($false))

    $SignedEd25519 = $false
    if (-not [string]::IsNullOrWhiteSpace($Ed25519KeyPath)) {
        if (-not (Test-Path $Ed25519KeyPath)) {
            throw "Ed25519 signing key file not found: $Ed25519KeyPath"
        }
        Write-Host ">>> Signing latest.yml with Ed25519 key..." -ForegroundColor Yellow
        cargo run --quiet -p astra-core --bin astra-sign-manifest -- sign $Ed25519KeyPath $LatestYmlPath
        if ($LASTEXITCODE -ne 0) { throw "astra-sign-manifest failed with exit code $LASTEXITCODE" }
        $SignedEd25519 = $true
    }

    # Emit astra-nexus-version.json manifest
    $VersionJsonObj = [ordered]@{
        version = $Version
        windows = [ordered]@{
            version        = $Version
            fileName       = $PortableName
            sha256         = $Sha256
            portableSha256 = $Sha256
            sha512         = $Sha512B64
            size           = $SizeBytes
            releaseDate    = $ReleaseDate
        }
    } | ConvertTo-Json -Depth 5
    [System.IO.File]::WriteAllText((Join-Path $DistDir "astra-nexus-version.json"), $VersionJsonObj, [System.Text.UTF8Encoding]::new($false))

    # Emit SHA256SUMS.txt
    [System.IO.File]::WriteAllText((Join-Path $DistDir "SHA256SUMS.txt"), "$Sha256  $PortableName`n", [System.Text.UTF8Encoding]::new($false))

    Write-Host ""
    Write-Host "=== Windows Release Build Complete ===" -ForegroundColor Green
    Write-Host "  Artifact : $PortablePath ($([Math]::Round($SizeBytes / 1MB, 2)) MB)"
    Write-Host "  SHA-256  : $Sha256"
    Write-Host "  Manifest : $LatestYmlPath (Signed Ed25519: $SignedEd25519)"
    Write-Host ""
    Write-Host "=== Release Upload Checklist (GitHub Releases -> Fallback Mirror) ===" -ForegroundColor Cyan
    Write-Host "  1) GitHub Release (tag v$Version -> https://github.com/stsoul4-ops/AstraNexusRust/releases/new):"
    Write-Host "     Upload EXACTLY these 2 files:"
    Write-Host "       - $PortablePath"
    Write-Host "       - $LatestYmlPath"
    Write-Host "  2) Optional backup server mirror (/opt/astra-nexus/public/uploads/):"
    Write-Host "       - win/$PortableName"
    Write-Host "       - win/latest.yml"
    Write-Host "       - astra-nexus-version.json"
    if (-not $SignedEd25519) {
        Write-Host "  Tip: pass -Ed25519KeyPath <seed.key> (generate via: cargo run -p astra-core --bin astra-sign-manifest -- genkey release.key) to sign latest.yml." -ForegroundColor DarkGray
    }
} finally {
    if ($null -eq $PrevEncodedRustflags) {
        Remove-Item Env:\CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    } else {
        $env:CARGO_ENCODED_RUSTFLAGS = $PrevEncodedRustflags
    }
    if ($null -eq $PrevCflags) {
        Remove-Item Env:\CFLAGS -ErrorAction SilentlyContinue
    } else {
        $env:CFLAGS = $PrevCflags
    }
    if ($null -eq $PrevCxxflags) {
        Remove-Item Env:\CXXFLAGS -ErrorAction SilentlyContinue
    } else {
        $env:CXXFLAGS = $PrevCxxflags
    }
    Pop-Location
}
