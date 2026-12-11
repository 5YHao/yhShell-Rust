Unicode true
!include "MUI2.nsh"
!include "x64.nsh"

Name "yhShell-Rust"
OutFile "${OUTPUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\yhShell-Rust"
InstallDirRegKey HKCU "Software\yhShell-Rust" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "${PROJECT_DIR}\web\assets\Shell.ico"
!define MUI_UNICON "${PROJECT_DIR}\web\assets\Shell.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\yhShell-Rust.exe"
!define MUI_FINISHPAGE_RUN_NOTCHECKED
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

Function .onInit
    ${IfNot} ${RunningX64}
        MessageBox MB_OK|MB_ICONSTOP "yhShell-Rust requires 64-bit Windows."
        Abort
    ${EndIf}
    SetRegView 64
    SetShellVarContext current
FunctionEnd

Function un.onInit
    SetRegView 64
    SetShellVarContext current
FunctionEnd

Section "yhShell-Rust (required)" SecApp
    SectionIn RO
    SetOutPath "$INSTDIR"
    File "${PACKAGE_DIR}\yhShell-Rust.exe"
    File /nonfatal "${PACKAGE_DIR}\WebView2Loader.dll"
    File /nonfatal "${PACKAGE_DIR}\libcrypto-3-x64__.dll"
    File /nonfatal "${PACKAGE_DIR}\libssl-3-x64__.dll"
    File /nonfatal "${PACKAGE_DIR}\zlib1__.dll"
    File "${PACKAGE_DIR}\README.md"
    WriteUninstaller "$INSTDIR\Uninstall.exe"
    CreateDirectory "$SMPROGRAMS\yhShell-Rust"
    CreateShortcut "$SMPROGRAMS\yhShell-Rust\yhShell-Rust.lnk" "$INSTDIR\yhShell-Rust.exe"
    CreateShortcut "$SMPROGRAMS\yhShell-Rust\Uninstall.lnk" "$INSTDIR\Uninstall.exe"
    WriteRegStr HKCU "Software\yhShell-Rust" "InstallDir" "$INSTDIR"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "DisplayName" "yhShell-Rust"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "DisplayVersion" "${VERSION}"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "DisplayIcon" "$INSTDIR\yhShell-Rust.exe"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "UninstallString" '$\"$INSTDIR\Uninstall.exe$\"'
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "URLInfoAbout" "https://github.com/5YHao/yhShell-Rust"
    WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "NoModify" 1
    WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust" "NoRepair" 1
SectionEnd

Section "Desktop shortcut" SecDesktop
    CreateShortcut "$DESKTOP\yhShell-Rust.lnk" "$INSTDIR\yhShell-Rust.exe"
SectionEnd

Section "Uninstall"
    Delete "$INSTDIR\yhShell-Rust.exe"
    Delete "$INSTDIR\WebView2Loader.dll"
    Delete "$INSTDIR\libcrypto-3-x64__.dll"
    Delete "$INSTDIR\libssl-3-x64__.dll"
    Delete "$INSTDIR\zlib1__.dll"
    Delete "$INSTDIR\README.md"
    Delete "$INSTDIR\Uninstall.exe"
    RMDir "$INSTDIR"
    Delete "$DESKTOP\yhShell-Rust.lnk"
    Delete "$SMPROGRAMS\yhShell-Rust\yhShell-Rust.lnk"
    Delete "$SMPROGRAMS\yhShell-Rust\Uninstall.lnk"
    RMDir "$SMPROGRAMS\yhShell-Rust"
    DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\yhShell-Rust"
    DeleteRegKey HKCU "Software\yhShell-Rust"
SectionEnd
