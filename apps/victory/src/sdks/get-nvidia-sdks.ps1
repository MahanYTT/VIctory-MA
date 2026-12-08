# Fetches the NVIDIA files DLSS and DLSS frame generation need (about 70 MB) from NVIDIA's own GitHub into
# nvidia-sdk\Streamline\bin\x64 here (git-ignored), where scripts\play-nvidia.ps1 looks for them. They are
# NVIDIA's, under NVIDIA's licences (saved beside them: read them); this repository does not and may not carry
# them, so each person gets them from NVIDIA directly. Get-NVIDIA-DLSS.cmd in the repository's folder runs this.
# Nothing of NVIDIA's is needed to build the layer: the files are loaded when the game runs.
param(
    [string]$StreamlineTag = 'v2.14.16',
    # Another folder for them than nvidia-sdk here (`victory get-dlss` names one under %LOCALAPPDATA%\victory).
    [string]$To = '',
    # Skip the signature check below (only if NVIDIA's files fail it for a reason you have looked into).
    [switch]$SkipSignatureCheck
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'   # Invoke-WebRequest's progress bar makes it many times slower
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$sdk = if ($To) { $To } else { Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..')).Path 'nvidia-sdk' }
$sl = Join-Path $sdk 'Streamline'
$bin = Join-Path $sl 'bin\x64'
# What is loaded when the game runs: Streamline's interposer and plugins, DLSS and the frame generation model.
$dlls = 'sl.interposer.dll', 'sl.common.dll', 'sl.dlss.dll', 'sl.dlss_g.dll', 'sl.reflex.dll', 'sl.pcl.dll', 'nvngx_dlss.dll', 'nvngx_dlssg.dll'

# One file from a URL, with curl's progress line where Windows has curl (it has since Windows 10 1803).
function Get-File([string]$Url, [string]$To) {
    New-Item -ItemType Directory -Force (Split-Path $To) | Out-Null
    $part = "$To.part"
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe --proto '=https' --location --fail --silent --show-error --progress-bar --output $part $Url
        if ($LASTEXITCODE -ne 0) { Remove-Item $part -ErrorAction SilentlyContinue; throw "could not get $Url" }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $part -UseBasicParsing -ErrorAction Stop
    }
    Move-Item $part $To -Force
}

# Bytes first..last of a URL.
function Get-Range([string]$Url, [long]$First, [long]$Last) {
    $q = [Net.HttpWebRequest]::Create($Url)
    $q.UserAgent = 'get-nvidia-sdks'
    $q.AddRange($First, $Last)
    $r = $q.GetResponse()
    try {
        if ([int]$r.StatusCode -ne 206) { throw 'the server does not give parts of the file' }
        $expected = $Last - $First + 1
        $cap = if ($expected -gt 0 -and $expected -le 128MB) { [int]$expected } else { 0 }
        $m = [IO.MemoryStream]::new($cap)
        try {
            $r.GetResponseStream().CopyTo($m)
            if ($m.Length -ne $expected) { throw "short HTTP range read (got $($m.Length), expected $expected)" }
            if ($m.Length -eq $m.Capacity -and $m.Length -gt 0) { $bytes = $m.GetBuffer() } else { $bytes = $m.ToArray() }
        } finally { $m.Dispose() }
        , $bytes
    } finally { $r.Close() }
}

# Standard IEEE 802.3 CRC-32 for checking zip entries extracted via HTTP range requests.
# Uses ntdll.dll!RtlComputeCrc32 via one-time P/Invoke for native speed, falling back to
# Windows PowerShell 5.1-safe pure PowerShell if Add-Type is blocked (e.g. Constrained Language Mode).
function Get-Crc32([byte[]]$Data) {
    if ($null -eq $Data -or $Data.Length -eq 0) { return [uint32]0 }
    if (-not $script:CrcNativeChecked) {
        $script:CrcNativeChecked = $true
        if (-not ('VictoryNativeCrc32' -as [type])) {
            try {
                Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
public static class VictoryNativeCrc32 {
    [DllImport("ntdll.dll")]
    public static extern uint RtlComputeCrc32(uint initial, byte[] buffer, int length);
}
'@ -ErrorAction Stop
            } catch {}
        }
        $script:CrcNativeReady = [bool]('VictoryNativeCrc32' -as [type])
    }
    if ($script:CrcNativeReady) {
        try {
            return [VictoryNativeCrc32]::RtlComputeCrc32([uint32]0, $Data, [int]$Data.Length)
        } catch {
            $script:CrcNativeReady = $false
        }
    }
    if (-not $script:CrcTable) {
        [uint32]$poly = [uint32]"0xEDB88320"
        $t = New-Object uint32[] 256
        for ($i = 0; $i -lt 256; $i++) {
            [uint32]$c = $i
            for ($k = 0; $k -lt 8; $k++) {
                if (($c -band [uint32]1) -ne 0) { $c = $poly -bxor ($c -shr 1) } else { $c = $c -shr 1 }
            }
            $t[$i] = $c
        }
        $script:CrcTable = $t
    }
    [uint32]$crc = [uint32]::MaxValue
    $t = $script:CrcTable
    for ($i = 0; $i -lt $Data.Length; $i++) {
        $crc = $t[($crc -bxor [uint32]$Data[$i]) -band [uint32]0xFF] -bxor ($crc -shr 8)
    }
    [uint32]($crc -bxor [uint32]::MaxValue)
}

function Assert-NvidiaSignature([string]$Path) {
    if ($SkipSignatureCheck) { return }
    $sig = Get-AuthenticodeSignature -LiteralPath $Path
    $who = if ($sig.SignerCertificate) { $sig.SignerCertificate.Subject } else { '' }
    if ($sig.Status -ne 'Valid' -or $who -notlike 'CN=NVIDIA Corporation,*') {
        throw "$(Split-Path $Path -Leaf) is not validly signed by NVIDIA Corporation ($($sig.Status)); not kept"
    }
}

# Takes the named files out of a zip on a server without downloading the whole zip: its directory is at
# its end, and matching entries within 2 MB of each other are coalesced into combined HTTP 206 range
# requests (reusing the fetched 2 MB tail when an entry already lies inside it). $Want: a regex on the
# paths in the zip. Each goes into $Into under the part of its path after the SDK's top folder.
function Get-FromZip([string]$Url, [string]$Want, [string]$Into, [hashtable]$Verified = $null) {
    # Where the file really is (the download address redirects), and how long it is.
    $h = [Net.HttpWebRequest]::Create($Url); $h.Method = 'HEAD'; $h.UserAgent = 'get-nvidia-sdks'
    $r = $h.GetResponse()
    try {
        $real = $r.ResponseUri.AbsoluteUri
        $length = $r.ContentLength
    } finally { $r.Close() }
    if ($length -le 0) { throw 'server did not report archive length' }
    $tailLen = [Math]::Min($length, [long]2MB)
    $tailStart = $length - $tailLen
    $tail = Get-Range $real $tailStart ($length - 1)
    $end = -1
    for ($i = $tail.Length - 22; $i -ge 0; $i--) {
        if ($tail[$i] -eq 0x50 -and $tail[$i + 1] -eq 0x4b -and $tail[$i + 2] -eq 5 -and $tail[$i + 3] -eq 6) { $end = $i; break }
    }
    if ($end -lt 0) { throw 'no zip directory found' }
    $dirSize = [long][BitConverter]::ToUInt32($tail, $end + 12)
    $dirAt = [long][BitConverter]::ToUInt32($tail, $end + 16)
    if ($dirAt -eq [uint32]::MaxValue -or $dirSize -eq [uint32]::MaxValue) { throw 'a zip64 archive' }
    if ($dirAt -ge $tailStart -and ($dirAt + $dirSize) -le $length) {
        $from = [int]($dirAt - $tailStart)
        $dir = New-Object byte[] $dirSize
        [Array]::Copy($tail, $from, $dir, 0, [int]$dirSize)
    } else {
        $dir = Get-Range $real $dirAt ($dirAt + $dirSize - 1)
    }

    # Collect all matching central-directory entries first, then sort by archive offset.
    $matched = [Collections.Generic.List[object]]::new()
    $at = 0
    while ($at + 46 -le $dir.Length -and [BitConverter]::ToUInt32($dir, $at) -eq 0x02014b50) {
        $method = [BitConverter]::ToUInt16($dir, $at + 10)
        $crcExpected = [BitConverter]::ToUInt32($dir, $at + 16)
        $packed = [long][BitConverter]::ToUInt32($dir, $at + 20)
        $size = [long][BitConverter]::ToUInt32($dir, $at + 24)
        $nameLen = [int][BitConverter]::ToUInt16($dir, $at + 28)
        $extraLen = [int][BitConverter]::ToUInt16($dir, $at + 30)
        $noteLen = [int][BitConverter]::ToUInt16($dir, $at + 32)
        $headerAt = [long][BitConverter]::ToUInt32($dir, $at + 42)
        $name = [Text.Encoding]::UTF8.GetString($dir, $at + 46, $nameLen)
        $at += 46 + $nameLen + $extraLen + $noteLen
        if ($name -notmatch $Want) { continue }
        if ($headerAt -eq [uint32]::MaxValue -or $packed -eq [uint32]::MaxValue -or $size -eq [uint32]::MaxValue) {
            throw "a zip64 entry: $name"
        }
        # Estimate span including the local header (its extra field may be longer than the directory's).
        $estEnd = [Math]::Min($length - 1, $headerAt + 30 + $nameLen + [Math]::Max($extraLen, 2048) + $packed - 1)
        $matched.Add([pscustomobject]@{
            Name        = $name
            Method      = $method
            CrcExpected = $crcExpected
            Packed      = $packed
            Size        = $size
            HeaderAt    = $headerAt
            EstEnd      = $estEnd
            InTail      = ($headerAt -ge $tailStart -and $estEnd -lt $length)
        })
    }
    if ($matched.Count -eq 0) { return 0 }
    $entries = @($matched | Sort-Object HeaderAt)

    # Coalesce adjacent matching entries whose gap is <= 2 MB into combined HTTP 206 range requests
    # (entries already inside the fetched 2 MB tail reuse $tail with zero HTTP requests).
    $maxGap = [long]2MB
    $chunks = [Collections.Generic.List[object]]::new()
    foreach ($e in $entries) {
        if ($chunks.Count -gt 0) {
            $cur = $chunks[$chunks.Count - 1]
            if ($cur.InTail -eq $e.InTail -and $e.HeaderAt -le ($cur.End + $maxGap)) {
                $cur.Entries.Add($e)
                if ($e.EstEnd -gt $cur.End) { $cur.End = $e.EstEnd }
                continue
            }
        }
        $list = [Collections.Generic.List[object]]::new()
        $list.Add($e)
        $chunks.Add([pscustomobject]@{
            Start   = $e.HeaderAt
            End     = $e.EstEnd
            InTail  = $e.InTail
            Entries = $list
        })
    }

    $rangeReqs = 0
    [long]$rangeBytes = 0
    foreach ($c in $chunks) {
        if (-not $c.InTail) {
            $rangeReqs++
            $rangeBytes += ($c.End - $c.Start + 1)
        }
    }
    Write-Host ("  fetching {0} files in {1} range request(s) ({2:N1} MB)..." -f $entries.Count, $rangeReqs, ($rangeBytes / 1MB))

    New-Item -ItemType Directory -Force $Into | Out-Null
    $rootFull = [IO.Path]::GetFullPath($Into).TrimEnd('\') + '\'
    $got = 0
    foreach ($c in $chunks) {
        if ($c.InTail) {
            $chunkBuf = $tail
            $bufBase = $tailStart
        } else {
            $chunkBuf = Get-Range $real $c.Start $c.End
            $bufBase = $c.Start
        }
        foreach ($e in $c.Entries) {
            $off = [int]($e.HeaderAt - $bufBase)
            if ($off -lt 0 -or ($off + 30) -gt $chunkBuf.Length) {
                throw "local header out of range for $($e.Name)"
            }
            if ([BitConverter]::ToUInt32($chunkBuf, $off) -ne 0x04034b50) {
                throw "no file header for $($e.Name)"
            }
            $localNameLen = [int][BitConverter]::ToUInt16($chunkBuf, $off + 26)
            $localExtraLen = [int][BitConverter]::ToUInt16($chunkBuf, $off + 28)
            $dataOff = 30 + $localNameLen + $localExtraLen
            $srcBuf = $chunkBuf
            $srcOff = $off + $dataOff
            if ($e.Packed -gt 0 -and ($srcOff + $e.Packed) -gt $chunkBuf.Length) {
                # Local extra field pushed compressed bytes past the chunk end: fetch this entry cleanly.
                $exactStart = $e.HeaderAt + $dataOff
                $exactEnd = $exactStart + $e.Packed - 1
                if ($exactEnd -ge $length) {
                    throw "compressed data past end of archive for $($e.Name)"
                }
                if ($exactStart -ge $tailStart) {
                    $srcBuf = $tail
                    $srcOff = [int]($exactStart - $tailStart)
                } else {
                    $srcBuf = Get-Range $real $exactStart $exactEnd
                    $srcOff = 0
                }
            }
            if ($e.Method -eq 0) {
                if ($e.Packed -ne $e.Size) { throw "$($e.Name) stored size mismatch ($($e.Packed) vs $($e.Size))" }
                $bytes = New-Object byte[] $e.Size
                if ($e.Size -gt 0) { [Array]::Copy($srcBuf, $srcOff, $bytes, 0, [int]$e.Size) }
            } elseif ($e.Method -eq 8) {
                if ($e.Packed -eq 0) { throw "$($e.Name) has empty deflate stream" }
                $initCap = if ($e.Size -gt 0 -and $e.Size -le 128MB) { [int]$e.Size } else { 0 }
                $out = [IO.MemoryStream]::new($initCap)
                $in = [IO.MemoryStream]::new($srcBuf, $srcOff, [int]$e.Packed, $false)
                $z = [IO.Compression.DeflateStream]::new($in, [IO.Compression.CompressionMode]::Decompress)
                try {
                    $z.CopyTo($out)
                    if ($out.Length -eq $out.Capacity -and $out.Length -gt 0) {
                        $bytes = $out.GetBuffer()
                    } else {
                        $bytes = $out.ToArray()
                    }
                } finally {
                    $z.Dispose()
                    $in.Dispose()
                    $out.Dispose()
                }
            } else {
                throw "$($e.Name) is packed in a way this script does not know ($($e.Method))"
            }
            if ($bytes.Length -ne $e.Size) {
                throw "$($e.Name) came out $($bytes.Length) bytes long, not $($e.Size)"
            }
            $crcActual = Get-Crc32 $bytes
            if ($crcActual -ne $e.CrcExpected) {
                throw "$($e.Name) failed CRC-32 check (got 0x$($crcActual.ToString('X8')), expected 0x$($e.CrcExpected.ToString('X8')))"
            }
            $rel = ($e.Name -replace '^.*?(?=(bin/x64/|license\.txt$))', '') -replace '/', '\'
            $to = [IO.Path]::GetFullPath((Join-Path $Into $rel))
            if (-not $to.StartsWith($rootFull, [StringComparison]::OrdinalIgnoreCase)) {
                throw "refusing archive entry outside destination: $($e.Name)"
            }
            New-Item -ItemType Directory -Force (Split-Path $to) | Out-Null
            $part = "$to.part"
            [IO.File]::WriteAllBytes($part, $bytes)
            if ($to -like '*.dll') {
                try { Assert-NvidiaSignature $part } catch { Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue; throw }
            }
            Move-Item -LiteralPath $part -Destination $to -Force
            if ($to -like '*.dll' -and $null -ne $Verified) {
                $Verified[(Split-Path -Leaf $to)] = $true
            }
            Write-Host ("  {0}  {1:N1} MB" -f $rel, ($e.Size / 1MB))
            $got++
        }
    }
    $got
}

# These DLLs are loaded into the game's process, so each one must carry a valid Authenticode signature
# from NVIDIA before it is kept. A file that fails is deleted, so a bad download is never used by accident.
function Assert-NvidiaSigned([string[]]$Names) {
    if ($SkipSignatureCheck) { Write-Host '  signature check skipped (-SkipSignatureCheck)'; return }
    $bad = @()
    foreach ($n in $Names) {
        $f = Join-Path $bin $n
        if (-not (Test-Path -LiteralPath $f)) { continue }
        $sig = Get-AuthenticodeSignature -LiteralPath $f
        $who = if ($sig.SignerCertificate) { $sig.SignerCertificate.Subject } else { '' }
        if ($sig.Status -ne 'Valid' -or $who -notlike 'CN=NVIDIA Corporation,*') {
            $bad += "$n ($($sig.Status)$(if ($who) { ', ' + $who }))"
            Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue
        }
    }
    if ($bad) { throw "Not signed by NVIDIA, removed: $($bad -join '; '). Run again, or see -SkipSignatureCheck." }
    Write-Host '  signatures: all valid, signed by NVIDIA'
}

function Test-DllReady([string]$Name) {
    $p = Join-Path $bin $Name
    (Test-Path -LiteralPath $p -PathType Leaf) -and ((Get-Item -LiteralPath $p).Length -gt 0)
}

Write-Host "NVIDIA Streamline $StreamlineTag with DLSS and frame generation, from github.com/NVIDIA-RTX/Streamline (about 70 MB):"
$missing = @($dlls | Where-Object { -not (Test-DllReady $_) })
if (-not $missing) {
    try {
        Assert-NvidiaSigned $dlls
        Write-Host "  all there already: $bin"
        return
    } catch {
        Write-Host '  re-fetching corrupted or unsigned NVIDIA DLLs...'
    }
}

$verified = [hashtable]::new([StringComparer]::OrdinalIgnoreCase)
$url = "https://github.com/NVIDIA-RTX/Streamline/releases/download/$StreamlineTag/streamline-sdk-$StreamlineTag.zip"
$names = ($dlls | ForEach-Object { [regex]::Escape($_) }) -join '|'
$want = "(^|/)bin/x64/($names|[^/]*license[^/]*\.txt)$|^([^/]+/)?license\.txt$"
try { [void](Get-FromZip $url $want $sl $verified) }
catch { Write-Host "  Taking the files out of the archive in place did not work ($($_.Exception.Message))." }

# If Get-FromZip stopped partway, check any pre-existing DLLs not refreshed in this run so corrupted
# files are deleted before deciding whether the full-archive fallback is needed.
$unverified = @($dlls | Where-Object { -not $verified.ContainsKey($_) -and (Test-DllReady $_) })
if ($unverified) {
    try {
        Assert-NvidiaSigned $unverified
        foreach ($u in $unverified) { $verified[$u] = $true }
    } catch {
        Write-Host "  pre-existing DLL check failed ($($_.Exception.Message)); falling back to full archive."
    }
}

if (@($dlls | Where-Object { -not (Test-DllReady $_) })) {
    # The whole archive then (263 MB).
    Write-Host '  Getting the whole archive instead (263 MB) ...'
    $zip = Join-Path $sdk "streamline-sdk-$StreamlineTag.zip"
    $into = Join-Path $sdk 'streamline-unpacked'
    try {
        Get-File $url $zip
        Expand-Archive -Path $zip -DestinationPath $into -Force -ErrorAction Stop
        $found = Get-ChildItem $into -Recurse -Filter 'sl.interposer.dll' |
            Where-Object { $_.FullName -match '\\bin\\x64\\sl\.interposer\.dll$' -and $_.FullName -notmatch '\\development\\' } |
            Select-Object -First 1
        if (-not $found) { throw 'The Streamline archive has no bin\x64\sl.interposer.dll.' }
        $top = Split-Path (Split-Path (Split-Path $found.FullName))
        New-Item -ItemType Directory -Force $bin | Out-Null
        Get-ChildItem (Join-Path $top 'bin\x64') -File |
            Where-Object { $dlls -contains $_.Name -or $_.Name -match 'license.*\.txt$' } |
            ForEach-Object {
                $dest = Join-Path $bin $_.Name
                $part = "$dest.part"
                Copy-Item -LiteralPath $_.FullName -Destination $part -Force
                if ($_.Extension -eq '.dll') {
                    try { Assert-NvidiaSignature $part } catch { Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue; throw }
                }
                Move-Item -LiteralPath $part -Destination $dest -Force
                if ($_.Extension -eq '.dll') { $verified[$_.Name] = $true }
            }
        Copy-Item (Join-Path $top 'license.txt') $sl -Force -ErrorAction SilentlyContinue
    } finally {
        Remove-Item $into -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item $zip -Force -ErrorAction SilentlyContinue
    }
}

$still = @($dlls | Where-Object { -not (Test-DllReady $_) })
if ($still) { throw "Not there after all: $($still -join ', ')" }
$remaining = @($dlls | Where-Object { -not $verified.ContainsKey($_) })
if ($remaining) {
    Assert-NvidiaSigned $remaining
} elseif ($SkipSignatureCheck) {
    Write-Host '  signature check skipped (-SkipSignatureCheck)'
} else {
    Write-Host '  signatures: all valid, signed by NVIDIA'
}
Write-Host "  licences: $(Join-Path $sl 'license.txt') (Streamline) and the *.license.txt files in $bin (DLSS, Reflex)"
Write-Host ''
Write-Host 'Done. They are used from the next start.'
