@echo off
rem Starts Petir data generation, or continues it from the saved positions.
rem "start.bat auto" (used by the autostart task) does nothing while paused.
setlocal
set EXE=%~dp0petir_datagen.exe
set DATA=C:\nnue\data
set WORKERS=11
rem No new iteration starts from SOFT nodes on; NODES is the hard limit.
set SOFT=20000
set NODES=80000
set TARGET=3000000000
if not exist "%DATA%" mkdir "%DATA%"
if /i "%~1"=="auto" if exist "%DATA%\pause.flag" exit /b 0
if exist "%DATA%\pause.flag" del "%DATA%\pause.flag"
echo Petir data generation: %WORKERS% workers, %SOFT% to %NODES% nodes per move, target %TARGET% positions.
echo Data folder %DATA%. pause.bat stops it after the current games; status.bat shows progress.
start "Petir datagen" /belownormal /min "%EXE%" --datagen --dir "%DATA%" --workers %WORKERS% --nodes %NODES% --soft-nodes %SOFT% --target %TARGET% --hash 16 --min-free-gb 50
