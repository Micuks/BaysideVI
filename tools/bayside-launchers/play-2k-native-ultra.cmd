@echo off
setlocal EnableExtensions DisableDelayedExpansion
rem larp-amd 4.6 runtime. Set the game folder with launcher.cmd first.
rem Series X, full textures, FSR 4 Native AA and FSR FG.
rem The preset uses supported picture controls and the game's quality settings.
set "LARP_RESOLUTION=2560x1440"
set "LARP_UPSCALER_SCALE=1"
set "LARP_SHARPENING=0.3"
set "LARP_FRAME_GENERATION=2x"
set "LARP_FSR_FG_PROXY=1"
set "LARP_PIPELINE_HOLD=drawn"
set "LARP_PRELOAD_THREADS=16"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0play.ps1" -LarpExe "%~dp0bin\larp.exe" -GameDirFile "%~dp0game-dir.txt"
set "run_status=%errorlevel%"
if not "%run_status%"=="0" pause
exit /b %run_status%
