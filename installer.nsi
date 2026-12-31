Unicode true
SetCompressor /SOLID lzma

!include "MUI2.nsh"

!ifndef APP_VERSION
!define APP_VERSION "2.5.2"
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

  ; Public LANStream app is sender-only (May 1). The receiver is a separate worker
  ; (LANStreamReceiver.exe) deployed and updated by TP Live Farm.
  nsExec::ExecToLog 'taskkill /IM LANStream.exe /F'
  nsExec::ExecToLog 'taskkill /IM sunshine.exe /F'

  File "target\release\LANStream.exe"
  File "assets\lanstream.ico"

  SetOutPath "$INSTDIR\vendor\streamer"
  File "scripts\abr\LICENSE"
  File "scripts\abr\README.txt"
  File "scripts\abr\sunshine.patch"
  File "scripts\abr\test.cpp"
  File /r /x "sunshinesvc.exe" "vendor\streamer\*.*"

  ; Certificate-free direct channel uses bundled FFmpeg for gdigrab capture + NVENC encode.
  SetOutPath "$INSTDIR\ffmpeg"
  File /r "vendor\ffmpeg\*.*"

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

  ; Best-effort firewall rules for sender app and its Sunshine streamer.
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream App"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream App" dir=in action=allow program="$INSTDIR\LANStream.exe" enable=yes profile=any'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Engine"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Engine" dir=in action=allow program="$INSTDIR\vendor\streamer\sunshine.exe" enable=yes profile=any'
  ; Certificate-free direct video channel (TCP 48300).
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Direct"'
  nsExec::ExecToLog 'netsh advfirewall firewall add rule name="LANStream Direct" dir=in action=allow protocol=TCP localport=48300 enable=yes profile=any'

  IfSilent +2 0
    Exec '"$INSTDIR\LANStream.exe"'
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog 'taskkill /IM LANStream.exe /F'
  nsExec::ExecToLog 'netsh advfirewall firewall delete rule name="LANStream Direct"'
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
