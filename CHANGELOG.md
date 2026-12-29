# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [v0.0.5] - 2026-12-29

### Added
- **DittoSR 0.7.1 Upscaler, GameSetup Integration & XeSS FG HUD Readout:** Added first-class `dittosr` upscaler support (`XBOX_UPSCALER=dittosr`, live `F10` switching, and `GameSetup.exe`), isolated FidelityFX provider loading from `runner\bin\dittosr\`, concise `DittoSR 0.7.1` HUD/status labels, fixed XeSS FG framerate display in both Full (`23 (46) fps`) and Mini (`FG 46`) performance HUDs, and fixed `GameSetup.exe` `Auto` / `XeSS FG` / `FSR FG` switching and persistence.
- **Native RenoDX HDR Tone Mapping & Live F10 Grading:** Added runtime RenoDX DXIL join (`hdr_join.ll`, `b13/space50` root CBV, finite bloom clamp, PQ output dither), 8 tone mappers (`RenoDX`, `PsychoV-22`, `RenoDRT`, `ACES`, `DICE`, `Reinhard`, `Vanilla`, `Off`), HDR10 static metadata refresh, 23 live `F10` HDR/grading controls, and launcher/`options.ini` HDR options (`hdr`, `hdr_tonemap`, `hdr_peak_nits`, `hdr_paper_white`).
- **Shader Compiler, Override & GPU Frame-Pacing Optimizations:** Added translator-wide `t252` descriptor table LCA hoisting (`XBOX_OPT_HOIST_T252`), 3-slot XeSS FG input ring (`RV_UNTIL_NEXT_PRESENT`) with two-frame resume hysteresis, fused `SV_StencilRef` depth-twin out, optimized post-process/exposure-histogram/bloom-downsample shader overrides, `CS_ShadowTileBalanceRTCost` loop clamp, bit-exact short `f32->f16` subnormal lowering, and `XBOX_SHADER_SAVE_ONLY` hash filter passthrough.
- **Visual Parity Fixes & Presets:** Added bounded stride-64 RT paint SRVs, live DOF toggle, `16x-sharp` negative mip LOD bias, live sun shadow sharpness (`100%–2000%`), hair tile shadows, extended tree LOD, water disturber order fix, auto-exposure & weather fixes, `settings-ps5-pro.ini` preset, and `worker_poll_us` passthrough in `benchmark.exe`.

### Notes
- **Shader Cache:** Includes `crates/xbox-shader` lowering and optimization upgrades — triggers a one-time shader/pipeline cache rebuild on first launch when upgrading from `v0.0.4`.

## [v0.0.4] - 2026-12-26

### Added
- **Fused Character Compute Network (`XBOX_CHARGRAPH_FUSE=1`):** Replaces multi-dispatch character MLP passes inside subrender tasks with two fused compute dispatches (`trunk` + `wide`), fusing 42k+ character jobs per session with zero dropped deferred passes.
- **GPU Pool & Heap Stall Elimination (`heaps.rs`, `poolfix.rs`, `material_pool.rs`):** Added per-kind `CreateHeap` serialization (`CREATE_GATE`), 32 MiB UMA upload slabs with churn-aware spare retention (cutting >=20 ms `CreateHeap` stalls from hundreds down to single digits), enlarged GPU record/material pools (`XBOX_RECORD_POOL`, `XBOX_MATERIAL_POOL_MIB`), and a dual-ended bitmap material allocator (`0x00f_9f00`, bottom-up 256 B constants / top-down 16 B view tables).
- **Local Shadow Map Isolation & Hardened Async Compute (`local_shadow.rs`, `barriers.rs`, `queues.rs`, `copyback.rs`):** Added sporadic 1024x1024 D16 local shadow scratch isolation with zero hot-path overhead on non-matching lists, fixed compute barrier sync/access masks, added `WriteBufferImmediate` compute capability probing with `CopyBufferRegion` fallback, fenced direct brackets for compute readbacks, and `XBOX_ASYNC_PRELUDE_SPLIT`.
- **Mip Streaming, Audio Ring, Frame Deadlines & Build Profiles:** Added per-frame mip residency budgeting (`XBOX_MIPS_FRAME_BUDGET_US`), batched COM retirement (`retire_together`) and async `xbox-mip-sent` draining, incomplete mip-exchange refusal, 8-slot audio command ring (`XBOX_AUDIO_RING_8`), millisecond buffer deadlines, 60 fps loading-screen cap (`XBOX_LOADING_FPS`), opt-in bounded worker polling (`XBOX_WORKER_POLL_US`, default `0` for APU TDP safety), `[profile.release-znver5]`, and pre-CRT CPU ISA feature guard (`.CRT$XIAA`).
- **Zero Shader Cache Rebuild:** No changes to `crates/xbox-shader/` — existing `VSH2` shader and pipeline caches stay 100% warm.

## [v0.0.3] - 2026-12-26

### Added
- **Memory Guard, Compile Throttling, RAM Trim & Texture Heap Compaction (`xbox-gpu`):** Added `memguard` and `compilemem` learned-footprint throttling (eliminating OOM crashes during cold shader/pipeline compilation), `ramtrim` driver-cache trimming (`XBOX_RAM_TRIM=driver-cache`), and sparse `texheap` compaction (`XBOX_COMPACT_TEXTURES`).
- **Shader Compiler Optimization Passes & Rooted Bindings (`xbox-shader`, `xbox-gpu`):** Added exact guarded-select elimination (`XBOX_GUARDED_SELECTS`), extra exact compiler passes (`XBOX_OPT_MORE`, `XBOX_LOOP_ALIKE`, `XBOX_OPT_WAVE_FOLD`), RayQuery guarded hit reads, widened `flat()` raw loads, `HostShader::rooted` (`XBOX_ROOT_CONSTANTS`, `XBOX_ROOT_LISTS`) with 64-dword root-signature overflow fallback, and the `VSH2` shader cache format (one-time shader/pipeline cache rebuild on first launch).
- **Sharpening, HDR, Input, Audio & Replacement Shaders:** Added AMD CAS and RCAS sharpeners (`XBOX_SHARPENER`, `XBOX_SHARPEN_DIRECT`), HDR10 PQ transfer handling for FSR frame generation, 4096-stripe descriptor table locking, per-frame mip residency gating, a dedicated raw mouse input thread, a high-priority Opus voice decode worker thread, and 38 AMD RayQuery committed-hit guards across updated replacement shaders (`99` usable).

### Changed
- **Runtime, Loader & HLE Hardening (Phases 1–3):** Performance, memory-stability, and correctness improvements across `xbox-loader`, `xbox-hle`, and `xbox-gpu`, plus updated [CREDITS.md](CREDITS.md) attribution.

## [v0.0.2] - 2026-12-26

### Fixed
- **Startup Input Initialization Panic (`xbox-hle` / `gameinput.rs`):** Fixed a slice-length panic in `Device::new` where copying the 4-byte `b"xbox"` device ID prefix into a 7-byte slice (`id[..7]`) crashed `emu-xbox.exe` immediately on startup. Added a unit test covering device ID initialization.
- **Controls Path Test (`xbox-hle` / `gameinput/mouse.rs`):** Updated the case-insensitive candidate-path test fixture to match the `emu-xbox` directory name.

## [v0.0.1 — EMU-XBOX] - 2026-12-26

Initial public release of **EMU-XBOX** (`emu-xbox`).

### Highlights
- **Multi-Vendor DirectX 12 & Direct-UMA Runtime (`emu-xbox.exe`, `crates/xbox-*`):**
  - Supports NVIDIA RTX 20/30/40/50, AMD Radeon RDNA 2/3/3.5/4 & Strix Halo APUs, and Intel Arc (Alchemist / Battlemage / Core Ultra) on Windows 11 x64.
  - Lossless Xbox Series X visuals on `>= 8 GB` discrete and `>= 24 GB` UMA systems; safe `series-s` entry tier for `6 GB` discrete / `16 GB` UMA GPUs.
  - Bundled Agility SDK, 97 HLSL shader overrides (`shader-replace\`), hardware ACE compute queue, Wave32/Intel/AMD shader lowering passes, and SEH PSO creation guard.
- **Upscaling & Frame Generation:**
  - Native DLSS / DLSS-G, AMD FSR `3.1.6` / `4-int8` / `4` & FSR `3.1` FG, and Intel XeSS `2.0.2` & XeSS FG with vendor-aware auto defaults.
- **Memory Safeguards & Unbuffered SSD Streaming:**
  - Shared VRAM/RAM safeguard engine (`tools/safeguards.rs`), live WDDM memory watchdog with hysteresis recovery that skips VRAM downgrades when dedicated VRAM has headroom, and periodic OS RAM logging.
  - 4 KiB-aligned `FILE_FLAG_NO_BUFFERING` SSD reads for archive streaming and immutable warm `dstorage` store records (overridable via `XBOX_DSTORAGE_UNBUFFERED=0|1`) to prevent Windows active System File Cache bloat.
- **Installer, Configurator, HUD & Automated Benchmarking:**
  - Zero-dependency native Windows installer (`EMU-XBOX-Setup.exe`), `GameSetup.exe` with RAM/VRAM/Resolution presets & 4K Output Test mode, `launch.exe`, and `uninstall.exe`.
  - Translucent obsidian-glass `F8`/`F9`/`F10` HUD & menus with live position/opacity/keybind controls.
  - Automated `benchmark.exe` with bundled PresentMon `2.6.0`, isolated golden saves, 5-minute looped routes, and shareable 4K report submission packs.
