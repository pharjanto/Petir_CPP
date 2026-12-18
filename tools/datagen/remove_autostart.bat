@echo off
rem Deletes the autostart task (run as administrator). Data is not touched.
schtasks /delete /tn "Petir datagen" /f
pause
