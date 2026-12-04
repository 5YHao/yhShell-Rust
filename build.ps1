param([switch]$Release,[switch]$Test,[switch]$Package)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$localCargo = Join-Path $root '.tools\cargo\bin\cargo.exe'
if (Test-Path $localCargo) {
    $env:CARGO_HOME = Join-Path $root '.tools\cargo'
    $env:RUSTUP_HOME = Join-Path $root '.tools\rustup'
    $env:PATH = "$(Join-Path $root '.tools\cargo\bin');$env:PATH"
}
$gcc = Join-Path $root '.tools\w64devkit\bin'
if (Test-Path $gcc) {
    $env:PATH = "$gcc;$env:PATH"
    $runtimeLibs = Join-Path $root '.tools\rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\lib\self-contained'
    if (Test-Path $runtimeLibs) { $env:LIBRARY_PATH = $runtimeLibs }
}
$env:CARGO_HTTP_MULTIPLEXING = 'false'
$env:CARGO_HTTP_TIMEOUT = '60'
Push-Location $root
try {
    if ($Test) { cargo test; if ($LASTEXITCODE) { throw 'Rust tests failed' } }
    $cargoArgs = @('build')
    if ($Release -or $Package) { $cargoArgs += '--release' }
    cargo @cargoArgs
    if ($LASTEXITCODE) { throw 'Rust build failed' }
    $profile = if ($Release -or $Package) { 'release' } else { 'debug' }
    # GNU WebView2 bindings load Microsoft's official loader DLL dynamically.
    $loader = Get-ChildItem "target\$profile\build\webview2-com-sys\*\out\x64\WebView2Loader.dll" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($loader) { Copy-Item $loader.FullName "target\$profile\WebView2Loader.dll" -Force }
    if ($Package) {
        New-Item -ItemType Directory -Force dist | Out-Null
        $version = ((Select-String -Path Cargo.toml -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value)
        $destination = Join-Path $root "dist\yhShell-Rust-$version-windows-x64"
        New-Item -ItemType Directory -Force $destination | Out-Null
        Copy-Item target\release\yhshell-rust.exe "$destination\yhShell-Rust.exe" -Force
        if (Test-Path target\release\WebView2Loader.dll) { Copy-Item target\release\WebView2Loader.dll $destination -Force }
        Copy-Item README.md $destination -Force
        Compress-Archive "$destination\*" "$destination.zip" -Force
        Get-FileHash "$destination.zip" -Algorithm SHA256 | ForEach-Object { "$($_.Hash.ToLower())  $([IO.Path]::GetFileName($_.Path))" } | Set-Content dist\SHA256SUMS.txt -Encoding utf8
    }
} finally { Pop-Location }
