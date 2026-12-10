@echo off
chcp 65001 >nul
title Cap nhat AGY Computer Use len phien ban moi nhat
echo ======================================================================
echo   AGY Computer Use - Kiem tra va Cap nhat Phien ban Moi (GitHub)
echo ======================================================================
echo.

set "HERE=%~dp0"
if "%HERE:~-1%"=="\" set "HERE=%HERE:~0,-1%"
set "AGY_EXE="

if exist "%HERE%\bin\agy-computer-use.exe" (
    set "AGY_EXE=%HERE%\bin\agy-computer-use.exe"
) else if exist "%HERE%\target\release\agy-computer-use.exe" (
    set "AGY_EXE=%HERE%\target\release\agy-computer-use.exe"
) else if exist "%LOCALAPPDATA%\agy-computer-use\bin\agy-computer-use.exe" (
    set "AGY_EXE=%LOCALAPPDATA%\agy-computer-use\bin\agy-computer-use.exe"
)

if not "%AGY_EXE%"=="" (
    echo Dang kiem tra ban phat hanh moi nhat tren GitHub...
    "%AGY_EXE%" --update %*
    if %ERRORLEVEL% equ 0 (
        echo.
        pause
        exit /b 0
    )
    echo.
    echo [THONG BAO] Chuyen sang trinh cap nhat du phong install.ps1...
)

if exist "%HERE%\install.ps1" (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%HERE%\install.ps1"
) else (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/Ducnguyen141224/agy-computer-use/main/install.ps1 | iex"
)

echo.
pause
