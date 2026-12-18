@echo off
setlocal EnableDelayedExpansion
rem Normalize stray quotes locally without parsing PATH as batch syntax.
set "PATH=!PATH:"=!"
setlocal DisableDelayedExpansion
cd /d "%~dp0" || exit /b 1
set "TOOLS=%~dp0target\lab-tools"
if exist "%TOOLS%\cargo\bin\cargo.exe" (
    set "CARGO_HOME=%TOOLS%\cargo"
    set "RUSTUP_HOME=%TOOLS%\rustup"
    set "PATH=%TOOLS%\cargo\bin;%TOOLS%\mingw64\bin;%PATH%"
)
if exist "%TOOLS%\pgsql\bin\initdb.exe" set "PATH=%TOOLS%\pgsql\bin;%PATH%"
if not defined RUNTIME_DSH_EXE if exist "E:\software\dsh\DeepSeek Harness.exe" set "RUNTIME_DSH_EXE=E:\software\dsh\DeepSeek Harness.exe"
if /i "%RUNTIME_DSH_EXE%"=="E:\software\dsh\DeepSeek Harness.exe" (
    set "RUNTIME_DSH_BIN_JS=E:\software\dsh\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh\lib\bin.js"
    set "LAB_DSH_DESKTOP=1"
)
if not defined RUNTIME_GODOT_EXE if exist "E:\software\godot\Godot_v4.8-stable_win64_console.exe" set "RUNTIME_GODOT_EXE=E:\software\godot\Godot_v4.8-stable_win64_console.exe"
set "quiet="
if /i "%~1"=="--quiet" set "quiet=--quiet"
if exist "D:\software\anaconda\python.exe" set "PATH=D:\software\anaconda;D:\software\anaconda\Library\bin;%PATH%"
python -c "import sys; sys.exit(sys.version_info < (3, 10))" >nul 2>&1
if not errorlevel 1 (
    python -X utf8 apps\lab\room.py %quiet%
) else (
    py -3 -X utf8 apps\lab\room.py %quiet%
)
if errorlevel 1 (
    if not defined quiet pause
    exit /b 1
)
