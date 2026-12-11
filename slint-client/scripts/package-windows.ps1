param(
    [Parameter(Mandatory)]
    [string]$Binary
)

$ErrorActionPreference = 'Stop'
$ClientDir = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Manifest = Join-Path $ClientDir 'Cargo.toml'
$Executable = (Resolve-Path -LiteralPath $Binary).Path
$PackageId = & cargo pkgid --locked --manifest-path $Manifest --package postroom
if ($LASTEXITCODE -ne 0) { throw 'Could not resolve the Postroom package version.' }
$Version = ($PackageId -split '[#@]')[-1]

$Reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Executable))
try {
    if ($Reader.ReadUInt16() -ne 0x5a4d) { throw 'The Postroom binary is missing the DOS header.' }
    $Reader.BaseStream.Position = 0x3c
    $Reader.BaseStream.Position = $Reader.ReadUInt32()
    if ($Reader.ReadUInt32() -ne 0x4550 -or $Reader.ReadUInt16() -ne 0x8664) {
        throw 'The Postroom binary is not a Windows x64 executable.'
    }
} finally {
    $Reader.Dispose()
}

$Dist = Join-Path $ClientDir 'dist'
$Staging = Join-Path $Dist ('.stage.' + [Guid]::NewGuid())
$Payload = Join-Path $Staging 'Postroom'
New-Item -ItemType Directory -Force $Payload | Out-Null
try {
    $PackagedExecutable = Join-Path $Payload 'postroom.exe'
    Copy-Item -LiteralPath $Executable -Destination $PackagedExecutable
    Copy-Item -LiteralPath (Join-Path $ClientDir '../LICENSE') -Destination $Payload
    $SlintLicense = 'LicenseRef-Slint-Royalty-free-2.0.md'
    Copy-Item -LiteralPath (Join-Path $ClientDir "licenses/$SlintLicense") -Destination $Payload

    $Asset = "Postroom-$Version-windows-x64.zip"
    $Archive = Join-Path $Staging $Asset
    Compress-Archive -LiteralPath $Payload -DestinationPath $Archive
    $Extracted = Join-Path $Staging 'check'
    Expand-Archive -LiteralPath $Archive -DestinationPath $Extracted
    $ExpectedHash = (Get-FileHash -LiteralPath $PackagedExecutable).Hash
    if ((Get-FileHash -LiteralPath (Join-Path $Extracted 'Postroom/postroom.exe')).Hash -ne $ExpectedHash) {
        throw 'The extracted executable does not match the release binary.'
    }
    foreach ($License in @('LICENSE', $SlintLicense)) {
        if (-not (Test-Path -LiteralPath (Join-Path $Extracted "Postroom/$License") -PathType Leaf)) {
            throw "The Windows archive is missing $License."
        }
    }

    $Digest = (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText("$Archive.sha256", "$Digest  $Asset`n", [Text.Encoding]::ASCII)
    Move-Item -LiteralPath $Archive, "$Archive.sha256" -Destination $Dist -Force
    Write-Output "$Digest  $Asset"
} finally {
    Remove-Item -LiteralPath $Staging -Recurse
}
