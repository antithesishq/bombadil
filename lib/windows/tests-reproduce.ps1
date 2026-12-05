#!/usr/bin/env pwsh
# Runs a browser test, then runs the `--reproduce` command that the CLI prints
# for it. The command is executed by cmd.exe with nothing but the binary name
# substituted, so paths and header values with spaces and shell metacharacters
# must survive the quoting.
#
# Usage: tests-reproduce.ps1 -Bombadil <bombadil.exe>

param(
    [Parameter(Mandatory = $true)]
    [string] $Bombadil
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$bombadil = (Resolve-Path -LiteralPath $Bombadil).Path
$work = Join-Path ([System.IO.Path]::GetTempPath()) (
    "bombadil-reproduce-" + [Guid]::NewGuid().ToString("N")
)
# A directory name with a space and cmd.exe metacharacters exercises quoting.
$fixture = Join-Path $work "fixture dir & 'quoted'"
New-Item -ItemType Directory -Path $fixture -Force | Out-Null

$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$index = Join-Path $repo (
    "lib/bombadil-browser-integration-tests/tests/console-error/index.html"
)
# The violation gives the run states and actions worth recording; a clean run
# that only reaches a time limit can produce a trace with no states.
$spec = Join-Path $fixture "violation.ts"
[System.IO.File]::WriteAllText(
    $spec,
    @'
import { always } from "@antithesishq/bombadil";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
export const violated = always(() => false);
'@
)

function Invoke-Bombadil {
    param([string[]] $Arguments, [int] $TimeoutSeconds = 120)
    $info = [System.Diagnostics.ProcessStartInfo]::new($bombadil)
    foreach ($argument in $Arguments) {
        $info.ArgumentList.Add($argument)
    }
    $info.WorkingDirectory = $work
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($info)
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        $process.Kill($true)
        throw "bombadil timed out"
    }
    [pscustomobject]@{
        ExitCode = $process.ExitCode
        Output = $stdout.Result + $stderr.Result
    }
}

Push-Location $work
try {
    $trace = Join-Path $work "original.bin"
    $header = "X-Repro=a value with spaces & 'quotes' and ^carets"
    $result = Invoke-Bombadil @(
        "browser", "test", ([System.Uri]::new($index)).AbsoluteUri, $spec,
        "--headless", "--no-sandbox",
        "--header", $header,
        "--exit-on-violation",
        "--time-limit", "30s",
        "--output-path", $trace
    )
    if ($result.ExitCode -ne 2) {
        Write-Host $result.Output
        throw "the original run exited with $($result.ExitCode), expected 2"
    }

    $plain = $result.Output -replace "`e\[[0-9;]*[A-Za-z]", ""
    $match = [regex]::Match(
        $plain,
        "(?ms)Reproduce this test using:\s*\r?\n\s*\r?\n\s*(bombadil .+?)\r?\n"
    )
    if (-not $match.Success) {
        Write-Host $plain
        throw "the CLI did not print a reproduce command"
    }
    $command = $match.Groups[1].Value.Trim()
    Write-Host "printed: $command"

    if ($command -notmatch "`"$([regex]::Escape($trace))`"") {
        throw "the trace path is not quoted in the printed command"
    }

    $cmd = "`"$bombadil`"" + $command.Substring("bombadil".Length)
    $runner = [System.Diagnostics.ProcessStartInfo]::new("cmd.exe")
    $runner.Arguments = "/d /s /c `"$cmd`""
    $runner.WorkingDirectory = $work
    $runner.UseShellExecute = $false
    $runner.RedirectStandardOutput = $true
    $runner.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($runner)
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit(180000)) {
        $process.Kill($true)
        throw "the reproduce command timed out"
    }
    $output = $stdout.Result + $stderr.Result
    Write-Host $output
    if ($process.ExitCode -ne 2) {
        throw "the reproduce command exited with $($process.ExitCode), expected 2"
    }
    if ($output -notmatch "reproduction finished") {
        throw "the reproduce command did not finish the recorded run"
    }
    Write-Host "ok    the printed reproduce command runs unchanged in cmd.exe"
}
finally {
    Pop-Location
    Write-Host "reproduce test output kept in $work"
}
