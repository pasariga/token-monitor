param(
    [string]$Linker,
    [string]$WindowsSqliteLibrary,
    [switch]$Test,
    [string]$Toolchain = 'stable-x86_64-pc-windows-msvc'
)

$ErrorActionPreference = 'Stop'
$project = $PSScriptRoot
$cargo = Get-Command cargo.exe -ErrorAction SilentlyContinue
if ($cargo) {
    $cargoPath = $cargo.Source
} else {
    $cargoPath = Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe'
}
if (!$WindowsSqliteLibrary) {
    foreach ($directory in ($env:LIB -split ';')) {
        if (!$directory) { continue }
        $candidate = Join-Path $directory 'winsqlite3.lib'
        if (Test-Path -LiteralPath $candidate) {
            $WindowsSqliteLibrary = $candidate
            break
        }
    }
}
if (!$WindowsSqliteLibrary) {
    $sdk = Join-Path $project 'tools/sdk/c'
    $crt = Join-Path $project 'tools/crt'
    $candidate = Join-Path $sdk 'um/x64/winsqlite3.lib'
    if ((Test-Path -LiteralPath $candidate -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $crt 'libcmt.lib') -PathType Leaf)) {
        $WindowsSqliteLibrary = $candidate
        $env:LIB = "$sdk/um/x64;$sdk/ucrt/x64;$crt;$env:LIB"
        if (!$Linker) {
            $rustc = Join-Path (Split-Path $cargoPath) 'rustc.exe'
            $sysroot = & $rustc "+$Toolchain" --print sysroot
            if ($LASTEXITCODE -ne 0) { throw 'Cannot locate the x64 MSVC Rust toolchain.' }
            $Linker = Join-Path $sysroot 'lib/rustlib/x86_64-pc-windows-msvc/bin/rust-lld.exe'
        }
    }
}
if (!(Test-Path -LiteralPath $WindowsSqliteLibrary -PathType Leaf)) {
    throw 'Run this in an x64 Native Tools PowerShell, or pass -WindowsSqliteLibrary with the SDK winsqlite3.lib path.'
}

$imports = Join-Path $project 'target/windows-sqlite'
New-Item -ItemType Directory -Path $imports -Force | Out-Null
Copy-Item -LiteralPath $WindowsSqliteLibrary -Destination (Join-Path $imports 'sqlite3.lib') -Force
$env:SQLITE3_LIB_DIR = $imports
$profilePath = [Environment]::GetFolderPath('UserProfile')
$env:CARGO_ENCODED_RUSTFLAGS = @(
    '-C', 'target-feature=+crt-static',
    "--remap-path-prefix=$profilePath=/build",
    "--remap-path-prefix=$($profilePath.Replace('\','/'))=/build"
) -join [char]31
if ($Linker) { $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $Linker }

Push-Location $project
try {
    if ($Test) {
        & $cargoPath "+$Toolchain" test --locked
    } else {
        & $cargoPath "+$Toolchain" build --locked --release
    }
    if ($LASTEXITCODE -ne 0) { throw "Cargo exited with code $LASTEXITCODE." }
    if (!$Test) {
        $dist = Join-Path $project 'dist'
        New-Item -ItemType Directory -Path $dist -Force | Out-Null
        Copy-Item 'target/release/token-monitor.exe' (Join-Path $dist 'TokenMonitor.exe') -Force
        Copy-Item 'THIRD-PARTY-LICENSE.txt' $dist -Force
        Copy-Item 'DEPENDENCY-LICENSES.txt' $dist -Force
    }
} finally {
    Pop-Location
}
