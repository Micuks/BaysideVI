param(
    [Parameter(Mandatory = $true)][string]$LarpExe,
    [Parameter(Mandatory = $true)][string]$GameDirFile
)

$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot

if (-not (Test-Path -LiteralPath $GameDirFile -PathType Leaf)) {
    throw 'Open the larp-amd 4.6 launcher.cmd and select your game folder on the Start tab.'
}

# The amd-4.6 GUI saves the folder as UTF-8 in game-dir.txt.
$gameDir = ([string](Get-Content -LiteralPath $GameDirFile -Encoding UTF8 -TotalCount 1)).Trim()
if (-not $gameDir) {
    throw 'Run launcher.cmd again and select your game folder.'
}
$titlePath = Join-Path $gameDir 'game_scarlett_master.exe'
if (-not (Test-Path -LiteralPath $titlePath -PathType Leaf)) {
    throw 'Run launcher.cmd again and select the folder containing game_scarlett_master.exe.'
}
if (-not (Test-Path -LiteralPath $LarpExe -PathType Leaf)) {
    throw 'Place the presets beside launcher.cmd in the full BaysideVI or larp-amd 4.6 runtime with the release bin\larp.exe.'
}
$title = (Get-Item -LiteralPath $titlePath).FullName

$bin = Split-Path -Parent $LarpExe
$env:LARP_GAME_DIR = Split-Path -Parent $title
$env:LARP_DATA_DIR = Join-Path $PSScriptRoot 'data'
$env:LARP_CACHE_DIR = Join-Path $PSScriptRoot 'cache'
$env:LARP_FSR_PATH = Join-Path $bin 'fsr'
$env:LARP_DLSS_PATH = Join-Path $bin 'dlss'

$env:LARP_UPSCALER = 'fsr'
$env:LARP_FSR_VERSION = '4'
$env:LARP_BORDERLESS = 'on'
$env:LARP_TEXTURE_DETAIL = 'full'
$env:LARP_XESS_FG = 'off'
if ($env:LARP_FSR_FG_PROXY -eq '1') {
    $env:LARP_FRAME_GENERATOR = 'fsr'
    $env:LARP_FSR_FG_VERSION = '3.1.6'
    $env:LARP_FSR_SWAPCHAIN_VERSION = '3.1'
    # The 4.6 GUI defaults to fg_hudless = on. Keep HUD-less capture off for these proxy presets.
    $env:LARP_FG_HUDLESS = '0'
}

# The amd-4.6 stock launch.ps1 clears inherited LARP_* variables. Pass the
# preset directly to the CLI and keep paths with spaces as one argument.
$launchArgs = @('run', $title, '--execute', '--console', 'series-x', '--', '-skipToIIS')
& $LarpExe @launchArgs
exit $LASTEXITCODE
