@echo off
chcp 65001 >nul
title Cai dat nhanh AGY Computer Use (Pure Rust)
echo ======================================================================
echo   AGY Computer Use (Pure Rust) - Cai dat tu dong cho Antigravity
echo ======================================================================
echo.

if exist "%~dp0bin\agy-computer-use.exe" (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1"
) else (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup.ps1" -Register -InstallPlugin
)

if %ERRORLEVEL% neq 0 (
    echo.
    echo [LOI] Qua trinh cai dat gap su co. Vui long kiem tra ket noi mang hoac Rust toolchain.
    pause
    exit /b %ERRORLEVEL%
)

echo.
echo [HOAN TAT] Da cai xong Pure-Rust Binary, Plugin, Extension Bridge, Rules, Skill va MCP vao Antigravity!
echo   - Bam "Refresh MCP servers" trong Antigravity la su dung duoc ngay.
echo   - Khi co phien ban moi, chi can nhap dup "capnhat.bat" hoac chay "agy-computer-use --update".
echo.
pause
