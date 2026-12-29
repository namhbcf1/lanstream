Unicode true
SetCompressor /SOLID lzma

!include "MUI2.nsh"

!ifndef APP_VERSION
!define APP_VERSION "2.4.0"
!endif

Name "LANStream v${APP_VERSION}"
OutFile "dist\LANStream-Setup-${APP_VERSION}.exe"
InstallDir "$LOCALAPPDATA\Programs\LANStream"
InstallDirRegKey HKCU "Software\LANStream" "InstallDir"
RequestExecutionLevel highest

!define MUI_ICON "assets\lanstream.ico"
!define MUI_UNICON "assets\lanstream.ico"
!define MUI_ABORTWARNING

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Section "LANStream" SecMain
  SetOutPath "$INSTDIR"

  ; Stop any running instances gracefully before overwriting binaries
  nsExec::ExecToLog 'taskkill /IM LANStream.exe /F'
  nsExec::ExecToLog 'taskkill /IM sunshine.exe /F'
  nsExec::ExecToLog 'taskkill /IM Moonlight.exe /F'

  File "target\release\LANStream.exe"
  File "assets\lanstream.ico"

  ; Hot-upgrade safe rotation for DirectShow DLL in case OBS or TikTok has previous versions loaded
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old4"
  IfFileExists "$INSTDIR\lanstream_vcam64.dll.old3" 0 +2
    Rename "$INSTDIR\lanstream_vcam64.dll.old3" "$INSTDIR\lanstream_vcam64.dll.old4"
  IfFileExists "$INSTDIR\lanstream_vcam64.dll.old2" 0 +2
    Rename "$INSTDIR\lanstream_vcam64.dll.old2" "$INSTDIR\lanstream_vcam64.dll.old3"
  IfFileExists "$INSTDIR\lanstream_vcam64.dll.old" 0 +2
    Rename "$INSTDIR\lanstream_vcam64.dll.old" "$INSTDIR\lanstream_vcam64.dll.old2"
  IfFileExists "$INSTDIR\lanstream_vcam64.dll" 0 +2
    Rename "$INSTDIR\lanstream_vcam64.dll" "$INSTDIR\lanstream_vcam64.dll.old"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old4"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old3"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old2"
  File "target\release\lanstream_vcam64.dll"
  File "target\release\lanstream_tap.dll"

  SetOutPath "$INSTDIR\vendor\moonlight"
  File /r /x "Moonlight Game Streaming Project" /x "Moonlight.ini" "vendor\moonlight\*.*"
  File "/oname=discord-rpc.dll" "target\release\lanstream_tap.dll"

  SetOutPath "$INSTDIR\vendor\streamer"
  File "scripts\abr\LICENSE"
  File "scripts\abr\README.txt"
  File "scripts\abr\sunshine.patch"
  File "scripts\abr\test.cpp"
  File /r /x "sunshinesvc.exe" "vendor\streamer\*.*"

  SetOutPath "$INSTDIR"
  WriteRegStr HKCU "Software\LANStream" "InstallDir" "$INSTDIR"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "DisplayName" "LANStream Bridge v${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "Publisher" "LANStream"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "DisplayIcon" "$INSTDIR\lanstream.ico"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "NoRepair" 1

  CreateShortcut "$DESKTOP\LANStream.lnk" "$INSTDIR\LANStream.exe" "" "$INSTDIR\lanstream.ico"
  CreateShortcut "$SMPROGRAMS\LANStream.lnk" "$INSTDIR\LANStream.exe" "" "$INSTDIR\lanstream.ico"

  ; Register 64-bit DirectShow Wireless Capture Card and Audio Capture Card filters
  nsExec::ExecToLog '"$SYSDIR\regsvr32.exe" /s "$INSTDIR\lanstream_vcam64.dll"'

  ; Best-effort firewall rules when user installs elevated (app also has 1-click button)
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream App"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream App" dir=in action=allow program="$INSTDIR\LANStream.exe" enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Engine"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Engine" dir=in action=allow program="$INSTDIR\vendor\streamer\sunshine.exe" enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Client"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Client" dir=in action=allow program="$INSTDIR\vendor\moonlight\Moonlight.exe" enable=yes profile=any'

  IfSilent +2 0
    Exec '"$INSTDIR\LANStream.exe"'
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /IM LANStream.exe /F'
  nsExec::ExecToLog 'taskkill /IM sunshine.exe /F'
  nsExec::ExecToLog 'taskkill /IM Moonlight.exe /F'

  Delete "$DESKTOP\LANStream.lnk"
  Delete "$SMPROGRAMS\LANStream.lnk"

  nsExec::ExecToLog '"$SYSDIR\regsvr32.exe" /u /s "$INSTDIR\lanstream_vcam64.dll"'

  RMDir /r "$INSTDIR\vendor"
  Delete "$INSTDIR\LANStream.exe"
  Delete "$INSTDIR\lanstream.ico"
  Delete "$INSTDIR\lanstream_vcam64.dll"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old2"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old3"
  Delete /REBOOTOK "$INSTDIR\lanstream_vcam64.dll.old4"
  Delete "$INSTDIR\lanstream_tap.dll"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream"
  DeleteRegKey HKCU "Software\LANStream"
SectionEnd
