$ErrorActionPreference = 'Stop'

$DesktopDir = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Config = Get-Content -Raw (Join-Path $DesktopDir 'src-tauri/tauri.conf.json') | ConvertFrom-Json
$Dist = Join-Path $DesktopDir 'dist'
$Target = 'x86_64-pc-windows-msvc'
if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $Dist 'target'
}
New-Item -ItemType Directory -Force $Dist, $env:CARGO_TARGET_DIR | Out-Null
$env:CARGO_TARGET_DIR = (Resolve-Path $env:CARGO_TARGET_DIR).Path
$Icon = $Config.bundle.icon | Where-Object { $_ -like '*.ico' } | Select-Object -First 1
if (-not $Icon -or -not (Test-Path (Join-Path $DesktopDir "src-tauri/$Icon") -PathType Leaf)) {
    throw 'The Tauri bundle configuration must include a Windows .ico file.'
}

Push-Location $DesktopDir
try {
    & bash ./scripts/tauri-cli build --ci --bundles nsis --target $Target -- --locked
    if ($LASTEXITCODE -ne 0) { throw 'Tauri failed to build the Windows installer.' }
} finally {
    Pop-Location
}

$BundleDir = Join-Path $env:CARGO_TARGET_DIR "$Target/release/bundle/nsis"
$Installers = @(Get-ChildItem $BundleDir -Filter "*_$($Config.version)_x64-setup.exe" -File)
if ($Installers.Count -ne 1) { throw "Expected one NSIS installer, found $($Installers.Count)." }
$Installer = $Installers[0]
$Metadata = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($Installer.FullName)
if ($Metadata.ProductName -cne $Config.productName -or $Metadata.ProductVersion -cne $Config.version) {
    throw 'The NSIS installer product metadata does not match tauri.conf.json.'
}

$SevenZip = Join-Path $env:ProgramFiles '7-Zip/7z.exe'
$Staging = Join-Path $Dist ('.stage.' + [Guid]::NewGuid())
New-Item -ItemType Directory $Staging | Out-Null
try {
    $Extracted = Join-Path $Staging 'extracted'
    & $SevenZip x -tNsis -y "-o$Extracted" $Installer.FullName
    if ($LASTEXITCODE -ne 0) { throw 'Could not extract the NSIS installer.' }
    $BinaryName = "$($Config.mainBinaryName).exe"
    $Payload = @(Get-ChildItem $Extracted -Filter $BinaryName -File -Recurse)
    if ($Payload.Count -ne 1) { throw "Could not identify the installed $BinaryName." }

    $Reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Payload[0].FullName))
    try {
        if ($Reader.ReadUInt16() -ne 0x5a4d) { throw 'The installed binary is missing the DOS header.' }
        $Reader.BaseStream.Position = 0x3c
        $Reader.BaseStream.Position = $Reader.ReadUInt32()
        if ($Reader.ReadUInt32() -ne 0x4550 -or $Reader.ReadUInt16() -ne 0x8664) {
            throw 'The installed binary is not a Windows x64 executable.'
        }
    } finally {
        $Reader.Dispose()
    }

    $Asset = "MattermostWorkspace-$($Config.version)-windows-x64-setup.exe"
    $Package = Join-Path $Staging $Asset
    Copy-Item $Installer.FullName $Package
    $Digest = (Get-FileHash $Package -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText("$Package.sha256", "$Digest  $Asset`n", [Text.Encoding]::ASCII)
    Move-Item -Force $Package, "$Package.sha256" -Destination $Dist
    if ((Get-FileHash (Join-Path $Dist $Asset) -Algorithm SHA256).Hash.ToLowerInvariant() -ne $Digest) {
        throw 'The copied Windows installer did not match its SHA-256.'
    }
    Write-Output "$Digest  $Asset"
} finally {
    Remove-Item $Staging -Recurse -Force
}
