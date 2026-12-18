@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0" || goto :bad_directory

set "node_check=const v=parseInt(process.versions.node,10);process.exit([18,20].includes(v)||v>=22?0:1)"
node.exe -e "%node_check%" >nul 2>&1
if not errorlevel 1 goto :check_npm
if defined NVM_HOME (
    for /d %%D in ("%NVM_HOME%\v*") do if exist "%%~fD\node.exe" if exist "%%~fD\npm.cmd" (
        "%%~fD\node.exe" -e "%node_check%" >nul 2>&1
        if not errorlevel 1 (
            set "PATH=%%~fD;%PATH%"
            goto :check_npm
        )
    )
)
echo Vite requires Node.js 18, 20, or 22 and later. Install Node.js 22 or later and try again.
goto :missing_dependency

:check_npm
where.exe npm.cmd >nul 2>&1
if errorlevel 1 (
    echo npm was not found. Install Node.js with npm and add it to PATH.
    goto :missing_dependency
)

if not exist "node_modules\.bin\tauri.cmd" goto :install_dependencies
if not exist "node_modules\.bin\vite.cmd" goto :install_dependencies

call npm.cmd run dev
set "preview_exit=%errorlevel%"
popd
if not "%preview_exit%"=="0" (
    echo Preview exited with code %preview_exit%.
    pause
)
exit /b %preview_exit%

:install_dependencies
echo Development dependencies are missing. Run npm ci with a compatible Node.js version, then try again.

:missing_dependency
popd
pause
exit /b 1

:bad_directory
echo Could not open the project folder.
pause
exit /b 1
