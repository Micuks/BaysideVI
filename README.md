# BaysideVI v3

BaysideVI v3.0.0 is a Windows x64 D3D12 fork focused on AMD RDNA 4. The release runtime is built from `3301566` on top of `iceboerg00/larp-amd` tag `amd-4.6` (`d9a350d`). [Upstream amd-4.6 release](https://github.com/iceboerg00/larp-amd/releases/tag/amd-4.6)

BaysideVI v1 and v2 are the ReVIctory-based releases. Their snapshots are preserved under tags `v1` and `v2`, and `v2-revictory` is the designated branch for that history.

## Quick start

### Full Windows package

1. Compare the ZIP's SHA-256 hash with `SHA256SUMS.txt` and extract `BaysideVI-v3.0.0-win64.zip` into a new writable folder. It contains the complete runtime and launchers. Game files are supplied separately by the player.
2. Open `launcher.cmd` to start the amd-4.6 GUI. On **Start**, browse to the folder containing `game_scarlett_master.exe`. The GUI writes `game-dir.txt` beside `launcher.cmd`.
3. Play from `launcher.cmd` or close it and run one of the presets below. Let the first launch finish compiling pipelines. Later launches reuse the `cache` folder.

When upgrading from larp-amd 4.5.1, use the full ZIP and copy your `data` folder into the new installation to carry over saves and game settings. Expect a one-time shader recompile.

| Preset | Settings |
| --- | --- |
| `play-4k-rt.cmd` | PortWatch settings on the Series X profile. Renders at 2560×1440 and outputs 3840×2160 with FSR 4 Quality, RT on and frame generation off. Uses your frame-rate setting. |
| `play-1440p-rt-fg.cmd` | 2560×1440 output, FSR 4 Quality and Series X RT. FSR 3.1.6 generates one frame per game frame through the AMD swap-chain proxy. |
| `play-2k-native-ultra.cmd` | 2560×1440 render and output, FSR 4 Native AA with 0.3 sharpening, and FSR 3.1.6 frame generation through the AMD proxy. Uses Series X with full textures and the game's existing quality settings. |

The presets use `game-dir.txt` from the GUI and launch `bin\larp.exe` directly, with their overrides applied only to that launch. They share the package's saves and caches and use the F10 frame-rate cap unless `LARP_FRAME_RATE` is set. The GUI defaults to `fg_hudless = on`. Both FSR proxy presets use `LARP_FG_HUDLESS=0` for their launch.

The presets set `LARP_PIPELINE_HOLD=drawn` and `LARP_PRELOAD_THREADS=16`. With a populated drawn-pipeline list, the title waits for the previously used pipelines and builds the rest in the background. A cold cache or short list can still require a full compile.

Enable ray tracing in the game for the RT presets. Use a 3840×2160 display mode for PortWatch, with AMD Virtual Super Resolution if needed. Disable driver upscaling and external frame generation for a Lab run.

### Standalone executable upgrade

1. Close the complete larp-amd 4.6 runtime and back up its `bin\larp.exe`.
2. Verify the standalone release `larp.exe` against `SHA256SUMS.txt` and copy it over `bin\larp.exe` in that folder.
3. Start from the larp-amd 4.6 `launcher.cmd` as usual. The drop-in uses the 4.6 runtime DLLs, replacement shaders and launchers. Use the full ZIP for a fresh installation or to get the bundled presets.

## Build from source

Use 64-bit Windows with the MSVC C++ build tools and a Windows SDK. The workspace uses Rust edition 2024 and declares Rust 1.88 as its minimum. The repository pins Rust 1.98.1 and the `x86_64-pc-windows-msvc` target.

Run these commands from the source root in a Windows x64 MSVC Rust environment. `LARP_RELEASE_VERSION` sets the version printed by `larp.exe --version`.

```powershell
$env:LARP_RELEASE_VERSION = 'BaysideVI-v3.0.0'
cargo build --locked --release -p larp
cargo test --locked -p larp-gpu --lib
```

Copy the resulting `target\release\larp.exe` to `bin\larp.exe` in a complete larp-amd 4.6 or BaysideVI v3 runtime folder outside the source checkout.

## What changed in BaysideVI v3

The rebase dropped `0b66a7b` (`skip_split_join`) because amd-4.6 includes the change from upstream PR #419 (`9c7e942`). It applies `NonUniformResourceIndex` to descriptors joined after per-lane skips on AMD. Preserving each lane's descriptor addresses the RX 9000 `amdxc64.dll` shader compile crash and wave-uniform mosaic lighting artifacts. BaysideVI makes **zero modifications to `crates/larp-shader/`** relative to amd-4.6. [Upstream PR #419](https://github.com/iceboerg00/larp-amd/pull/419)

- **`f0b1992`** matches the FSR frame-generation proxy context and generation rectangle to the swap-chain window.
- **`5b09ba9` (Wave 1)** shards subrender maps, uses a 64-bit bitset for dynamic descriptor heaps, batches descriptor releases, and adds the `used_pipeline` fast path.
- **`dde9456` (Wave 2)** pools per-submit scratch, caches RTV and DSV binds, snapshots live ray-tracing state, and deduplicates UAV barriers.
- **`be59d36` (Wave 3)** avoids shared locks on pieces and shadow cache hits, coalesces eligible heap uploads without a separate allocation per write, and raises `HELD_LATELY` to 64.
- **`3301566`** pauses the FSR FG proxy when presentation goes aside or falls back, and before resize or generator switch. It rotates through a three-slot UI-plane ring and defaults to `allow_async=false`. `LARP_FSR_FG_ASYNC=1` opts in to async proxy dispatch.

### Inherited from amd-4.6

- Releases old render targets after a respawn or an upscaler change to prevent the slowdown that persisted through the session.
- Translates two additional pixel shaders in a safer form on AMD to address device removals seen on RX 9000 and RX 7000. Also fixes black in-game phone photos.
- Ships the new `launcher.cmd` GUI, enables `fg_hudless` by default in the package, and includes the upstream three-buffer swap chain and FSR presentation pacing.
- Supports native Hor+ ultrawide output at 2560×1080, 3440×1440, 3840×1600, and 5120×1440. [Upstream amd-4.6 release](https://github.com/iceboerg00/larp-amd/releases/tag/amd-4.6)
- Includes `larpcity/larp` fixes for async cancellation (#1742), object private data and names (#1765), destroyed descriptor heap cache cleanup (#1836), sparse buffer range overflow (#2197), and XMA overlap-buffer safety (#722).

## Measured 60 s PresentMon 2.6.0 benchmarks

AMD Ryzen 7 9700X, 32 GB DDR5-6000, AMD Radeon RX 9070 XT 16 GB, Windows 11 and an NVMe SSD. Captures used the same indoor safehouse save and covered a static camera or continuous mouse pan. The runtime logs recorded 0 draws dropped for missing pipelines in the compared v3 and larp-amd 4.5 runs.

The BaysideVI captures used the pre-rebase 4.5.1-based Wave 3 build `ab58f8b`, with its async FG default in the FG runs. They were recorded before the amd-4.6 rebase and before `3301566` changed proxy pause handling, UI-plane buffering, and the async default.

Release validation for the rebased `larp BaysideVI-v3.0.0` binary used a native Windows x64 build with rustc 1.98.1 and MSVC. All 88 runnable `larp-gpu` unit tests passed (99 total, 11 hardware or debug-layer tests ignored).

Average, MBP 1% low and MBD 1% low are in FPS. MBP uses time between presents and MBD uses time between display changes. In the Daily preset, the presentation results include generated frames.

### PortWatch 4K RT

2560×1440 → 3840×2160, FSR 4 Quality, frame generation off, RT on.

| Run | Build | Average FPS | MBP 1% low | MBD 1% low |
| --- | --- | ---: | ---: | ---: |
| Static | larp-amd 4.5 | 37.16 | 35.27 | 34.88 |
| Static | BaysideVI v3 Wave 3 | 37.41 | 35.65 | 34.89 |
| Continuous mouse pan | larp-amd 4.5 | 37.8 | 28.23 | 31.03 |
| Continuous mouse pan | BaysideVI v3 Wave 3 | 38.05 | 29.59 | 31.07 |

The ReVIctory-based BaysideVI v2 static 4K RT capture recorded 15.66 average FPS and 9.69 MBP 1% low. The v3 rows use `bv3_final_pw_rt` and `bv3_final_pan_pw_rt`. The larp-amd 4.5 rows use `larp45_pw_rt_clean` and `larp45_realpan_pw_rt`.

### Daily 1440p RT + FG

1706×960 nominal → 2560×1440, FSR 4 Quality, FSR 3.1.6 FG on and RT on. The runtime rounds the render size to its 16-pixel grid, and the capture logs report 1712×960.

| Run | Build | AMD FG proxy | Average FPS | MBP 1% low | MBD 1% low |
| --- | --- | --- | ---: | ---: | ---: |
| Static | larp-amd 4.5 | On | 97.99 | 67.36 | 56.86 |
| Static | BaysideVI v3 Wave 3 | On | 98.62 | 68.36 | 65.53 |
| Continuous mouse pan | larp-amd 4.5 | Off | 87.46 | 47.9 | 39.91 |
| Continuous mouse pan | BaysideVI v3 Wave 3 | On | 90.56 | 61.3 | 58.75 |

During continuous pan, Wave 3 with the proxy on recorded **+47.2% MBD 1% low** versus larp-amd 4.5 with the proxy off (58.75 versus 39.91 FPS). Separate proxy-on launch checks reported **8/8 clean launches** for BaysideVI v3 and a **50% black-screen rate** for larp-amd 4.5.

The v3 rows use `bv3_final_daily_rt` and `bv3_final_pan_daily_rt`. The larp-amd 4.5 rows use `larp45_daily_rt` and `larp45_realpan_daily_rt_noproxy`.

## Documentation

- [Setup, quick start and save migration](docs/setup-and-quickstart.md)
- [Troubleshooting and crashes](docs/troubleshooting-and-crashes.md)
- [Controls and input](docs/controls-and-input.md)
- [FAQ](docs/faq.md)
- [CLI and environment variables](docs/environment-variables.md)

## Credits and license

BaysideVI is licensed under GPL-3.0-or-later. It builds on `iceboerg00/larp-amd` at `amd-4.6`, `gamingwithhomie/larp`, and `Marvisak/VIctory`. [License](LICENSE) · [larp-amd](https://github.com/iceboerg00/larp-amd/tree/amd-4.6) · [larp](https://github.com/gamingwithhomie/larp) · [VIctory](https://github.com/Marvisak/VIctory)
