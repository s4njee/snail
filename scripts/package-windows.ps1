#Requires -Version 7.0
[CmdletBinding()]
param(
    [string] $OutputDirectory = "dist",
    [switch] $Release
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if (-not $IsWindows -or [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne "X64") {
    throw "Snail's Windows package must be built on x86-64 Windows."
}

$projectRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))
$manifest = Get-Content -LiteralPath (Join-Path $projectRoot "Cargo.toml") -Raw
$versionMatch = [regex]::Match($manifest, '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"')
if (-not $versionMatch.Success) {
    throw "Could not read the workspace package version."
}
$version = $versionMatch.Groups[1].Value
$packageName = "snail-$version-windows-x86_64"
$outputRoot = [IO.Path]::GetFullPath((Join-Path $projectRoot $OutputDirectory))
$stageRoot = [IO.Path]::GetFullPath((Join-Path $outputRoot $packageName))
if ($stageRoot -eq $projectRoot -or -not $stageRoot.StartsWith($outputRoot, [StringComparison]::OrdinalIgnoreCase)) {
    throw "Refusing unsafe staging path: $stageRoot"
}

if ($Release) {
    if ($env:SNAIL_WINDOWS_SIGNING_THUMBPRINT -notmatch '^[0-9a-fA-F]{40}$') { throw 'Set SNAIL_WINDOWS_SIGNING_THUMBPRINT to an Authenticode certificate in the current user signing store.' }
    if ($env:SNAIL_UPDATE_PUBLIC_KEY -notmatch '^[0-9a-fA-F]{64}$') { throw 'Set SNAIL_UPDATE_PUBLIC_KEY to the release public key.' }
    $signTool = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if (-not $signTool) { throw 'Start PowerShell in the Windows SDK environment with signtool.exe on PATH.' }
    $compiler = Get-Command ISCC.exe -ErrorAction SilentlyContinue
    if (-not $compiler) { throw 'Install Inno Setup and put ISCC.exe on PATH.' }
    function Sign-Package([string] $file) {
        & $signTool.Source sign /sha1 $env:SNAIL_WINDOWS_SIGNING_THUMBPRINT /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 $file
        if ($LASTEXITCODE -ne 0) { throw "Authenticode signing failed for $file." }
        & $signTool.Source verify /pa /v $file
        if ($LASTEXITCODE -ne 0) { throw "Authenticode verification failed for $file." }
    }
}

Push-Location $projectRoot
try {
    # The runner has the Visual C++ Redistributable installed, but a clean PC need not have it.
    $crtConfig = "target.x86_64-pc-windows-msvc.rustflags=['-C','target-feature=+crt-static']"
    cargo --config $crtConfig build --release --locked --target x86_64-pc-windows-msvc --bin snail --bin snail-cli
    if ($LASTEXITCODE -ne 0) { throw "Release build failed." }

    $targetRoot = Join-Path $projectRoot "target\x86_64-pc-windows-msvc\release"
    $executables = @(
        (Join-Path $targetRoot "snail.exe"),
        (Join-Path $targetRoot "snail-cli.exe")
    )
    foreach ($executable in $executables) {
        if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) {
            throw "Expected release executable is missing: $executable"
        }
    }

    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    if (-not (Test-Path -LiteralPath $vswhere)) { throw "Visual Studio vswhere.exe is missing." }
    $vsRoot = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $vsRoot) { throw "Could not locate Visual Studio's x64 build tools." }
    $dumpbin = Get-ChildItem -LiteralPath (Join-Path $vsRoot "VC\Tools\MSVC") -Filter dumpbin.exe -Recurse |
        Where-Object FullName -Match '\\bin\\Hostx64\\x64\\dumpbin\.exe$' |
        Sort-Object FullName -Descending |
        Select-Object -First 1
    if ($null -eq $dumpbin) { throw "Could not find the x64 dumpbin.exe dependency inspector." }

    foreach ($executable in $executables) {
        $versionInfo = (Get-Item -LiteralPath $executable).VersionInfo
        if ($versionInfo.ProductName -cne "Snail" -or $versionInfo.ProductVersion -cne $version) {
            throw "Missing or incorrect Snail version metadata in $executable (expected $version)."
        }

        $dump = & $dumpbin.FullName /nologo /dependents $executable
        if ($LASTEXITCODE -ne 0) { throw "Could not inspect runtime dependencies in $executable." }
        $imports = @($dump |
            ForEach-Object { if ($_ -match '^\s+([A-Za-z0-9_.-]+\.dll)\s*$') { $Matches[1] } } |
            Sort-Object -Unique)
        if ($imports.Count -eq 0) { throw "No runtime dependencies found in $executable." }
        foreach ($import in $imports) {
            $apiSetContract = $import -match '^(api|ext)-ms-win-.*\.dll$'
            $vcRedistributable = $import -match '^(vcruntime|msvcp|msvcr|concrt|vccorlib)\d'
            if ($vcRedistributable -or (-not $apiSetContract -and -not (Test-Path -LiteralPath (Join-Path $env:WINDIR "System32\$import")))) {
                throw "Unexpected non-system runtime dependency in $([IO.Path]::GetFileName($executable)): $import"
            }
        }
    }

    New-Item -ItemType Directory -Force -Path $outputRoot | Out-Null
    if (Test-Path -LiteralPath $stageRoot) { Remove-Item -LiteralPath $stageRoot -Recurse -Force }
    New-Item -ItemType Directory -Path $stageRoot | Out-Null
    Copy-Item -LiteralPath $executables[0] -Destination $stageRoot
    Copy-Item -LiteralPath $executables[1] -Destination $stageRoot
    Copy-Item -LiteralPath (Join-Path $projectRoot "docs\WINDOWS.md") -Destination (Join-Path $stageRoot "README-WINDOWS.md")
    foreach ($license in @("LICENSE-MIT", "LICENSE-APACHE")) {
        Copy-Item -LiteralPath (Join-Path $projectRoot $license) -Destination $stageRoot
    }
    $fontLicenses = New-Item -ItemType Directory -Path (Join-Path $stageRoot "font-licenses")
    Get-ChildItem -LiteralPath (Join-Path $projectRoot "crates/snail/assets/fonts") -Filter "*.txt" -File |
        Copy-Item -Destination $fontLicenses.FullName

    if ($Release) {
        Sign-Package (Join-Path $stageRoot 'snail.exe')
        Sign-Package (Join-Path $stageRoot 'snail-cli.exe')
    }

    $unexpected = Get-ChildItem -LiteralPath $stageRoot -File | Where-Object Name -NotIn @(
        "snail.exe", "snail-cli.exe", "README-WINDOWS.md", "LICENSE-MIT", "LICENSE-APACHE"
    )
    if ($unexpected) { throw "Unexpected loose package file: $($unexpected.Name -join ', ')" }

    $zip = Join-Path $outputRoot "$packageName.zip"
    if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
    Compress-Archive -LiteralPath $stageRoot -DestinationPath $zip -CompressionLevel Optimal
    $checksum = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    $checksumPath = "$zip.sha256"
    Set-Content -LiteralPath $checksumPath -Value "$checksum  $([IO.Path]::GetFileName($zip))" -Encoding ascii

    if ($Release) {
        $installer = Join-Path $outputRoot "$packageName-setup.exe"
        if (Test-Path -LiteralPath $installer) { Remove-Item -LiteralPath $installer -Force }
        & $compiler.Source "/DStageDir=$stageRoot" "/DAppVersion=$version" "/DIconPath=$projectRoot\crates\snail\assets\windows\snail.ico" "/O$outputRoot" "/F$packageName-setup" (Join-Path $projectRoot 'packaging\windows\snail.iss')
        if ($LASTEXITCODE -ne 0) { throw 'Could not build the Snail setup executable.' }
        Sign-Package $installer
        $digest = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash.ToLowerInvariant()
        Set-Content -LiteralPath "$installer.sha256" -Value "$digest  $([IO.Path]::GetFileName($installer))" -Encoding ascii
        Write-Output $installer
    }

    Write-Output $zip
    Write-Output $checksumPath
}
finally {
    Pop-Location
}
