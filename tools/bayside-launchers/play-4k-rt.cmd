@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem larp-amd 4.6 runtime. Set the game folder with launcher.cmd first.
rem PortWatch: Series X RT, 1440p render, FSR 4 Quality, 4K output, no FG.
rem The game uses the configured frame-rate cap. Set the display to 4K.
set "LARP_RESOLUTION=3840x2160"
set "LARP_UPSCALER_SCALE=0.667"
set "LARP_SHARPENING=off"
set "LARP_FRAME_GENERATION=off"
set "LARP_FSR_FG_PROXY=0"
set "LARP_PIPELINE_HOLD=drawn"
set "LARP_PRELOAD_THREADS=16"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0play.ps1" -LarpExe "%~dp0bin\larp.exe" -GameDirFile "%~dp0game-dir.txt"
set "run_status=%errorlevel%"
if not "%run_status%"=="0" pause
exit /b %run_status%
