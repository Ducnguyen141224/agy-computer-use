@echo off
chcp 65001 >nul
title Cai AGY Computer Use Chrome Extension (1 lan duy nhat)
set "EXT_DIR=%~dp0extension"
if "%EXT_DIR:~-1%"=="\" set "EXT_DIR=%EXT_DIR:~0,-1%"
set "AGY_EXE=%~dp0target\release\agy-computer-use.exe"
if not exist "%AGY_EXE%" set "AGY_EXE=%~dp0bin\agy-computer-use.exe"
if not exist "%AGY_EXE%" set "AGY_EXE=%LOCALAPPDATA%\agy-computer-use\bin\agy-computer-use.exe"

if exist "%AGY_EXE%" (
    "%AGY_EXE%" --setup-extension >nul 2>&1
)
powershell.exe -NoProfile -Command "Set-Clipboard -Value '%EXT_DIR%'"

echo ======================================================================
echo   AGY Computer Use Chrome Extension (Khong bao gio hoi quyen lai!)
echo ======================================================================
echo.
echo Da dang ky Pure-Rust Native Messaging Bridge va chep san duong dan vao Clipboard:
echo   %EXT_DIR%
echo.
echo Huong dan 3 buoc (chi lam 1 lan duy nhat tren profile Chrome):
echo   1. Mo tab moi trong Chrome va truy cap:  chrome://extensions
echo   2. Bat cong tac "Developer mode" (Che do danh cho nha phat trien) goc phai tren.
echo   3. Bam "Load unpacked" (Tai tien ich da giai nen) -^> Nhan Ctrl+V -^> Enter -^> Select Folder.
echo.
echo Tu nay moi tab cong viec se tu dong gom gon vao Tab Group "Antigravity"
echo va moi ban cap nhat sau nay se tu dong nap code moi ma khong can cai lai!
echo.
pause
