# Fetches VISE v1.2.2 (github.com/letilav0/VISE, MIT-licensed script extender, Luau runtime,
# ViceHook 0.34.0 compatibility layer, runtime VFS, texture replacer, and in-game trainer menu; ~19.5 MB) into
# %LOCALAPPDATA%\victory\vise (or $env:VICTORY_HOME\vise, or the folder -To names).
# The ZIP archive and its core runtime binaries are verified against the exact SHA-256 digests
# published with VISE v1.2.2 (SHA256SUMS.txt). User configuration files (vise.ini,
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

$version = '1.2.2'
$prefix = "VISE-Runner-Bundle-$version-windows-x64/"
$packageHash = '06F92C6684E45F3EB51930889DB33A2E8033FBECB0DD18BD5C2AB4086C249CDD'
$coreHash    = 'A6651556D28A47E885C646D39A0126F80BF26DF468030CBD034B14EC56A455A9'
$url = "https://github.com/letilav0/VISE/releases/download/v$version/VISE-Runner-Bundle-$version-windows-x64.zip"

$pinnedHashes = @{
    'vise_core.dll'             = $coreHash
    'ViceHook.dll'              = '2A006C2FB1532A7D496FD7C6753493864BA6A39E03C024C3022D40CC6000497A'
    'xinput1_4.dll'             = 'F8A26120AE1C9B181015F38B3100DB9C3CAEF97576C24A3360761A4E44A3A9E6'
    'vise-bundle.json'          = '0E29491DDE216DE04F5FA871E2A29C51F6054FA0BDCC54BCB7C7ABEE3E29DF81'
    'plugins/vise-luau.asi'     = 'EF5F02FE979E9C710A0E7053BAEA1F783DFBF9B8A508637EA6A77AC6A59354C3'
    'plugins/vise-menu.asi'     = '86F99490B0FBA2D9E6A101AB8466478AA1923494486E96DD6968B8D673CE7109'
    'plugins/vise-mnk.asi'      = 'D15C9A01DFE212B16E0E11CC2F842B8C5348DC85A4128FDF856C3943BD8543C9'
    'plugins/vise-textures.asi' = 'A9AE49E05D2FB6021BADFAB1DD6D779444023D4B58D41BB3CAA7931F04CE5F08'
    'plugins/vise-vfs.asi'      = 'D143925CC244FE4201F402201348C50FF61C713034AF8B404C506ADB28B62A9F'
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

Write-Host "VISE v$version (MIT-licensed script extender & mod framework), from github.com/letilav0/VISE (~19.5 MB):"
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
        'mods/stream/README.txt',
        'mods/textures/README.txt'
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
    foreach ($sub in @('plugins', 'plugins\.disabled', 'scripts', 'scripts\.disabled', 'mods', 'mods\stream', 'mods\textures', 'packages')) {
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
