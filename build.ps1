param([switch]$Release,[switch]$Test,[switch]$Package,[switch]$Dev)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot

function Assert-PackagePathNotReparsePoint {
    param([string]$Path)
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Refusing to package through a symbolic link or junction: $Path"
    }
}

function Stop-StagedApp {
    param([string]$AppPath)
    Assert-PackagePathNotReparsePoint $AppPath
    if (-not (Test-Path -LiteralPath $AppPath -PathType Leaf)) { return }
    foreach ($process in (Get-Process -Name 'yhShell-Rust' -ErrorAction SilentlyContinue)) {
        try {
            # Keep a handle to this process until after the check and Kill, so a
            # recycled PID cannot point at a different process in between.
            try {
                $null = $process.Handle
                $processPath = $process.MainModule.FileName
            } catch { continue }
            if (-not [string]::Equals($processPath, $AppPath, [StringComparison]::OrdinalIgnoreCase)) { continue }
            Write-Host "Stopping staged yhShell-Rust (PID $($process.Id)): $AppPath"
            try { $process.Kill() } catch {
                if (-not $process.HasExited) { throw }
            }
            if (-not $process.WaitForExit(5000)) { throw "Close the staged application before packaging: $AppPath" }
        } finally { $process.Dispose() }
    }
}

function Invoke-PackageRetry {
    param([string]$Action, [int]$Attempts, [scriptblock]$Operation)
    for ($attempt = 1; $attempt -le $Attempts; $attempt++) {
        try { & $Operation; return } catch {
            if ($attempt -eq $Attempts) { throw "$Action failed after $Attempts attempts: $($_.Exception.Message)" }
            Write-Host "$Action failed (attempt $attempt/$Attempts); retrying in 2s..."
            Start-Sleep -Seconds 2
        }
    }
}

function Publish-PackageFile {
    param([string]$TemporaryPath, [string]$DestinationPath)
    Assert-PackagePathNotReparsePoint $DestinationPath
    # Both paths are in dist. Replace an existing artifact without deleting it first.
    if ([IO.File]::Exists($DestinationPath)) {
        [IO.File]::Replace($TemporaryPath, $DestinationPath, [NullString]::Value)
    } else {
        [IO.File]::Move($TemporaryPath, $DestinationPath)
    }
}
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
        $distRoot = Join-Path $root 'dist'
        $version = ((Select-String -LiteralPath Cargo.toml -Pattern '^version = "([^"\r\n]+)"').Matches[0].Groups[1].Value)
        if ($version -notmatch '^[0-9][0-9A-Za-z.+-]*$') { throw "Invalid package version: $version" }
        $destination = Join-Path $distRoot "yhShell-Rust-$version-windows-x64"
        $stagedApp = Join-Path $destination 'yhShell-Rust.exe'
        $zip = "$destination.zip"
        $installer = "$destination-setup.exe"
        $sha = Join-Path $distRoot 'SHA256SUMS.txt'
        foreach ($path in @($root, $distRoot, $destination, $zip, $installer, $sha)) {
            Assert-PackagePathNotReparsePoint $path
        }
        New-Item -ItemType Directory -Force -Path $distRoot, $destination | Out-Null

        $payload = @{'yhShell-Rust.exe' = 'target\release\yhshell-rust.exe'; 'README.md' = 'README.md'}
        if (Test-Path -LiteralPath 'target\release\WebView2Loader.dll') { $payload['WebView2Loader.dll'] = 'target\release\WebView2Loader.dll' }
        foreach ($dll in $openSslRuntime) { $payload[$dll] = "target\release\$dll" }
        Invoke-PackageRetry 'Staging release files' 5 {
            Stop-StagedApp $stagedApp
            foreach ($name in $payload.Keys) {
                $path = Join-Path $destination $name
                Assert-PackagePathNotReparsePoint $path
                Copy-Item -LiteralPath $payload[$name] -Destination $path -Force
            }
        }

        Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
        $token = [guid]::NewGuid().ToString('N')
        $tempZip = "$zip.$token.tmp"
        $tempInstaller = "$installer.$token.tmp.exe"
        try {
            Invoke-PackageRetry 'Creating portable ZIP' 5 {
                if (Test-Path -LiteralPath $tempZip) { Remove-Item -LiteralPath $tempZip -Force }
                Stop-StagedApp $stagedApp
                $archive = [IO.Compression.ZipFile]::Open($tempZip, [IO.Compression.ZipArchiveMode]::Create)
                try {
                    foreach ($name in $payload.Keys) {
                        $path = Join-Path $destination $name
                        Assert-PackagePathNotReparsePoint $path
                        $null = [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $path, $name, [IO.Compression.CompressionLevel]::Optimal)
                    }
                } finally { $archive.Dispose() }
            }
            Invoke-PackageRetry 'Publishing portable ZIP' 5 { Publish-PackageFile $tempZip $zip }

            $nsisArgs = @('/V2', "/DVERSION=$version", "/DPROJECT_DIR=$root", "/DPACKAGE_DIR=$destination", "/DOUTPUT_FILE=$tempInstaller", (Join-Path $root 'installer\windows.nsi'))
            Invoke-PackageRetry 'Compiling NSIS installer' 3 {
                if (Test-Path -LiteralPath $tempInstaller) { Remove-Item -LiteralPath $tempInstaller -Force }
                Stop-StagedApp $stagedApp
                & $nsis.Source @nsisArgs
                if ($LASTEXITCODE -ne 0) { throw "makensis.exe exited with code $LASTEXITCODE" }
                if (-not (Test-Path -LiteralPath $tempInstaller -PathType Leaf)) { throw 'makensis.exe did not produce an installer' }
            }
            Invoke-PackageRetry 'Publishing NSIS installer' 5 { Publish-PackageFile $tempInstaller $installer }
        } finally {
            foreach ($path in @($tempZip, $tempInstaller)) {
                if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue }
            }
        }
        Get-FileHash -LiteralPath $zip, $installer -Algorithm SHA256 | ForEach-Object { "$($_.Hash.ToLower())  $([IO.Path]::GetFileName($_.Path))" } | Set-Content -LiteralPath $sha -Encoding utf8
        Write-Host "ZIP: $zip"
        Write-Host "Installer: $installer"
    }
} finally { Pop-Location }
