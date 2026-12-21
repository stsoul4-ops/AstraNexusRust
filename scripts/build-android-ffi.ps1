[CmdletBinding()]
param(
    [string]$AndroidProject = 'C:\Projects\AstraNexusAndroid',
    [ValidateSet('release', 'debug')]
    [string]$Profile = 'release',
    [int]$MinSdk = 26
)

$ErrorActionPreference = 'Stop'

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RustRoot = Split-Path -Parent $ScriptDir

$sdkCandidates = @(
    $env:ANDROID_HOME,
    $env:ANDROID_SDK_ROOT,
    (Join-Path $env:LOCALAPPDATA 'Android\Sdk')
) | Where-Object { $_ -and (Test-Path $_) }

if (-not $env:ANDROID_NDK_HOME -or -not (Test-Path $env:ANDROID_NDK_HOME)) {
    foreach ($sdk in $sdkCandidates) {
        $preferredNdk = Join-Path $sdk 'ndk\27.2.12479018'
        if (Test-Path $preferredNdk) {
            $env:ANDROID_NDK_HOME = $preferredNdk
            break
        }
        $ndkParent = Join-Path $sdk 'ndk'
        if (Test-Path $ndkParent) {
            $latest = Get-ChildItem -Path $ndkParent -Directory |
                Sort-Object { try { [version]$_.Name } catch { $_.Name } } |
                Select-Object -Last 1
            if ($latest) {
                $env:ANDROID_NDK_HOME = $latest.FullName
                break
            }
        }
    }
}

$cmakeBin = $null
foreach ($sdk in $sdkCandidates) {
    $preferredCmakeBin = Join-Path $sdk 'cmake\3.22.1\bin'
    if (Test-Path $preferredCmakeBin) {
        $cmakeBin = $preferredCmakeBin
        break
    }
    $cmakeParent = Join-Path $sdk 'cmake'
    if (Test-Path $cmakeParent) {
        $latestCmake = Get-ChildItem -Path $cmakeParent -Directory |
            Sort-Object { try { [version]$_.Name } catch { $_.Name } } |
            Select-Object -Last 1
        if ($latestCmake) {
            $candidateBin = Join-Path $latestCmake.FullName 'bin'
            if (Test-Path $candidateBin) {
                $cmakeBin = $candidateBin
                break
            }
        }
    }
}

if (-not $env:ANDROID_NDK_HOME -or -not (Test-Path $env:ANDROID_NDK_HOME)) {
    throw 'ERROR: ANDROID_NDK_HOME not found. Install NDK 27.2.12479018.'
}

$cargoNdkCmd = Get-Command 'cargo-ndk' -ErrorAction SilentlyContinue
if (-not $cargoNdkCmd) {
    throw "ERROR: cargo-ndk not found in PATH ($env:PATH)."
}

Write-Host "==> Rust workspace : $RustRoot"
Write-Host "==> Android project: $AndroidProject"
Write-Host "==> Android NDK    : $env:ANDROID_NDK_HOME"
if ($cmakeBin) {
    Write-Host "==> SDK CMake bin  : $cmakeBin"
}
Write-Host "==> Cargo profile  : $Profile"

$JniLibsDir = Join-Path $AndroidProject 'app\src\main\jniLibs'
$KotlinOutDir = Join-Path $AndroidProject 'app\src\main\kotlin'
New-Item -ItemType Directory -Force -Path $JniLibsDir, $KotlinOutDir | Out-Null

$prevLocation = Get-Location
$prevRustFlags = $env:RUSTFLAGS
$prevPath = $env:PATH
$prevCmakeGenerator = $env:CMAKE_GENERATOR
try {
    Set-Location $RustRoot

    $pageFlag = '-C link-arg=-Wl,-z,max-page-size=16384'
    if ([string]::IsNullOrWhiteSpace($prevRustFlags)) {
        $env:RUSTFLAGS = $pageFlag
    } elseif ($prevRustFlags -notlike "*$pageFlag*") {
        $env:RUSTFLAGS = "$prevRustFlags $pageFlag"
    }

    if ($cmakeBin) {
        $env:PATH = "$cmakeBin;$prevPath"
    }
    $ninjaFound = ($cmakeBin -and (Test-Path (Join-Path $cmakeBin 'ninja.exe'))) -or `
        [bool](Get-Command 'ninja.exe' -ErrorAction SilentlyContinue)
    if ([string]::IsNullOrWhiteSpace($prevCmakeGenerator) -and $ninjaFound) {
        $env:CMAKE_GENERATOR = 'Ninja'
    }

    $ndkArgs = @(
        'ndk',
        '-t', 'arm64-v8a',
        '-t', 'armeabi-v7a',
        '-t', 'x86_64',
        '-P', "$MinSdk",
        '-o', $JniLibsDir,
        'build',
        '-p', 'astra-ffi',
        '--lib'
    )
    if ($Profile -eq 'release') {
        $ndkArgs += '--release'
    }

    Write-Host '==> Building libastra_ffi.so for Android ABIs (arm64-v8a, armeabi-v7a, x86_64)...'
    & cargo @ndkArgs
    $ndkExit = $LASTEXITCODE

    # Restore Android-only build flags immediately before any host MSVC builds.
    $env:RUSTFLAGS = $prevRustFlags
    $env:CMAKE_GENERATOR = $prevCmakeGenerator
    $env:PATH = $prevPath

    if ($ndkExit -ne 0) {
        throw "cargo ndk build failed with exit code $ndkExit"
    }

    $readelf = Get-ChildItem -Path (Join-Path $env:ANDROID_NDK_HOME 'toolchains\llvm\prebuilt') `
        -Recurse -Filter 'llvm-readelf.exe' -ErrorAction SilentlyContinue |
        Select-Object -First 1 -ExpandProperty FullName

    foreach ($abi in @('arm64-v8a', 'armeabi-v7a', 'x86_64')) {
        $soFile = Join-Path $JniLibsDir "$abi\libastra_ffi.so"
        if (-not (Test-Path $soFile)) {
            throw "ERROR: Expected $soFile was not created!"
        }
        $sizeBytes = (Get-Item $soFile).Length
        $sizeMb = [math]::Round($sizeBytes / 1MB, 2)
        Write-Host "  [OK] $abi/libastra_ffi.so ($sizeMb MB, $sizeBytes bytes)"

        if ($readelf) {
            $loadLines = & $readelf -l $soFile | Where-Object { $_ -match '^\s*LOAD\b' }
            $aligns = @()
            foreach ($line in $loadLines) {
                $parts = ($line.Trim() -split '\s+')
                if ($parts.Length -gt 0) {
                    $aligns += $parts[-1]
                }
            }
            $uniqAligns = @($aligns | Sort-Object -Unique)
            Write-Host ("       ELF LOAD alignments: {0}" -f ($uniqAligns -join ' '))
            if ($abi -in @('arm64-v8a', 'x86_64')) {
                if ($uniqAligns.Count -eq 0) {
                    throw "ERROR: No ELF LOAD segments found in $soFile!"
                }
                $badAligns = @()
                foreach ($alignStr in $uniqAligns) {
                    $parsedAlign = -1
                    try {
                        $parsedAlign = [Convert]::ToInt64($alignStr.Trim(), 16)
                    } catch {
                        $parsedAlign = -1
                    }
                    if ($parsedAlign -lt 0x4000) {
                        $badAligns += $alignStr
                    }
                }
                if ($badAligns.Count -gt 0) {
                    throw "ERROR: $soFile is NOT 16 KB aligned! Found alignments: $($uniqAligns -join ', ')"
                }
            }
        }
    }

    Write-Host '==> Building host astra_ffi.dll for uniffi-bindgen...'
    & cargo build -p astra-ffi --lib
    if ($LASTEXITCODE -ne 0) {
        throw "Host cargo build -p astra-ffi failed with exit code $LASTEXITCODE"
    }

    $hostCdylib = Join-Path $RustRoot 'target\debug\astra_ffi.dll'
    if (-not (Test-Path $hostCdylib)) {
        throw "ERROR: Host cdylib not found at $hostCdylib"
    }

    Write-Host '==> Generating UniFFI Kotlin bindings...'
    & cargo run -p astra-ffi --features bindgen-cli --bin uniffi-bindgen -- generate `
        --library $hostCdylib `
        --language kotlin `
        --out-dir $KotlinOutDir
    if ($LASTEXITCODE -ne 0) {
        throw "uniffi-bindgen failed with exit code $LASTEXITCODE"
    }

    $ktOut = Join-Path $KotlinOutDir 'uniffi\astra_ffi\astra_ffi.kt'
    if (-not (Test-Path $ktOut)) {
        throw "ERROR: Expected Kotlin bindings not found at $ktOut"
    }
    Write-Host "==> Done! Generated bindings at: $ktOut"
} finally {
    $env:RUSTFLAGS = $prevRustFlags
    $env:CMAKE_GENERATOR = $prevCmakeGenerator
    $env:PATH = $prevPath
    Set-Location $prevLocation
}
