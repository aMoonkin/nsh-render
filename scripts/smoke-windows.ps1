# One real Windows run of the demo with a window capture.
#
# Builds the demo's Windows development host on first use, starts
# `nsh dev --server-only`, launches the host with `NSH_RENDER_CAPTURE` set,
# and waits for the PNG. An SSH session lives in session 0, which has no
# interactive desktop, so the host is launched through a temporary
# interactive scheduled task (`schtasks /IT`) when needed; a script already
# running in the console session launches the host directly.
#
# Exits:
#   0  captured a non-empty PNG
#   1  the run failed (no PNG, the host died, the dev server failed, or the
#      nsh CLI is missing)
#   2  skipped: no interactive desktop session (log in and rerun)
#
# This is a smoke script, not part of scripts/verify.sh: it needs the demo's
# dev server, an interactive desktop session and a few seconds of a real
# window.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke-windows.ps1
#
# Environment overrides: SMOKE_PORT (8899), SMOKE_CAPTURE_AFTER (60),
# SMOKE_HOST_TIMEOUT (180s), SMOKE_DEV_TIMEOUT (1800s for the first build).

[CmdletBinding()]
param(
    [int]$Port = $(if ($env:SMOKE_PORT) { [int]$env:SMOKE_PORT } else { 8899 }),
    [int]$CaptureAfter = $(if ($env:SMOKE_CAPTURE_AFTER) { [int]$env:SMOKE_CAPTURE_AFTER } else { 60 }),
    [int]$HostTimeout = $(if ($env:SMOKE_HOST_TIMEOUT) { [int]$env:SMOKE_HOST_TIMEOUT } else { 180 }),
    [int]$DevTimeout = $(if ($env:SMOKE_DEV_TIMEOUT) { [int]$env:SMOKE_DEV_TIMEOUT } else { 1800 })
)

$ErrorActionPreference = 'Stop'

# An SSH session does not get the rustup shims on PATH, but `nsh dev` builds
# the host with cargo: make the installed toolchain visible when needed.
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargo = Get-ChildItem (Join-Path $env:USERPROFILE '.rustup\toolchains\*\bin\cargo.exe') `
        -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($cargo) { $env:PATH = $cargo.DirectoryName + ';' + $env:PATH }
}

$Root = Split-Path -Parent $PSScriptRoot
$OutDir = Join-Path $Root 'target\verify'
$Png = Join-Path $OutDir 'smoke-windows.png'
$Log = Join-Path $OutDir 'smoke-windows.log'
$DevLog = Join-Path $OutDir 'smoke-windows-dev.log'
$DevErr = Join-Path $OutDir 'smoke-windows-dev.err.log'
$Demo = Join-Path $Root 'examples\dcc-demo'
$HostExe = Join-Path $Demo 'target\debug\nsh-app-nsh-dcc-demo-native-windows-host.exe'
$HostName = 'nsh-app-nsh-dcc-demo-native-windows-host'

function Write-Step([string]$Message) {
    Write-Host ("smoke-windows: {0}" -f $Message)
}

function Find-Nsh {
    $command = Get-Command nsh -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }
    $vendored = Join-Path $Root 'vendor\nsh\target\debug\nsh.exe'
    if (Test-Path -LiteralPath $vendored) { return $vendored }
    return $null
}

function Stop-Tree([System.Diagnostics.Process]$Process) {
    if ($null -eq $Process) { return }
    try { & taskkill.exe /PID $Process.Id /T /F 2>&1 | Out-Null } catch {}
    try { if (-not $Process.HasExited) { $Process.Kill() } } catch {}
}

function Stop-Host {
    Get-Process -Name $HostName -ErrorAction SilentlyContinue |
        ForEach-Object { try { Stop-Process -Id $_.Id -Force } catch {} }
}

# The interactive desktop session: SSH runs in session 0, which cannot show a
# Win32/DirectComposition window. Pick the first explorer.exe outside 0.
function Get-InteractiveSession {
    $shell = Get-Process -Name explorer -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -ne 0 } |
        Select-Object -First 1
    if ($shell) { return $shell.SessionId }
    return $null
}

$nsh = Find-Nsh
if (-not $nsh) {
    Write-Host 'smoke-windows: no nsh CLI (build vendor\nsh or put nsh on PATH)' -ForegroundColor Red
    exit 1
}

$interactiveSession = Get-InteractiveSession
if ($null -eq $interactiveSession) {
    Write-Step 'SKIP: no interactive desktop session (log in on the console and rerun)'
    exit 2
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Remove-Item -LiteralPath $Png, $Log, $DevLog, $DevErr -Force -ErrorAction SilentlyContinue

$devProcess = $null
$taskName = "nsh-smoke-win-$PID"
$launcher = Join-Path $OutDir "smoke-windows-host-$PID.cmd"
$scheduled = $false
$merged = $false

# The dev server's stderr holds the URL, the app's console output and — with
# `-v` — the host's forwarded `log` lines (including `nsh-render-windows`).
# It cannot share a file with the host's own `>>` redirect (Windows opens the
# redirect target without sharing), so keep it separate and append it once
# the server has stopped.
function Merge-DevLog {
    if ($script:merged) { return }
    $script:merged = $true
    if (-not (Test-Path -LiteralPath $Log)) { New-Item -ItemType File -Path $Log | Out-Null }
    foreach ($file in @($DevLog, $DevErr)) {
        if (Test-Path -LiteralPath $file) {
            Get-Content -LiteralPath $file -Encoding UTF8 |
                Add-Content -LiteralPath $Log -Encoding UTF8
        }
    }
}

try {
    # `nsh dev --server-only` serves hosts but builds none, so a checkout that
    # never ran the demo has no Windows host binary. `nsh dev` builds it before
    # launching: start it once and stop as soon as the binary appears.
    if (-not (Test-Path -LiteralPath $HostExe)) {
        Write-Step 'building the Windows dev host (first run)'
        $buildLog = Join-Path $OutDir 'smoke-windows-build.log'
        $build = Start-Process -FilePath $nsh `
            -ArgumentList @('dev', '--port', ($Port + 1), $Demo) `
            -RedirectStandardOutput $buildLog `
            -RedirectStandardError ($buildLog + '.err') `
            -PassThru -WindowStyle Hidden
        $deadline = (Get-Date).AddSeconds($DevTimeout)
        while ((Get-Date) -lt $deadline -and -not (Test-Path -LiteralPath $HostExe)) {
            if ($build.HasExited) { break }
            Start-Sleep -Seconds 2
        }
        Stop-Tree $build
        Stop-Host
        Start-Sleep -Seconds 2
        if (-not (Test-Path -LiteralPath $HostExe)) {
            Write-Host ("smoke-windows: the dev host was not built at {0}" -f $HostExe) -ForegroundColor Red
            if (Test-Path -LiteralPath $buildLog) { Get-Content -LiteralPath $buildLog -Tail 30 }
            exit 1
        }
    }

    Write-Step ("starting the dev server on port {0}" -f $Port)
    $devProcess = Start-Process -FilePath $nsh `
        -ArgumentList @('dev', '-v', '--server-only', '--port', $Port, $Demo) `
        -RedirectStandardOutput $DevLog `
        -RedirectStandardError $DevErr `
        -PassThru -WindowStyle Hidden

    $url = $null
    $deadline = (Get-Date).AddSeconds($DevTimeout)
    while ((Get-Date) -lt $deadline -and -not $url) {
        foreach ($file in @($DevErr, $DevLog)) {
            if (-not (Test-Path -LiteralPath $file)) { continue }
            $match = Select-String -LiteralPath $file -Pattern 'dev server (ws://\S+)' |
                Select-Object -Last 1
            if ($match) { $url = $match.Matches[0].Groups[1].Value; break }
        }
        if (-not $url -and $devProcess.HasExited) {
            Write-Host 'smoke-windows: the dev server exited' -ForegroundColor Red
            foreach ($file in @($DevErr, $DevLog)) {
                if (Test-Path -LiteralPath $file) { Get-Content -LiteralPath $file -Tail 20 }
            }
            exit 1
        }
        if (-not $url) { Start-Sleep -Seconds 1 }
    }
    if (-not $url) {
        Write-Host 'smoke-windows: the dev server did not start' -ForegroundColor Red
        exit 1
    }

    $config = Get-Content -LiteralPath (Join-Path $Demo 'nsh.json') -Raw | ConvertFrom-Json
    $appName = $config.name
    $appId = $config.id

    @(
        '@echo off',
        ('cd /d "{0}"' -f $Demo),
        ('set "NSH_DEV_APP_DIR={0}"' -f $Demo),
        ('set "NSH_RENDER_CAPTURE={0}"' -f $Png),
        ('set "NSH_RENDER_CAPTURE_AFTER={0}"' -f $CaptureAfter),
        'set "RUST_LOG=info"',
        ('"{0}" --dev-server "{1}" --name "{2} (smoke)" --app-id "{3}" --window-size 900x700 >> "{4}" 2>&1' -f $HostExe, $url, $appName, $appId, $Log)
    ) | Set-Content -LiteralPath $launcher -Encoding ASCII

    $currentSession = (Get-Process -Id $PID).SessionId
    if ($currentSession -eq $interactiveSession) {
        Write-Step ("launching {0} on the interactive desktop ({1})" -f $appName, $url)
        # The launcher owns the capture environment so the direct and scheduled
        # paths behave identically; `Start-Process` runs it in this session.
        Start-Process -FilePath $env:ComSpec -ArgumentList @('/c', $launcher) -WindowStyle Hidden | Out-Null
    } else {
        Write-Step ("launching {0} in desktop session {1} via schtasks ({2})" -f $appName, $interactiveSession, $url)
        & schtasks.exe /Create /TN $taskName /TR $launcher /SC ONCE /ST 23:59 /IT /F 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Host 'smoke-windows: could not create the interactive task' -ForegroundColor Red
            exit 1
        }
        $scheduled = $true
        & schtasks.exe /Run /TN $taskName 2>&1 | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Host 'smoke-windows: could not run the interactive task' -ForegroundColor Red
            exit 1
        }
    }

    $deadline = (Get-Date).AddSeconds($HostTimeout)
    $seenHost = $false
    while ((Get-Date) -lt $deadline) {
        if ((Test-Path -LiteralPath $Png) -and (Get-Item -LiteralPath $Png).Length -gt 0) {
            $bytes = (Get-Item -LiteralPath $Png).Length
            Write-Step ("captured {0} bytes to {1}" -f $bytes, $Png)
            exit 0
        }
        # The launcher's process is the host itself: once it has been seen and
        # is gone, no capture is coming.
        if (Get-Process -Name $HostName -ErrorAction SilentlyContinue) {
            $seenHost = $true
        } elseif ($seenHost) {
            break
        }
        Start-Sleep -Seconds 1
    }

    if ((Test-Path -LiteralPath $Png) -and (Get-Item -LiteralPath $Png).Length -gt 0) {
        $bytes = (Get-Item -LiteralPath $Png).Length
        Write-Step ("captured {0} bytes to {1}" -f $bytes, $Png)
        exit 0
    }
    Write-Host ("smoke-windows: no capture after {0}s (log: {1})" -f $HostTimeout, $Log) -ForegroundColor Red
    if (Test-Path -LiteralPath $Log) { Get-Content -LiteralPath $Log -Tail 20 }
    if (Test-Path -LiteralPath $DevErr) { Get-Content -LiteralPath $DevErr -Tail 20 }
    exit 1
} finally {
    if ($scheduled) {
        & schtasks.exe /Delete /TN $taskName /F 2>&1 | Out-Null
    }
    Stop-Host
    Stop-Tree $devProcess
    Start-Sleep -Milliseconds 500
    Merge-DevLog
    Remove-Item -LiteralPath $launcher, $DevLog, $DevErr -Force -ErrorAction SilentlyContinue
}
