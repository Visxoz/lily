# Rebuilds vendor/<crate> from crates.io with patches/<crate>.patch applied.
# Run after cloning and after updating Slint.
# CI vendors into a folder outside the repo with -Destination.
param([string]$Destination)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
if (-not $Destination) { $Destination = Join-Path $root 'vendor' }
$lock = Get-Content (Join-Path $root 'Cargo.lock') -Raw

$slintVersion = {
    if ($lock -notmatch 'name = "i-slint-core-macros"\r?\nversion = "([^"]+)"') {
        throw 'i-slint-core-macros is not in Cargo.lock'
    }
    $Matches[1]
}

$crates = @(
    @{
        # Pinned to the same crates.io Slint version as i-slint-core-macros.
        Name    = 'i-slint-common'
        Version = $slintVersion
        Hint    = 'Slint changed how it loads SLINT_FONT_PATH. Check whether it still reads the files into memory, and update or drop the patch.'
    },
    @{
        # Intentionally omits parley's complex-scripts (~2.9 MB .rdata savings) and lets the renderer evict idle Parley caches.
        Name    = 'i-slint-core'
        Version = $slintVersion
        Hint    = 'Slint changed its Parley text layout cache or features. Check textlayout/sharedparley and Cargo.toml, and update the patch.'
    },
    @{
        # Lazily initializes AccessKit on Windows so UIAutomationCore stays unloaded without a screen reader.
        Name    = 'i-slint-backend-winit'
        Version = $slintVersion
        Hint    = 'Slint changed its winit AccessKit integration. Check accesskit.rs, event_loop.rs, and winitwindowadapter.rs, and update the patch.'
    },
    @{
        # Uses native D3D12 with small slabs, idle cache trimming, and surface drop while minimized.
        Name    = 'i-slint-renderer-skia'
        Version = $slintVersion
        Hint    = 'Slint changed the Skia renderer. Check D3D12 surface, idle cache trim, and minimize teardown, and update the patch.'
    }
)

New-Item -ItemType Directory -Force $Destination | Out-Null
foreach ($c in $crates) {
    $name = $c.Name
    $version = & $c.Version
    $vendor = Join-Path $Destination $name
    $patch = Join-Path $root "patches\$name.patch"

    $staging = Join-Path ([IO.Path]::GetTempPath()) "$name-$version-$PID"
    New-Item -ItemType Directory -Force $staging | Out-Null
    try {
        $crate = Join-Path $staging 'crate.tar.gz'
        Write-Host "Fetching $name $version"
        Invoke-WebRequest "https://static.crates.io/crates/$name/$name-$version.crate" -OutFile $crate
        # Path patches get no checksum in Cargo.lock, so check the index's as Cargo would.
        $index = (Invoke-WebRequest "https://index.crates.io/$($name.Substring(0, 2))/$($name.Substring(2, 2))/$name" -UseBasicParsing).Content
        $entry = $index -split "`n" | Where-Object { $_.Contains("`"vers`":`"$version`"") } |
            ForEach-Object { $_ | ConvertFrom-Json }
        if (-not $entry) { throw "$name $version is not in the crates.io index" }
        if ((Get-FileHash $crate -Algorithm SHA256).Hash -ne $entry.cksum) {
            throw "$name $version does not match its crates.io checksum"
        }
        tar -xzf $crate -C $staging
        if ($LASTEXITCODE -ne 0) { throw "could not unpack $name" }
        $source = Join-Path $staging "$name-$version"
        foreach ($file in '.cargo_vcs_info.json', '.cargo-ok', 'Cargo.toml.orig', 'Cargo.lock') {
            Remove-Item (Join-Path $source $file) -Force -ErrorAction SilentlyContinue
        }

        git -C $source apply --check $patch
        if ($LASTEXITCODE -ne 0) {
            throw "patches\$name.patch no longer applies to $name $version. $($c.Hint)"
        }
        git -C $source apply $patch

        if (Test-Path $vendor) { Remove-Item $vendor -Recurse -Force }
        Move-Item $source $vendor
        Write-Host "Vendored $name $version with its patch"
    }
    finally {
        Remove-Item $staging -Recurse -Force -ErrorAction SilentlyContinue
    }
}
