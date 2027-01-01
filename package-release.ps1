param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+$')][string]$Version,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [string]$Toolchain = '1.101.0-x86_64-pc-windows-msvc'
)

$ErrorActionPreference = 'Stop'
$project = $PSScriptRoot
$output = [IO.Path]::GetFullPath($OutputDirectory)
if (Test-Path -LiteralPath $output) { throw "Output directory already exists: $output" }
if (-not $IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'Windows x64 PowerShell is required.'
}

Push-Location $project
try {
    $meta = & cargo "+$Toolchain" metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Cargo metadata failed.' }
    $package = ($meta | ConvertFrom-Json).packages | Where-Object { $_.name -eq 'token-monitor' }
    if (@($package).Count -ne 1 -or $package.version -ne $Version) {
        throw 'Cargo package version does not match the requested release.'
    }
    $iss = Get-Content -LiteralPath 'installer/TokenMonitor.iss'
    $setupName = "TokenMonitor-$Version-win-x64-Setup"
    if ($iss -cnotcontains "AppVersion=$Version" -or $iss -cnotcontains "OutputBaseFilename=$setupName") {
        throw 'Installer version or basename does not match Cargo.'
    }

    $kits = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Windows Kits/10/Lib'
    $sdk = Get-ChildItem -LiteralPath $kits -Directory |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'um/x64/winsqlite3.lib') -PathType Leaf } |
        Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
    if (!$sdk) { throw 'Windows SDK winsqlite3.lib not found.' }
    $sqlite = Join-Path $sdk.FullName 'um/x64/winsqlite3.lib'
    $env:SQLITE3_NO_PKG_CONFIG = '1'
    & .\build.ps1 -Toolchain $Toolchain -WindowsSqliteLibrary $sqlite -Test
    & .\build.ps1 -Toolchain $Toolchain -WindowsSqliteLibrary $sqlite

    $iscc = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Inno Setup 6/ISCC.exe'
    if (!(Test-Path -LiteralPath $iscc -PathType Leaf)) { throw 'Inno Setup 6 ISCC.exe not found.' }
    Write-Host "ISCC version: $((Get-Item -LiteralPath $iscc).VersionInfo.ProductVersion)"
    & $iscc 'installer/TokenMonitor.iss'
    if ($LASTEXITCODE -ne 0) { throw "Inno Setup exited with $LASTEXITCODE" }
    $setupBuilt = Join-Path $project "dist/$setupName.exe"
    if (!(Test-Path -LiteralPath $setupBuilt -PathType Leaf)) { throw 'Expected Setup.exe was not built.' }

    $work = Join-Path ([IO.Path]::GetTempPath()) ("token-monitor-package-" + [Guid]::NewGuid())
    $stage = Join-Path $work 'portable'
    $extracted = Join-Path $work 'extracted'
    New-Item -ItemType Directory -Path $stage, $output -Force | Out-Null
    try {
        $members = @('TokenMonitor.exe', 'LICENSE', 'THIRD-PARTY-LICENSE.txt', 'DEPENDENCY-LICENSES.txt')
        Copy-Item -LiteralPath 'dist/TokenMonitor.exe' -Destination $stage
        foreach ($name in $members | Where-Object { $_ -ne 'TokenMonitor.exe' }) {
            Copy-Item -LiteralPath $name -Destination $stage
        }
        $portable = Join-Path $output "TokenMonitor-$Version-win-x64-Portable.zip"
        $setup = Join-Path $output "$setupName.exe"
        Copy-Item -LiteralPath $setupBuilt -Destination $setup
        Compress-Archive -LiteralPath @($members | ForEach-Object { Join-Path $stage $_ }) -DestinationPath $portable
        $zip = [IO.Compression.ZipFile]::OpenRead($portable)
        try {
            $actual = @($zip.Entries | ForEach-Object { $_.FullName } | Sort-Object)
            if ($actual.Count -ne $members.Count -or (Compare-Object ($members | Sort-Object) $actual)) {
                throw "Unexpected portable ZIP contents: $actual"
            }
            foreach ($entry in $zip.Entries) {
                $stream = $entry.Open()
                try {
                    $actualHash = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
                    $expectedHash = (Get-FileHash -LiteralPath (Join-Path $stage $entry.FullName) -Algorithm SHA256).Hash
                    if ($actualHash -ne $expectedHash) { throw "ZIP member mismatch: $($entry.FullName)" }
                } finally { $stream.Dispose() }
            }
        } finally { $zip.Dispose() }
        Expand-Archive -LiteralPath $portable -DestinationPath $extracted

        # Exercise the packaged release executable, never the runner's real home or index.
        $smoke = Join-Path $work 'smoke'
        $profile = Join-Path $smoke 'profile'
        $codex = Join-Path $profile '.codex'
        $sessions = Join-Path $codex 'sessions'
        $local = Join-Path $smoke 'local'
        New-Item -ItemType Directory -Path $sessions, (Join-Path $codex 'archived_sessions'), $local -Force | Out-Null
        Copy-Item -LiteralPath 'tests/fixtures/codex_compressed/plain.zst' -Destination (
            Join-Path $sessions 'rollout-2026-10-01T00-00-00-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl.zst'
        )
        $vars = @{
            USERPROFILE = $profile
            LOCALAPPDATA = $local
            CODEX_HOME = $codex
            CLAUDE_CONFIG_DIR = (Join-Path $profile '.claude')
            GEMINI_CLI_HOME = $profile
            TOKEN_MONITOR_OPENCODE_DB = $null
            OPENCODE_DB = $null
        }
        $saved = @{}
        foreach ($key in $vars.Keys) {
            $saved[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
            [Environment]::SetEnvironmentVariable($key, $vars[$key], 'Process')
        }
        try {
            $exe = Join-Path $extracted 'TokenMonitor.exe'
            $result = Join-Path $smoke 'snapshot.json'
            $index = Join-Path $smoke 'index'
            $process = Start-Process -FilePath $exe -ArgumentList @('--scan-once', ('"' + $result + '"'), ('"' + $index + '"')) -Wait -PassThru
            if ($process.ExitCode -ne 0) { throw "Packaged executable exited with $($process.ExitCode)" }
            $snapshot = Get-Content -LiteralPath $result -Raw | ConvertFrom-Json -AsHashtable
            if ($snapshot.interrupted -or $snapshot.codex.lifetime -ne 160 -or $snapshot.codex.coverage -ne 'Available') {
                throw 'Packaged executable compressed-rollout smoke failed.'
            }
            $notice = Join-Path $smoke 'notice.txt'
            $process = Start-Process -FilePath $exe -ArgumentList @('--license', ('"' + $notice + '"')) -Wait -PassThru
            if ($process.ExitCode -ne 0 -or (Get-FileHash -LiteralPath $notice).Hash -ne (Get-FileHash -LiteralPath (Join-Path $stage 'THIRD-PARTY-LICENSE.txt')).Hash) {
                throw 'Embedded notice mismatch.'
            }
            Write-Host 'Packaged portable executable: compressed fixture lifetime=160; coverage=Available; embedded notice matches.'
        } finally {
            foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key, $saved[$key], 'Process') }
        }

        # Install into a fresh temporary path on this disposable runner. No GUI launch.
        $install = Join-Path $work 'installed'
        $setupProcess = Start-Process -FilePath $setup -ArgumentList @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/NOICONS', ('/DIR="' + $install + '"')) -Wait -PassThru
        if ($setupProcess.ExitCode -ne 0) { throw "Setup exited with $($setupProcess.ExitCode)" }
        foreach ($name in @('TokenMonitor.exe', 'THIRD-PARTY-LICENSE.txt', 'DEPENDENCY-LICENSES.txt')) {
            if ((Get-FileHash -LiteralPath (Join-Path $install $name)).Hash -ne (Get-FileHash -LiteralPath (Join-Path $stage $name)).Hash) {
                throw "Installed payload mismatch: $name"
            }
        }
        Write-Host 'Setup installed into a temporary directory: all three shipped payload hashes match.'
        $sumLines = @($setup, $portable) | ForEach-Object {
            ((Get-FileHash -LiteralPath $_ -Algorithm SHA256).Hash.ToLowerInvariant()) + '  ' + (Split-Path -Leaf $_)
        }
        $sumLines | Set-Content -LiteralPath (Join-Path $output 'SHA256SUMS.txt') -Encoding utf8NoBOM
        Get-Content -LiteralPath (Join-Path $output 'SHA256SUMS.txt')
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force
    }
} finally {
    Pop-Location
}
