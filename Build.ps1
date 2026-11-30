param([switch]$Check, [switch]$NoInstall, [switch]$Published)
$ErrorActionPreference = 'Stop'
$workspace = if ($env:CODEX_SESSION_BAR_WORKSPACE) {
    (Resolve-Path -LiteralPath $env:CODEX_SESSION_BAR_WORKSPACE).Path
} elseif ((Split-Path -Leaf (Split-Path -Parent $PSScriptRoot)) -eq 'tools') {
    (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
} else { (Resolve-Path -LiteralPath $PSScriptRoot).Path }
$tmpRoot = [IO.Path]::GetFullPath((Join-Path $workspace 'tmp'))
$buildRoot = [IO.Path]::GetFullPath((Join-Path $tmpRoot 'session-bar-rust-build'))
if (-not $buildRoot.StartsWith($tmpRoot + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Build temporary content must stay within workspace/tmp'
}
foreach ($directory in @($tmpRoot, $buildRoot)) {
    [IO.Directory]::CreateDirectory($directory) | Out-Null
    if ((Get-Item -LiteralPath $directory).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw 'Build temporary content must stay within workspace/tmp'
    }
}
$env:TEMP = $buildRoot
$env:TMP = $buildRoot
$env:TMPDIR = $buildRoot
$env:RUSTUP_AUTO_INSTALL = '0'
$rustc = (& rustup which rustc 2>$null | Select-Object -Last 1)
if (-not $rustc -or -not (Test-Path -LiteralPath $rustc)) {
    throw 'An installed Rust MSVC toolchain and Visual Studio C++ Build Tools are required.'
}
$toolchain = Split-Path -Parent $rustc
$env:RUSTC = $rustc
$env:RUSTDOC = Join-Path $toolchain 'rustdoc.exe'
$env:CARGO_HOME = Join-Path $buildRoot 'cargo-home'
$env:CARGO_TARGET_DIR = Join-Path $buildRoot 'target'
$env:PATH = $toolchain + ';' + $env:PATH
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
$previousChannel = $env:CODEX_SESSION_BAR_PUBLISHED_BUILD
$previousDevNumber = $env:CODEX_SESSION_BAR_DEV_BUILD_NUMBER
$buildLock = [IO.File]::Open((Join-Path $buildRoot 'build.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
try {
    $env:CODEX_SESSION_BAR_PUBLISHED_BUILD = if ($Published) { '1' } else { $null }
    $env:CODEX_SESSION_BAR_DEV_BUILD_NUMBER = $null
    if (-not $Published) {
        $logRoot = Join-Path $workspace 'log'
        [IO.Directory]::CreateDirectory($logRoot) | Out-Null
        if ((Get-Item -LiteralPath $logRoot).Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'The build number log must be in the workspace log directory.'
        }
        $counter = Join-Path $logRoot 'session-bar-dev-build-number.txt'
        $last = [long]0
        if (Test-Path -LiteralPath $counter) {
            $entry = Get-Item -LiteralPath $counter
            if ($entry.PSIsContainer -or $entry.Length -gt 32 -or ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
                -not [long]::TryParse([IO.File]::ReadAllText($counter).Trim(), [ref]$last) -or $last -lt 1 -or $last -eq [long]::MaxValue) {
                throw 'Invalid Session Bar development build number.'
            }
        }
        $env:CODEX_SESSION_BAR_DEV_BUILD_NUMBER = ($last + 1).ToString([Globalization.CultureInfo]::InvariantCulture)
    }
    if ($Check) {
        $testRoot = Join-Path $tmpRoot ('csb-t-' + [Guid]::NewGuid().ToString('N').Substring(0, 12))
        [IO.Directory]::CreateDirectory($testRoot) | Out-Null
        try {
            $env:TEMP = $testRoot
            $env:TMP = $testRoot
            $env:TMPDIR = $testRoot
            & (Join-Path $toolchain 'cargo.exe') test --locked --jobs 2 --manifest-path $manifest
            if ($LASTEXITCODE -ne 0) { throw 'Rust tests failed' }
        } finally {
            $env:TEMP = $buildRoot
            $env:TMP = $buildRoot
            $env:TMPDIR = $buildRoot
        }
    }
    & (Join-Path $toolchain 'cargo.exe') build --release --locked --jobs 2 --manifest-path $manifest
    if ($LASTEXITCODE -ne 0) { throw 'Rust build failed' }
    $artifact = Join-Path $env:CARGO_TARGET_DIR 'release/codex-session-bar.exe'
    if (-not $Published) {
        $staged = Join-Path $buildRoot 'dev-build-number.pending'
        [IO.File]::WriteAllText($staged, $env:CODEX_SESSION_BAR_DEV_BUILD_NUMBER + "`n")
        if ($last -eq 0) { [IO.File]::Move($staged, $counter) }
        else { [IO.File]::Replace($staged, $counter, [NullString]::Value) }
        Write-Output ('Development build ' + $env:CODEX_SESSION_BAR_DEV_BUILD_NUMBER)
    }
    if ($NoInstall) {
        Write-Output ('Built ' + $artifact)
    } else {
        $destination = Join-Path $PSScriptRoot 'bin'
        [IO.Directory]::CreateDirectory($destination) | Out-Null
        Copy-Item -LiteralPath $artifact -Destination (Join-Path $destination 'codex-session-bar.exe') -Force
        Write-Output ('Built ' + (Join-Path $destination 'codex-session-bar.exe'))
    }
} finally {
    $env:CODEX_SESSION_BAR_PUBLISHED_BUILD = $previousChannel
    $env:CODEX_SESSION_BAR_DEV_BUILD_NUMBER = $previousDevNumber
    $buildLock.Dispose()
}
