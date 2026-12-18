@echo off
rem Shows the progress file (updated every 5 minutes) and how many processes run.
set DATA=C:\nnue\data
if exist "%DATA%\status.txt" (type "%DATA%\status.txt") else echo No status file yet.
set COUNT=0
for /f %%n in ('tasklist /fi "imagename eq petir_datagen.exe" /nh ^| "%SystemRoot%\System32\find.exe" /c /i "petir_datagen.exe"') do set COUNT=%%n
echo.
echo Processes running now: %COUNT% (launcher + workers; 0 = not running)
if exist "%DATA%\pause.flag" echo Pause flag is set: start.bat clears it and continues.
pause
