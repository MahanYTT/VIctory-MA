# Fetches VISE v0.7.1 (github.com/letilav0/VISE, MIT-licensed script extender, Luau runtime,
# ViceHook 0.10.1 compatibility layer, runtime VFS, and in-game trainer menu; ~6.5 MB) into
# %LOCALAPPDATA%\victory\vise (or $env:VICTORY_HOME\vise, or the folder -To names).
# The ZIP archive and its core runtime binaries are verified against the exact SHA-256 digests
# published with VISE v0.7.1 (SHA256SUMS.txt). User configuration files (vise.ini,
# plugins\vise-menu-settings.json, plugins\vise-mnk.ini, plugins\vise-vfs.ini), user mods\
# assets, custom scripts\, and disabled plugin/script states are preserved across upgrades.
param(
    [Alias('Dest')]
    [string]$To = ''
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$dir = if ($To) {
    $To
} elseif ($env:VICTORY_HOME) {
    Join-Path $env:VICTORY_HOME 'vise'
} else {
    Join-Path $env:LOCALAPPDATA 'victory\vise'
}

$version = '0.7.1'
$prefix = "VISE-Runner-Bundle-$version-windows-x64/"
$packageHash = 'FE435141E72282498AEA1E2E82FD5A4058B3642964179A5935F323EF9100D2AD'
$coreHash    = 'F7773F6B41F012008325A9302D549E5E1E6465D2221FD6C7CBC540E8D0DD6688'
$url = "https://github.com/letilav0/VISE/releases/download/v$version/VISE-Runner-Bundle-$version-windows-x64.zip"

$pinnedHashes = @{
    'vise_core.dll'         = $coreHash
    'ViceHook.dll'          = 'FBD1FA86871FD9FB96E3780B3F25F2BEFCBD055EBA7C9B29B15FE53974108147'
    'xinput1_4.dll'         = '97CD3D0FD5914870E87814970FE469CCB1CE78A6BA43A357A30743767430E759'
    'vise-bundle.json'      = 'BF8AD391650A6471E82FBA231F6B84837981E880D40BC3800B7B37847E14456F'
    'plugins/vise-luau.asi' = '7EBE824F3F38F539ECF3737B3F6AE951E5904FB056B6AE86C9E835330FEAEBCD'
    'plugins/vise-menu.asi' = '7471F6E38194B87EEDE3B362AC045A018D07B5EDFDD2461774C72946B6DAEA0F'
    'plugins/vise-mnk.asi'  = '84F6CC638F6668F3FB5110BFD74BFAF3B26BE8ED0C3EBCBB920FAFDA5C0B14AD'
    'plugins/vise-vfs.asi'  = '30B510871BC61BA9420071DEB7807C3D4480CA259FB463A059F3D5645B2BF7DD'
}

$coreTarget = Join-Path $dir 'vise_core.dll'
$bundleTarget = Join-Path $dir 'vise-bundle.json'
if ((Test-Path -LiteralPath $coreTarget) -and
    (Test-Path -LiteralPath $bundleTarget) -and
    (Get-FileHash -LiteralPath $coreTarget -Algorithm SHA256).Hash -eq $coreHash -and
    (Get-FileHash -LiteralPath $bundleTarget -Algorithm SHA256).Hash -eq $pinnedHashes['vise-bundle.json']) {
    Write-Host "VISE v$version is already installed in $dir"
    exit 0
}

Write-Host "VISE v$version (MIT-licensed script extender & mod framework), from github.com/letilav0/VISE (~6.5 MB):"
New-Item -ItemType Directory -Force -Path $dir | Out-Null
$part = Join-Path $dir "VISE-Runner-Bundle-$version-windows-x64.zip.part"
$stage = Join-Path $dir ".stage-vise-$version-$PID"

try {
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe --proto '=https' --location --fail --silent --show-error --progress-bar --output $part $url
        if ($LASTEXITCODE -ne 0) { throw "could not download $url" }
    } else {
        Invoke-WebRequest -Uri $url -OutFile $part -UseBasicParsing
    }

    $gotPkg = (Get-FileHash -LiteralPath $part -Algorithm SHA256).Hash
    if ($gotPkg -ne $packageHash) {
        throw "VISE v$version archive SHA-256 mismatch (got $gotPkg, expected $packageHash); not kept"
    }

    if (Test-Path -LiteralPath $stage) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead($part)
    try {
        $stageFull = [IO.Path]::GetFullPath($stage)
        if (-not $stageFull.EndsWith('\')) { $stageFull += '\' }

        foreach ($entry in $zip.Entries) {
            if ([string]::IsNullOrEmpty($entry.Name)) { continue }
            $fullName = $entry.FullName.Replace('\', '/')
            if ($fullName.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
                $rel = $fullName.Substring($prefix.Length)
            } else {
                $rel = $fullName
            }
            if ([string]::IsNullOrWhiteSpace($rel)) { continue }
            if ($rel.StartsWith('/') -or $rel.Contains('..') -or $rel.Contains(':')) {
                throw "refused unsafe archive entry: $fullName"
            }
            $dst = [IO.Path]::GetFullPath((Join-Path $stage ($rel.Replace('/', '\'))))
            if (-not $dst.StartsWith($stageFull, [StringComparison]::OrdinalIgnoreCase)) {
                throw "archive entry escapes stage directory: $fullName"
            }
            $parent = Split-Path -Parent $dst
            if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dst, $true)
        }
    } finally {
        $zip.Dispose()
    }

    # Verify all pinned core/plugin hashes before deploying into $dir.
    foreach ($rel in $pinnedHashes.Keys) {
        $stagedFile = Join-Path $stage ($rel.Replace('/', '\'))
        if (-not (Test-Path -LiteralPath $stagedFile)) {
            throw "VISE archive missing required file: $rel"
        }
        $got = (Get-FileHash -LiteralPath $stagedFile -Algorithm SHA256).Hash
        if ($got -ne $pinnedHashes[$rel]) {
            throw "VISE file $rel SHA-256 mismatch (got $got, expected $($pinnedHashes[$rel]))"
        }
    }

    # Also verify every entry listed in SHA256SUMS.txt inside the bundle.
    $sumsPath = Join-Path $stage 'SHA256SUMS.txt'
    if (Test-Path -LiteralPath $sumsPath) {
        foreach ($line in (Get-Content -LiteralPath $sumsPath)) {
            if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
                $want = $Matches[1].ToUpperInvariant()
                $rel = $Matches[2].Replace('\', '/').TrimStart('./')
                $sf = Join-Path $stage ($rel.Replace('/', '\'))
                if (-not (Test-Path -LiteralPath $sf)) {
                    throw "VISE bundle missing file listed in SHA256SUMS.txt: $rel"
                }
                $got = (Get-FileHash -LiteralPath $sf -Algorithm SHA256).Hash
                if ($got -ne $want) {
                    throw "VISE SHA256SUMS mismatch for $rel (got $got, expected $want)"
                }
            }
        }
    }

    # Deploy extracted files while preserving user configs, mods, scripts, and disabled states.
    $preserveIfExists = @(
        'vise.ini',
        'plugins/vise-menu-settings.json',
        'plugins/vise-mnk.ini',
        'plugins/vise-vfs.ini',
        'mods/README.txt',
        'mods/stream/README.txt'
    )
    $stagePrefix = [IO.Path]::GetFullPath($stage)
    if (-not $stagePrefix.EndsWith('\')) { $stagePrefix += '\' }

    Get-ChildItem -LiteralPath $stage -Recurse -File | ForEach-Object {
        $relWin = $_.FullName.Substring($stagePrefix.Length)
        $relPosix = $relWin.Replace('\', '/')

        # If a bundled plugin was previously moved to plugins/.disabled/ by the user,
        # update it in .disabled/ instead of silently re-enabling it.
        if ($relPosix -match '^plugins/([^/]+\.asi)$') {
            $leaf = $Matches[1]
            $disabledDst = Join-Path $dir "plugins\.disabled\$leaf"
            $activeDst = Join-Path $dir "plugins\$leaf"
            if ((Test-Path -LiteralPath $disabledDst) -and -not (Test-Path -LiteralPath $activeDst)) {
                Copy-Item -LiteralPath $_.FullName -Destination $disabledDst -Force
                return
            }
        }

        $targetFile = Join-Path $dir $relWin
        if ($preserveIfExists -contains $relPosix -and (Test-Path -LiteralPath $targetFile)) {
            return
        }

        # Preserve disabled proxy state if user manually disabled xinput1_4.dll.
        if ($relPosix -eq 'xinput1_4.dll') {
            $offProxy = Join-Path $dir 'xinput1_4.dll.off'
            if ((Test-Path -LiteralPath $offProxy) -and -not (Test-Path -LiteralPath $targetFile)) {
                Copy-Item -LiteralPath $_.FullName -Destination $offProxy -Force
                return
            }
        }

        $targetParent = Split-Path -Parent $targetFile
        if ($targetParent) { New-Item -ItemType Directory -Force -Path $targetParent | Out-Null }
        Copy-Item -LiteralPath $_.FullName -Destination $targetFile -Force
    }

    # Ensure standard user directories exist.
    foreach ($sub in @('plugins', 'plugins\.disabled', 'scripts', 'scripts\.disabled', 'mods', 'mods\stream')) {
        New-Item -ItemType Directory -Force -Path (Join-Path $dir $sub) | Out-Null
    }

    # Ensure vise-mnk.asi stays in standby under both victory.exe and renamed launcher
    # hosts (e.g. dxhost64.exe) on fresh installs so VIctory-MA's native M&K is undisturbed.
    $mnkIni = Join-Path $dir 'plugins\vise-mnk.ini'
    if (-not (Test-Path -LiteralPath $mnkIni)) {
        $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        [System.IO.File]::WriteAllText(
            $mnkIni,
            "# Defaulted off by VIctory-MA (native M&K built in). Set enabled = 1 to opt in.`r`nenabled = 0`r`nmouse_look_on_start = 0`r`n",
            $utf8NoBom
        )
    }
} finally {
    Remove-Item -LiteralPath $part -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "  VISE v$version verified (SHA-256) and installed in $dir"
Write-Host "  Press Insert in-game to open VISE Menu (plugins/, scripts/, mods/ under $dir)"
