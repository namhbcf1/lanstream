@echo off
setlocal EnableExtensions
set "LANSTREAM_EXE=%LOCALAPPDATA%\Programs\LANStream\LANStreamReceiver.exe"
if not exist "%LANSTREAM_EXE%" if exist "%~dp0target\release\LANStreamReceiver.exe" set "LANSTREAM_EXE=%~dp0target\release\LANStreamReceiver.exe"
if not exist "%LANSTREAM_EXE%" if exist "%~dp0..\lanstream\target\release\LANStreamReceiver.exe" set "LANSTREAM_EXE=%~dp0..\lanstream\target\release\LANStreamReceiver.exe"
if not exist "%LANSTREAM_EXE%" (
  echo Khong tim thay LANStreamReceiver.exe
  pause
  exit /b 1
)
if /i "%~1"=="1" goto p1
if /i "%~1"=="2" goto p2
if /i "%~1"=="3" goto p3
if /i "%~1"=="all" goto all
:menu
cls
echo ============================================================
echo   LANStream Receiver Multi-Profile  -  toi da 3 vung thu doc lap
echo   P1: kenh chinh, du lieu cu (giu nguyen)
echo   P2: kenh thu 2, thu muc/audio/camera rieng
echo   P3: kenh thu 3, thu muc/audio/camera rieng
echo ============================================================
echo.
echo   [1] Mo LANStream Receiver P1
echo   [2] Mo LANStream Receiver P2
echo   [3] Mo LANStream Receiver P3
echo   [4] Mo ca 3 profile
echo   [5] Thoat
echo.
set "pick="
set /p "pick=Chon: "
if "%pick%"=="1" goto p1
if "%pick%"=="2" goto p2
if "%pick%"=="3" goto p3
if "%pick%"=="4" goto all
if "%pick%"=="5" goto done
goto menu
:p1
set "LANSTREAM_PROFILE_SLOT="
start "" "%LANSTREAM_EXE%" --profile=1
goto done
:p2
set "LANSTREAM_PROFILE_SLOT="
start "" "%LANSTREAM_EXE%" --profile=2
goto done
:p3
set "LANSTREAM_PROFILE_SLOT="
start "" "%LANSTREAM_EXE%" --profile=3
goto done
:all
call :launch 1
timeout /t 2 /nobreak >nul
call :launch 2
timeout /t 2 /nobreak >nul
call :launch 3
goto done
:launch
set "LANSTREAM_PROFILE_SLOT="
start "" "%LANSTREAM_EXE%" --profile=%~1
exit /b 0
:done
endlocal
