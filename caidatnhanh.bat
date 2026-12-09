@echo off
chcp 65001 >nul
title Cai dat nhanh AGY Computer Use v1.3.0
echo ===============================================================
echo   AGY Computer Use v1.3.0 - Cai dat tu dong cho Antigravity
echo ===============================================================
echo.

powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup.ps1" -Register -InstallPlugin
if %ERRORLEVEL% neq 0 (
    echo.
    echo [LOI] Qua trinh cai dat gap su co. Hay kiem tra da cai Node.js 22+ va .NET 10 SDK chua.
    pause
    exit /b %ERRORLEVEL%
)

echo.
echo [HOAN TAT] Da cai xong Plugin, Extension Bridge, Rules, Skill va MCP vao Antigravity!
echo Ban chi can bam "Refresh MCP servers" trong Antigravity la su dung duoc ngay.
echo.
pause
