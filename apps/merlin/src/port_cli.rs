//! Standardized `--port-info` and `--port-prepare` CLI commands.
//!
//! Rules:
//! - Strictly single-line UTF-8 JSON on `stdout`; all diagnostics/logs on `stderr`.
//! - Never launches the title, never opens a window, never prints host paths/PII.
//! - `--port-info` answers in < 1 s and exits 0.
//! - `--port-prepare` streams progress JSON at least every 5 s and exits:
//!   - `0` when state is `ready`
//!   - `1` when state is `partial` (interrupted, missing recorded PSOs, or failures)
//!   - `2` on invalid arguments or missing game directory.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use merlin_hle::gpu_pipeline::{
    self, DiscoveredShader, PrepSummary, blobs_has_entries, read_prep_summary,
};
use merlin_shader::{Container, FourCC, HwStage, native_programs};

use crate::port_manifest::{
    JsonVal, PortSnapshot, PrepPayload, port_commit, port_version, prep_progress_line,
    to_json_line,
};
use crate::shader::{MAX_FILE, sources};
use crate::Console;

static PREPARE_STOP: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
    PREPARE_STOP.store(true, Ordering::Relaxed);
    1
}

#[cfg(windows)]
fn install_ctrl_handler() {
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    // SAFETY: valid static callback, never unregistered before exit.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }
}

#[cfg(not(windows))]
fn install_ctrl_handler() {}

fn read_ini_key(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    for raw in text.lines() {
        let line = raw
            .split(';')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("")
            .trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(key) {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn find_options_ini() -> Option<PathBuf> {
    if let Some(p) = merlin_hle::run_info::options_ini() {
        return Some(p.to_path_buf());
    }
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.parent()?.join("options.ini");
    candidate.is_file().then_some(candidate)
}

fn parse_bool_str(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "enabled" | "yes" => Some(true),
        "0" | "off" | "false" | "disabled" | "no" => Some(false),
        _ => None,
    }
}

/// Builds the effective `settings` and `info` maps shared by live `port.json`
/// and `--port-info` (zero paths, zero user names).
pub fn collect_effective_fields(
    console: Console,
    settings_path: Option<&Path>,
    stream_budget_mb: Option<u64>,
    card_budget_mb: Option<u64>,
    build_id: Option<&str>,
    dxgi_budget_mb: Option<u64>,
) -> (BTreeMap<String, JsonVal>, BTreeMap<String, JsonVal>) {
    let options_ini = find_options_ini();
    let get_opt = |env_key: &str, ini_key: &str| -> Option<String> {
        std::env::var(env_key)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| options_ini.as_deref().and_then(|p| read_ini_key(p, ini_key)))
    };
    let get_set = |key: &str| -> Option<String> {
        settings_path.and_then(|p| read_ini_key(p, key))
    };

    let mut settings = BTreeMap::new();
    let console_str = match console {
        Console::SeriesX => "series-x",
        Console::SeriesS => "series-s",
    };
    settings.insert("console".into(), JsonVal::Str(console_str.into()));

    let upscaler = get_set("upscaler").unwrap_or_else(|| "auto".into()).to_ascii_lowercase();
    settings.insert("upscaler".into(), JsonVal::Str(upscaler));
    if let Some(mode) = get_set("upscaler_mode") {
        settings.insert("upscaler_mode".into(), JsonVal::Str(mode.to_ascii_lowercase()));
    }

    let fg_setting = get_set("frame_generation").unwrap_or_else(|| "off".into());
    let fg_on = !matches!(fg_setting.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "");
    settings.insert("frame_generation".into(), JsonVal::Bool(fg_on));
    if fg_on {
        if let Some(fg_kind) = get_set("frame_generator") {
            settings.insert("frame_generator".into(), JsonVal::Str(fg_kind.to_ascii_lowercase()));
        }
        settings.insert("frame_generation_mode".into(), JsonVal::Str(fg_setting.to_ascii_lowercase()));
    }

    if let Some(res) = std::env::var("MERLIN_RESOLUTION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| get_set("resolution"))
    {
        settings.insert("resolution".into(), JsonVal::Str(res.to_ascii_lowercase()));
    }

    let safeguards_on = get_opt("MERLIN_SAFEGUARDS", "safeguards")
        .and_then(|v| parse_bool_str(&v))
        .unwrap_or(false);
    settings.insert("safeguards".into(), JsonVal::Bool(safeguards_on));

    if let Some(tf) = get_opt("MERLIN_TEXTURE_FILTERING", "texture_filtering") {
        settings.insert("texture_filtering".into(), JsonVal::Str(tf.to_ascii_lowercase()));
    }
    if let Some(rt) = get_opt("MERLIN_SUBRENDER_WORKERS", "recording_threads")
        && rt != "default"
    {
        if let Ok(n) = rt.parse::<u64>() {
            settings.insert("recording_threads".into(), JsonVal::Uint(n));
        } else {
            settings.insert("recording_threads".into(), JsonVal::Str(rt.to_ascii_lowercase()));
        }
    }
    if let Some(ace) = get_opt("MERLIN_OPT_ACE_COMPUTE", "ace_compute").and_then(|v| parse_bool_str(&v)) {
        settings.insert("ace_compute".into(), JsonVal::Bool(ace));
    }
    if let Some(fw) = get_opt("MERLIN_OPT_FENCE_WAIT", "fence_wait").and_then(|v| parse_bool_str(&v)) {
        settings.insert("fence_wait".into(), JsonVal::Bool(fw));
    }
    let sr_on = get_opt("MERLIN_SHADER_REPLACE", "shader_replace")
        .and_then(|v| parse_bool_str(&v))
        .unwrap_or(true);
    settings.insert("shader_replace".into(), JsonVal::Bool(sr_on));

    if let Some(uma) = get_opt("MERLIN_UMA_MODE", "uma_mode")
        && uma != "default"
    {
        settings.insert("uma_mode".into(), JsonVal::Str(uma.to_ascii_lowercase()));
    }
    if let Some(hold) = get_opt("MERLIN_PIPELINE_HOLD", "pipeline_hold") {
        settings.insert("pipeline_hold".into(), JsonVal::Str(hold.to_ascii_lowercase()));
    }
    if let Some(wl) = get_opt("MERLIN_HOST_MAX_WAVE", "wave_lanes")
        && wl != "default"
    {
        settings.insert("wave_lanes".into(), JsonVal::Str(wl.to_ascii_lowercase()));
    }
    if let Some(fv) = get_opt("MERLIN_FSR_VERSION", "fsr_version")
        && fv != "default"
    {
        settings.insert("fsr_version".into(), JsonVal::Str(fv.to_ascii_lowercase()));
    }
    if let Some(sb) = stream_budget_mb.filter(|&n| n > 0) {
        settings.insert("stream_budget_mib".into(), JsonVal::Uint(sb));
    }
    if let Some(cb) = card_budget_mb.filter(|&n| n > 0) {
        settings.insert("card_budget_mib".into(), JsonVal::Uint(cb));
    }
    if let Some(km) = get_opt("MERLIN_KEPT_MIPS_MB", "kept_mips_mb")
        && let Ok(n) = km.parse::<u64>()
        && n > 0
    {
        settings.insert("kept_mips_mib".into(), JsonVal::Uint(n));
    }

    let mut info = BTreeMap::new();
    if let Some(id) = build_id.filter(|s| !s.is_empty()) {
        info.insert("build_id".into(), JsonVal::Str(id[..id.len().min(8)].to_owned()));
    }
    if let Some(mb) = dxgi_budget_mb.filter(|&n| n > 0) {
        info.insert("dxgi_budget_mib".into(), JsonVal::Uint(mb));
    }
    (settings, info)
}

fn prep_payload_from_summary(s: &PrepSummary) -> PrepPayload {
    PrepPayload {
        state: s.state(),
        shaders_total: Some(s.shaders_total),
        shaders_ready: Some(s.shaders_ready),
        shaders_unsupported: Some(s.shaders_unsupported),
        pipelines_total: Some(s.pipelines_total),
        pipelines_ready: Some(s.pipelines_ready),
        pipelines_failed: Some(s.pipelines_failed),
        pipelines_unsupported: Some(s.pipelines_unsupported),
    }
}

/// Evaluates current cache preparation state against the live adapter/driver
/// and translator digest without modifying anything or compiling shaders.
pub fn inspect_preparation(
    cfg: &merlin_core::Config,
    version: &str,
    stamp: Option<&merlin_hle::AdapterStamp>,
) -> PrepPayload {
    let shaders_dir = cfg.cache_dir.join("shaders");
    let pipes_dir = cfg.cache_dir.join("pipelines");
    let has_shaders = merlin_hle::shader_cache::cache_has_entries(&shaders_dir);
    let has_blobs = blobs_has_entries(&pipes_dir);
    let has_recorded = pipes_dir.join("created-pipelines.bin").is_file();

    if let Some(summary) = read_prep_summary(&pipes_dir) {
        let shader_hex = merlin_hle::shader_cache::build_hex();
        let matches = stamp.is_some_and(|st| {
            summary.matches_stamp(version, &shader_hex, &st.pci_id(), &st.driver_version)
        });
        if matches {
            return prep_payload_from_summary(&summary);
        }
        if has_shaders || has_blobs || has_recorded {
            return PrepPayload {
                state: "partial",
                ..PrepPayload::default()
            };
        }
    }

    if !has_shaders && !has_blobs {
        PrepPayload {
            state: "empty",
            ..PrepPayload::default()
        }
    } else {
        PrepPayload {
            state: "unknown",
            ..PrepPayload::default()
        }
    }
}

fn resolve_exe_and_settings(
    exe_arg: Option<&Path>,
    cfg: &merlin_core::Config,
) -> (Option<PathBuf>, Option<PathBuf>, Option<String>) {
    let exe = exe_arg
        .map(PathBuf::from)
        .or_else(|| cfg.game_dir.as_ref().map(|d| d.join("game_scarlett_master.exe")))
        .filter(|p| p.is_file());
    let (settings_path, build_id) = match &exe {
        Some(p) => {
            let title_dir = p.parent().unwrap_or(Path::new("."));
            let manifest = std::fs::read_to_string(title_dir.join("MicrosoftGame.config"))
                .unwrap_or_default();
            let title = merlin_hle::runtime::Title::from_manifest(&manifest);
            let sp = cfg.data_dir.join(format!("{:08X}", title.id)).join("settings.ini");
            let bid = std::fs::read(p)
                .ok()
                .map(|bytes| blake3::hash(&bytes).to_hex()[..8].to_owned());
            (sp.is_file().then_some(sp), bid)
        }
        None => (None, None),
    };
    (exe, settings_path, build_id)
}

fn emit_stdout_line(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

pub fn run_port_info(
    exe_arg: Option<&Path>,
    console: Console,
    stream_budget: Option<u64>,
    card_budget: Option<u64>,
) -> i32 {
    let Ok(cfg) = merlin_core::Config::load() else {
        eprintln!("merlin: failed to resolve configuration");
        return 2;
    };
    let (_exe, settings_path, build_id) = resolve_exe_and_settings(exe_arg, &cfg);
    let stamp = merlin_hle::adapter_stamp();
    let version = port_version();
    let prep = inspect_preparation(&cfg, &version, stamp.as_ref());
    let (settings, mut info) = collect_effective_fields(
        console,
        settings_path.as_deref(),
        stream_budget,
        card_budget,
        build_id.as_deref(),
        stamp.as_ref().map(|s| s.dxgi_budget_mb),
    );
    info.insert("warmup.state".into(), JsonVal::Str(prep.state.into()));
    if let Some(t) = prep.pipelines_total {
        info.insert("warmup.pipelines_total".into(), JsonVal::Uint(t));
    }
    if let Some(r) = prep.pipelines_ready {
        info.insert("warmup.pipelines_ready".into(), JsonVal::Uint(r));
    }
    let snap = PortSnapshot {
        version,
        commit: port_commit(),
        settings,
        info,
        preparation: Some(prep),
    };
    emit_stdout_line(&to_json_line(&snap));
    0
}

fn scan_game_shaders(game_dir: &Path, stop: &AtomicBool) -> Vec<DiscoveredShader> {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    let mut out = Vec::new();
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    let mut last_heartbeat = Instant::now();

    for entry in walkdir::WalkDir::new(game_dir)
        .into_iter()
        .filter_map(Result::ok)
    {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if !entry.file_type().is_file() || entry.metadata().map_or(0, |m| m.len()) > MAX_FILE {
            continue;
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(5) {
            last_heartbeat = Instant::now();
            emit_stdout_line(&prep_progress_line(&PrepPayload {
                state: "partial",
                shaders_total: (!out.is_empty()).then_some(out.len() as u64),
                ..PrepPayload::default()
            }));
        }
        let Ok(data) = std::fs::read(entry.path()) else {
            continue;
        };
        for (idx, job) in sources(&data).into_iter().enumerate() {
            if idx % 256 == 0 && stop.load(Ordering::Relaxed) {
                return out;
            }
            let Some(bytes) = job.bytes() else {
                continue;
            };
            let h = blake3::hash(&bytes);
            if !seen.insert(*h.as_bytes()) {
                continue;
            }
            let Ok(container) = Container::parse(&bytes) else {
                continue;
            };
            let Some(dxil) = container.part(FourCC::DXIL) else {
                continue;
            };
            let Ok(programs) = native_programs(dxil.data) else {
                continue;
            };
            if let Some(first) = programs.first() {
                let stage = match first.stage {
                    HwStage::Vs => "vertex",
                    HwStage::Ps => "pixel",
                    HwStage::Cs => "compute",
                    HwStage::Ms => "mesh",
                    _ => continue,
                };
                out.push(DiscoveredShader {
                    stage,
                    bytes: bytes.into_owned(),
                });
            }
            if last_heartbeat.elapsed() >= Duration::from_secs(5) {
                last_heartbeat = Instant::now();
                emit_stdout_line(&prep_progress_line(&PrepPayload {
                    state: "partial",
                    shaders_total: (!out.is_empty()).then_some(out.len() as u64),
                    ..PrepPayload::default()
                }));
            }
        }
    }
    out
}

pub fn run_port_prepare(exe_arg: Option<&Path>) -> i32 {
    let Ok(cfg) = merlin_core::Config::load() else {
        eprintln!("merlin: failed to resolve configuration");
        return 2;
    };
    let game_dir = exe_arg
        .and_then(|p| if p.is_file() { p.parent() } else { Some(p) })
        .map(PathBuf::from)
        .or_else(|| cfg.game_dir.clone());
    let Some(game_dir) = game_dir.filter(|p| p.is_dir()) else {
        eprintln!("merlin: game directory not found for --port-prepare");
        return 2;
    };
    let Ok(shaders_dir) = cfg.cache_subdir("shaders") else {
        eprintln!("merlin: failed to open shader cache directory");
        return 2;
    };
    merlin_hle::modules::d3d12x::use_shader_cache(shaders_dir);
    let _ = merlin_hle::modules::d3d12x::shader_replace::open();

    install_ctrl_handler();
    PREPARE_STOP.store(false, Ordering::Relaxed);

    // Emit an immediate startup progress line so harnesses never wait > 5 s during archive scanning.
    emit_stdout_line(&prep_progress_line(&PrepPayload {
        state: "partial",
        ..PrepPayload::default()
    }));

    let threads = std::env::var("MERLIN_PRELOAD_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let containers = scan_game_shaders(&game_dir, &PREPARE_STOP);
    if PREPARE_STOP.load(Ordering::Relaxed) {
        emit_stdout_line(&prep_progress_line(&PrepPayload {
            state: "partial",
            ..PrepPayload::default()
        }));
        return 1;
    }
    let version = port_version();

    match gpu_pipeline::prepare_offline(&version, containers, threads, &PREPARE_STOP, |summary| {
        let payload = prep_payload_from_summary(summary);
        emit_stdout_line(&prep_progress_line(&payload));
    }) {
        Ok(summary) => {
            if summary.state() == "ready" && !PREPARE_STOP.load(Ordering::Relaxed) {
                0
            } else {
                1
            }
        }
        Err(e) => {
            eprintln!("merlin: --port-prepare failed: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prep_payload_maps_ready_and_partial() {
        let mut s = PrepSummary {
            port_version: "0.0.3".into(),
            shader_build_hex: "00".repeat(32),
            adapter_pci: "1002:1586".into(),
            driver_version: "32.0.32029.2010".into(),
            has_recorded_psos: true,
            shaders_total: 10,
            shaders_ready: 10,
            shaders_unsupported: 1,
            pipelines_total: 20,
            pipelines_ready: 20,
            pipelines_failed: 0,
            pipelines_unsupported: 2,
        };
        assert_eq!(prep_payload_from_summary(&s).state, "ready");
        s.has_recorded_psos = false;
        assert_eq!(prep_payload_from_summary(&s).state, "partial");
        s.has_recorded_psos = true;
        s.pipelines_failed = 1;
        assert_eq!(prep_payload_from_summary(&s).state, "partial");
    }
}
