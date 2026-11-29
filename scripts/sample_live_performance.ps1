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
                --no_track_input --v1_metrics --output_file (Join-Path $outputPath "$name.csv")
        } else {
            Start-Sleep -Seconds $Seconds
        }
        $elapsed = $timer.Elapsed.TotalMilliseconds
        $game.Refresh()
        if ($cli) { $cli.Refresh() }
        $summary = @{
            game_cpu_percent_one_core = ($game.TotalProcessorTime.TotalMilliseconds - $cpu) * 100 / $elapsed
            client_cpu_percent_one_core = if ($cli -and !$cli.HasExited) {
                ($cli.TotalProcessorTime.TotalMilliseconds - $clientCpu) * 100 / $elapsed
            }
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
