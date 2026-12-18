@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0"
if errorlevel 1 (
    echo Could not open the project folder.
    if /i not "%~1"=="--no-pause" pause
    exit /b 1
)

powershell.exe -NoProfile -ExecutionPolicy Bypass -File ".\build.ps1" -Package
set "build_exit=%errorlevel%"
if "%build_exit%"=="0" (
    echo Packaging complete. The portable ZIP and Setup installer are in "%CD%\dist".
) else (
    echo Packaging failed with exit code %build_exit%.
)
popd
if /i not "%~1"=="--no-pause" pause
exit /b %build_exit%
