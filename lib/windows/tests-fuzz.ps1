#!/usr/bin/env pwsh
# Fuzz tests for the Windows binary: browser and terminal, with parallelism,
# plus the trace output of the recorded violations.
#
# Usage: tests-fuzz.ps1 -Bombadil <bombadil.exe>

param(
    [Parameter(Mandatory = $true)]
    [string] $Bombadil
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$bombadil = (Resolve-Path -LiteralPath $Bombadil).Path
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$work = Join-Path ([System.IO.Path]::GetTempPath()) (
    "bombadil-fuzz-" + [Guid]::NewGuid().ToString("N")
)
New-Item -ItemType Directory -Path $work -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $work "fuzz-test-output") `
    -Force | Out-Null
Push-Location $work

$failures = 0

function Invoke-Bombadil {
    param([string[]] $Arguments, [int] $TimeoutSeconds = 300)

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
        throw "bombadil $($Arguments -join ' ') timed out"
    }
    [pscustomobject]@{
        ExitCode = $process.ExitCode
        Output = $stdout.Result + $stderr.Result
    }
}

function Check {
    param([bool] $Condition, [string] $Message)
    if ($Condition) {
        Write-Host "ok    $Message"
    }
    else {
        Write-Host "FAIL  $Message"
        $script:failures++
    }
}

function Find-Trace {
    param([string] $Regex)
    Get-ChildItem -Path (Join-Path $work "fuzz-test-output") -File |
        Where-Object { $_.Name -match $Regex } |
        Sort-Object LastWriteTime -Descending
}

try {
    $clean = Invoke-Bombadil @(
        "browser", "fuzz", "--headless", "--no-sandbox",
        "--parallelism", "2",
        "--time-limit-fuzz", "20s",
        "--time-limit-run", "5s",
        "--output-path", "fuzz-test-output/clean.bin",
        (Join-Path $repo "lib/bombadil-browser-integration-tests/tests/links/a.html")
    )
    Check ($clean.ExitCode -eq 0) `
        "browser fuzz without violations exits 0 (got $($clean.ExitCode))"
    if ($clean.ExitCode -ne 0) {
        Write-Host $clean.Output
    }
    Check (Test-Path "fuzz-test-output/clean-0.bin") `
        "browser fuzz writes a trace for each parallel run"

    $violation = Invoke-Bombadil @(
        "browser", "fuzz", "--headless", "--no-sandbox",
        "--parallelism", "2",
        "--exit-on-violation",
        "--time-limit-fuzz", "1m",
        "--time-limit-run", "10s",
        "--output-path", "fuzz-test-output/violation.bin",
        (Join-Path $repo "lib/bombadil-browser-integration-tests/tests/console-error/index.html")
    )
    Check ($violation.ExitCode -eq 2) `
        "browser fuzz with a violation exits 2 (got $($violation.ExitCode))"
    if ($violation.ExitCode -ne 2) {
        Write-Host $violation.Output
    }
    $traces = @(Find-Trace '^violation-\d+\.bin$')
    Check ($traces.Count -gt 0) "browser fuzz names a violating run"
    # The campaign writes one trace per run, and not every run needs to have
    # found the violation. At least one of them must show it.
    $found = $false
    foreach ($trace in $traces) {
        $shown = Invoke-Bombadil @("trace", $trace.FullName)
        if ($shown.Output -match "violated") {
            $found = $true
            break
        }
    }
    Check $found "browser fuzz trace reports the violation"

    $terminalClean = Invoke-Bombadil @(
        "terminal", "fuzz",
        "--time-limit-fuzz", "10s",
        "--time-limit-run", "2s",
        "--output-path", "fuzz-test-output/terminal-clean.bin",
        "--", "cmd"
    )
    Check ($terminalClean.ExitCode -eq 0) `
        "terminal fuzz without violations exits 0 (got $($terminalClean.ExitCode))"
    if ($terminalClean.ExitCode -ne 0) {
        Write-Host $terminalClean.Output
    }
    Check (Test-Path "fuzz-test-output/terminal-clean-0.bin") `
        "terminal fuzz writes a trace"

    $terminalViolation = Invoke-Bombadil @(
        "terminal", "fuzz",
        "--exit-on-violation",
        "--time-limit-fuzz", "1m",
        "--time-limit-run", "2s",
        "--output-path", "fuzz-test-output/terminal-violation.bin",
        "--", "cmd", "/c", "exit 3"
    )
    Check ($terminalViolation.ExitCode -eq 2) `
        "terminal fuzz with a violation exits 2 (got $($terminalViolation.ExitCode))"
    if ($terminalViolation.ExitCode -ne 2) {
        Write-Host $terminalViolation.Output
    }
    $terminalTraces = @(Find-Trace '^terminal-violation-\d+\.bin$')
    Check ($terminalTraces.Count -gt 0) "terminal fuzz names a violating run"
    $terminalFound = $false
    foreach ($terminalTrace in $terminalTraces) {
        $shown = Invoke-Bombadil @("trace", $terminalTrace.FullName)
        if ($shown.Output -match "violated") {
            $terminalFound = $true
            break
        }
    }
    Check $terminalFound "terminal fuzz trace reports the violation"

    $spec = Join-Path $work "terminal-violation.ts"
    [System.IO.File]::WriteAllText(
        $spec,
        @'
import { always } from "@antithesishq/bombadil";
import { actions } from "@antithesishq/bombadil/terminal";
export const violated = always(() => false);
export const typing = actions(() => [{ TypeText: { CharSet: [{ Literal: "x" }] } }]);
'@
    )
    $original = Invoke-Bombadil @(
        "terminal", "test",
        "--specification", $spec,
        "--time-limit", "3s",
        "--output-path", "fuzz-test-output/terminal-original.bin",
        "--", "cmd"
    )
    Check ($original.ExitCode -eq 2) `
        "terminal test for shrinking exits 2 (got $($original.ExitCode))"
    $shrunk = Invoke-Bombadil @(
        "terminal", "shrink",
        "--trace", "fuzz-test-output/terminal-original.bin",
        "--specification", $spec,
        "--parallelism", "2",
        "--", "cmd"
    )
    Check ($shrunk.ExitCode -eq 0) `
        "terminal shrink exits 0 (got $($shrunk.ExitCode))"
    Check ($shrunk.Output -match "Shrinking finished") `
        "terminal shrink finishes"
    $shrunkTrace = [regex]::Match(
        $shrunk.Output, "Shrunk trace written to: (.+)"
    )
    Check $shrunkTrace.Success "terminal shrink names the shrunk trace"
    if ($shrunkTrace.Success) {
        $path = $shrunkTrace.Groups[1].Value.Trim()
        $shown = Invoke-Bombadil @("trace", $path)
        Check ($shown.ExitCode -eq 0) "the shrunk terminal trace can be read"
    }
}
finally {
    Pop-Location
    Write-Host "fuzz test output kept in $work"
}

if ($failures -gt 0) {
    Write-Host "$failures fuzz check(s) failed"
    exit 1
}
