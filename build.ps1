param([switch]$Release,[switch]$Test,[switch]$Package,[switch]$Dev)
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
$localOpenSsl = Join-Path $root '.tools\strawberry-perl\c'
if ((Test-Path $gcc) -and -not $env:OPENSSL_DIR -and (Test-Path "$localOpenSsl\lib\libcrypto.a")) {
    $env:OPENSSL_DIR = $localOpenSsl
    $env:OPENSSL_STATIC = '0'
    $env:OPENSSL_NO_VENDOR = '1'
}
if (-not $env:OPENSSL_DIR) {
    $localPerl = Join-Path $root '.tools\strawberry-perl\perl\bin\perl.exe'
    if (-not $env:OPENSSL_SRC_PERL -and (Test-Path $localPerl)) { $env:OPENSSL_SRC_PERL = $localPerl }
}
$openSslRuntime = @()
if ($env:OPENSSL_DIR -eq $localOpenSsl) {
    $env:PATH = "$env:PATH;$localOpenSsl\bin"
    $openSslRuntime = @('libcrypto-3-x64__.dll', 'libssl-3-x64__.dll', 'zlib1__.dll')
}
$env:CARGO_HTTP_MULTIPLEXING = 'false'
$env:CARGO_HTTP_TIMEOUT = '60'
Push-Location $root
try {
    if ($Dev) {
        if ($Release -or $Test -or $Package) { throw '-Dev cannot be combined with -Release, -Test or -Package' }
        & (Join-Path $root 'node_modules\.bin\tauri.cmd') dev
        if ($LASTEXITCODE) { throw 'Tauri development failed' }
        return
    }
    if ($Package) {
        $nsis = Get-Command makensis.exe -ErrorAction SilentlyContinue
        if (-not $nsis) {
            $nsisCandidates = @(
                "${env:ProgramFiles(x86)}\NSIS\makensis.exe",
                "$env:ProgramFiles\NSIS\makensis.exe"
            )
            $nsisPath = $nsisCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
            if ($nsisPath) { $nsis = Get-Command $nsisPath }
        }
        if (-not $nsis) { throw 'NSIS not found. Install NSIS 3 and add makensis.exe to PATH to build the installer.' }
    }
    if ($Test) { cargo test; if ($LASTEXITCODE) { throw 'Rust tests failed' } }
    $cargoArgs = @('build')
    if ($Release -or $Package) { $cargoArgs += '--release' }
    cargo @cargoArgs
    if ($LASTEXITCODE) { throw 'Rust build failed' }
    $profile = if ($Release -or $Package) { 'release' } else { 'debug' }
    # GNU WebView2 bindings load Microsoft's official loader DLL dynamically.
    $loader = Get-ChildItem "target\$profile\build\webview2-com-sys\*\out\x64\WebView2Loader.dll" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($loader) { Copy-Item $loader.FullName "target\$profile\WebView2Loader.dll" -Force }
    foreach ($dll in $openSslRuntime) { Copy-Item "$localOpenSsl\bin\$dll" "target\$profile\$dll" -Force }
    if ($Package) {
        New-Item -ItemType Directory -Force dist | Out-Null
        $version = ((Select-String -Path Cargo.toml -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value)
        $destination = Join-Path $root "dist\yhShell-Rust-$version-windows-x64"
        New-Item -ItemType Directory -Force $destination | Out-Null
        Copy-Item target\release\yhshell-rust.exe "$destination\yhShell-Rust.exe" -Force
        if (Test-Path target\release\WebView2Loader.dll) { Copy-Item target\release\WebView2Loader.dll $destination -Force }
        foreach ($dll in $openSslRuntime) { Copy-Item "target\release\$dll" $destination -Force }
        Copy-Item README.md $destination -Force
        Compress-Archive "$destination\*" "$destination.zip" -Force
        $installer = Join-Path $root "dist\yhShell-Rust-$version-windows-x64-setup.exe"
        & $nsis.Source /V2 "/DVERSION=$version" "/DPROJECT_DIR=$root" "/DPACKAGE_DIR=$destination" "/DOUTPUT_FILE=$installer" (Join-Path $root 'installer\windows.nsi')
        if ($LASTEXITCODE) { throw 'NSIS installer build failed' }
        Get-FileHash -Path "$destination.zip", $installer -Algorithm SHA256 | ForEach-Object { "$($_.Hash.ToLower())  $([IO.Path]::GetFileName($_.Path))" } | Set-Content dist\SHA256SUMS.txt -Encoding utf8
        Write-Host "ZIP: $destination.zip"
        Write-Host "Installer: $installer"
    }
} finally { Pop-Location }
