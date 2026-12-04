# BaysideVI

Windows Direct3D 12 compatibility layer for running an Xbox Series title from user-supplied files. This repository is a fork of [ReVIctory](https://github.com/ReTerryDavis/ReVIctory) (branched from commit `925ac0a`), which builds on [VIctory](https://github.com/Marvisak/VIctory).

> Source code only. No game files, executables, shaders, keys, or assets are hosted or linked here. Supply your own lawfully obtained files at runtime. This project is independent and not affiliated with Rockstar Games, Take-Two Interactive, or Microsoft.

The fork is developed and profiled on Windows 11 with a Ryzen 7 9700X, 32 GB DDR5-6000, and a Radeon RX 9070 XT (16 GB). It focuses on cutting CPU frame-prep time and display latency on Windows D3D12, fixing the off-center 1440p pause map reticle, and bringing in five AMD and ray-tracing fixes from ScarlettPort v0.6.0.

## What changed here

### CPU frame preparation and memory watching

On Windows, tracking which guest pages changed on the CPU before the GPU reads them takes a large slice of every frame. These paths in `victory-gpu` no longer block command recording or presentation:

- `watch.rs` and `soft.rs` run non-blocking 1.5 s sweeps, coalesce `SpanSet` unions, group `refresh_ahead` work, bound `Bits::max_piece`, hash on every 8th pass (`HASH_EVERY = 8`), and avoid per-call allocations in `changed_since`.
- `draw.rs` stops re-reading unchanged textures that have no write watch every frame (ported from `VIctory-xmem` PR #163), advancing them along the normal backoff schedule instead.
- `victory-shader` marks immutable `SLOT_MEMORY` page directory loads pure so `opt.rs` reuses them across stores and fault-note branches (adapted from `VIctory-xmem` PR #166, bumping translator version to 13).
- `queue.rs` and `queue/behind.rs` use a two-pass non-blocking `ValueWait` with chunk-boundary preemption instead of holding up submissions.
- `texture.rs` shards the texture table 64 ways (`BITS = 6`, `PADDED = 14`) to cut contention across recording threads, and `descriptor/` caches descriptor layouts lazily.
- `host/place.rs`, `memory.rs`, `host.rs`, and `list.rs` add opt-in `VICTORY_BVH_SIZE_COPY=1` (adapted from `VIctory-9070XT` / `VIctory-NVIDIA` `1788f11`, redesigned with command-point GPU readback captures, arena page leases, and physical-alias tracking) so compacted BVH sizes written by address reach copy destinations after the builder runs instead of reading stale submission-time bytes.
- `apps/victory/src/run.rs` holds a Windows `SetThreadExecutionState` guard while `--execute` runs so idle sleep does not interrupt gameplay or long benchmark traces, restoring the previous thread state on exit.
- The workspace allocator switches to `mimalloc` on Windows (`Cargo.toml`).

### 1440p output, 4K UI stage, and latency

Upstream assumes a 4K UI canvas. Forcing a 1440p output without adjusting the UI pool leaves the pause map reticle stuck at `(0.333, 0.333)` instead of screen center.

- `victory-loader/src/resolution.rs` patches the output configuration atomically to render the world at 1440p while keeping the UI overlay at 3840x2160 (`uiOverlay=1`, `uiResolution=3840x2160`), backed by a 142 MiB triple-buffered UI pool. That puts the pause map reticle back at `(0.50, 0.50)`.
- `apps/victory/src/fsr_4k.rs` adds an `ultra` preset (`0.77` scale factor) alongside the stock FSR 3.1 and FSR 4.1.2 paths.
- `crates/victory-gpu/src/antilag2.rs` wires in lock-free AMD Anti-Lag 2 pacing (`VICTORY_ANTILAG2=1`).
- `crates/victory-loader/src/rt_preset.rs` adds selectable ray-tracing presets (`VICTORY_RT_PRESET`).

### Five modules ported from ScarlettPort v0.6.0

Five modules from ScarlettPort v0.6.0 are ported here, with extra fixes for D3D12 resource lifetimes and lock ordering:

| Module | Files | What it does | Switch |
|---|---|---|---|
| RDNA 4 shader crash workaround | `victory-shader/src/emit/lower/amd.rs` | Emits a separate non-uniform heap handle for buffer size queries so AMD's `amdxc64` compiler does not dereference null during PSO creation (originally DexNom/VIctory PR 62). Combined with `SLOT_MEMORY` pure CSE, translator version is 13 so older caches rebuild automatically. | Always on |
| RT BVH compacted-size guard | `victory-gpu/src/dxr.rs`, `victory-hle/src/bvh_probe.rs`, `apps/victory/src/run.rs` | Wraps `xboxbvhbuilder.dll` across startup imports, late DLL loads, and `GetProcAddress` so the prebuild upper bound is written synchronously to compacted-size slots before the title reads them, and blocks stale GPU copy-back overwrites. Preflights batches before publishing answers, preserves `GetLastError` on failed `VirtualFree`, and backs off automatically when `VICTORY_INPLACE != 0` and `VICTORY_PORT_CONSTANTS=1` both bypass shadow copy-back. | `VICTORY_BVH_SIZE_ANSWER=1` (default on with `VICTORY_BVH_BUILDER=1`; `0` disables) |
| Indoor mirror ambient lighting | `victory-gpu/src/mirror.rs`, `draw.rs`, `list/thin.rs` | Adds the room's ambient light estimate to the mirror reflection pass right before `ps_mirror_volumetric_sky` so indoor mirrors are not pitch black when ray tracing is off. Automatically drops to `0.0` whenever `VICTORY_BVH_BUILDER=1`. Uses bind-time RTV/DSV snapshots and private per-recorder CPU staging slots. | `VICTORY_MIRROR_AMBIENT=1` (default `1`; `0` disables) |
| Device-local scratch UAV pool | `victory-gpu/src/host/uav_pool.rs`, `host.rs`, `host/place.rs` | Pools transient device-local scratch UAV buffers, returns them in `COMMON` state only after the drawing-queue fence confirms completion, and drops COM objects outside pool and host locks. | `VICTORY_UAV_POOL=1` (default on; `0` uses legacy path) |
| Two-level 64-bit bitmap slot allocator | `victory-gpu/src/descriptor/slots.rs`, `descriptor/host.rs` | Replaces the linear dynamic descriptor scan with a two-level bitmap and batches slot returns under a single lock, while verifying heap instance IDs on deferred cleanup in both allocator modes. | `VICTORY_SLOTS_BITMAP=1` (opt-in; default keeps `Vec<bool>` to avoid reported descriptor artifacts) |

## Measured numbers

All hardware numbers below come from one machine: Ryzen 7 9700X, 32 GB DDR5-6000, Radeon RX 9070 XT (16 GB), Windows 11, NVMe SSD, Zen 5 native release build (`RUSTFLAGS="-C target-cpu=native"`, translator v13), same indoor safehouse save (~6,000 draws/frame), captured with PresentMon 2.6.0 after warming the 4,987 drawn pipelines (`victory warm --used`: 4,987 built in 338 s, 0 missing pipelines, 0 compiler crashes).

| Mode | Render and output | FG | RT | Duration | Avg FPS | 1% Low | Present / DisplayChange p50, p99 | DisplayLatency p50 |
|---|---|---|---|---|---|---|---|---|
| PortWatch standard (`pw_nort`) | 2560x1440 -> 3840x2160 (FSR 4.1.2 Quality) | Off | Off (`constant:0.35`) | 60 s (1,868 frames) | 31.18 | 20.55 (MBD 21.53) | Present 31.36 / 48.66 ms | 18.26 ms |
| PortWatch RT (`pw_rt`) | 2560x1440 -> 3840x2160 (FSR 4.1.2 Quality) | Off | On (`performance`, `BVH_SIZE_COPY=1`, `BVH_SIZE_ANSWER=0`) | 60 s (1,098 frames) | 18.34 | 15.03 (MBD 14.73) | Present 53.94 / 66.53 ms | 5.92 ms |
| Daily 1440p (`no_rt`) | 1971x1108 -> 2560x1440 (FSR 4.1.2 Ultra) | FSR 4.0.2 FG | Off (`constant:0.35`) | 30 s (1,866 frames) | 62.29 | MBD 24.27 (MBP 16.81) | DisplayChange 15.88 / 41.20 ms | 15.32 ms |
| Daily 1440p RT (`rt`) | 1971x1108 -> 2560x1440 (FSR 4.1.2 Ultra) | FSR 4.0.2 FG | On (`performance`, `BVH_SIZE_COPY=1`, `BVH_SIZE_ANSWER=0`) | 30 s (1,290 frames) | 43.14 | MBD 33.68 (MBP 18.50) | DisplayChange 22.94 / 29.69 ms | 15.45 ms |

Notes on the table:
- With FSR 4 Frame Generation enabled (`no_rt` and `rt`), real and generated frames call `Present()` in tight pairs (0.3-1 ms apart) before frame pacing spaces them out on the display, so `MsBetweenDisplayChange` (MBD) reflects the actual displayed 1% Low while `MsBetweenPresents` (MBP) reflects the underlying uninterpolated slow frames.
- On 4K RT (`pw_rt`), enabling `VICTORY_BVH_SIZE_COPY=1` with `VICTORY_BVH_SIZE_ANSWER=0` raised 60 s average FPS from 14.32 to 18.34 (+28%), raised 1% Low from 7.66 to 15.03 (+96%), cut DisplayLatency p50 from 44.97 ms to 5.92 ms, and cut by-address page faults from 2,048 to 758 with 0 dropped draws. On 8-core Zen 5, lowering `VICTORY_THIN_THREADS` from 12 to 6 raised Daily 1440p MBD 1% Low from 21.20 to 24.27 FPS (no-RT) and from 24.17 to 33.68 FPS (RT).

Additional checks on the same build:
- Windows MSVC `RUSTFLAGS=-D warnings cargo check --workspace --tests --locked` (default and `--all-features`) passes with 0 warnings and 0 errors.
- Unit suites pass on Windows MSVC (`victory-shader` AMD/waterfall/CSE 36/36, `victory-loader` resolution 9/9, `victory-hle` 239/239, `victory-gpu` 96/96 targeted copy/DXR/memory/shadow tests in default and `--all-features`, `victory` 41/41 including `KeepAwake`).
- Device-local scratch UAV pool hit rate reached 99.8% (`1976` hits / `4` misses) during the 60 s `pw_nort` run.
- Pause map reticle stays centered at `(0.50, 0.50)` at 1440p output.
- With RT on (`VICTORY_BVH_BUILDER=1`), indoor bounce lighting, glass terrarium transparency, and the in-game phone screen all render cleanly with 0 dropped draws (`dropped 0 without a host`). With RT off, `VICTORY_AMBIENT=constant:0.35` avoids an indoor auto-exposure collapse seen with the dynamic `0.8` estimate in the safehouse living room, though the phone screen stays washed out by the sky reflection fallback when rays are disabled.

## Requirements

- Windows 10 or 11 (x64) on a CPU with AVX2
- Direct3D 12 GPU with Shader Model 6.6 and Mesh Shaders (tested on AMD Radeon RX 9070 XT 16 GB; NVIDIA and Intel GPUs are not tested on this fork)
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
cargo build --locked --release --bin victory
```

If you are building for the machine you play on (for example Ryzen 9000 / Zen 5), enabling native codegen helps the CPU-heavy command translation threads:

```cmd
set RUSTFLAGS=-C target-cpu=native
cargo build --locked --release --bin victory
```

Because translator version 13 changes both buffer size-query lowering (`amd.rs`) and `SLOT_MEMORY` CSE (`opt.rs`), the first run after upgrading from an older translator version rebuilds shader caches automatically.

## Running and presets

### PortWatch Lab reference mode (1440p rendered -> 4K output, no frame generation)

PortWatch Lab scores builds at 2560x1440 internal render scaled to 3840x2160 output with frame generation off, logged for at least 60 seconds with PresentMon, CapFrameX, or OCAT. Set Windows desktop resolution to 3840x2160 (via native 4K or AMD VSR / NVIDIA DSR) and run without `VICTORY_FSR_FRAMEGEN`:

```cmd
set VICTORY_OUTPUT=3840x2160
set VICTORY_FSR_4K=quality
set VICTORY_FSR_VERSION=4
set VICTORY_FSR_FRAMEGEN=0
set VICTORY_ANTILAG2=1
set VICTORY_AMBIENT=constant:0.35
set VICTORY_MIRROR_AMBIENT=1
target\release\victory.exe run "<path-to-game-dir>\game_scarlett_master.exe" --execute --console series-x
```

### Daily 1440p play (RT off, FSR 4 Ultra + FG + Anti-Lag 2)

```cmd
set VICTORY_OUTPUT=2560x1440
set VICTORY_FSR_4K=ultra
set VICTORY_FSR_VERSION=4
set VICTORY_FSR_SHARPEN=0
set VICTORY_FSR_FRAMEGEN=1
set VICTORY_ANTILAG2=1
set VICTORY_AMBIENT=constant:0.35
set VICTORY_MIRROR_AMBIENT=1
set VICTORY_INPLACE=2
set VICTORY_INPLACE_MB=1536
set VICTORY_THIN=1
set VICTORY_THIN_THREADS=6
target\release\victory.exe run "<path-to-game-dir>\game_scarlett_master.exe" --execute --console series-x
```

### Ray tracing enabled (RT on)

When `VICTORY_BVH_BUILDER=1` is set, `VICTORY_MIRROR_AMBIENT` drops to `0.0` automatically. Leave `VICTORY_AMBIENT` unset so the title's own ray-traced indirect lighting runs. For best 4K/1440p RT throughput and clean indoor glass transparency on RX 9070 XT, enable `VICTORY_BVH_SIZE_COPY=1` with `VICTORY_BVH_SIZE_ANSWER=0` (combining both at once turned indoor terrarium glass opaque in testing):

```cmd
set VICTORY_OUTPUT=2560x1440
set VICTORY_FSR_4K=ultra
set VICTORY_FSR_VERSION=4
set VICTORY_FSR_FRAMEGEN=1
set VICTORY_ANTILAG2=1
set VICTORY_BVH_BUILDER=1
set VICTORY_BVH_SIZE_COPY=1
set VICTORY_BVH_SIZE_ANSWER=0
set VICTORY_RT_PRESET=performance
set VICTORY_INPLACE=0
set VICTORY_THIN=1
set VICTORY_THIN_THREADS=6
target\release\victory.exe run "<path-to-game-dir>\game_scarlett_master.exe" --execute --console series-x
```

## Known limits

- Tested only on AMD Radeon RX 9070 XT (RDNA 4) and Ryzen 7 9700X on Windows 11. Other GPU vendors and older drivers have not been verified on this branch.
- `VICTORY_SLOTS_BITMAP=1` is opt-in rather than default because upstream ScarlettPort testers reported intermittent descriptor corruption with the bitmap allocator enabled.
- Four geometry-shader and barycentric tests in `victory-shader` (`gs_tests`, `rect::tests`, `barycentric_tests`) fail `PSV0` container validation against older Windows SDK `dxil.dll` builds; the AMD size-query and waterfall tests pass.
- Ray tracing still carries a heavy CPU and GPU cost compared with the ambient stand-in path.
- Mouth animation in cutscenes and occasional single-frame geometry or texture pops inherited from upstream remain open.

## Credits and license

- Upstream architecture and D3D12 runtime: [Marvisak/VIctory](https://github.com/Marvisak/VIctory) and [ReTerryDavis/ReVIctory](https://github.com/ReTerryDavis/ReVIctory)
- Ported modules adapted from ScarlettPort v0.6.0 (`amd.rs`, `dxr.rs`, `mirror.rs`, `uav_pool.rs`, `slots.rs`)
- `SLOT_MEMORY` pure CSE and watchless texture recheck backoff adapted from [lobomfz/VIctory-xmem](https://github.com/lobomfz/VIctory-xmem) (PRs #166 and #163)
- `VICTORY_BVH_SIZE_COPY` concept adapted from [vi-rdna4/VIctory-9070XT](https://github.com/vi-rdna4/VIctory-9070XT) and [trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA) (`1788f11`)
- AMD `amdxc64` buffer size-query workaround originally from DexNom/VIctory PR 62 (MrToucann, IxMxAMAR)
- Redistributable FidelityFX SDK 2.4.0 binaries under `bin/fidelityfx-2.4.0/` are MIT-licensed by AMD

Licensed under the GNU General Public License v3.0 or later. See [LICENSE](LICENSE).
