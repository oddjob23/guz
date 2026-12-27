param(
    [switch]$SkipBuild,
    [switch]$SkipTests,
    [switch]$SkipSmoke,
    [string]$Label = "snapshot"
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

try {
    # Remap local user & repo paths out of panic metadata inside the release binary.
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

    if (-not $SkipBuild) {
        Write-Host "==> Building release binary..." -ForegroundColor Cyan
        cargo build --release --locked
        if ($LASTEXITCODE -ne 0) {
            cargo build --release
            if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        }
    }

    $exe = Join-Path $root 'target\x86_64-pc-windows-msvc\release\guz.exe'
    if (-not (Test-Path $exe)) {
        $exe = Join-Path $root 'target\release\guz.exe'
    }
    if (-not (Test-Path $exe)) {
        throw "Release binary not found at $exe"
    }

    $exeBytes = (Get-Item $exe).Length
    $exeKb = [math]::Round($exeBytes / 1024, 1)
    $exeMb = [math]::Round($exeBytes / 1MB, 3)

    # Pure PowerShell PE section parser (zero external tools required)
    $bytes = [System.IO.File]::ReadAllBytes($exe)
    $peOffset = [System.BitConverter]::ToInt32($bytes, 0x3C)
    $numSections = [System.BitConverter]::ToUInt16($bytes, $peOffset + 6)
    $optHeaderSize = [System.BitConverter]::ToUInt16($bytes, $peOffset + 20)
    $sectionOffset = $peOffset + 24 + $optHeaderSize
    $sections = @{}
    for ($i = 0; $i -lt $numSections; $i++) {
        $off = $sectionOffset + ($i * 40)
        $name = [System.Text.Encoding]::ASCII.GetString($bytes, $off, 8).TrimEnd([char]0)
        $rawSize = [System.BitConverter]::ToUInt32($bytes, $off + 16)
        $sections[$name] = $rawSize
    }
    $secSummary = ($sections.GetEnumerator() | Sort-Object Value -Descending | ForEach-Object { "$($_.Key)=$([math]::Round($_.Value / 1024, 1))KB" }) -join ', '
    Write-Host "==> guz.exe: $exeBytes bytes ($exeKb KB / $exeMb MB) [$secSummary]" -ForegroundColor Green

    if (-not $SkipTests) {
        Write-Host "==> Running release unit tests..." -ForegroundColor Cyan
        cargo test --release
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    $smoke = $null
    $latestJson = Join-Path $root 'perf\latest.json'
    if (-not $SkipSmoke) {
        Write-Host "==> Running guz.exe --perf-smoke..." -ForegroundColor Cyan
        if (Test-Path $latestJson) { Remove-Item $latestJson -Force }
        $proc = Start-Process -FilePath $exe -ArgumentList '--perf-smoke', '--out', $latestJson -Wait -PassThru -WindowStyle Hidden
        if ($proc.ExitCode -ne 0) {
            Write-Warning "guz.exe --perf-smoke exited with code $($proc.ExitCode)"
        }
        if (Test-Path $latestJson) {
            $smoke = Get-Content $latestJson -Raw | ConvertFrom-Json
            $activeWsStr = if ($null -ne $smoke.active_working_set_mb) { " | ActiveWS=$($smoke.active_working_set_mb)MB" } else { "" }
            $initStr = if ($null -ne $smoke.startup_warmup_ms) { " | Init=$($smoke.startup_warmup_ms)ms" } else { "" }
            $warmStr = if ($null -ne $smoke.warm_wake_ms) { " | WarmWake=$($smoke.warm_wake_ms)ms" } else { "" }
            $idxStr = if ($null -ne $smoke.indexer_startup_ms) { " | Idx=$($smoke.indexer_startup_ms)ms" } else { "" }
            Write-Host "==> Smoke: FPS=$($smoke.fps) | p95=$($smoke.p95_ms)ms | p99=$($smoke.p99_ms)ms | jank=$($smoke.jank_frames) | IdleWS=$($smoke.working_set_mb)MB$activeWsStr | Priv=$($smoke.private_mb)MB | IdleCPU=$($smoke.idle_cpu_percent)% | Wake=$($smoke.wake_to_frame_ms)ms$warmStr$initStr$idxStr | Query=$($smoke.query_us)us" -ForegroundColor Green
        }
    }

    # Budget checks against PERF_BUDGETS.md
    $violations = @()
    if ($exeBytes -gt 1572864) { $violations += "EXE > 1.5 MB ceiling ($exeMb MB)" }
    elseif ($exeBytes -gt 1153434) { $violations += "EXE > 1.1 MB target ($exeMb MB)" }

    if ($smoke) {
        if ($smoke.working_set_mb -gt 20.0) { $violations += "RAM WS > 20 MB ceiling ($($smoke.working_set_mb) MB)" }
        elseif ($smoke.working_set_mb -gt 14.0) { $violations += "RAM WS > 14 MB target ($($smoke.working_set_mb) MB)" }
        if ($smoke.idle_cpu_percent -gt 0.05) { $violations += "Idle CPU > 0.05% ($($smoke.idle_cpu_percent)%)" }
        if ($smoke.wake_to_frame_ms -gt 20.0) { $violations += "Wake > 20 ms ($($smoke.wake_to_frame_ms) ms)" }
        if ($smoke.query_us -gt 5000.0) { $violations += "Query > 5 ms ($($smoke.query_us) us)" }
        if ($smoke.fps -gt 0 -and $smoke.fps -lt 60.0) { $violations += "FPS < 60 ($($smoke.fps))" }
    }

    $histPath = Join-Path $root 'perf\HISTORY.md'
    if (-not (Test-Path $histPath)) {
        @(
            '# Guz Performance History',
            '',
            '| Timestamp (UTC) | Label | EXE (KB) | Sections | WS (MB) | Priv (MB) | Idle CPU% | Wake (ms) | Query (us) | FPS | p95 (ms) | p99 (ms) | Jank | Status |',
            '| :--- | :--- | ---: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |'
        ) | Set-Content -Path $histPath -Encoding UTF8
    }

    $ts = (Get-Date).ToUniversalTime().ToString('yyyy-MM-dd HH:mm:ss')
    $notes = @()
    if ($smoke -and $null -ne $smoke.active_working_set_mb -and $smoke.active_working_set_mb -gt 0) {
        $notes += "ActiveWS=$($smoke.active_working_set_mb)MB"
    }
    if ($smoke -and $null -ne $smoke.warm_wake_ms -and $smoke.warm_wake_ms -gt 0) {
        $notes += "WarmWake=$($smoke.warm_wake_ms)ms"
    }
    if ($smoke -and $null -ne $smoke.startup_warmup_ms -and $smoke.startup_warmup_ms -gt 0) {
        $notes += "Init=$($smoke.startup_warmup_ms)ms"
    }
    $noteSuffix = if ($notes.Count -gt 0) { " (" + ($notes -join ', ') + ")" } else { "" }
    $status = if ($violations.Count -eq 0) { "PASS$noteSuffix" } else { 'WARN: ' + ($violations -join '; ') + $noteSuffix }
    $wsCol = if ($smoke) { $smoke.working_set_mb } else { '-' }
    $prCol = if ($smoke) { $smoke.private_mb } else { '-' }
    $cpuCol = if ($smoke) { $smoke.idle_cpu_percent } else { '-' }
    $wkCol = if ($smoke) { $smoke.wake_to_frame_ms } else { '-' }
    $qCol = if ($smoke) { $smoke.query_us } else { '-' }
    $fpsCol = if ($smoke) { $smoke.fps } else { '-' }
    $p95Col = if ($smoke) { $smoke.p95_ms } else { '-' }
    $p99Col = if ($smoke) { $smoke.p99_ms } else { '-' }
    $jkCol = if ($smoke) { $smoke.jank_frames } else { '-' }

    $row = "| $ts | $Label | $exeKb | ``$secSummary`` | $wsCol | $prCol | $cpuCol | $wkCol | $qCol | $fpsCol | $p95Col | $p99Col | $jkCol | $status |"
    Add-Content -Path $histPath -Value $row -Encoding UTF8

    if ($violations.Count -gt 0) {
        Write-Warning ("Budget warnings: " + ($violations -join '; '))
    } else {
        Write-Host "==> All performance budgets PASS!" -ForegroundColor Green
    }
}
finally {
    Pop-Location
}
