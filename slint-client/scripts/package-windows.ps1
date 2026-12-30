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
    Copy-Item -LiteralPath (Join-Path $ClientDir "licenses/emojis.txt") -Destination $Payload
    $Notices = Join-Path $Payload 'THIRD-PARTY-NOTICES.txt'
    & python (Join-Path $PSScriptRoot 'third-party-notices.py') --target x86_64-pc-windows-msvc --output $Notices
    if ($LASTEXITCODE -ne 0) { throw 'Could not collect pinned third-party notices.' }

    $Asset = "Postroom-$Version-windows-x64.zip"
    $Archive = Join-Path $Staging $Asset
    Compress-Archive -LiteralPath $Payload -DestinationPath $Archive
    $Digest = (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText("$Archive.sha256", "$Digest  $Asset`n", [Text.Encoding]::ASCII)
    & (Join-Path $PSScriptRoot 'verify-windows.ps1') -Archive $Archive -Binary $Executable -Version $Version
    Move-Item -LiteralPath $Archive, "$Archive.sha256" -Destination $Dist -Force
} finally {
    Remove-Item -LiteralPath $Staging -Recurse -Force
}
