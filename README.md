# BaysideVI

Windows Direct3D 12 compatibility layer for running an Xbox Series title from user-supplied files. This repository is a fork of [ReVIctory](https://github.com/ReTerryDavis/ReVIctory) (v2 rebased/merged on upstream commit `d8d805e`), which builds on [VIctory](https://github.com/Marvisak/VIctory).

> Source code only. No game files, executables, shaders, keys, or assets are hosted or linked here. Supply your own lawfully obtained files at runtime. This project is independent and not affiliated with Rockstar Games, Take-Two Interactive, or Microsoft.

This fork is developed and profiled on Windows 11 with a Ryzen 7 9700X (8c/16t), 32 GB DDR5-6000, and an AMD Radeon RX 9070 XT (16 GB). BaysideVI v2 focuses on shader translation efficiency, surgical recomp write-filter soundness, camera-panning frame-time stability, and clean software-BVH ray-traced visuals on RDNA 4.

## What changed in v2

### Shader compiler and DXIL lowering (translator v25)

- `victory-shader/src/emit/opt.rs` marks immutable `SLOT_MEMORY` and `SLOT_MEMORY_VAS` page-directory loads pure so redundant address lookups are eliminated across stores and fault-note branches.
- `victory-dxil/src/bitcode.rs` adds `skip_empty_edges` (`VICTORY_LOOP_EXIT` / `VICTORY_JOIN_EDGES`) alongside upstream `mark_precise_output` (`SV_Position` `!dx.precise` glass precision fix), keeping DXIL control flow compact without breaking glass precision.
- `victory-shader` hardens Wave32 `console_lane` and split-wave `readlane` selector lowering, enforces a 32 KiB LDS cap with shared `LoopCaps` abort routing, and tightens divergent scalar phi tainting.
- Translator version is bumped to `25` so stale shader caches rebuild cleanly on first launch.

### Surgical recomp memory tracking and CPU frame prep

- `victory-gpu/src/recomp_mem.rs` preserves GPU-only allocations sharing 4 KiB pages with CPU-visible buffers in write-filter mode 2 (`VICTORY_RECOMP_WRITE_FILTER=2`).
- `victory-gpu/src/host.rs`, `host/front.rs`, and `host/refresh.rs` track `Step::FilteredGpuWrite` across write hazards and deferred flushes so filtered GPU writes never lose ordering against later reads.
- `victory-gpu/src/draw.rs` backs off watchless texture rechecks instead of re-reading unchanged textures every frame.
- `victory-recomp` adds AVX-512 acceleration for `SpatialSegmentCull`.

### Camera-panning smoothness and VRAM sweep offloading

- `victory-gpu/src/vram.rs` offloads `sweep()` trim work off the submit lane onto `victory-later` with a `ClearSweeping` drop guard, eliminating multi-frame stalls during continuous left/right camera movement while integrating upstream Killflash v5 (`VICTORY_SWEEP_ROUND`).
- `victory-gpu/src/commit.rs` debounces the system-memory commit valve (`LOW = 1 GiB`, `FLOOR = 512 MiB`, `ENGAGE_STREAK = 2`) so brief streaming bursts do not trigger repeated submit-lane drains.
- `victory-gpu/src/pool.rs` drops reclaimed memory blocks outside pool locks.

### RT-preserving firefly and interior sky-leak cleanup (`VICTORY_RT_FIREFLY`)

Upstream `d8d805e` disables the broken RDNA 4 `0x0D` `HW_BVH` path on GFX12 (which returned zero ray hits) so RX 9070 XT runs real software-BVH ray tracing (`intersect.rs`). Under software-BVH RT, unmapped BVH pages can let missed interior ScreenProbe rays leak bright outdoor sky/sun energy onto indoor characters (overexposing hair, skin, and clothing) and leave isolated 2x2 white firefly blobs on dark interior walls and ceilings.

`VICTORY_RT_FIREFLY` (enabled by default whenever `VICTORY_BVH_BUILDER=1`; set `VICTORY_RT_FIREFLY=0` to disable) runs two lightweight compute passes with <1 ms total GPU overhead:

- `rt_clean_probe_raymiss` (`crates/victory-gpu/src/ambient/hlsl_ext.rs`, `ambient/mod.rs`, `draw.rs`): runs after `CS_ScreenProbe_RayMiss` using resource-scoped UAV barriers (no global `NULL` UAV drains). All real BVH ray hits (`0 < dist < 50 m`) are preserved untouched (only scrubbing NaN/Inf and >48 HDR spikes). Missed interior rays, including indoor foreground characters detected via an 8x8 non-sky `EXTRA_INDOOR_SHARE` computed in `cache_depth`, are clamped to `0.20` HDR energy.
- `rt_clean_hdr` (`crates/victory-gpu/src/ambient/hlsl_ext.rs`, `ambient/mod.rs`, `external.rs`, `victory-hle/src/modules/fidelityfx.rs`): runs once per frame in-place on the pre-upscaler linear HDR color texture right before FSR/DLSS (zero HUD). Uses a 12x12 shared-memory tile and radius-2 perimeter ring (`hi2`) with an exact early exit so >99.9% of pixels skip depth-cache reads and writes while removing isolated 1x1-3x3 white RT fireflies without blurring window frames, lamps, TV, glass, or skybox details.

## Measured numbers (v2)

All hardware numbers below come from one machine: Ryzen 7 9700X (8c/16t), 32 GB DDR5-6000, AMD Radeon RX 9070 XT (16 GB), Windows 11, NVMe SSD, release build (translator v25), same indoor safehouse save (~6,300 draws/frame), captured for 60 seconds per mode with PresentMon 2.6.0 after warming all 5,028 drawn pipelines (`victory warm --used`: 5,028/5,028 built in 234 s, 0 failures). Both static camera and continuous left/right camera panning (`CameraPan`) were tested.

| Mode | Render and output | FG | RT | Camera | Duration | Avg FPS | 1% Low | MBD p50 / p95 / p99 | DisplayLatency p50 |
|---|---|---|---|---|---|---|---|---|---|
| PortWatch 4K No-RT (`pw_nort`) | 2560x1440 -> 3840x2160 (FSR 4 Quality) | Off | Off | Static | 60 s (2,245 frames) | 37.48 | 25.54 MBP (28.53 MBD) | 26.12 / 31.24 / 35.06 ms | 21.09 ms |
| PortWatch 4K RT (`pw_rt`) | 2560x1440 -> 3840x2160 (FSR 4 Quality) | Off | On (SW-BVH + `RT_FIREFLY=1`) | Static | 60 s (936 frames) | 15.66 | 9.69 MBP (10.73 MBD) | 61.38 / 84.20 / 93.23 ms | 54.41 ms |
| PortWatch 4K RT Pan (`pan_pw_rt`) | 2560x1440 -> 3840x2160 (FSR 4 Quality) | Off | On (SW-BVH + `RT_FIREFLY=1`) | Continuous Pan | 60 s (1,106 frames) | 18.50 | 10.88 MBP (11.96 MBD) | 51.96 / 71.46 / 83.62 ms | 43.73 ms |
| Daily 1440p No-RT (`daily_nort`) | 1706x960 -> 2560x1440 (FSR 4 Quality) | FSR FG | Off | Static | 60 s (4,704 frames) | 78.44 | 45.70 MBD (28.30 MBP) | 12.44 / 17.43 / 21.88 ms | 11.86 ms |
| Daily 1440p RT (`daily_rt`) | 1706x960 -> 2560x1440 (FSR 4 Quality) | FSR FG | On (SW-BVH + `RT_FIREFLY=1`) | Static | 60 s (2,809 frames) | 46.90 | 24.03 MBD (15.46 MBP) | 20.39 / 31.57 / 41.61 ms | 18.17 ms |
| Daily 1440p RT Pan (`pan_daily_rt`) | 1706x960 -> 2560x1440 (FSR 4 Quality) | FSR FG | On (SW-BVH + `RT_FIREFLY=1`) | Continuous Pan | 60 s (2,911 frames) | 48.61 | 30.74 MBD (17.76 MBP) | 19.96 / 27.05 / 32.53 ms | 17.07 ms |

Comparison vs BaysideVI v1 (same hardware, 60 s PresentMon 2.6.0):
- PortWatch 4K No-RT (`pw_nort`): 31.18 -> 37.48 Avg FPS (+20.2%), 20.55 -> 25.54 MBP 1% Low (+24.3%), 21.53 -> 28.53 MBD 1% Low (+32.5%).
- Daily 1440p No-RT + FG (`daily_nort`): 62.29 -> 78.44 Avg FPS (+25.9%), 24.27 -> 45.70 MBD 1% Low (+88.3%), p99 41.20 -> 21.88 ms, DisplayLatency p50 15.32 -> 11.86 ms.
- Daily 1440p RT + FG (`daily_rt`): 43.14 -> 46.90 Avg FPS static / 48.61 Avg FPS continuous pan, now running real software-BVH RT on RDNA 4 with zero dark-room fireflies, zero blown-out indoor hair/skin, and zero glass terrarium flash.
- Notes on RT throughput and desktop VRAM: upstream `d8d805e` replaced the broken RDNA 4 `0x0D` `HW_BVH` path (which returned zero ray hits) with full software-BVH traversal, so v2 RT renders real ray-traced lighting rather than empty rays. During the 60 s captures above, Windows Desktop Window Manager (`dwm.exe`) and desktop apps held ~9.8 GB of the 16 GB VRAM pool (leaving ~12.2 GB DXGI process budget), causing 4K RT (`pw_rt`) to run near its 85% VRAM target with ~6.5 GB shared spillover; on a clean desktop with minimal background VRAM usage, 1440p RT and 4K RT headroom improves further.
- With FSR Frame Generation enabled, real and generated frames present in tight pairs before display pacing, so `MsBetweenDisplayChange` (MBD) tracks actual displayed 1% Low while `MsBetweenPresents` (MBP) tracks raw present intervals.

Additional verification on the final v2 commit:
- Windows MSVC `RUSTFLAGS="-D warnings" cargo check --workspace --tests --locked` passes with 0 warnings and 0 errors.
- `cargo xtask policy` passes (`461 files ok`).
- Targeted `victory-gpu` unit suite (`recomp_mem:: commit:: pool:: vram:: ambient::`) passes 65/65, including HLSL compilation and PSO build validation for `rt_clean_probe_raymiss` and `rt_clean_hdr`.
- Visual inspection across 9/9 consecutive RT launches (5 rapid stress launches + all 4 formal 60 s RT captures, static and panning) and 2/2 No-RT captures confirms zero 4K black screens, zero glass terrarium flashes, zero dark-room white fireflies, and natural dark brown hair and skin tones on indoor characters.

## Requirements

- Windows 10 or 11 (x64) on a CPU with AVX2 (AVX-512 used automatically when present)
- Direct3D 12 GPU with Shader Model 6.6 and Mesh Shaders (tested on AMD Radeon RX 9070 XT 16 GB)
- 32 GB RAM minimum, 64 GB recommended
- Rust toolchain matching `rust-toolchain.toml` and Visual Studio Build Tools ("Desktop development with C++")
- Your own game files placed outside this repository

## Build from source

```cmd
git clone https://github.com/Micuks/BaysideVI.git
cd BaysideVI
copy victory.example.toml victory.toml
```

Edit `victory.toml` and point `[paths].game_dir` at your game folder (outside this repo). Keep `cache_dir` and `data_dir` outside the repo too.

Compile a release binary:

```cmd
cargo build --locked --release -p victory
```

Because translator version `25` updates shader lowering and DXIL bitcode passes, run `victory warm --used` or allow the first launch after upgrading to rebuild shader caches automatically.

## Running and presets

### PortWatch Lab reference mode (1440p rendered -> 4K output, no frame generation)

Set Windows desktop resolution to 3840x2160 (native 4K or AMD VSR / NVIDIA DSR) and run with frame generation disabled:

```cmd
set VICTORY_OUTPUT=3840x2160
set VICTORY_FSR_4K=quality
set VICTORY_FSR_VERSION=4
set VICTORY_FSR_FRAMEGEN=0
target\release\victory.exe run "<path-to-game-dir>\game_scarlett_master.exe" --execute --console series-x
```

### Daily 1440p play (No-RT, FSR 4 Quality + Frame Generation)

```cmd
set VICTORY_OUTPUT=2560x1440
set VICTORY_FSR_4K=quality
set VICTORY_FSR_VERSION=4
set VICTORY_FSR_FRAMEGEN=1
target\release\victory.exe run "<path-to-game-dir>\game_scarlett_master.exe" --execute --console series-x
```

### Ray tracing enabled (RT on, software-BVH + `VICTORY_RT_FIREFLY`)

`VICTORY_RT_FIREFLY` is enabled by default whenever `VICTORY_BVH_BUILDER=1` (set `VICTORY_RT_FIREFLY=0` to disable):

```cmd
set VICTORY_OUTPUT=2560x1440
set VICTORY_FSR_4K=quality
set VICTORY_FSR_VERSION=4
set VICTORY_FSR_FRAMEGEN=1
set VICTORY_BVH_BUILDER=1
target\release\victory.exe run "<path-to-game-dir>\game_scarlett_master.exe" --execute --console series-x
```

## Known limits

- Tested on AMD Radeon RX 9070 XT (RDNA 4) and Ryzen 7 9700X on Windows 11. Other GPU vendors and older drivers have not been verified on this branch (the DLSS path also invokes `rt_clean_hdr` when RT is active, though only FSR 4 has been hardware-tested here).
- Software-BVH ray tracing (`VICTORY_BVH_BUILDER=1`) remains GPU- and VRAM-heavy at 4K output on 16 GB cards, especially if background desktop apps consume significant VRAM.
