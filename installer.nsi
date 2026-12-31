Unicode true
SetCompressor /SOLID lzma

!include "MUI2.nsh"

!ifndef APP_VERSION
!define APP_VERSION "3.0.0"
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

  ; Public LANStream app is sender-only (Máy 1) with native DXGI + Media Foundation
  ; hardware encoding. No Sunshine, no Moonlight, no FFmpeg bundled.
  nsExec::ExecToLog 'taskkill /IM LANStream.exe /F'
  nsExec::ExecToLog 'taskkill /IM sunshine.exe /F'

  ; Clean up legacy vendor directories from older 2.x installations on upgrade.
  RMDir /r "$INSTDIR\vendor\streamer"
  RMDir /r "$INSTDIR\ffmpeg"

  File "target\release\LANStream.exe"
  File "assets\lanstream.ico"

  SetOutPath "$INSTDIR"
  WriteRegStr HKCU "Software\LANStream" "InstallDir" "$INSTDIR"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "DisplayName" "LANStream Sender v${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "Publisher" "LANStream"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "DisplayIcon" "$INSTDIR\lanstream.ico"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream" "NoRepair" 1

  CreateShortcut "$DESKTOP\LANStream.lnk" "$INSTDIR\LANStream.exe" "" "$INSTDIR\lanstream.ico"
  CreateShortcut "$SMPROGRAMS\LANStream.lnk" "$INSTDIR\LANStream.exe" "" "$INSTDIR\lanstream.ico"

  ; Best-effort firewall rules for sender app and certificate-free direct video channel (TCP + UDP 48300).
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream App"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream App" dir=in action=allow program="$INSTDIR\LANStream.exe" enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Engine"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Direct"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Direct" dir=in action=allow protocol=TCP localport=48300 enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Direct UDP"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Direct UDP" dir=in action=allow protocol=UDP localport=48300 enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Discovery"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Discovery" dir=in action=allow protocol=UDP localport=48195 enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Pair"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Pair" dir=in action=allow protocol=TCP localport=48196 enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Webcam"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Webcam" dir=in action=allow protocol=TCP localport=48197 enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Audio"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Audio" dir=in action=allow protocol=TCP localport=48210 enable=yes profile=any'

  IfSilent +2 0
    Exec '"$INSTDIR\LANStream.exe"'
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /IM LANStream.exe /F'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Direct"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Direct UDP"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Discovery"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Pair"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Webcam"'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Audio"'
  nsExec::ExecToLog 'taskkill /IM sunshine.exe /F'

  Delete "$DESKTOP\LANStream.lnk"
  Delete "$SMPROGRAMS\LANStream.lnk"

  RMDir /r "$INSTDIR\vendor\streamer"
  RMDir /r "$INSTDIR\ffmpeg"
  Delete "$INSTDIR\LANStream.exe"
  Delete "$INSTDIR\lanstream.ico"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LANStream"
  DeleteRegKey HKCU "Software\LANStream"
SectionEnd
