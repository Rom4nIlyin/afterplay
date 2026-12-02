@echo off
chcp 65001 >nul
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0Register-TaskManagerGroup.ps1" -AppDir "%~dp0.."
echo.
pause
