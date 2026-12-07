# Fetches Microsoft's Direct3D 12 Agility SDK runtime (D3D12Core.dll + d3d12SDKLayers.dll, from Microsoft's own
# NuGet package Microsoft.Direct3D.D3D12 1.620.2, about 25 MB) into a D3D12 folder: by default the one beside
# target\release\victory.exe; `victory get-d3d12` places it beside victory.exe (and caches a copy in %LOCALAPPDATA%\victory\D3D12).
# Both Windows 10 (Shader Model 6.6) and Windows 11 (ID3D12Device15 / D3D12_OPTIONS22 64-bit byte-offset buffer SRVs)
# benefit from Agility SDK 1.620.2 (`D3D12SDKVersion = 620`). The package and DLL are verified against pinned SHA-256
# hashes and Microsoft Corporation's Authenticode signature.
param(
    [string]$Version = '1.620.2',
    [string]$To = ''
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$dir = if ($To) { $To } else { Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..')).Path 'target\release\D3D12' }
# Pinned SHA-256 of D3D12Core.dll 1.620.2.0 first (launchers inspect the first hash after $core).
$core = '70A6D47D335B4A15180544C01A35B84474522A369DC582D85FE057313A3AEAA0'
# Pinned SHA-256 of Microsoft.Direct3D.D3D12 1.620.2 NuGet package.
$package = '70489669C2BBEAF318B62D72B0AC3E753D521387BFC848C9763791C4E920BFCC'
$url = "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/$Version/microsoft.direct3d.d3d12.$Version.nupkg"

$target = Join-Path $dir 'D3D12Core.dll'
if ((Test-Path $target) -and (Get-FileHash $target -Algorithm SHA256).Hash -eq $core) {
    if ($env:LOCALAPPDATA) {
        $cacheDir = Join-Path $env:LOCALAPPDATA 'victory\D3D12'
        if ($cacheDir -ne $dir) {
            New-Item -ItemType Directory -Force $cacheDir | Out-Null
            foreach ($f in @('D3D12Core.dll', 'd3d12SDKLayers.dll', 'microsoft-d3d12-license.txt')) {
                $srcFile = Join-Path $dir $f
                if (Test-Path $srcFile) {
                    Copy-Item $srcFile (Join-Path $cacheDir $f) -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }
    Write-Host "Microsoft's Direct3D 12 runtime $Version is already in $dir"
    exit 0
}
Write-Host "Microsoft's Direct3D 12 runtime $Version (Agility SDK 620), from nuget.org (about 25 MB):"
New-Item -ItemType Directory -Force $dir | Out-Null
$part = Join-Path $dir "microsoft.direct3d.d3d12.$Version.nupkg.part"
try {
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe --proto '=https' --location --fail --silent --show-error --progress-bar --output $part $url
        if ($LASTEXITCODE -ne 0) { throw "could not get $url" }
    } else {
        Invoke-WebRequest -Uri $url -OutFile $part -UseBasicParsing
    }
    $hash = (Get-FileHash $part -Algorithm SHA256).Hash
    if ($hash -ne $package) { throw "the package is not the one this build was tested with (SHA-256 $hash); not kept" }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($part)
    $dll = "$target.part"
    $layersTarget = Join-Path $dir 'd3d12SDKLayers.dll'
    $layersPart = "$layersTarget.part"
    try {
        $entry = $zip.Entries | Where-Object FullName -eq 'build/native/bin/x64/D3D12Core.dll'
        if (-not $entry) { throw 'the package has no build/native/bin/x64/D3D12Core.dll' }
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dll, $true)
        $layersEntry = $zip.Entries | Where-Object FullName -eq 'build/native/bin/x64/d3d12SDKLayers.dll'
        if ($layersEntry) { [IO.Compression.ZipFileExtensions]::ExtractToFile($layersEntry, $layersPart, $true) }
        $lic = $zip.Entries | Where-Object FullName -eq 'LICENSE.txt'
        if ($lic) { [IO.Compression.ZipFileExtensions]::ExtractToFile($lic, (Join-Path $dir 'microsoft-d3d12-license.txt'), $true) }
    } finally { $zip.Dispose() }
    $hash = (Get-FileHash $dll -Algorithm SHA256).Hash
    if ($hash -ne $core) { Remove-Item $dll -Force; throw "D3D12Core.dll is not the file this build was tested with (SHA-256 $hash); not kept" }
    $sig = Get-AuthenticodeSignature $dll
    if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notlike 'CN=Microsoft Corporation,*') {
        Remove-Item $dll -Force; throw "D3D12Core.dll is not validly signed by Microsoft ($($sig.Status)); not kept"
    }
    Move-Item $dll $target -Force
    if (Test-Path $layersPart) {
        $lsig = Get-AuthenticodeSignature $layersPart
        if ($lsig.Status -eq 'Valid' -and $lsig.SignerCertificate.Subject -like 'CN=Microsoft Corporation,*') {
            Move-Item $layersPart $layersTarget -Force
        } else {
            Remove-Item $layersPart -Force -ErrorAction SilentlyContinue
        }
    }
    if ($env:LOCALAPPDATA) {
        $cacheDir = Join-Path $env:LOCALAPPDATA 'victory\D3D12'
        if ($cacheDir -ne $dir) {
            New-Item -ItemType Directory -Force $cacheDir | Out-Null
            foreach ($f in @('D3D12Core.dll', 'd3d12SDKLayers.dll', 'microsoft-d3d12-license.txt')) {
                $srcFile = Join-Path $dir $f
                if (Test-Path $srcFile) {
                    Copy-Item $srcFile (Join-Path $cacheDir $f) -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }
} finally {
    Remove-Item $part -Force -ErrorAction SilentlyContinue
}
Write-Host ('  D3D12Core.dll  {0:N1} MB, signed by Microsoft' -f ((Get-Item $target).Length / 1MB))
Write-Host "  in $dir (licence: microsoft-d3d12-license.txt beside it)"
