@echo off
setlocal
rem Starts larp with the larptown settings; arguments go to run-perf.ps1 (for example: run.bat -Scale 1.0).
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0run-perf.ps1" %*
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" pause
exit /b %RC%
