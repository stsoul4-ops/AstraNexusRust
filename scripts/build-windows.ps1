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
    [string]$Version = "",
    [string]$Target = "x86_64-pc-windows-msvc",
    [string]$Ed25519KeyPath = $env:ASTRA_UPDATE_SIGNING_KEY,
    [switch]$BuildInstaller,
    [switch]$SkipInstaller,
    [switch]$SkipTests,
    [switch]$SkipChecks,
    [switch]$PublishRelease,
    [string]$ReleaseRepo = "",
    [string]$ReleaseNotes = ""
)

$ErrorActionPreference = "Stop"

function Get-Sha512Base64 {
    param([Parameter(Mandatory = $true)][string]$Path)
    $Alg = [System.Security.Cryptography.SHA512]::Create()
    try {
        $Stream = [System.IO.File]::OpenRead($Path)
        try {
            return [Convert]::ToBase64String($Alg.ComputeHash($Stream))
        } finally {
            $Stream.Dispose()
        }
    } finally {
        $Alg.Dispose()
    }
}

function Assert-NoLocalPathLeaks {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string[]]$ForbiddenSubstrings
    )
    $RawBytes = [System.IO.File]::ReadAllBytes($Path)
    $Latin1 = [System.Text.Encoding]::GetEncoding(28591)
    $Blob = $Latin1.GetString($RawBytes)
    $Encodings = @(
        @{ Label = "UTF-8"; Enc = [System.Text.Encoding]::UTF8 },
        @{ Label = "UTF-16LE"; Enc = [System.Text.Encoding]::Unicode }
    )
    foreach ($needle in $ForbiddenSubstrings) {
        if ([string]::IsNullOrWhiteSpace($needle)) { continue }
        $variants = @($needle, $needle.ToLowerInvariant()) | Select-Object -Unique
        foreach ($variant in $variants) {
            foreach ($encInfo in $Encodings) {
                $patBytes = $encInfo.Enc.GetBytes($variant)
                if ($patBytes.Length -eq 0 -or $RawBytes.Length -lt $patBytes.Length) { continue }
                $patStr = $Latin1.GetString($patBytes)
                $cmp = if ($encInfo.Label -eq "UTF-8") { [System.StringComparison]::OrdinalIgnoreCase } else { [System.StringComparison]::Ordinal }
                $idx = $Blob.IndexOf($patStr, $cmp)
                if ($idx -ge 0) {
                    throw "Binary hygiene check FAILED: local path '$needle' ($($encInfo.Label)) found in $Path at byte offset $idx"
                }
            }
        }
    }
}

function Find-InnoSetupCompiler {
    $Cmd = Get-Command "iscc.exe" -ErrorAction SilentlyContinue
    if ($Cmd -and (Test-Path $Cmd.Source)) {
        return $Cmd.Source
    }
    foreach ($Candidate in @(
        (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe"),
        (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6\ISCC.exe"),
        (Join-Path $env:ProgramFiles "Inno Setup 6\ISCC.exe")
    )) {
        if (-not [string]::IsNullOrWhiteSpace($Candidate) -and (Test-Path $Candidate)) {
            return $Candidate
        }
    }
    return $null
}

function Find-GitHubCli {
    $Cmd = Get-Command "gh.exe" -ErrorAction SilentlyContinue
    if ($Cmd -and (Test-Path $Cmd.Source)) {
        return $Cmd.Source
    }
    foreach ($Candidate in @(
        (Join-Path $env:ProgramFiles "GitHub CLI\gh.exe"),
        (Join-Path $env:LOCALAPPDATA "Programs\GitHub CLI\gh.exe"),
        (Join-Path $env:USERPROFILE "scoop\shims\gh.exe")
    )) {
        if (-not [string]::IsNullOrWhiteSpace($Candidate) -and (Test-Path $Candidate)) {
            return $Candidate
        }
    }
    return $null
}

function Resolve-WorkspaceVersion {
    param([Parameter(Mandatory = $true)][string]$CargoTomlPath)
    if (Test-Path $CargoTomlPath) {
        $InWorkspacePackage = $false
        foreach ($Line in (Get-Content -Path $CargoTomlPath -Encoding UTF8)) {
            $Trimmed = $Line.Trim()
            if ($Trimmed -match '^\[(.+)\]$') {
                $InWorkspacePackage = ($Matches[1] -eq 'workspace.package')
                continue
            }
            if ($InWorkspacePackage -and $Trimmed -match '^version\s*=\s*"([^"]+)"') {
                return $Matches[1].Trim()
            }
        }
    }
    return "2.0.3"
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = Resolve-WorkspaceVersion -CargoTomlPath (Join-Path $RepoRoot "Cargo.toml")
}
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

    $LeakNeedles = [System.Collections.Generic.List[string]]::new()
    foreach ($candidate in @($env:USERPROFILE, $RepoRoot)) {
        if (-not [string]::IsNullOrWhiteSpace($candidate)) {
            $clean = $candidate.TrimEnd('\', '/')
            if (-not $LeakNeedles.Contains($clean)) { $LeakNeedles.Add($clean) }
            $fwd = $clean -replace '\\', '/'
            if (-not $LeakNeedles.Contains($fwd)) { $LeakNeedles.Add($fwd) }
        }
    }

    Write-Host ">>> Checking release binary for leaked local paths..." -ForegroundColor Yellow
    Assert-NoLocalPathLeaks -Path $BuiltExe -ForbiddenSubstrings $LeakNeedles.ToArray()

    $DistDir = Join-Path $RepoRoot "dist\windows"
    New-Item -ItemType Directory -Force -Path $DistDir | Out-Null

    $PortableName = "AstraNexus-Portable-$Version.exe"
    $PortablePath = Join-Path $DistDir $PortableName
    Copy-Item -Force $BuiltExe $PortablePath

    # Compute SHA-256 (hex lowercase) and SHA-512 (base64) for Portable binary
    $PortableSha256 = (Get-FileHash -Algorithm SHA256 -Path $PortablePath).Hash.ToLowerInvariant()
    $PortableSha512B64 = Get-Sha512Base64 -Path $PortablePath
    $PortableSizeBytes = (Get-Item $PortablePath).Length

    # Build Inno Setup installer when ISCC.exe is available (or required via -BuildInstaller)
    $SetupName = "AstraNexus-Setup-$Version.exe"
    $SetupPath = Join-Path $DistDir $SetupName
    $SetupBuilt = $false
    $SetupSha256 = $null
    $SetupSha512B64 = $null
    $SetupSizeBytes = 0

    if (-not $SkipInstaller) {
        $IsccPath = Find-InnoSetupCompiler
        if (-not $IsccPath) {
            if ($BuildInstaller) {
                throw "Inno Setup compiler (ISCC.exe) not found. Install via: winget install --id JRSoftware.InnoSetup --exact --scope user"
            }
            Write-Warning "ISCC.exe not found; skipping Setup installer build. Install Inno Setup 6 (`winget install --id JRSoftware.InnoSetup --scope user`) or pass -BuildInstaller."
        } else {
            $IssPath = Join-Path $RepoRoot "installer\AstraNexus.iss"
            if (-not (Test-Path $IssPath)) {
                throw "Inno Setup script not found at $IssPath"
            }
            Write-Host ">>> Building Inno Setup installer ($SetupName) via $IsccPath..." -ForegroundColor Yellow
            & $IsccPath /Q `
                "/DMyAppVersion=$Version" `
                "/DMySourceExe=$PortablePath" `
                "/DMyOutputDir=$DistDir" `
                "/DMyOutputBaseFilename=AstraNexus-Setup-$Version" `
                $IssPath
            if ($LASTEXITCODE -ne 0) { throw "ISCC.exe failed with exit code $LASTEXITCODE" }
            if (-not (Test-Path $SetupPath)) {
                throw "Expected Setup installer was not created at $SetupPath"
            }

            Write-Host ">>> Checking Setup installer for leaked local paths..." -ForegroundColor Yellow
            Assert-NoLocalPathLeaks -Path $SetupPath -ForbiddenSubstrings $LeakNeedles.ToArray()

            $SetupSha256 = (Get-FileHash -Algorithm SHA256 -Path $SetupPath).Hash.ToLowerInvariant()
            $SetupSha512B64 = Get-Sha512Base64 -Path $SetupPath
            $SetupSizeBytes = (Get-Item $SetupPath).Length
            $SetupBuilt = $true
        }
    }

    $ReleaseDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ss.fffZ")

    # Emit latest.yml with LF line endings (UTF-8 without BOM), compatible with
    # both GitHub Releases (`/releases/latest/download/latest.yml`) and server mirrors.
    if ($SetupBuilt) {
        $LatestYml = @"
version: $Version
files:
  - url: $SetupName
    sha512: $SetupSha512B64
    size: $SetupSizeBytes
path: $SetupName
sha512: $SetupSha512B64
sha256: $SetupSha256
size: $SetupSizeBytes
portableSha256: $PortableSha256
portableSha512: $PortableSha512B64
portableSize: $PortableSizeBytes
releaseDate: '$ReleaseDate'
"@
    } else {
        $LatestYml = @"
version: $Version
files:
  - url: $PortableName
    sha512: $PortableSha512B64
    size: $PortableSizeBytes
path: $PortableName
sha512: $PortableSha512B64
sha256: $PortableSha256
portableSha256: $PortableSha256
size: $PortableSizeBytes
portableSize: $PortableSizeBytes
releaseDate: '$ReleaseDate'
"@
    }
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
    $WinManifestObj = [ordered]@{
        version           = $Version
        fileName          = if ($SetupBuilt) { $SetupName } else { $PortableName }
        sha256            = if ($SetupBuilt) { $SetupSha256 } else { $PortableSha256 }
        sha512            = if ($SetupBuilt) { $SetupSha512B64 } else { $PortableSha512B64 }
        size              = if ($SetupBuilt) { $SetupSizeBytes } else { $PortableSizeBytes }
        portableFileName  = $PortableName
        portableSha256    = $PortableSha256
        portableSha512    = $PortableSha512B64
        portableSize      = $PortableSizeBytes
        releaseDate       = $ReleaseDate
    }
    $VersionJsonObj = [ordered]@{
        version = $Version
        windows = $WinManifestObj
    } | ConvertTo-Json -Depth 5
    [System.IO.File]::WriteAllText((Join-Path $DistDir "astra-nexus-version.json"), $VersionJsonObj, [System.Text.UTF8Encoding]::new($false))

    # Emit SHA256SUMS.txt
    $SumsLines = [System.Collections.Generic.List[string]]::new()
    if ($SetupBuilt) {
        $SumsLines.Add("$SetupSha256  $SetupName")
    }
    $SumsLines.Add("$PortableSha256  $PortableName")
    [System.IO.File]::WriteAllText((Join-Path $DistDir "SHA256SUMS.txt"), (($SumsLines -join "`n") + "`n"), [System.Text.UTF8Encoding]::new($false))

    Write-Host ""
    Write-Host "=== Windows Release Build Complete ===" -ForegroundColor Green
    if ($SetupBuilt) {
        Write-Host "  Setup    : $SetupPath ($([Math]::Round($SetupSizeBytes / 1MB, 2)) MB)"
        Write-Host "  Setup256 : $SetupSha256"
    }
    Write-Host "  Portable : $PortablePath ($([Math]::Round($PortableSizeBytes / 1MB, 2)) MB)"
    Write-Host "  Port256  : $PortableSha256"
    Write-Host "  Manifest : $LatestYmlPath (Signed Ed25519: $SignedEd25519)"
    Write-Host ""
    Write-Host "=== Release Upload Checklist (GitHub Releases -> Fallback Mirror) ===" -ForegroundColor Cyan
    Write-Host "  1) GitHub Release (tag v$Version -> https://github.com/stsoul4-ops/AstraNexusRust/releases/new):"
    if ($SetupBuilt) {
        Write-Host "       - $SetupPath"
    }
    Write-Host "       - $PortablePath"
    Write-Host "       - $LatestYmlPath"
    Write-Host "  2) Optional backup server mirror (/opt/astra-nexus/public/uploads/):"
    if ($SetupBuilt) {
        Write-Host "       - win/$SetupName"
    }
    Write-Host "       - win/$PortableName"
    Write-Host "       - win/latest.yml"
    Write-Host "       - astra-nexus-version.json"
    if (-not $SignedEd25519) {
        Write-Host "  Tip: pass -Ed25519KeyPath <seed.key> (generate via: cargo run -p astra-core --bin astra-sign-manifest -- genkey release.key) to sign latest.yml." -ForegroundColor DarkGray
    }

    if ($PublishRelease) {
        $GhPath = Find-GitHubCli
        if (-not $GhPath) {
            throw "GitHub CLI (gh.exe) not found. Install via: winget install --id GitHub.cli --exact"
        }

        function Invoke-GhCli {
            param(
                [Parameter(Mandatory = $true)][string[]]$Arguments,
                [switch]$Quiet
            )
            $PrevPref = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            try {
                $OutLines = @(& $GhPath @Arguments 2>&1)
                $ExitCode = [int]$LASTEXITCODE
                if (-not $Quiet -and $OutLines.Count -gt 0) {
                    $OutLines | Out-Host
                }
                return @{
                    ExitCode = $ExitCode
                    Output   = (($OutLines | Out-String).Trim())
                }
            } finally {
                $ErrorActionPreference = $PrevPref
            }
        }

        function Invoke-GhWithRetry {
            param(
                [Parameter(Mandatory = $true)][string[]]$Arguments,
                [string]$Label = "gh",
                [switch]$Quiet,
                [switch]$StopOnNotFound,
                [int]$MaxAttempts = 5
            )
            $LastRes = @{ ExitCode = 1; Output = "" }
            for ($attempt = 1; $attempt -le $MaxAttempts; $attempt++) {
                $LastRes = Invoke-GhCli -Arguments $Arguments -Quiet:$Quiet
                if ($LastRes.ExitCode -eq 0) {
                    return $LastRes
                }
                if ($StopOnNotFound -and $LastRes.Output -match 'release not found|Not Found|\b404\b') {
                    return $LastRes
                }
                if ($attempt -lt $MaxAttempts -and $LastRes.Output -match 'timeout|EOF|reset|refused|502|503|504|i/o timeout|handshake') {
                    Write-Warning "$Label attempt $attempt/$MaxAttempts failed with transient error; retrying in 2s..."
                    Start-Sleep -Seconds 2
                    continue
                }
                return $LastRes
            }
            return $LastRes
        }

        $PrevGodebug = $env:GODEBUG
        $env:GODEBUG = "tlsmlkem=0,http2client=0"
        try {
            # Phase A: Offline token check
            $AuthRes = Invoke-GhCli -Arguments @("auth", "token") -Quiet
            if ($AuthRes.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($AuthRes.Output)) {
                throw "GitHub CLI is not authenticated. Run 'gh auth login' first."
            }

            $ReleaseAssets = [System.Collections.Generic.List[string]]::new()
            if ($SetupBuilt) {
                $ReleaseAssets.Add($SetupPath)
            }
            $ReleaseAssets.Add($PortablePath)
            $ReleaseAssets.Add($LatestYmlPath)
            $ReleaseAssets.Add((Join-Path $DistDir "astra-nexus-version.json"))
            $ReleaseAssets.Add((Join-Path $DistDir "SHA256SUMS.txt"))

            $TagName = "v$Version"
            $RepoArgs = if (-not [string]::IsNullOrWhiteSpace($ReleaseRepo)) {
                @("--repo", $ReleaseRepo)
            } else {
                @()
            }

            # Phase B: Check / create release metadata cleanly (without assets yet)
            $ViewArgs = @("release", "view", $TagName) + $RepoArgs
            $ProbeRes = Invoke-GhWithRetry -Arguments $ViewArgs -Label "gh release view $TagName" -Quiet -StopOnNotFound
            $ReleaseExists = ($ProbeRes.ExitCode -eq 0)
            if (-not $ReleaseExists -and $ProbeRes.Output -notmatch 'release not found|Not Found|\b404\b') {
                throw "Failed to query existing release $TagName (exit $($ProbeRes.ExitCode)): $($ProbeRes.Output)"
            }

            if ($ReleaseExists) {
                if (-not [string]::IsNullOrWhiteSpace($ReleaseNotes)) {
                    $EditNotesTmp = Join-Path $env:TEMP ("astra-release-notes-$Version-" + [guid]::NewGuid().ToString("N") + ".md")
                    try {
                        [System.IO.File]::WriteAllText($EditNotesTmp, $ReleaseNotes, [System.Text.UTF8Encoding]::new($false))
                        $EditArgs = @("release", "edit", $TagName, "--notes-file", $EditNotesTmp) + $RepoArgs
                        $EditRes = Invoke-GhWithRetry -Arguments $EditArgs -Label "gh release edit $TagName"
                        if ($EditRes.ExitCode -ne 0) {
                            throw "gh release edit failed with exit code $($EditRes.ExitCode): $($EditRes.Output)"
                        }
                    } finally {
                        Remove-Item -Force -ErrorAction SilentlyContinue $EditNotesTmp
                    }
                }
            } else {
                $EffectiveNotes = if (-not [string]::IsNullOrWhiteSpace($ReleaseNotes)) {
                    $ReleaseNotes
                } else {
                    $NoteLines = [System.Collections.Generic.List[string]]::new()
                    $NoteLines.Add("## Astra Nexus v$Version (Windows x86_64)")
                    $NoteLines.Add("")
                    if ($SetupBuilt) {
                        $SetupSizeMb = [Math]::Round($SetupSizeBytes / 1MB, 2)
                        $NoteLines.Add(('- **Installer (`{0}`)**: {1} MB | SHA-256: `{2}`' -f $SetupName, $SetupSizeMb, $SetupSha256))
                    }
                    $PortableSizeMb = [Math]::Round($PortableSizeBytes / 1MB, 2)
                    $NoteLines.Add(('- **Portable (`{0}`)**: {1} MB | SHA-256: `{2}`' -f $PortableName, $PortableSizeMb, $PortableSha256))
                    $NoteLines.Add("")
                    $NoteLines.Add('Attached manifests: `latest.yml`, `astra-nexus-version.json`, and `SHA256SUMS.txt`.')
                    $NoteLines -join "`n"
                }

                $CurrentBranch = (git rev-parse --abbrev-ref HEAD).Trim()
                if ([string]::IsNullOrWhiteSpace($CurrentBranch) -or $CurrentBranch -eq "HEAD") {
                    $CurrentBranch = "main"
                }

                $NotesTmpPath = Join-Path $env:TEMP ("astra-release-notes-$Version-" + [guid]::NewGuid().ToString("N") + ".md")
                try {
                    [System.IO.File]::WriteAllText($NotesTmpPath, $EffectiveNotes, [System.Text.UTF8Encoding]::new($false))
                    Write-Host ">>> Creating GitHub release metadata for $TagName from branch '$CurrentBranch'..." -ForegroundColor Yellow
                    $CreateArgs = @("release", "create", $TagName, "--title", "Astra Nexus v$Version (Windows)", "--notes-file", $NotesTmpPath, "--target", $CurrentBranch, "--latest") + $RepoArgs
                    $CreateRes = Invoke-GhWithRetry -Arguments $CreateArgs -Label "gh release create $TagName"
                    if ($CreateRes.ExitCode -ne 0 -and $CreateRes.Output -notmatch 'already exists') {
                        throw "gh release create failed with exit code $($CreateRes.ExitCode): $($CreateRes.Output)"
                    }
                } finally {
                    Remove-Item -Force -ErrorAction SilentlyContinue $NotesTmpPath
                }
            }

            # Phase C: Per-asset upload with retries
            foreach ($AssetPath in $ReleaseAssets) {
                $AssetName = Split-Path -Leaf $AssetPath
                Write-Host ">>> Uploading $AssetName to release $TagName..." -ForegroundColor Yellow
                $UploadArgs = @("release", "upload", $TagName, $AssetPath, "--clobber") + $RepoArgs
                $UploadRes = Invoke-GhWithRetry -Arguments $UploadArgs -Label "gh release upload $AssetName"
                if ($UploadRes.ExitCode -ne 0) {
                    throw "gh release upload '$AssetName' failed with exit code $($UploadRes.ExitCode): $($UploadRes.Output)"
                }
            }

            # Phase D: Confirm release URL
            $UrlArgs = @("release", "view", $TagName) + $RepoArgs + @("--json", "url", "--jq", ".url")
            $UrlRes = Invoke-GhWithRetry -Arguments $UrlArgs -Label "gh release view url" -Quiet
            $PublishedUrl = if ($UrlRes.ExitCode -eq 0 -and -not [string]::IsNullOrWhiteSpace($UrlRes.Output)) {
                $UrlRes.Output
            } else {
                "https://github.com/stsoul4-ops/AstraNexusRust/releases/tag/$TagName"
            }
            Write-Host "  Release  : $PublishedUrl" -ForegroundColor Green
        } finally {
            if ($null -eq $PrevGodebug) {
                Remove-Item Env:\GODEBUG -ErrorAction SilentlyContinue
            } else {
                $env:GODEBUG = $PrevGodebug
            }
        }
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
