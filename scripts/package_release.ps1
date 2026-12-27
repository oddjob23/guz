param(
    [switch]$Build
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

try {
    # Read version from [package] section of Cargo.toml
    $cargoTomlPath = Join-Path $root 'Cargo.toml'
    if (-not (Test-Path -LiteralPath $cargoTomlPath)) {
        throw "Cargo.toml not found at $cargoTomlPath"
    }
    $cargoLines = Get-Content -LiteralPath $cargoTomlPath
    $inPackage = $false
    $version = $null
    foreach ($line in $cargoLines) {
        $trimmed = $line.Trim()
        if ($trimmed -match '^\[(.+)\]$') {
            $inPackage = ($Matches[1] -eq 'package')
            continue
        }
        if ($inPackage -and $trimmed -match '^version\s*=\s*"([^"]+)"') {
            $version = $Matches[1]
            break
        }
    }
    if ([string]::IsNullOrWhiteSpace($version)) {
        throw "Could not parse package version from $cargoTomlPath"
    }

    if ($Build) {
        $userProf = $env:USERPROFILE
        $remapFlags = @(
            "-C", "target-feature=+crt-static",
            "-C", "link-arg=/OPT:REF",
            "-C", "link-arg=/OPT:ICF",
            "-C", "link-arg=/DEBUG:NONE",
            "--remap-path-prefix=$root=/src"
        )
        if ($userProf) {
            $remapFlags += "--remap-path-prefix=$userProf=/u"
        }
        $env:RUSTFLAGS = ($remapFlags -join ' ')

        Write-Host "==> Building release binary..." -ForegroundColor Cyan
        cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            cargo build --release
            if ($LASTEXITCODE -ne 0) {
                exit $LASTEXITCODE
            }
        }
    }

    $exeCandidates = @(
        (Join-Path $root 'target\x86_64-pc-windows-msvc\release\guz.exe'),
        (Join-Path $root 'target\release\guz.exe')
    )
    $exePath = $null
    foreach ($candidate in $exeCandidates) {
        if (Test-Path -LiteralPath $candidate) {
            $exePath = $candidate
            break
        }
    }
    if (-not $exePath) {
        throw "Release binary not found. Checked: $($exeCandidates -join ', '). Re-run with -Build to compile it."
    }

    $requiredFiles = @('README.md', 'CONTRIBUTING.md', 'LICENSE', 'PERF_BUDGETS.md')
    foreach ($fileName in $requiredFiles) {
        $fullPath = Join-Path $root $fileName
        if (-not (Test-Path -LiteralPath $fullPath)) {
            throw "Required release file missing: $fullPath"
        }
    }
    $profilesSrc = Join-Path $root 'profiles'
    if (-not (Test-Path -LiteralPath $profilesSrc -PathType Container)) {
        throw "Required profiles directory missing: $profilesSrc"
    }

    $packageName = "guz-v$version-win64"
    $distDir = Join-Path $root 'dist'
    $stageDir = Join-Path $distDir $packageName
    $zipPath = Join-Path $distDir "$packageName.zip"
    $sumsPath = Join-Path $distDir 'SHA256SUMS.txt'

    if (-not (Test-Path -LiteralPath $distDir)) {
        New-Item -ItemType Directory -Path $distDir -Force | Out-Null
    }
    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null

    Write-Host "==> Staging $packageName..." -ForegroundColor Cyan
    Copy-Item -LiteralPath $exePath -Destination (Join-Path $stageDir 'guz.exe') -Force
    foreach ($fileName in $requiredFiles) {
        Copy-Item -LiteralPath (Join-Path $root $fileName) -Destination (Join-Path $stageDir $fileName) -Force
    }
    Copy-Item -LiteralPath $profilesSrc -Destination (Join-Path $stageDir 'profiles') -Recurse -Force

    Write-Host "==> Compressing to $zipPath..." -ForegroundColor Cyan
    Compress-Archive -Path $stageDir -DestinationPath $zipPath -Force

    Write-Host "==> Generating SHA-256 checksums..." -ForegroundColor Cyan
    $zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $exeHash = (Get-FileHash -LiteralPath (Join-Path $stageDir 'guz.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
    $sumLines = @(
        "$zipHash  $packageName.zip",
        "$exeHash  $packageName/guz.exe"
    )
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllLines($sumsPath, $sumLines, $utf8NoBom)

    $zipBytes = (Get-Item -LiteralPath $zipPath).Length
    $exeBytes = (Get-Item -LiteralPath (Join-Path $stageDir 'guz.exe')).Length
    Write-Host "==> Packaged successfully!" -ForegroundColor Green
    Write-Host "    Stage: $stageDir"
    Write-Host "    EXE:   $([math]::Round($exeBytes / 1KB, 1)) KB ($exeBytes bytes)"
    Write-Host "    ZIP:   $zipPath ($([math]::Round($zipBytes / 1KB, 1)) KB)"
    Write-Host "    Sums:  $sumsPath"
}
finally {
    Pop-Location
}
