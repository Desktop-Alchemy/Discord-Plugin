param([string]$Destination)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$target = Join-Path $root 'target'
$triple = 'x86_64-pc-windows-msvc'
$package = Join-Path $root 'package'
$cargoManifest = Join-Path $root 'Cargo.toml'
$manifestPath = Join-Path $package 'plugin.json'
$manifest = Get-Content -Raw -Encoding UTF8 -LiteralPath $manifestPath | ConvertFrom-Json
$metadata = & cargo metadata --manifest-path $cargoManifest --locked --no-deps --format-version 1
if ($LASTEXITCODE -ne 0) { throw 'Could not read the locked Rust package metadata.' }
$crate = ($metadata | ConvertFrom-Json).packages | Where-Object { $_.name -eq 'alchemy-discord-plugin' }
if ($crate.version -ne $manifest.version) { throw 'Cargo and plugin versions must match.' }
if (!$Destination) { $Destination = "output/Discord-$($manifest.version)-windows-x64.m18plugin" }
if (![IO.Path]::IsPathRooted($Destination)) { $Destination = Join-Path $root $Destination }
$destinationPath = [IO.Path]::GetFullPath($Destination)
if ([IO.Path]::GetExtension($destinationPath) -ne '.m18plugin') {
    throw 'Use an .m18plugin output path.'
}

& cargo build --manifest-path $cargoManifest --locked --release --target $triple --target-dir $target --bin alchemy-discord
if ($LASTEXITCODE -ne 0) { throw "Discord plugin build failed ($LASTEXITCODE)." }
$entries = [ordered]@{
    'plugin.json' = $manifestPath
    'alchemy-discord.exe' = Join-Path $target "$triple/release/alchemy-discord.exe"
    'ASSET-NOTICES.txt' = Join-Path $package 'ASSET-NOTICES.txt'
    'LICENSE-PHOSPHOR-MIT.txt' = Join-Path $package 'LICENSE-PHOSPHOR-MIT.txt'
}
if ($manifest.executable -ne 'alchemy-discord.exe') { throw 'Unexpected manifest executable.' }
foreach ($icon in $manifest.icons | Sort-Object -Property path) {
    if ($icon.path -cnotmatch '^icons/[a-z0-9-]+\.png$') { throw "Invalid icon path: $($icon.path)" }
    $entries[$icon.path] = Join-Path $package $icon.path
}

Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$parent = Split-Path -Parent $destinationPath
[IO.Directory]::CreateDirectory($parent) | Out-Null
$temporary = Join-Path $parent ([guid]::NewGuid().ToString('N') + '.tmp')
try {
    $archive = [IO.Compression.ZipFile]::Open($temporary, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($entry in $entries.GetEnumerator()) {
            $item = $archive.CreateEntry($entry.Key, [IO.Compression.CompressionLevel]::Optimal)
            $item.LastWriteTime = [DateTimeOffset]::Parse('1980-01-01T00:00:00+00:00')
            $inputFile = [IO.File]::OpenRead($entry.Value)
            try {
                $outputFile = $item.Open()
                try { $inputFile.CopyTo($outputFile) }
                finally { $outputFile.Dispose() }
            } finally {
                $inputFile.Dispose()
            }
        }
    } finally {
        $archive.Dispose()
    }
    if ([IO.File]::Exists($destinationPath)) {
        [IO.File]::Replace($temporary, $destinationPath, [NullString]::Value)
    } else {
        [IO.File]::Move($temporary, $destinationPath)
    }
} finally {
    if ([IO.File]::Exists($temporary)) { [IO.File]::Delete($temporary) }
}
Write-Output $destinationPath
