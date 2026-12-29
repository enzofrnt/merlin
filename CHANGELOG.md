# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [v0.0.1 — MERLIN] - 2026-12-29

Initial public release of **MERLIN** (`merlin`), a multi-vendor DirectX 12 & Direct-UMA compatibility runtime for Windows 11 x64.

### Highlights
- **Multi-Vendor DirectX 12 & Direct-UMA Runtime (`merlin.exe`, `crates/merlin-*`):**
  - Supports NVIDIA RTX 20/30/40/50, AMD Radeon RDNA 2/3/3.5/4 & Strix Halo APUs, and Intel Arc (Alchemist / Battlemage / Core Ultra) on Windows 11 x64.
  - Lossless Xbox Series X visuals on `>= 8 GB` discrete and `>= 24 GB` UMA systems; safe `series-s` entry tier for `6 GB` discrete / `16 GB` UMA GPUs.
  - Bundled Agility SDK, optimized HLSL shader overrides (`shader-replace\`), hardware ACE compute queue, Wave32/Intel/AMD shader lowering passes, `t252` descriptor table LCA hoisting (`MERLIN_OPT_HOIST_T252`), SEH PSO creation guard, and pre-CRT CPU ISA feature guard.
- **Upscaling, Frame Generation & HUD Readouts:**
  - Supports **DittoSR 0.7.1** (isolated FidelityFX provider in `runner\bin\dittosr\`), **AMD FSR 3.1.6 / 4-int8 / 4**, **Intel XeSS 2.0.2**, and **NVIDIA DLSS**, all live-switchable via `F10` and selectable in `GameSetup.exe`.
  - Supports **Intel XeSS FG** (3-slot input ring with resume hysteresis), **AMD FSR 3.1 FG**, and **NVIDIA DLSS-G**, with accurate generated framerate readouts in both Full (`23 (46) fps`) and Mini (`FG 46`) performance HUDs and concise `DittoSR 0.7.1` HUD/status labels.
  - Fixed `GameSetup.exe` `Auto` / `XeSS FG` / `FSR FG` switching and persistence.
- **Native RenoDX HDR Tone Mapping & Live F10 Grading:**
  - Runtime RenoDX DXIL join (`b13/space50` root CBV, finite bloom clamp, PQ output dither), 8 tone mappers (`RenoDX`, `PsychoV-22`, `RenoDRT`, `ACES`, `DICE`, `Reinhard`, `Vanilla`, `Off`), HDR10 static metadata refresh, 23 live `F10` HDR/grading controls, and launcher/`options.ini` HDR options.
- **Performance, GPU Pool Hardening & Visual Parity:**
  - Fused character compute network (`MERLIN_CHARGRAPH_FUSE=1`), per-kind `CreateHeap` serialization, 32 MiB UMA upload slabs, dual-ended bitmap material pool, local shadow map isolation, hardened async compute barriers/readbacks, per-frame mip residency budgeting, 8-slot audio command ring, and `settings-ps5-pro.ini` preset.
  - Bounded stride-64 RT paint SRVs, live DOF toggle, `16x-sharp` negative mip LOD bias, live sun shadow sharpness (`100%–2000%`), hair tile shadows, extended tree LOD, water disturber order fix, auto-exposure & weather fixes, and `worker_poll_us` passthrough in `benchmark.exe`.
- **Memory Safeguards, Unbuffered SSD Streaming & Installer Suite:**
  - Shared VRAM/RAM safeguard engine (`tools/safeguards.rs`), live WDDM memory watchdog with hysteresis recovery, `memguard` / `compilemem` throttling, sparse `texheap` compaction, and 4 KiB-aligned `FILE_FLAG_NO_BUFFERING` SSD streaming reads.
  - Zero-dependency native Windows installer (`MERLIN-v0.0.1-Setup.exe`), `GameSetup.exe`, `launch.exe`, `uninstall.exe`, translucent obsidian-glass `F8`/`F9`/`F10` HUD, and automated `benchmark.exe` with bundled PresentMon `2.6.0`.
