@echo off
setlocal
set "LANSTREAM_EXE=%LOCALAPPDATA%\Programs\LANStream\LANStreamReceiver.exe"
if not exist "%LANSTREAM_EXE%" if exist "%~dp0target\release\LANStreamReceiver.exe" set "LANSTREAM_EXE=%~dp0target\release\LANStreamReceiver.exe"
if not exist "%LANSTREAM_EXE%" if exist "%~dp0..\lanstream\target\release\LANStreamReceiver.exe" set "LANSTREAM_EXE=%~dp0..\lanstream\target\release\LANStreamReceiver.exe"
if not exist "%LANSTREAM_EXE%" (
  echo Khong tim thay LANStreamReceiver.exe
  pause
  exit /b 1
)
set "LANSTREAM_PROFILE_SLOT="
start "" "%LANSTREAM_EXE%" --profile=3
endlocal
