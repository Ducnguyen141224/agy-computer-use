@echo off
chcp 65001 >nul
title Cai dat nhanh AGY Computer Use v1.3.0 (Pure Rust)
echo ===============================================================
echo   AGY Computer Use v1.3.0 (Pure Rust) - Cai dat cho Antigravity
echo ===============================================================
echo.

powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup.ps1" -Register -InstallPlugin
if %ERRORLEVEL% neq 0 (
    echo.
    echo [LOI] Qua trinh cai dat gap su co. Hay kiem tra Rust toolchain tren may.
    pause
    exit /b %ERRORLEVEL%
)

echo.
echo [HOAN TAT] Da cai xong Pure-Rust Binary, Plugin, Extension Bridge, Rules, Skill va MCP vao Antigravity!
echo Ban chi can bam "Refresh MCP servers" trong Antigravity la su dung duoc ngay (khong can Node.js hay .NET).
echo.
pause
