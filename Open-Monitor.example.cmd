@echo off
setlocal

REM Copy this template to a private directory as Open-Monitor.cmd and edit the two paths below.
REM Keep personal paths out of the repository. Paths with spaces are supported when quoted.

set "PAIRTERN_EXE=C:\Path\To\pairtern.exe"
set "PAIRTERN_STORE_ROOT=D:\Path With Spaces\pairtern-store"

if not exist "%PAIRTERN_EXE%" (
    echo [PairTern] Executable not found: "%PAIRTERN_EXE%"
    echo Edit your private Open-Monitor.cmd to set PAIRTERN_EXE to the absolute pairtern.exe path.
    exit /b 1
)

start "" /min "%PAIRTERN_EXE%" --store-root "%PAIRTERN_STORE_ROOT%" monitor
exit /b %ERRORLEVEL%
