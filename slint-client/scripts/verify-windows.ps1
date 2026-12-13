[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$Archive,

    [Parameter(Mandatory)]
    [string]$Binary,

    [Parameter(Mandatory)]
    [ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$')]
    [string]$Version
)

$ErrorActionPreference = 'Stop'
$ClientDir = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Path = (Resolve-Path -LiteralPath $Archive).Path
$Executable = (Resolve-Path -LiteralPath $Binary).Path
$ExpectedName = "Postroom-$Version-windows-x64.zip"
if ([IO.Path]::GetFileName($Path) -cne $ExpectedName) {
    throw "Expected versioned archive $ExpectedName."
}
$Digest = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
if ([IO.File]::ReadAllText("$Path.sha256") -cne "$Digest  $ExpectedName`n") {
    throw 'The Windows checksum does not match the archive and filename.'
}

# PEReader checks the compiler output without executing it. The rest of this
# script proves that the archived executable is byte-identical to that file.
$ExecutableStream = [IO.File]::OpenRead($Executable)
try {
    $Reader = [Reflection.PortableExecutable.PEReader]::new($ExecutableStream)
    try {
        $Headers = $Reader.PEHeaders
        $Flags = $Headers.CoffHeader.Characteristics
        $ExecutableFlag = [Reflection.PortableExecutable.Characteristics]::ExecutableImage
        $DllFlag = [Reflection.PortableExecutable.Characteristics]::Dll
        if ($Headers.IsCoffOnly -or
            $Headers.CoffHeader.Machine -ne [Reflection.PortableExecutable.Machine]::Amd64 -or
            $Headers.PEHeader.Magic -ne [Reflection.PortableExecutable.PEMagic]::PE32Plus -or
            -not ($Flags -band $ExecutableFlag) -or ($Flags -band $DllFlag)) {
            throw 'Expected a Windows x64 PE32+ executable, not a DLL or object file.'
        }
    } finally {
        $Reader.Dispose()
    }
} finally {
    $ExecutableStream.Dispose()
}

$SlintLicense = 'LicenseRef-Slint-Royalty-free-2.0.md'
$ExpectedFiles = @{
    'Postroom/postroom.exe' = $Executable
    'Postroom/LICENSE' = (Join-Path $ClientDir '../LICENSE')
    "Postroom/$SlintLicense" = (Join-Path $ClientDir "licenses/$SlintLicense")
    "Postroom/emojis.txt" = (Join-Path $ClientDir "licenses/emojis.txt")
    'Postroom/THIRD-PARTY-NOTICES.txt' = $null
}
$Zip = [IO.Compression.ZipFile]::OpenRead($Path)
try {
    $Names = @($Zip.Entries | ForEach-Object FullName)
    $Directories = @($Zip.Entries | Where-Object FullName -CEQ 'Postroom/')
    if ($Directories.Count -gt 1 -or ($Directories | Where-Object Length -NE 0) -or
        $Names.Count -ne ($ExpectedFiles.Count + $Directories.Count)) {
        throw 'The Windows archive must contain exactly one Postroom payload.'
    }
    foreach ($Name in $ExpectedFiles.Keys) {
        $Match = @($Zip.Entries | Where-Object FullName -CEQ $Name)
        if ($Match.Count -ne 1) { throw "Missing or duplicate archive entry: $Name" }
        if ($Name -ceq 'Postroom/THIRD-PARTY-NOTICES.txt') {
            $Notices = [IO.Path]::GetTempFileName()
            try {
                [IO.Compression.ZipFileExtensions]::ExtractToFile($Match[0], $Notices, $true)
                & python (Join-Path $PSScriptRoot 'third-party-notices.py') --target x86_64-pc-windows-msvc --check $Notices
                if ($LASTEXITCODE -ne 0) { throw 'Packaged third-party notices did not verify.' }
            } finally {
                Remove-Item -LiteralPath $Notices -Force
            }
            continue
        }
        $SourceHash = (Get-FileHash -LiteralPath $ExpectedFiles[$Name] -Algorithm SHA256).Hash
        $EntryStream = $Match[0].Open()
        try {
            if ((Get-FileHash -InputStream $EntryStream -Algorithm SHA256).Hash -cne $SourceHash) {
                throw "Archive entry does not match its source: $Name"
            }
        } finally {
            $EntryStream.Dispose()
        }
    }
} finally {
    $Zip.Dispose()
}

Write-Output "$Digest  $ExpectedName"
