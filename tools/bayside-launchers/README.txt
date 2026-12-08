BaysideVI v3.0.0 for Windows x64
================================

Windows D3D12 runtime based on larp-amd 4.6 and focused on AMD RDNA 4.

Extract the entire ZIP into a writable folder. Run launcher.cmd
to open the amd-4.6 GUI. Use Browse on the Start tab to select your own
game folder containing game_scarlett_master.exe. The GUI saves that
selection in game-dir.txt. Game files are supplied separately by the player.

Play from launcher.cmd or use a preset.

  play-4k-rt.cmd          Series X RT, FSR 4 Quality from 1440p to 4K,
                         frame generation off.
  play-1440p-rt-fg.cmd     Series X RT, 1440p FSR 4 Quality and FSR 3.1.6
                         frame generation through AMD's swap-chain proxy.
  play-2k-native-ultra.cmd 1440p FSR 4 Native AA, 0.3 sharpening, FSR 3.1.6
                         frame generation, Series X with full textures
                         and the game's existing quality settings.

Keep play.ps1 and the presets beside launcher.cmd. Presets launch
bin\larp.exe directly, apply their overrides for that launch, and share
the package's data\ and cache\ folders. The F10 frame-rate cap applies
unless LARP_FRAME_RATE is set. The 4.6 GUI defaults to fg_hudless = on.
The FSR proxy presets use LARP_FG_HUDLESS=0 for their launch.

Enable ray tracing in the game for the RT presets. For a PortWatch run,
select 3840x2160 display output and disable external upscaling and frame
generation. AMD Virtual Super Resolution is allowed.

Verify the ZIP or standalone binary against SHA256SUMS.txt. To upgrade
a complete larp-amd 4.6 installation, close it, back up bin\larp.exe, and
replace it with the standalone release binary. For a 4.5.1 upgrade, use
the full ZIP in a new folder and copy over data\. Let the one-time shader
recompile finish on first launch.

GPL-3.0-or-later. See LICENSE and BUILD.txt for attribution and source
build instructions.
