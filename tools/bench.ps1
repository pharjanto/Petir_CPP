# Fixed-depth bench over a position list (default: the 360 bench positions),
# one engine process, new game and empty hash before every position.
# Prints one line per position and the totals; -Out also writes them to a file.
#
#   powershell -File tools/bench.ps1 -Exe path\petir64.exe [-DepthOffset 0] [-Hash 16] [-Out file.txt]
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [int]$DepthOffset = 0,
    [int]$Hash = 16,
    [string]$Positions = "",
    [string]$Out = ""
)
$ErrorActionPreference = 'Stop'
if (-not $Positions) { $Positions = Join-Path $PSScriptRoot 'eval_diff/bench-games.json' }
$suite = Get-Content $Positions -Raw | ConvertFrom-Json
$startInfo = New-Object Diagnostics.ProcessStartInfo (Resolve-Path $Exe)
$startInfo.WorkingDirectory = Split-Path (Resolve-Path $Exe)
$startInfo.UseShellExecute = $false
$startInfo.RedirectStandardInput = $true
$startInfo.RedirectStandardOutput = $true
# A fresh PowerShell's UTF-8 console encoding writes a byte-order mark into the
# engine's stdin as soon as it starts, which turns "uci" into an unknown command.
[Console]::InputEncoding = New-Object Text.UTF8Encoding $false
$engine = [Diagnostics.Process]::Start($startInfo)

function Send([string]$line) { $engine.StandardInput.WriteLine($line) }
function ReadUntil([string]$prefix) {
    $lines = @()
    while ($true) {
        $line = $engine.StandardOutput.ReadLine()
        if ($null -eq $line) { throw "engine exited (last lines: $($lines[-3..-1] -join ' / '))" }
        $lines += $line
        if ($line.StartsWith($prefix)) { return $lines }
    }
}

Send 'uci'; $null = ReadUntil 'uciok'
Send "setoption name Hash value $Hash"
Send 'setoption name OwnBook value false'
$results = @()
$totalNodes = 0; $totalMs = 0
foreach ($entry in $suite) {
    $name, $group, $position, $depth = $entry
    Send 'ucinewgame'
    Send "position $position"
    Send 'isready'; $null = ReadUntil 'readyok'
    Send "go depth $($depth + $DepthOffset)"
    $lines = ReadUntil 'bestmove'
    $info = $lines | Where-Object { $_ -match ' nodes \d+' } | Select-Object -Last 1
    $nodes = [int64]([regex]::Match($info, ' nodes (\d+)').Groups[1].Value)
    $ms = [int64]([regex]::Match($info, ' time (\d+)').Groups[1].Value)
    $score = [regex]::Match($info, ' score (cp|mate) (-?\d+)').Value.Trim()
    $best = ($lines[-1] -split ' ')[1]
    $totalNodes += $nodes; $totalMs += $ms
    $results += "{0} {1} nodes {2} ms {3} {4}" -f $name, $best, $nodes, $ms, $score
}
Send 'quit'
$engine.WaitForExit(5000) | Out-Null
$results += "total: {0} positions, {1} nodes, {2} ms, {3:N0} knps" -f $suite.Count, $totalNodes, $totalMs, ($totalNodes / [Math]::Max(1, $totalMs))
if ($Out) { $results | Set-Content -Encoding ascii $Out }
$results[-1]
