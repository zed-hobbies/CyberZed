@echo off
setlocal enableextensions enabledelayedexpansion

rem One-click Windows installer bundling for this repo.
rem
rem - Double-click to build
rem - From a terminal (no pause): bundle-windows.cmd --no-pause
rem - Help: bundle-windows.cmd --help
rem - Install after build: bundle-windows.cmd --install
rem - Choose arch: bundle-windows.cmd --arch x86_64
rem
rem Optional overrides (env vars):
rem   ZED_BUNDLE_ARCH             x86_64 or aarch64
rem   ZED_BUNDLE_CARGO_TARGET_DIR e.g. F:\ZedBuild
rem   ZED_BUNDLE_OUTPUT_DIR       e.g. F:\ZedBuild
rem   ZED_BUNDLE_INNO_DIR_ROOT    e.g. F:\ZedInno

set "PAUSE_AT_END=1"
set "INSTALL_AFTER_BUILD=0"
set "SHOW_HELP=0"
set "ARCH_OVERRIDE="

:parse_args
if "%~1"=="" goto args_done
if /i "%~1"=="--no-pause" set "PAUSE_AT_END=0" & shift & goto parse_args
if /i "%~1"=="-no-pause" set "PAUSE_AT_END=0" & shift & goto parse_args
if /i "%~1"=="--install" set "INSTALL_AFTER_BUILD=1" & shift & goto parse_args
if /i "%~1"=="-Install" set "INSTALL_AFTER_BUILD=1" & shift & goto parse_args
if /i "%~1"=="--help" set "SHOW_HELP=1" & shift & goto parse_args
if /i "%~1"=="-Help" set "SHOW_HELP=1" & shift & goto parse_args
if /i "%~1"=="-h" set "SHOW_HELP=1" & shift & goto parse_args
if /i "%~1"=="--arch" (
  if "%~2"=="" (
    echo ERROR: --arch requires a value: x86_64 or aarch64
    goto :fail
  )
  set "ARCH_OVERRIDE=%~2"
  shift
  shift
  goto parse_args
)
if /i "%~1"=="--aarch64" set "ARCH_OVERRIDE=aarch64" & shift & goto parse_args
if /i "%~1"=="--x86_64" set "ARCH_OVERRIDE=x86_64" & shift & goto parse_args
echo WARNING: Ignoring unknown argument: %~1
shift
goto parse_args

:args_done

set "REPO_ROOT=%~dp0"

rem When invoked from outside this directory, %~dp0 can resolve to the caller CWD.
rem Recover by probing for the repo's bundling script.
if not exist "%REPO_ROOT%script\bundle-windows.ps1" if exist "%REPO_ROOT%Zed\script\bundle-windows.ps1" (
  set "REPO_ROOT=%REPO_ROOT%Zed\"
)

if defined ARCH_OVERRIDE (
  set "ARCH=%ARCH_OVERRIDE%"
) else if defined ZED_BUNDLE_ARCH (
  set "ARCH=%ZED_BUNDLE_ARCH%"
) else (
  set "ARCH=x86_64"
)

if defined ZED_BUNDLE_CARGO_TARGET_DIR (
  set "CARGO_TARGET_DIR=%ZED_BUNDLE_CARGO_TARGET_DIR%"
) else (
  rem Try to reuse this repo's configured cargo target-dir for cache reuse.
  set "CARGO_TARGET_DIR="
  set "CARGO_CONFIG=%REPO_ROOT%.cargo\\config.toml"
  if exist "%CARGO_CONFIG%" (
    for /f "usebackq tokens=1,* delims==" %%A in (`findstr /i /c:"target-dir" "%CARGO_CONFIG%"`) do (
      set "CARGO_TARGET_DIR=%%B"
      goto :cargo_target_done
    )
  )
  :cargo_target_done
  if defined CARGO_TARGET_DIR (
    set "CARGO_TARGET_DIR=!CARGO_TARGET_DIR:\"=!"
    for /f "tokens=* delims= " %%A in ("!CARGO_TARGET_DIR!") do set "CARGO_TARGET_DIR=%%A"
  ) else (
    set "CARGO_TARGET_DIR=F:\ZedBuild"
  )
)

if defined ZED_BUNDLE_OUTPUT_DIR (
  set "OUTPUT_DIR=%ZED_BUNDLE_OUTPUT_DIR%"
) else (
  set "OUTPUT_DIR=F:\ZedBuild"
)

if defined ZED_BUNDLE_INNO_DIR_ROOT (
  set "INNO_DIR_ROOT=%ZED_BUNDLE_INNO_DIR_ROOT%"
) else (
  set "INNO_DIR_ROOT=F:\ZedInno"
)

where pwsh.exe >nul 2>nul
if errorlevel 1 (
  echo ERROR: pwsh.exe not found. Install PowerShell 7+ and ensure it is on PATH.
  goto :fail
)

set "BUNDLE_PS1=%REPO_ROOT%script\bundle-windows.ps1"
if not exist "%BUNDLE_PS1%" (
  echo ERROR: Cannot find "%BUNDLE_PS1%"
  goto :fail
)

set "ISCC_EXE=%LOCALAPPDATA%\Programs\Inno Setup 6\ISCC.exe"
if not exist "%ISCC_EXE%" set "ISCC_EXE=C:\Program Files (x86)\Inno Setup 6\ISCC.exe"
if not exist "%ISCC_EXE%" (
  echo ERROR: ISCC.exe not found. Install Inno Setup 6.
  goto :fail
)

if not exist "%CARGO_TARGET_DIR%" mkdir "%CARGO_TARGET_DIR%" >nul 2>nul
if not exist "%OUTPUT_DIR%" mkdir "%OUTPUT_DIR%" >nul 2>nul
if not exist "%INNO_DIR_ROOT%" mkdir "%INNO_DIR_ROOT%" >nul 2>nul

echo.
echo === Zed Windows bundle ===
echo Repo         : "%REPO_ROOT%"
echo Arch         : %ARCH%
echo Cargo target : "%CARGO_TARGET_DIR%"
echo Output dir   : "%OUTPUT_DIR%"
echo Inno staging : "%INNO_DIR_ROOT%"
echo Inno Setup   : "%ISCC_EXE%"
echo.

set "PS_EXTRA_ARGS="
if "%SHOW_HELP%"=="1" set "PS_EXTRA_ARGS=%PS_EXTRA_ARGS% -Help"

pushd "%REPO_ROOT%"
pwsh -NoProfile -ExecutionPolicy Bypass -File "%BUNDLE_PS1%" ^
  -Architecture "%ARCH%" ^
  -CargoTargetDir "%CARGO_TARGET_DIR%" ^
  -OutputDir "%OUTPUT_DIR%" ^
  -InnoDirRoot "%INNO_DIR_ROOT%" ^
  -InnoSetupPath "%ISCC_EXE%" %PS_EXTRA_ARGS%
set "EXITCODE=%ERRORLEVEL%"
popd

if not "%EXITCODE%"=="0" (
  echo.
  echo FAILED with exit code %EXITCODE%.
  goto :fail_exitcode
)

echo.
echo DONE.
echo Installer     : "%OUTPUT_DIR%\Zed-%ARCH%.exe"
echo Remote server : "%OUTPUT_DIR%\zed-remote-server-windows-%ARCH%.zip"
if "%INSTALL_AFTER_BUILD%"=="1" if "%SHOW_HELP%"=="0" (
  echo.
  echo Launching installer...
  start "" "%OUTPUT_DIR%\Zed-%ARCH%.exe"
)
goto :success

:fail
set "EXITCODE=1"
:fail_exitcode
if "%PAUSE_AT_END%"=="1" pause
exit /b %EXITCODE%

:success
if "%PAUSE_AT_END%"=="1" pause
exit /b 0
