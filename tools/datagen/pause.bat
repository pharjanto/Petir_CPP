@echo off
rem Asks every worker to stop after its current game (a few seconds).
rem start.bat continues from the saved positions.
set DATA=C:\nnue\data
if not exist "%DATA%" mkdir "%DATA%"
type nul > "%DATA%\pause.flag"
echo Pause requested: the workers stop after their current game.
echo Run start.bat to continue.
pause
