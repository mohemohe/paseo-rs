param(
    [string]$Version = $env:VERSION,
    [string]$OutputDir = $env:OUTPUT_DIR
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ([string]::IsNullOrWhiteSpace($Version)) {
    throw 'Version is required (pass -Version or set VERSION).'
}
if ($Version -notmatch '^[0-9A-Za-z._-]+$') {
    throw "Version contains unsupported characters: $Version"
}

$ProjectRoot = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutputDir)) {
    $OutputDir = Join-Path $ProjectRoot 'dist/release/windows'
}

$TargetTriple = 'x86_64-pc-windows-msvc'
$AppName = 'Paseo.rs'
$LicensePath = Join-Path $ProjectRoot 'LICENSE'
$NoticesPath = Join-Path $ProjectRoot 'docs/third-party-notices.md'

if (-not (Test-Path -LiteralPath $LicensePath -PathType Leaf)) {
    throw "Missing license file: $LicensePath"
}
if (-not (Test-Path -LiteralPath $NoticesPath -PathType Leaf)) {
    throw "Missing third-party notices: $NoticesPath"
}

Push-Location $ProjectRoot
try {
    Write-Host '==> Reading Cargo metadata'
    $metadataJson = cargo metadata --format-version 1 --no-deps --locked
    if ($LASTEXITCODE -ne 0) {
        throw "cargo metadata failed with exit code $LASTEXITCODE"
    }
    $targetDir = (($metadataJson -join "`n") | ConvertFrom-Json).target_directory
    if ([string]::IsNullOrWhiteSpace($targetDir)) {
        throw 'Could not read target_directory from cargo metadata.'
    }

    Write-Host "==> Building release binaries for $TargetTriple"
    cargo build `
        --locked `
        --release `
        --target $TargetTriple `
        -p paseo-desktop-app `
        -p paseo-cli `
        -p paseo-plugin-runtime `
        --bin paseo-desktop `
        --bin paseo-rs `
        --bin paseo-plugin-host
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }

    $binDir = Join-Path $targetDir "$TargetTriple/release"
    $binaries = @('paseo-desktop.exe', 'paseo-rs.exe', 'paseo-plugin-host.exe')
    foreach ($bin in $binaries) {
        $binPath = Join-Path $binDir $bin
        if (-not (Test-Path -LiteralPath $binPath -PathType Leaf)) {
            throw "Built executable not found: $binPath"
        }
    }

    $stagingDir = Join-Path ([System.IO.Path]::GetTempPath()) ("paseo-windows-release-" + [System.Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $stagingDir | Out-Null
    try {
        $archiveStem = "$AppName-$Version-windows-x86_64"
        $zipName = "$archiveStem.zip"
        $packageDir = Join-Path $stagingDir $archiveStem
        New-Item -ItemType Directory -Force -Path $packageDir | Out-Null

        Write-Host "==> Packaging $zipName"
        foreach ($bin in $binaries) {
            Copy-Item -LiteralPath (Join-Path $binDir $bin) -Destination (Join-Path $packageDir $bin) -Force
        }
        Copy-Item -LiteralPath $LicensePath -Destination (Join-Path $packageDir 'LICENSE') -Force
        Copy-Item -LiteralPath $NoticesPath -Destination (Join-Path $packageDir 'third-party-notices.md') -Force

        $zipPath = Join-Path $stagingDir $zipName
        Compress-Archive -Path $packageDir -DestinationPath $zipPath -CompressionLevel Optimal

        $hash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        $sumPath = Join-Path $stagingDir 'SHA256SUMS.txt'
        [System.IO.File]::WriteAllText($sumPath, "$hash  $zipName`n", [System.Text.UTF8Encoding]::new($false))

        New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
        Copy-Item -LiteralPath $zipPath -Destination (Join-Path $OutputDir $zipName) -Force
        Copy-Item -LiteralPath $sumPath -Destination (Join-Path $OutputDir 'SHA256SUMS.txt') -Force
        Write-Host "`nRelease artifacts: $OutputDir"
    } finally {
        if (Test-Path -LiteralPath $stagingDir) {
            Remove-Item -LiteralPath $stagingDir -Recurse -Force
        }
    }
} finally {
    Pop-Location
}
