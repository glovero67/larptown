@echo off
rem Fetches the FSR runtime from its public SDK repository into .\fsr (once).
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0get-fsr.ps1"
pause
