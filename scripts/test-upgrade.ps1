# SPDX-License-Identifier: GPL-3.0-or-later
#Requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BaselineZip,
    [Parameter(Mandatory)][string]$NewZip,
    [Parameter(Mandatory)][string]$ReportDirectory,
    [switch]$MockTray
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'Windows is required for the portable upgrade test.' }
if ($MockTray -and $env:GITHUB_ACTIONS) { throw 'Mock tray is for local previews only.' }

# Only the three distributed files may be overwritten, even inside the sandbox.
function Install-TestPackage([string]$ArchivePath, [string]$InstallPath, [bool]$Overwrite) {
    $archive = [IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        $names = 'ATK-Pulse.exe', 'LICENSE', '使用说明.txt'
        if ($archive.Entries.Count -ne $names.Count) { throw 'Unexpected ZIP contents.' }
        foreach ($name in $names) {
            $entry = $archive.GetEntry("ATK-Pulse/$name")
            if (!$entry) { throw "Missing ZIP entry ATK-Pulse/$name." }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $InstallPath $name), $Overwrite)
        }
    } finally {
        $archive.Dispose()
    }
    $version = [Diagnostics.FileVersionInfo]::GetVersionInfo((Join-Path $InstallPath 'ATK-Pulse.exe'))
    if ($version.ProductVersion -cne $version.FileVersion -or $version.OriginalFilename -cne 'ATK-Pulse.exe' -or
        $version.FileVersion -cnotmatch '^\d+\.\d+\.\d+$') { throw 'Invalid portable version metadata.' }
    $version.FileVersion
}

function Invoke-UpgradeProbe([string]$Flag, [string]$OutputPath) {
    $start = [Diagnostics.ProcessStartInfo]::new($exe)
    $start.WorkingDirectory = $install
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.WindowStyle = 'Hidden'
    $start.ArgumentList.Add($Flag)
    $start.ArgumentList.Add($OutputPath)
    if ($MockTray -and $Flag -ceq '--smoke-settings') { $start.ArgumentList.Add('--mock-tray') }
    $start.Environment['LOCALAPPDATA'] = $localRoot
    $start.Environment['ATK_BATTERY_DATA_DIR'] = $legacy
    $start.Environment['TEMP'] = $start.Environment['TMP'] = Join-Path $staging 'temp'
    $start.Environment['PATH'] = [Environment]::SystemDirectory + ';' + [Environment]::GetFolderPath('Windows')
    $start.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(45000)) {
            $process.Kill($true)
            $process.WaitForExit()
            throw "Upgrade probe timed out in $Flag."
        }
        if ($process.ExitCode -ne 0) {
            throw "Upgrade probe $Flag failed with code $($process.ExitCode). $($stderr.GetAwaiter().GetResult())"
        }
    } finally {
        $process.Dispose()
    }
    if (!(Test-Path -LiteralPath $OutputPath -PathType Leaf)) { throw "No result from $Flag." }
}

function Assert-ProbeResult([string]$Path, [string[]]$Checks) {
    $result = Get-Content -LiteralPath $Path -Raw -Encoding utf8 | ConvertFrom-Json
    foreach ($key in @('successful', 'hardware_access') + $Checks) {
        if ($result.$key -isnot [bool] -or $result.$key -ne ($key -cne 'hardware_access')) {
            throw "Unexpected $key in $Path."
        }
    }
}

$reportDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ReportDirectory)
[IO.Directory]::CreateDirectory((Split-Path -Parent $reportDir)) | Out-Null
New-Item -Path $reportDir -ItemType Directory | Out-Null
$report = [ordered]@{ successful = $false; hardware_access = $false; mock_tray = [bool]$MockTray }
$tempRoot = [IO.Path]::TrimEndingDirectorySeparator((Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).ProviderPath)
$staging = Join-Path $tempRoot ('atk-pulse-upgrade-' + [Guid]::NewGuid().ToString('N'))
New-Item -Path $staging -ItemType Directory | Out-Null
try {
    $install = Join-Path $staging 'ATK-Pulse'
    $exe = Join-Path $install 'ATK-Pulse.exe'
    $localRoot = Join-Path $staging 'local'
    $legacy = Join-Path $localRoot 'ATK_Battery_Monitor_v02'
    $original = Join-Path $localRoot 'ATK_Battery_Monitor'
    $state = Join-Path $localRoot 'ATK_Pulse_Rust_Preview'
    $records = Join-Path $state 'records'
    foreach ($dir in $install, $legacy, $original, $records, (Join-Path $staging 'temp')) {
        [IO.Directory]::CreateDirectory($dir) | Out-Null
    }
    $baseline = Join-Path $staging 'baseline.zip'
    $candidate = Join-Path $staging 'candidate.zip'
    Copy-Item -LiteralPath $BaselineZip -Destination $baseline
    Copy-Item -LiteralPath $NewZip -Destination $candidate
    $report.baseline_sha256 = (Get-FileHash -LiteralPath $baseline).Hash.ToLowerInvariant()
    if ($report.baseline_sha256 -cne 'ba079b7fbaba4bbb97c9758f7a5e160ea7b80d2bab811f674ed0abc596725a06') {
        throw 'Expected the official V0.9.0 portable ZIP.'
    }
    $report.new_sha256 = (Get-FileHash -LiteralPath $candidate).Hash.ToLowerInvariant()
    $report.baseline_version = Install-TestPackage $baseline $install $false
    if ($report.baseline_version -cne '0.9.0') { throw 'Unexpected baseline version.' }
    Invoke-UpgradeProbe '--smoke-settings' (Join-Path $staging 'settings.bmp')
    $dataResult = Join-Path $staging 'data.json'
    Invoke-UpgradeProbe '--smoke-data' $dataResult
    Assert-ProbeResult $dataResult @('reopened', 'exported')

    # Reassemble the isolated V0.9.0 fixtures into their normal per-user locations.
    Copy-Item -LiteralPath (Join-Path $staging 'data.fixture/original/battery_history.csv') -Destination $original
    Copy-Item -LiteralPath (Join-Path $staging 'data.fixture/records/battery_samples.v2.csv') -Destination $records
    foreach ($file in 'battery_samples.v2.csv', 'device_links.json') {
        Copy-Item -LiteralPath (Join-Path $staging "settings.fixture/$file") -Destination $legacy
    }
    # The settings smoke ends by unlinking the devices. Restore the paired scenario and a custom position.
    $settings = Get-Content -LiteralPath (Join-Path $staging 'settings.fixture/preview/settings.json') -Raw | ConvertFrom-Json
    $settings.selected = '373b:11e4:fixtureusb'
    $settings.links = @(@{
        wired_uid = $settings.selected; wireless_uid = '373b:11d9:fixtureradio'
        wired_model_id = 'atk_f1_v2_ultimate'; wireless_model_id = 'atk_f1_v2_ultimate'
    })
    $settings.bindings = @{ '373b:11d9:fixtureradio' = 'atk_f1_v2_ultimate' }
    $settings.badge.offset = 137
    $settings | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $state 'settings.json') -Encoding utf8
    $sentinel = Join-Path $install 'user-note.txt'
    Set-Content -LiteralPath $sentinel -Value 'Retain this file on upgrade.' -Encoding utf8
    $protected = @($sentinel, (Join-Path $staging 'settings.fixture/preview/settings.json')) + @(Get-ChildItem -LiteralPath $localRoot -Recurse -File | Select-Object -ExpandProperty FullName)
    $hashes = Get-FileHash -LiteralPath $protected

    $report.new_version = Install-TestPackage $candidate $install $true
    if ([version]$report.new_version -le [version]$report.baseline_version) { throw 'The upgrade must install a newer build.' }
    $upgrade = Join-Path $staging 'upgrade.json'
    Invoke-UpgradeProbe '--smoke-upgrade' $upgrade
    $checks = 'settings', 'history', 'appended'
    Assert-ProbeResult $upgrade $checks
    foreach ($key in $checks) { $report[$key] = $true }
    foreach ($before in $hashes) {
        if ((Get-FileHash -LiteralPath $before.Path).Hash -cne $before.Hash) {
            throw "The upgrade changed a protected file at $($before.Path)."
        }
    }
    $report.preserved_files = $hashes.Count
    $report.successful = $true
    Write-Host "Passed portable upgrade $($report.baseline_version) -> $($report.new_version) with $($hashes.Count) preserved files."
} catch {
    $report.error = $_.Exception.Message
    throw
} finally {
    $report | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $reportDir 'upgrade.json') -Encoding utf8
    $resolved = (Resolve-Path -LiteralPath $staging).ProviderPath
    if ($resolved -cne $staging -or (Split-Path -Parent $resolved) -cne $tempRoot -or
        (Split-Path -Leaf $resolved) -cnotmatch '^atk-pulse-upgrade-[a-f0-9]{32}$' -or
        ((Get-Item -LiteralPath $resolved -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Get-ChildItem -LiteralPath $resolved -Recurse -Force -Attributes ReparsePoint | Select-Object -First 1)) {
        throw 'The generated upgrade directory failed the cleanup boundary check.'
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
