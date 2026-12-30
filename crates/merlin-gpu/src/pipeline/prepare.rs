//! Headless, resumable offline shader and pipeline preparation (`--port-prepare`).
//!
//! Runs strictly without creating a window or launching the title:
//! 1. Translates every unique console shader container discovered under `game_dir`
//!    into `cache/shaders/` (`shader_cache`).
//! 2. Pre-warms compute PSOs (1:1), `known-variants.txt` graphics PSOs whose
//!    shaders were found, and (when `created-pipelines.bin` exists) every
//!    recorded graphics/mesh PSO and quad-mask variant into `cache/pipelines/blobs/`.
//! 3. Writes `cache/pipelines/prep-summary.txt` stamped with the active port
//!    version, translator digest, GPU PCI ID, and driver version.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::blobs::{self, PrepSummary};
use super::created;
use super::host::{GraphicsState, HostPipeline};
use super::{Shader, shader_hashed};

/// One discovered shader container ready for offline translation and PSO warmup.
pub struct DiscoveredShader {
    pub stage: &'static str,
    pub bytes: Vec<u8>,
}

/// Runs headless shader translation + PSO warmup, invoking `on_progress` at
/// least every 5 seconds and once at the end. Respects `stop` for clean Ctrl-C
/// interruption and resumability.
pub fn prepare_offline(
    port_version: &str,
    containers: Vec<DiscoveredShader>,
    threads: usize,
    stop: &AtomicBool,
    mut on_progress: impl FnMut(&PrepSummary) + Send,
) -> Result<PrepSummary, String> {
    let pipeline_dir = blobs::dir()
        .cloned()
        .ok_or_else(|| "pipeline cache directory not initialized".to_owned())?;
    let stamp = crate::host::adapter_stamp();
    // Initialize the headless D3D12 device before translating so wave32/AMD/Intel
    // compiler flags match a real run exactly.
    if crate::host::host().is_none() {
        return Err("failed to initialize headless D3D12 device".to_owned());
    }
    let _ = crate::shader_replace::open();

    let shader_build_hex = crate::shader_cache::build_hex();
    let (adapter_pci, driver_version) = stamp
        .as_ref()
        .map(|s| (s.pci_id(), s.driver_version.clone()))
        .unwrap_or_else(|| ("0000:0000".to_owned(), "unknown".to_owned()));

    // Deduplicate containers by full BLAKE3 hash.
    let mut by_short: HashMap<String, Arc<Shader>> = HashMap::new();
    let mut unique: Vec<(&'static str, Vec<u8>, blake3::Hash)> = Vec::new();
    let mut seen_full: HashSet<[u8; 32]> = HashSet::new();
    for ds in containers {
        let h = blake3::hash(&ds.bytes);
        if seen_full.insert(*h.as_bytes()) {
            unique.push((ds.stage, ds.bytes, h));
        }
    }

    let shaders_raw_total = unique.len() as u64;
    let shaders_ready = AtomicU64::new(0);
    let shaders_unsupported = AtomicU64::new(0);
    let next_idx = AtomicUsize::new(0);
    let workers = threads.max(1);
    let compute_shaders: Mutex<Vec<Arc<Shader>>> = Mutex::new(Vec::new());
    let all_shaders: Mutex<Vec<(String, Arc<Shader>)>> = Mutex::new(Vec::new());
    let last_emit = Mutex::new(Instant::now());

    // Unsupported shaders/pipelines are excluded from totals per Issue #181 so they
    // do not prevent `ready` / exit code 0 when all supported entries are warm.
    let make_snapshot = |has_recorded: bool,
                         p_raw_total: u64,
                         p_ready: u64,
                         p_failed: u64,
                         p_unsup: u64| {
        let s_unsup = shaders_unsupported.load(Ordering::Relaxed);
        PrepSummary {
            port_version: port_version.to_owned(),
            shader_build_hex: shader_build_hex.clone(),
            adapter_pci: adapter_pci.clone(),
            driver_version: driver_version.clone(),
            has_recorded_psos: has_recorded,
            shaders_total: shaders_raw_total.saturating_sub(s_unsup),
            shaders_ready: shaders_ready.load(Ordering::Relaxed),
            shaders_unsupported: s_unsup,
            pipelines_total: p_raw_total.saturating_sub(p_unsup),
            pipelines_ready: p_ready,
            pipelines_failed: p_failed,
            pipelines_unsupported: p_unsup,
        }
    };
    let recorded_list = created::list();
    let has_recorded_psos = !recorded_list.is_empty();
    on_progress(&make_snapshot(has_recorded_psos, 0, 0, 0, 0));

    let progress_cb = Mutex::new(&mut on_progress);

    // Stage 1: Translate unique shaders into `cache/shaders/`.
    std::thread::scope(|scope| {
        for _ in 0..workers.min(unique.len().max(1)) {
            scope.spawn(|| {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    let Some((stage, bytes, full)) = unique.get(i) else {
                        break;
                    };
                    let ok = if crate::shader_cache::has_cached(bytes) {
                        true
                    } else {
                        crate::shader_cache::host_shader(bytes).is_ok()
                    };
                    if ok {
                        shaders_ready.fetch_add(1, Ordering::Relaxed);
                        let sh = shader_hashed(stage, bytes, *full, None);
                        if *stage == "compute" {
                            compute_shaders.lock().unwrap_or_else(|e| e.into_inner()).push(sh.clone());
                        }
                        all_shaders
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((sh.hash.clone(), sh));
                    } else {
                        shaders_unsupported.fetch_add(1, Ordering::Relaxed);
                    }
                    let should_emit = {
                        let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                        if last.elapsed() >= Duration::from_secs(5) {
                            *last = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    if should_emit {
                        let snap = make_snapshot(has_recorded_psos, 0, 0, 0, 0);
                        if let Ok(mut cb) = progress_cb.lock() {
                            (*cb)(&snap);
                        }
                    }
                }
            });
        }
    });

    for (short, sh) in all_shaders.into_inner().unwrap_or_else(|e| e.into_inner()) {
        by_short.entry(short).or_insert(sh);
    }

    // Also resolve any shaders stored only in `created-shaders.bin`.
    let created_bytes = created::container_bytes();
    let mut stored = created::ListedShaders::new(&created_bytes);
    let with_quad = created::quads();
    let quad_target_sets: HashSet<String> = recorded_list
        .iter()
        .filter(|l| with_quad.contains(&l.key()))
        .filter_map(|l| Some(l.graphics()?.target_set()))
        .collect();

    // Stage 2: Build deduplicated PSO worklist.
    struct WorkItem {
        shaders: Vec<Arc<Shader>>,
        graphics: Option<Box<GraphicsState>>,
        quad: bool,
    }
    // SAFETY: GraphicsState input-layout pointers refer to its own owned CStrings
    // and are only read during HostPipeline::new (identical to `make::Pending`).
    unsafe impl Send for WorkItem {}
    unsafe impl Sync for WorkItem {}
    let mut work: Vec<WorkItem> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for cs in compute_shaders.into_inner().unwrap_or_else(|e| e.into_inner()) {
        let key = format!("compute:{}", cs.hash);
        if seen_keys.insert(key) {
            work.push(WorkItem {
                shaders: vec![cs],
                graphics: None,
                quad: false,
            });
        }
    }

    let push_listed = |listed: &created::Listed,
                       stored: &mut created::ListedShaders<'_>,
                       work: &mut Vec<WorkItem>,
                       seen_keys: &mut HashSet<String>| {
        let key = listed.key();
        if !seen_keys.insert(key.clone()) {
            return;
        }
        let resolved: Option<Vec<Arc<Shader>>> = listed
            .shaders
            .iter()
            .map(|(stage, hash)| {
                by_short
                    .get(hash)
                    .filter(|s| s.stage == *stage)
                    .cloned()
                    .or_else(|| stored.resolve(stage, hash))
            })
            .collect();
        let Some(shaders) = resolved else {
            return;
        };
        let graphics = listed.graphics();
        let needs_quad = graphics
            .as_ref()
            .is_some_and(|g| quad_target_sets.contains(&g.target_set()));
        if needs_quad {
            work.push(WorkItem {
                shaders: shaders.clone(),
                graphics: listed.graphics(),
                quad: true,
            });
        }
        work.push(WorkItem {
            shaders,
            graphics,
            quad: false,
        });
    };

    for item in &recorded_list {
        push_listed(item, &mut stored, &mut work, &mut seen_keys);
    }
    for item in &created::known_variants() {
        push_listed(item, &mut stored, &mut work, &mut seen_keys);
    }

    let pipelines_total = work.len() as u64;
    let pipelines_ready = AtomicU64::new(0);
    let pipelines_failed = AtomicU64::new(0);
    let pipelines_unsupported = AtomicU64::new(0);
    let next_pso = AtomicUsize::new(0);

    if !stop.load(Ordering::Relaxed) {
        std::thread::scope(|scope| {
            for _ in 0..workers.min(work.len().max(1)) {
                scope.spawn(|| {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let i = next_pso.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = work.get(i) else {
                            break;
                        };
                        let warming = item.graphics.is_some();
                        let (made, passed) = blobs::unless_on_disk(warming, || {
                            HostPipeline::new(&item.shaders, item.graphics.as_deref(), item.quad)
                        });
                        if passed || made.is_some() {
                            pipelines_ready.fetch_add(1, Ordering::Relaxed);
                        } else if item.shaders.iter().any(|s| {
                            matches!(s.translated.get(), Some(None))
                                || (item.quad
                                    && s.stage == "pixel"
                                    && matches!(s.quad.get(), Some(None)))
                        }) {
                            pipelines_unsupported.fetch_add(1, Ordering::Relaxed);
                        } else {
                            pipelines_failed.fetch_add(1, Ordering::Relaxed);
                        }
                        let should_emit = {
                            let mut last = last_emit.lock().unwrap_or_else(|e| e.into_inner());
                            if last.elapsed() >= Duration::from_secs(5) {
                                *last = Instant::now();
                                true
                            } else {
                                false
                            }
                        };
                        if should_emit {
                            let snap = make_snapshot(
                                has_recorded_psos,
                                pipelines_total,
                                pipelines_ready.load(Ordering::Relaxed),
                                pipelines_failed.load(Ordering::Relaxed),
                                pipelines_unsupported.load(Ordering::Relaxed),
                            );
                            if let Ok(mut cb) = progress_cb.lock() {
                                (*cb)(&snap);
                            }
                        }
                    }
                });
            }
        });
    }

    blobs::end();
    let final_summary = make_snapshot(
        has_recorded_psos,
        pipelines_total,
        pipelines_ready.load(Ordering::Relaxed),
        pipelines_failed.load(Ordering::Relaxed),
        pipelines_unsupported.load(Ordering::Relaxed),
    );
    if !stop.load(Ordering::Relaxed) {
        let _ = blobs::write_prep_summary(&pipeline_dir, &final_summary);
    }
    if let Ok(mut cb) = progress_cb.lock() {
        (*cb)(&final_summary);
    }
    Ok(final_summary)
}
