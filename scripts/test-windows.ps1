# SPDX-License-Identifier: GPL-3.0-or-later
#Requires -Version 7.2
[CmdletBinding(DefaultParameterSetName = 'Unit')]
param(
    [Parameter(Mandatory)]
    [string]$ReportDirectory,
    [Parameter(ParameterSetName = 'Unit')]
    [ValidateSet('x86_64-pc-windows-msvc', 'x86_64-pc-windows-gnu')]
    [string]$Target = 'x86_64-pc-windows-gnu',
    [Parameter(ParameterSetName = 'Unit')]
    [switch]$Offline,
    [Parameter(ParameterSetName = 'Unit')]
    [switch]$IncludeLocalStandby,
    [Parameter(Mandatory, ParameterSetName = 'Smoke')]
    [string]$Executable,
    [Parameter(ParameterSetName = 'Smoke')]
    [ValidatePattern('^--smoke-[a-z][a-z0-9-]*$')]
    [string[]]$ExtraSmoke = @(),
    [Parameter(ParameterSetName = 'Smoke')]
    [switch]$MockTray
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'Windows is required for native ATK-Pulse acceptance.' }

$testReport = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ReportDirectory)
$testParent = Split-Path -Parent $testReport
[IO.Directory]::CreateDirectory($testParent) | Out-Null
New-Item -Path $testReport -ItemType Directory | Out-Null
$testReport = (Resolve-Path -LiteralPath $testReport).ProviderPath

$environment = @{
    LOCALAPPDATA = Join-Path $testReport 'localappdata'
    ATK_BATTERY_DATA_DIR = Join-Path $testReport 'isolated-data'
    TEMP = Join-Path $testReport 'temp'
    TMP = Join-Path $testReport 'temp'
}
$previous = @{}
foreach ($name in $environment.Keys) {
    [IO.Directory]::CreateDirectory($environment[$name]) | Out-Null
    $previous[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
    [Environment]::SetEnvironmentVariable($name, $environment[$name], 'Process')
}

function Test-Bitmap([string]$Path) {
    $bytes = [IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -lt 54 -or $bytes[0] -ne 0x42 -or $bytes[1] -ne 0x4d) {
        throw "Invalid BMP signature or header in $Path."
    }
    $size = [BitConverter]::ToUInt32($bytes, 2)
    $dataStart = [BitConverter]::ToUInt32($bytes, 10)
    $headerSize = [BitConverter]::ToUInt32($bytes, 14)
    $width = [BitConverter]::ToInt32($bytes, 18)
    $height = [Math]::Abs([long][BitConverter]::ToInt32($bytes, 22))
    $planes = [BitConverter]::ToUInt16($bytes, 26)
    $bits = [BitConverter]::ToUInt16($bytes, 28)
    $compression = [BitConverter]::ToUInt32($bytes, 30)
    if ($size -ne $bytes.Length -or $dataStart -lt 54 -or $headerSize -lt 40 -or
        $width -lt 1 -or $width -gt 8192 -or $height -lt 1 -or $height -gt 8192 -or
        $planes -ne 1 -or $bits -ne 32 -or $compression -ne 0 -or
        ([long]$dataStart + [long]$width * $height * 4) -ne $bytes.Length) {
        throw "Invalid BMP dimensions or pixel data in $Path."
    }
    $pixelColor = [BitConverter]::ToUInt32($bytes, [int]$dataStart)
    for ($offset = [int]$dataStart + 4; $offset -lt $bytes.Length; $offset += 4) {
        if ([BitConverter]::ToUInt32($bytes, $offset) -ne $pixelColor) {
            return [ordered]@{ width = $width; height = $height }
        }
    }
    throw "The screenshot is a solid color in $Path."
}

function Invoke-Smoke([string]$Program, [string]$Flag) {
    $name = $Flag.Substring(2)
    $extension = if ($Flag -ceq '--smoke-data') { '.json' } else { '.bmp' }
    $resultPath = Join-Path $testReport ($name + $extension)
    $log = Join-Path $testReport ($name + '.log')
    $start = [Diagnostics.ProcessStartInfo]::new($Program)
    $start.ArgumentList.Add($Flag)
    $start.ArgumentList.Add($resultPath)
    if ($MockTray -and $Flag -cne '--smoke-data') { $start.ArgumentList.Add('--mock-tray') }
    $start.WorkingDirectory = Split-Path -Parent $Program
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WindowStyle = 'Hidden'
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.Environment['PATH'] = @(
        [Environment]::SystemDirectory,
        [Environment]::GetFolderPath([Environment+SpecialFolder]::Windows)
    ) -join [IO.Path]::PathSeparator

    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(45000)) {
            $process.Kill($true)
            $process.WaitForExit()
            throw "Packaged acceptance timed out in $Flag."
        }
        [IO.File]::WriteAllText($log, $stdout.GetAwaiter().GetResult() + $stderr.GetAwaiter().GetResult())
        if ($process.ExitCode -ne 0) {
            Get-Content -LiteralPath $log | Write-Host
            throw "Packaged acceptance failed in $Flag with exit code $($process.ExitCode)."
        }
    } finally {
        $process.Dispose()
    }
    if ($Flag -ceq '--smoke-data') {
        $data = Get-Content -LiteralPath $resultPath -Raw -Encoding utf8 | ConvertFrom-Json
        foreach ($key in 'successful', 'reopened', 'exported', 'hardware_access') {
            if ($data.$key -isnot [bool] -or $data.$key -ne ($key -cne 'hardware_access')) {
                throw "Invalid data smoke result for $key."
            }
        }
        Write-Host "Passed $Flag with isolated reopen and export."
        return [ordered]@{ option = $Flag; reopened = $data.reopened; exported = $data.exported }
    }
    $image = Test-Bitmap $resultPath
    Write-Host "Passed $Flag with $($image.width)x$($image.height) BMP."
    [ordered]@{ option = $Flag; width = $image.width; height = $image.height }
}

try {
    if ($PSCmdlet.ParameterSetName -ceq 'Smoke') {
        $binary = (Resolve-Path -LiteralPath $Executable).ProviderPath
        if (!(Test-Path -LiteralPath $binary -PathType Leaf)) { throw 'The packaged executable is missing.' }
        $cases = @('--smoke', '--smoke-history', '--smoke-settings', '--smoke-badge', '--smoke-data') + $ExtraSmoke
        $results = foreach ($flag in $cases | Select-Object -Unique) { Invoke-Smoke $binary $flag }
        $report = [ordered]@{
            successful = $true
            hardware_access = $false
            mock_tray = [bool]$MockTray
            cases = @($results)
        }
        $report | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $testReport 'smoke.json') -Encoding utf8
    } else {
        Push-Location -LiteralPath (Split-Path -Parent $PSScriptRoot)
        try {
            $cargoArgs = @('test', '--locked', '--color', 'never', '--target', $Target)
            if ($Offline) { $cargoArgs += '--offline' }
            if ($IncludeLocalStandby) { $cargoArgs += @('--features', 'local-standby') }
            $log = Join-Path $testReport 'windows-tests.log'
            & cargo @cargoArgs 2>&1 | Tee-Object -FilePath $log | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cargo test failed with exit code $LASTEXITCODE." }
            $summaries = [regex]::Matches([IO.File]::ReadAllText($log),
                '(?m)^test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out;')
            $passed = 0
            foreach ($summary in $summaries) {
                if (($summary.Groups[2..5].Value -ne '0').Count -gt 0) {
                    throw 'Isolated release acceptance cannot have failed, ignored, measured, or filtered tests.'
                }
                $passed += [int]$summary.Groups[1].Value
            }
            if ($passed -lt 1) { throw 'Cargo did not report any completed tests.' }
            $standbyPassed = Select-String -LiteralPath $log -Quiet -Pattern '^test overview::power::local_standby_subscription_and_delivery \.\.\. ok\s*$'
            if ([bool]$IncludeLocalStandby -ne [bool]$standbyPassed) {
                throw 'System log test coverage does not match the requested acceptance mode.'
            }
            [ordered]@{ successful = $true; hardware_access = $false; passed = $passed; target = $Target; local_standby = [bool]$standbyPassed } |
                ConvertTo-Json | Set-Content -LiteralPath (Join-Path $testReport 'windows-tests.json') -Encoding utf8
            Write-Host "Passed $passed isolated Rust tests."
        } finally {
            Pop-Location
        }
    }
} finally {
    foreach ($name in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previous[$name], 'Process')
    }
}
