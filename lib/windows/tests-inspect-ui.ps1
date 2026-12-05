#!/usr/bin/env pwsh
# End-to-end test of the inspect UI on Windows.
#
# Usage: tests-inspect-ui.ps1 -Bombadil <bombadil.exe> [-Mode managed|external-create-target|external-attach]
#
# Mirrors the `inspect-test` CI job: generate a trace, serve it with
# `browser inspect`, and run the inspect specification against the UI with the
# browser driver. The external modes additionally check attaching to an
# already running Chrome over the remote debugging protocol.

param(
    [Parameter(Mandatory = $true)]
    [string] $Bombadil,

    [ValidateSet("managed", "external-create-target", "external-attach")]
    [string] $Mode = "managed",

    [string] $TimeLimit = "20s",

    [int] $InspectorPort = 1073,

    [int] $DebuggerPort = 9222
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $false

$bombadil = (Resolve-Path -LiteralPath $Bombadil).Path
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$inspectSpec = Join-Path $repo "lib/bombadil-inspect/test/inspect.spec.ts"
$consoleError = Join-Path $repo (
    "lib/bombadil-browser-integration-tests/tests/console-error/index.html"
)

$work = Join-Path ([System.IO.Path]::GetTempPath()) (
    "bombadil-inspect-" + [Guid]::NewGuid().ToString("N")
)
New-Item -ItemType Directory -Path $work | Out-Null

$background = [System.Collections.Generic.List[hashtable]]::new()

function Start-Background {
    param([string] $Name, [string] $FilePath, [string[]] $Arguments)

    $info = [System.Diagnostics.ProcessStartInfo]::new($FilePath)
    foreach ($argument in $Arguments) {
        $info.ArgumentList.Add($argument)
    }
    $info.WorkingDirectory = $work
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.RedirectStandardInput = $true

    $process = [System.Diagnostics.Process]::Start($info)
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    $script:background.Add(@{
            Name = $Name
            Process = $process
            Out = $stdout
            Err = $stderr
        })
}

function Wait-ForEndpoint {
    param([string] $Url, [int] $Seconds = 30)

    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        # curl, not Invoke-WebRequest: a configured proxy would otherwise
        # intercept requests to localhost.
        $status = & curl.exe --noproxy "*" --silent --output NUL `
            --write-out "%{http_code}" --max-time 2 $Url
        if ($LASTEXITCODE -eq 0 -and $status -ne "000") {
            return
        }
        Start-Sleep -Milliseconds 500
    }
    throw "timed out waiting for $Url"
}

function Stop-Background {
    foreach ($entry in $script:background) {
        try {
            if (-not $entry.Process.HasExited) {
                $entry.Process.Kill($true)
            }
            $entry.Process.WaitForExit(10000) | Out-Null
        }
        catch {
            Write-Warning "failed to stop $($entry.Name): $_"
        }
        $log = Join-Path $work "$($entry.Name).log"
        [System.IO.File]::WriteAllText(
            $log,
            $entry.Out.Result + $entry.Err.Result
        )
    }
    $script:background.Clear()
}

try {
    $report = Join-Path $work "report"
    $info = [System.Diagnostics.ProcessStartInfo]::new($bombadil)
    foreach ($argument in @(
            "browser", "test", $consoleError,
            "--headless", "--no-sandbox",
            "--output-path", $report,
            "--exit-on-violation",
            "--time-limit", "30s"
        )) {
        $info.ArgumentList.Add($argument)
    }
    $info.WorkingDirectory = $work
    $info.UseShellExecute = $false
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $generate = [System.Diagnostics.Process]::Start($info)
    $generate.WaitForExit(180000) | Out-Null
    if (-not (Test-Path -LiteralPath $report)) {
        throw "the trace '$report' was not written"
    }

    Start-Background "inspect-server" $bombadil @(
        "browser", "inspect", $report,
        "--no-open", "--port", "$InspectorPort"
    ) | Out-Null
    Wait-ForEndpoint "http://localhost:$InspectorPort"

    $common = @(
        "--instrument-javascript=",
        "--output-path", "inspect-test-output",
        "--time-limit", $TimeLimit
    )

    if ($Mode -eq "managed") {
        $arguments = @("browser", "test", "--headless", "--no-sandbox") +
            $common + @("http://localhost:$InspectorPort", $inspectSpec)
    }
    else {
        if (-not $env:CHROME) {
            throw "CHROME must point at a Chrome executable for $Mode"
        }
        $initialUrl = "about:blank"
        $external = @("--remote-debugger", "http://localhost:$DebuggerPort")
        if ($Mode -eq "external-create-target") {
            $external += "--create-target"
        }
        else {
            $initialUrl = "http://localhost:$InspectorPort"
        }

        $userDataDir = Join-Path $work "chrome-profile"
        Start-Background "chrome" $env:CHROME @(
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--remote-debugging-port=$DebuggerPort",
            "--user-data-dir=$userDataDir",
            $initialUrl
        ) | Out-Null
        Wait-ForEndpoint "http://localhost:$DebuggerPort/json/version"

        $arguments = @("browser", "test-external") + $external + $common +
            @("http://localhost:$InspectorPort", $inspectSpec)
    }

    $check = [System.Diagnostics.ProcessStartInfo]::new($bombadil)
    foreach ($argument in $arguments) {
        $check.ArgumentList.Add($argument)
    }
    $check.WorkingDirectory = $work
    $check.UseShellExecute = $false
    $check.RedirectStandardOutput = $true
    $check.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($check)
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit(600000)) {
        $process.Kill($true)
        throw "the inspect test timed out"
    }
    $output = $stdout.Result + $stderr.Result
    Write-Host $output
    if ($process.ExitCode -ne 0) {
        Get-ChildItem -Recurse $work | ForEach-Object {
            Write-Host "  $($_.FullName)"
        }
        throw "the inspect test exited with $($process.ExitCode)"
    }
}
finally {
    Stop-Background
    Write-Host "inspect test output kept in $work"
}
