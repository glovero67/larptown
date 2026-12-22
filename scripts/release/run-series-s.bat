@echo off
setlocal
rem Starts larp in Series S mode (cards with 8 to 12 GB); arguments go to run-perf.ps1 (for example: run.bat -Scale 1.0).
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0run-perf.ps1" -Console series-s -Scale 0.77 %*
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" pause
exit /b %RC%
