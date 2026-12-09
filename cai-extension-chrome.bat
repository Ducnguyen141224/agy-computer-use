@echo off
chcp 65001 >nul
title Cai AGY Computer Use Chrome Extension (1 lan duy nhat)
set "EXT_DIR=%~dp0extension"
if "%EXT_DIR:~-1%"=="\" set "EXT_DIR=%EXT_DIR:~0,-1%"

node --input-type=module -e "import { ensureNativeMessagingHostRegistered, ensureExtensionHub } from './src/extension-hub.mjs'; ensureNativeMessagingHostRegistered({ force: true }); await ensureExtensionHub();"
powershell.exe -NoProfile -Command "Set-Clipboard -Value '%EXT_DIR%'"

echo ======================================================================
echo   AGY Computer Use Chrome Extension (Khong bao gio hoi quyen lai!)
echo ======================================================================
echo.
echo Da dang ky Native Messaging Bridge va chep san duong dan vao Clipboard:
echo   %EXT_DIR%
echo.
echo Huong dan 3 buoc (chi lam 1 lan duy nhat tren profile Chrome):
echo   1. Mo tab moi trong Chrome va truy cap:  chrome://extensions
echo   2. Bat cong tac "Developer mode" (Che do danh cho nha phat trien) goc phai tren.
echo   3. Bam "Load unpacked" (Tai tien ich da giai nen) -^> Nhan Ctrl+V -^> Enter -^> Select Folder.
echo.
echo Tu nay moi tab cong viec se tu dong gom gon vao Tab Group "Antigravity"
echo va KHONG BAO GIO hien popup xin cap phep trinh duyet nua!
echo.
pause
