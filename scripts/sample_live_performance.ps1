[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Output,
    [string]$PresentMon,
    [ValidateSet('static', 'animations', 'client-disconnected', 'baselib', 'vanilla')]
    [string]$Scenario = 'static',
    [ValidateSet('hidden', 'panel', 'highlights', 'full')]
    [string[]]$Modes = @('hidden', 'panel', 'highlights', 'full'),
    [ValidateRange(10, 60)][int]$Seconds = 15,
    [ValidateRange(1, 10)][int]$Repeats = 3
)
$ErrorActionPreference = 'Stop'
$game = Get-Process -Name SlayTheSpire2
if (@($game).Count -ne 1) { throw 'Expected one running game process.' }
$gameLog = Join-Path $env:APPDATA 'SlayTheSpire2\logs\godot.log'
if (!(Test-Path -LiteralPath $gameLog)) { throw 'The focus-aware game log is unavailable.' }
if (!('SpireMindPerf.Foreground' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

namespace SpireMindPerf {
    public static class Foreground {
        [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();
        [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);

        public static uint ProcessId() {
            GetWindowThreadProcessId(GetForegroundWindow(), out uint pid);
            return pid;
        }
    }
}
'@
}
$profile = Join-Path ([IO.Path]::GetTempPath()) 'SpireMind-profile'
$null = New-Item -ItemType Directory -Path $profile -Force
if (Test-Path -LiteralPath $Output) { throw 'Choose a new output directory.' }
$outputPath = (New-Item -ItemType Directory -Path $Output).FullName
$hasObserver = $Scenario -notin @('baselib', 'vanilla')
if (!$hasObserver) {
    if (!$PresentMon) { throw 'The external-only baselines require PresentMon.' }
    $Modes = @('hidden')
}
if ($Scenario -eq 'client-disconnected') { $Modes = @('hidden') }

function Get-OptionalClient {
    Get-Process -Name spiremind -ErrorAction SilentlyContinue | Select-Object -First 1
}

for ($round = 0; $round -lt $Repeats; $round++) {
    for ($step = 0; $step -lt $Modes.Count; $step++) {
        $mode = $Modes[($step + $round) % $Modes.Count]
        $name = '{0:D2}-{1}-{2}' -f ($round + 1), $Scenario, $mode
        $id = [Guid]::NewGuid().ToString('N')
        $result = Join-Path $profile "$id.json"
        $focused = [SpireMindPerf.Foreground]::ProcessId() -eq $game.Id
        $logOffset = (Get-Item -LiteralPath $gameLog).Length
        if ($hasObserver) {
            $handoff = Join-Path $profile "$id.tmp"
            [IO.File]::WriteAllText($handoff, "$id $mode $Seconds")
            [IO.File]::Move($handoff, (Join-Path $profile 'request.txt'), $true)
        }
        Start-Sleep -Milliseconds 2600
        $game.Refresh()
        $cpu = $game.TotalProcessorTime.TotalMilliseconds
        $cli = Get-OptionalClient
        $clientCpu = if ($cli) { $cli.TotalProcessorTime.TotalMilliseconds }
        $timer = [Diagnostics.Stopwatch]::StartNew()
        if ($PresentMon) {
            & $PresentMon --process_id $game.Id --timed $Seconds --terminate_after_timed --no_console_stats `
                --no_track_input --v1_metrics --qpc_time --output_file (Join-Path $outputPath "$name.csv")
        } else {
            Start-Sleep -Seconds $Seconds
        }
        $elapsed = $timer.Elapsed.TotalMilliseconds
        $focusedAtEnd = [SpireMindPerf.Foreground]::ProcessId() -eq $game.Id
        $log = [IO.File]::Open($gameLog, 'Open', 'Read', [IO.FileShare]'ReadWrite, Delete')
        try {
            $log.Position = $logOffset
            $reader = [IO.StreamReader]::new($log)
            $lostFocus = $reader.ReadToEnd().Contains('Limiting background FPS')
        } finally {
            $log.Dispose()
        }
        $remainedFocused = $focused -and $focusedAtEnd -and !$lostFocus
        $game.Refresh()
        if ($cli) { $cli.Refresh() }
        $summary = @{
            valid_foreground = $remainedFocused
            game_cpu_percent_one_core = ($game.TotalProcessorTime.TotalMilliseconds - $cpu) * 100 / $elapsed
            client_cpu_percent_one_core = if ($cli -and !$cli.HasExited) {
                ($cli.TotalProcessorTime.TotalMilliseconds - $clientCpu) * 100 / $elapsed
            }
        }
        if (!$remainedFocused) {
            Write-Warning "$name lost foreground focus. Exclude it from FPS comparisons."
        }
        if ($hasObserver) {
            $deadline = [DateTime]::UtcNow.AddSeconds(4)
            while (!(Test-Path -LiteralPath $result) -and [DateTime]::UtcNow -lt $deadline) {
                Start-Sleep -Milliseconds 200
            }
            if (!(Test-Path -LiteralPath $result)) { throw "Observer did not complete $name." }
            $summary.observer = Get-Content -LiteralPath $result -Raw | ConvertFrom-Json
            if ($Scenario -eq 'static' -and (!$summary.observer.initial_connected -or
                    $null -eq $summary.observer.initial_state -or $summary.observer.state_changes -ne 0)) {
                Write-Warning "$name was not a stable connected recommendation. Keep it separate from paired samples."
            }
        }
        $summary | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath (Join-Path $outputPath "$name.json") -Encoding utf8NoBOM
        Write-Output "Completed $name."
    }
}
