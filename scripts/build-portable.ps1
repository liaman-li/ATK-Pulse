# SPDX-License-Identifier: GPL-3.0-or-later
#Requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$OutputDirectory,
    [string]$ReportDirectory,
    [string]$BaselineZip,
    [ValidateSet('x86_64-pc-windows-msvc', 'x86_64-pc-windows-gnu')]
    [string]$Target = 'x86_64-pc-windows-gnu',
    [switch]$Offline,
    [ValidatePattern('^v(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)$')]
    [string]$ReleaseTag,
    [ValidatePattern('^--smoke-[a-z][a-z0-9-]*$')]
    [string[]]$ExtraSmoke = @(),
    [switch]$MockTray
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'Windows is required to build the portable ATK-Pulse ZIP.' }
$root = Split-Path -Parent $PSScriptRoot
$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$runTemp = [IO.Path]::TrimEndingDirectorySeparator((Resolve-Path -LiteralPath ([IO.Path]::GetTempPath())).ProviderPath)
$staging = Join-Path $runTemp ('atk-pulse-portable-' + [Guid]::NewGuid().ToString('N'))
New-Item -Path $staging -ItemType Directory | Out-Null
$reportPath = if ($ReportDirectory) { $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ReportDirectory) } else { Join-Path $staging 'reports' }

Push-Location -LiteralPath $root
try {
    $metadataJson = & cargo metadata --locked --offline --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Cargo could not resolve locked project metadata.' }
    $metadata = $metadataJson | ConvertFrom-Json
    $manifest = Join-Path $root 'Cargo.toml'
    $package = @($metadata.packages | Where-Object {
        [IO.Path]::GetFullPath($_.manifest_path) -eq $manifest
    })
    if ($package.Count -ne 1 -or $package[0].version -cnotmatch '^(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)$') {
        throw 'The Rust package needs a numeric three-component version.'
    }
    $version = $package[0].version
    if ($ReleaseTag) {
        $tagReference = "refs/tags/v$version"
        if ($ReleaseTag -cne "v$version") {
            throw "Release tag $ReleaseTag does not match Cargo version $version."
        }
        $tagType = & git cat-file -t $tagReference
        if ($LASTEXITCODE -ne 0 -or $tagType -cne 'tag') { throw "$tagReference must be annotated." }
        $tagged = & git rev-parse "$tagReference^{commit}"
        if ($LASTEXITCODE -ne 0) { throw "Cannot resolve the target commit of $tagReference." }
        $head = & git rev-parse HEAD
        if ($LASTEXITCODE -ne 0 -or $head -cne $tagged) { throw 'Checkout differs from the release tag.' }
        & git merge-base --is-ancestor $tagged refs/remotes/origin/main
        if ($LASTEXITCODE -ne 0) { throw "$ReleaseTag is outside origin/main history." }
        $gitChanges = & git status --porcelain --untracked-files=normal
        if ($LASTEXITCODE -ne 0 -or $gitChanges) { throw 'The release checkout must match the tagged tree.' }
    }

    [IO.Directory]::CreateDirectory($output) | Out-Null
    if ($MockTray -and ($ReleaseTag -or $env:GITHUB_ACTIONS)) { throw 'Mock tray is for local previews only.' }
    if (!$BaselineZip) {
        if ($Offline) { throw 'Offline verification requires -BaselineZip with the official V0.9.0 ZIP.' }
        $BaselineZip = Join-Path $staging 'ATK-Pulse-V0.9.0-win64.zip'
        $uri = 'https://github.com/liaman-li/ATK-Pulse/releases/download/v0.9.0/ATK-Pulse-V0.9.0-win64.zip'
        Invoke-WebRequest -Uri $uri -OutFile $BaselineZip -MaximumRetryCount 2 -TimeoutSec 90
    }
    $zipName = "ATK-Pulse-V$version-win64.zip"
    if ($MockTray) { $zipName = "ATK-Pulse-V$version-local-preview.zip" }
    $zipOutput = Join-Path $output $zipName
    $shaOutput = Join-Path $output 'SHA256SUMS.txt'
    if ((Test-Path -LiteralPath $zipOutput) -or (Test-Path -LiteralPath $shaOutput)) {
        throw "Portable output already exists in $output. Choose another output directory."
    }

    $acceptance = Join-Path $PSScriptRoot 'test-windows.ps1'
    & $acceptance -Target $Target -Offline:$Offline -ReportDirectory (Join-Path $reportPath 'unit')
    $unit = Get-Content -LiteralPath (Join-Path $reportPath 'unit/windows-tests.json') -Raw | ConvertFrom-Json
    if ($unit.successful -isnot [bool] -or !$unit.successful -or $unit.passed -lt 1 -or
        $unit.hardware_access -isnot [bool] -or $unit.hardware_access) {
        throw 'Invalid isolated Rust unit test report.'
    }
    $rcFile = Join-Path $staging 'app.rc'
    $digits = $version.Replace('.', ',') + ',0'
    @"
1 ICON "data/atk_pulse.ico"
1 VERSIONINFO
FILEVERSION $digits
PRODUCTVERSION $digits
FILEOS 0x40004
FILETYPE 1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "Liebe Kiana\0"
            VALUE "FileDescription", "ATK-Pulse\0"
            VALUE "FileVersion", "$version\0"
            VALUE "OriginalFilename", "ATK-Pulse.exe\0"
            VALUE "ProductName", "ATK-Pulse\0"
            VALUE "ProductVersion", "$version\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"@ | Set-Content -LiteralPath $rcFile -Encoding ascii
    if ($Target -eq 'x86_64-pc-windows-msvc') {
        $resource = Join-Path $staging 'app.res'
        $rc = (Get-Command rc.exe -ErrorAction SilentlyContinue | Select-Object -First 1).Source
        if (!$rc) {
            $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits/10/bin'
            $rc = Get-ChildItem -Path "$kits/10.*/x64/rc.exe" -File |
                Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
                Select-Object -First 1 -ExpandProperty FullName
        }
        if (!$rc) { throw 'The Windows SDK resource compiler is required.' }
        & $rc /nologo /fo $resource $rcFile | Out-Host
    } else {
        $resource = Join-Path $staging 'app.o'
        & windres -I . -i $rcFile -O coff -o $resource | Out-Host
    }
    if ($LASTEXITCODE) { throw 'Windows resource compilation failed.' }
    $cargoArgs = @('rustc', '--locked', '--release', '--target', $Target, '--bin', 'atk-pulse-overview')
    if ($Offline) { $cargoArgs += '--offline' }
    $cargoArgs += @('--', '-C', "link-arg=$resource")
    & cargo @cargoArgs | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Cargo build failed with exit code $LASTEXITCODE." }
    $binary = Join-Path $metadata.target_directory "$Target/release/atk-pulse-overview.exe"
    $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($binary)
    if ($info.ProductVersion -cne $version -or $info.FileVersion -cne $version -or $info.OriginalFilename -cne 'ATK-Pulse.exe') {
        throw 'Portable file metadata does not match Cargo version.'
    }
    $image = [IO.File]::ReadAllBytes($binary)
    $header = [BitConverter]::ToInt32($image, 0x3c)
    if ($image[0] -ne 0x4d -or $image[1] -ne 0x5a -or
        [BitConverter]::ToUInt32($image, $header) -ne 0x4550 -or
        [BitConverter]::ToUInt16($image, $header + 4) -ne 0x8664 -or
        [BitConverter]::ToUInt16($image, $header + 24) -ne 0x20b -or
        [BitConverter]::ToUInt16($image, $header + 92) -ne 2) {
        throw 'Expected a Windows x64 GUI PE executable.'
    }

    $app = Join-Path $staging 'ATK-Pulse'
    New-Item -Path $app -ItemType Directory | Out-Null
    Copy-Item -LiteralPath $binary -Destination (Join-Path $app 'ATK-Pulse.exe')
    Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination $app
    Copy-Item -LiteralPath (Join-Path $root '使用说明.txt') -Destination $app
    $zip = Join-Path $staging $zipName
    Compress-Archive -LiteralPath $app -DestinationPath $zip -CompressionLevel Optimal
    $extract = Join-Path $staging 'extracted'
    Expand-Archive -LiteralPath $zip -DestinationPath $extract
    $unpacked = Join-Path $extract 'ATK-Pulse'
    if ((Get-ChildItem -LiteralPath $unpacked -File).Count -ne 3) { throw 'Unexpected contents in portable ZIP.' }
    $unpackedBinary = Join-Path $unpacked 'ATK-Pulse.exe'
    if ((Get-FileHash -LiteralPath $unpackedBinary).Hash -cne (Get-FileHash -LiteralPath $binary).Hash) {
        throw 'Extracted executable differs from the locked build.'
    }
    $required = @('--smoke-overview-100','--smoke-history-100','--smoke-settings-100','--smoke-voltage')
    & $acceptance -Executable $unpackedBinary -ReportDirectory (Join-Path $reportPath 'packaged') -ExtraSmoke ($required + $ExtraSmoke) -MockTray:$MockTray

    $smoke = Get-Content -LiteralPath (Join-Path $reportPath 'packaged/smoke.json') -Raw | ConvertFrom-Json
    if ($smoke.mock_tray -isnot [bool] -or $smoke.mock_tray -ne [bool]$MockTray) { throw "Unexpected tray test mode" }
    if ($smoke.successful -isnot [bool] -or !$smoke.successful -or
        $smoke.hardware_access -isnot [bool] -or $smoke.hardware_access) {
        throw 'Invalid smoke report.'
    }
    foreach ($flag in (@('--smoke', '--smoke-history', '--smoke-settings', '--smoke-badge', '--smoke-data') + $required)) {
        if ($smoke.cases.option -cnotcontains $flag) { throw "Missing required smoke case $flag." }
    }
    $digest = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    # Block every package (including a tag build) until the same ZIP has upgraded V0.9.0.
    $upgradeDir = Join-Path $reportPath 'upgrade'
    & (Join-Path $PSScriptRoot 'test-upgrade.ps1') -BaselineZip $BaselineZip -NewZip $zip -ReportDirectory $upgradeDir -MockTray:$MockTray
    $upgrade = Get-Content -LiteralPath (Join-Path $upgradeDir 'upgrade.json') -Raw | ConvertFrom-Json
    if ($upgrade.successful -isnot [bool] -or !$upgrade.successful -or
        $upgrade.hardware_access -isnot [bool] -or $upgrade.hardware_access -or
        $upgrade.mock_tray -isnot [bool] -or $upgrade.mock_tray -ne [bool]$MockTray -or
        $upgrade.new_version -cne $version -or $upgrade.new_sha256 -cne $digest) {
        throw 'The upgrade report does not match this package.'
    }
    [IO.File]::Copy($zip, $zipOutput, $false)
    $createdSha = $false
    try {
        $stream = [IO.File]::Open($shaOutput, 'CreateNew', 'Write', 'None')
        $createdSha = $true
        try {
            $line = [Text.Encoding]::ASCII.GetBytes("$digest  $zipName" + [char]10)
            $stream.Write($line, 0, $line.Length)
        } finally {
            $stream.Dispose()
        }
    } catch {
        if ($createdSha) { Remove-Item -LiteralPath $shaOutput -ErrorAction SilentlyContinue }
        Remove-Item -LiteralPath $zipOutput -ErrorAction SilentlyContinue
        throw
    }
    [pscustomobject]@{
        version = $version
        zip_path = $zipOutput
        zip_name = $zipName
        sha256_path = $shaOutput
        sha256 = $digest
    }
} finally {
    Pop-Location
    $resolved = (Resolve-Path -LiteralPath $staging).ProviderPath
    if ($resolved -cne $staging -or (Split-Path -Parent $resolved) -cne $runTemp -or
        (Split-Path -Leaf $resolved) -cnotmatch '^atk-pulse-portable-[a-f0-9]{32}$' -or
        ((Get-Item -LiteralPath $resolved -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        (Get-ChildItem -LiteralPath $resolved -Recurse -Force -Attributes ReparsePoint | Select-Object -First 1)) {
        throw 'The generated staging directory failed the cleanup boundary check.'
    }
    Remove-Item -LiteralPath $resolved -Recurse -Force
}
