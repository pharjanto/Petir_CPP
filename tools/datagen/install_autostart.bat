@echo off
rem Run once with right-click, "Run as administrator": data generation then
rem starts 2 minutes after every reboot, even before anyone logs in.
rem Windows asks for your sign-in password (not the PIN) once.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install_autostart.ps1"
pause
