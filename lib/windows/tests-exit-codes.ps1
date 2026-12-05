#!/usr/bin/env pwsh
# Checks the exit codes documented in the CLI reference, on Windows.
#
# Usage: tests-exit-codes.ps1 -Bombadil <bombadil.exe> [-Suites terminal,browser]
#
# This mirrors lib/nix/tests-exit-codes.sh. The POSIX shell, `cat`, and
# `timeout` are replaced by `cmd` and by a process runner with a deadline, so
# the same scenarios run through ConPTY on Windows.

param(
    [Parameter(Mandatory = $true)]
    [string] $Bombadil,

    [string[]] $Suites = @("terminal", "browser")
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$bombadil = (Resolve-Path -LiteralPath $Bombadil).Path
$work = Join-Path ([System.IO.Path]::GetTempPath()) (
    "bombadil-exit-codes-" + [Guid]::NewGuid().ToString("N")
)
New-Item -ItemType Directory -Path $work | Out-Null

function Write-TestFile {
    param([string] $Name, [string] $Content)
    $path = Join-Path $work $Name
    [System.IO.File]::WriteAllText(
        $path,
        $Content,
        [System.Text.UTF8Encoding]::new($false)
    )
    return $path
}

$terminalViolation = Write-TestFile "terminal-violation.ts" @'
import { always } from "@antithesishq/bombadil";
import { actions } from "@antithesishq/bombadil/terminal";
export const violated = always(() => false);
export const typing = actions(() => [{ TypeText: { CharSet: [{ Literal: "x" }] } }]);
'@

$terminalPass = Write-TestFile "terminal-pass.ts" @'
import { always } from "@antithesishq/bombadil";
import { actions } from "@antithesishq/bombadil/terminal";
export const holds = always(() => true);
export const typing = actions(() => [{ TypeText: { CharSet: [{ Literal: "x" }] } }]);
'@

$browserViolation = Write-TestFile "browser-violation.ts" @'
import { always } from "@antithesishq/bombadil";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
export const violated = always(() => false);
'@

$browserPass = Write-TestFile "browser-pass.ts" @'
import { always } from "@antithesishq/bombadil";
export { clicks } from "@antithesishq/bombadil/browser/defaults/actions";
export const holds = always(() => true);
'@

$index = Write-TestFile "index.html" @'
<!doctype html>
<html><head><title>Exit codes</title></head><body><button>OK</button></body></html>
'@

$failures = 0

function Invoke-Check {
    param(
        [int] $Expected,
        [string] $Name,
        [string[]] $Arguments,
        [int] $TimeoutSeconds = 180
    )

    $log = Join-Path $work "$Name.log"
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
    $timedOut = -not $process.WaitForExit($TimeoutSeconds * 1000)
    if ($timedOut) {
        try {
            $process.Kill($true)
        }
        catch {
            $process.Kill()
        }
        $process.WaitForExit()
    }
    $actual = $process.ExitCode
    $output = $stdout.Result + $stderr.Result
    [System.IO.File]::WriteAllText($log, $output)

    if ($timedOut) {
        Write-Host "FAIL  ${Name}: timed out after $TimeoutSeconds seconds"
        $failures++
    }
    elseif ($actual -eq $Expected) {
        Write-Host "ok    ${Name}: exit $actual"
    }
    else {
        Write-Host "FAIL  ${Name}: exit $actual, expected $Expected"
        Write-Host "      bombadil $($Arguments -join ' ')"
        $output -split "`r?`n" | ForEach-Object { Write-Host "      | $_" }
        $failures++
    }
}

function Test-TerminalSuite {
    Invoke-Check 2 "terminal-test-violation" @(
        "terminal", "test",
        "--specification", $terminalViolation,
        "--time-limit", "3s",
        "--output-path", "terminal-test-violation",
        "--", "cmd"
    )
    Invoke-Check 2 "terminal-test-violation-exit-early" @(
        "terminal", "test",
        "--specification", $terminalViolation,
        "--exit-on-violation",
        "--time-limit", "30s",
        "--output-path", "terminal-test-violation-exit-early",
        "--", "cmd"
    )
    Invoke-Check 0 "terminal-test-pass" @(
        "terminal", "test",
        "--specification", $terminalPass,
        "--time-limit", "3s",
        "--output-path", "terminal-test-pass",
        "--", "cmd"
    )
    Invoke-Check 1 "terminal-test-error" @(
        "terminal", "test",
        "--specification", (Join-Path $work "missing.ts"),
        "--time-limit", "3s",
        "--output-path", "terminal-test-error",
        "--", "cmd"
    )
    Invoke-Check 1 "terminal-test-usage-error" @(
        "terminal", "test",
        "--specification", $terminalViolation,
        "--no-such-flag",
        "--time-limit", "3s",
        "--output-path", "terminal-test-usage-error",
        "--", "cmd"
    )
    Invoke-Check 0 "help" @("--help")

    Invoke-Check 2 "terminal-fuzz-violation" @(
        "terminal", "fuzz",
        "--specification", $terminalViolation,
        "--time-limit-run", "2s",
        "--time-limit-fuzz", "5s",
        "--output-path", "terminal-fuzz-violation",
        "--", "cmd"
    )
    Invoke-Check 2 "terminal-fuzz-violation-exit-early" @(
        "terminal", "fuzz",
        "--specification", $terminalViolation,
        "--exit-on-violation",
        "--time-limit-run", "30s",
        "--time-limit-fuzz", "30s",
        "--output-path", "terminal-fuzz-violation-exit-early",
        "--", "cmd"
    )
    Invoke-Check 0 "terminal-fuzz-pass" @(
        "terminal", "fuzz",
        "--specification", $terminalPass,
        "--time-limit-run", "2s",
        "--time-limit-fuzz", "5s",
        "--output-path", "terminal-fuzz-pass",
        "--", "cmd"
    )
    Invoke-Check 1 "terminal-fuzz-error" @(
        "terminal", "fuzz",
        "--specification", (Join-Path $work "missing.ts"),
        "--time-limit-run", "2s",
        "--time-limit-fuzz", "5s",
        "--output-path", "terminal-fuzz-error",
        "--", "cmd"
    )
    Invoke-Check 1 "terminal-fuzz-runs-failed" @(
        "terminal", "fuzz",
        "--specification", $terminalPass,
        "--time-limit-run", "2s",
        "--time-limit-fuzz", "5s",
        "--output-path", "terminal-fuzz-runs-failed",
        "--", ".\does-not-exist"
    )
}

function Test-BrowserSuite {
    $origin = ([System.Uri]::new($index)).AbsoluteUri

    Invoke-Check 2 "browser-test-violation" @(
        "browser", "test", "--headless", "--no-sandbox",
        "--time-limit", "5s",
        "--output-path", "browser-test-violation.bin",
        $origin, $browserViolation
    )
    Invoke-Check 2 "browser-test-violation-exit-early" @(
        "browser", "test", "--headless", "--no-sandbox",
        "--exit-on-violation",
        "--time-limit", "60s",
        "--output-path", "browser-test-violation-exit-early.bin",
        $origin, $browserViolation
    )
    Invoke-Check 0 "browser-test-pass" @(
        "browser", "test", "--headless", "--no-sandbox",
        "--time-limit", "5s",
        "--output-path", "browser-test-pass.bin",
        $origin, $browserPass
    )
    Invoke-Check 1 "browser-test-error" @(
        "browser", "test", "--headless", "--no-sandbox",
        "--time-limit", "5s",
        "--output-path", "browser-test-error.bin",
        $origin, (Join-Path $work "missing.ts")
    )
    # A bare Windows path must be treated as a file URL, not as a URL whose
    # scheme is the drive letter.
    Invoke-Check 2 "browser-test-absolute-path" @(
        "browser", "test", "--headless", "--no-sandbox",
        "--time-limit", "5s",
        "--output-path", "browser-test-absolute-path.bin",
        $index, $browserViolation
    )

    Invoke-Check 2 "browser-fuzz-violation" @(
        "browser", "fuzz", "--headless", "--no-sandbox",
        "--time-limit-run", "5s",
        "--time-limit-fuzz", "10s",
        "--output-path", "browser-fuzz-violation.bin",
        $origin, $browserViolation
    )
    Invoke-Check 2 "browser-fuzz-violation-exit-early" @(
        "browser", "fuzz", "--headless", "--no-sandbox",
        "--exit-on-violation",
        "--time-limit-run", "60s",
        "--time-limit-fuzz", "60s",
        "--output-path", "browser-fuzz-violation-exit-early.bin",
        $origin, $browserViolation
    )
    Invoke-Check 0 "browser-fuzz-pass" @(
        "browser", "fuzz", "--headless", "--no-sandbox",
        "--time-limit-run", "5s",
        "--time-limit-fuzz", "10s",
        "--output-path", "browser-fuzz-pass.bin",
        $origin, $browserPass
    )
    Invoke-Check 1 "browser-fuzz-error" @(
        "browser", "fuzz", "--headless", "--no-sandbox",
        "--time-limit-run", "5s",
        "--time-limit-fuzz", "10s",
        "--output-path", "browser-fuzz-error.bin",
        $origin, (Join-Path $work "missing.ts")
    )
}

Push-Location $work
try {
    foreach ($suite in $Suites) {
        switch ($suite) {
            "terminal" { Test-TerminalSuite }
            "browser" { Test-BrowserSuite }
            default {
                Write-Error "unknown suite: $suite" -ErrorAction Stop
            }
        }
    }
}
finally {
    Pop-Location
}

if ($failures -gt 0) {
    Write-Host "$failures exit code check(s) failed"
    exit 1
}
