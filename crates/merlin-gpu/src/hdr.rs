//! HDR10 presentation (`MERLIN_HDR=1`): queries the host display's HDR luminance
//! via `IDXGIOutput6::GetDesc1` for `XDisplayTryEnableHdrMode`, configures the
//! swap chain color space (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`) and
//! HDR10 static metadata, and arms the runtime RenoDX tone-mapping / vignette
//! shader hooks (`merlin_shader::emit::hdr_join`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_HDR_METADATA_HDR10, DXGI_HDR_METADATA_TYPE_HDR10, DXGI_OUTPUT_DESC1,
    IDXGIFactory1, IDXGIOutput6, IDXGISwapChain3, IDXGISwapChain4,
};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct Settings {
    output: bool,
    tonemap: bool,
    join: bool,
    vignette_off: bool,
    vignette_hook: bool,
}

fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(|| {
        let get = |name| std::env::var(name).ok();
        let settings = settings_from(
            get("MERLIN_HDR").as_deref(),
            get("MERLIN_HDR_TONEMAP").as_deref(),
            get("MERLIN_HDR_JOIN").as_deref(),
            get("MERLIN_VIGNETTE").as_deref(),
            get("MERLIN_NO_VIGNETTE").as_deref(),
            get("MERLIN_HDR_VIGNETTE").as_deref(),
        );
        let vignette_hook = vignette_hook(settings.vignette_off, get("MERLIN_VIGNETTE_RUNTIME").as_deref());
        merlin_shader::emit::hdr_join::set(settings.join, vignette_hook);
        Settings { vignette_hook, ..settings }
    })
}

/// Ensures `merlin_shader::emit::hdr_join` settings are latched before shader cache lookup.
pub(crate) fn init_composite_hooks() {
    let _ = settings();
}

fn vignette_hook(vignette_off: bool, runtime: Option<&str>) -> bool {
    vignette_off || runtime.is_none() || runtime.and_then(parse_bool_flag) == Some(true)
}

fn vignette_switchable(settings: &Settings) -> bool {
    settings.join || settings.vignette_hook
}

fn parse_bool_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn asked_on(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
}

fn settings_from(
    hdr: Option<&str>,
    tonemap: Option<&str>,
    join: Option<&str>,
    vignette: Option<&str>,
    no_vignette: Option<&str>,
    hdr_vignette: Option<&str>,
) -> Settings {
    let output = hdr.is_some_and(asked_on);
    let tonemap = output && !tonemap.is_some_and(|v| v.trim().eq_ignore_ascii_case("off"));
    let join = tonemap && !join.is_some_and(|v| v.trim() == "0");
    let vignette_off = match vignette.and_then(parse_bool_flag) {
        Some(false) => true,
        Some(true) => false,
        None => no_vignette.and_then(parse_bool_flag) == Some(true)
            || hdr_vignette.and_then(|v| v.trim().parse::<f32>().ok()) == Some(0.0),
    };
    Settings { output, tonemap, join, vignette_off, vignette_hook: vignette_off }
}

/// Whether HDR10 output was opted in via `MERLIN_HDR=1`.
pub fn hdr_enabled() -> bool {
    settings().output
}

pub(crate) fn tonemap_enabled() -> bool {
    settings().tonemap
}

pub(crate) fn vignette_off() -> bool {
    settings().vignette_off
}

pub(crate) fn vignette_switchable_at_runtime() -> bool {
    vignette_switchable(settings())
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

static PAPER_WHITE_SET: AtomicU32 = AtomicU32::new(0);

/// SDR UI paper white brightness in nits on an HDR10 output (`MERLIN_HDR_PAPER_WHITE`, 40..=1000, default 150).
pub fn paper_white() -> f32 {
    let set = PAPER_WHITE_SET.load(Ordering::Relaxed);
    if set != 0 {
        return f32::from_bits(set);
    }
    static NITS: OnceLock<f32> = OnceLock::new();
    *NITS.get_or_init(|| {
        std::env::var("MERLIN_HDR_PAPER_WHITE")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .unwrap_or(150.0)
            .clamp(40.0, 1000.0)
    })
}

/// Live UI paper white in nits (40..=1000), applied on the next frame.
pub fn set_paper_white(nits: f32) {
    if nits.is_finite() {
        PAPER_WHITE_SET.store(nits.clamp(40.0, 1000.0).to_bits(), Ordering::Relaxed);
    }
}

/// Restores UI paper white back to its startup default (`MERLIN_HDR_PAPER_WHITE`, else 150).
pub fn clear_paper_white() {
    PAPER_WHITE_SET.store(0, Ordering::Relaxed);
}

const PEAK_NITS_AUTO: u32 = u32::MAX;
static PEAK_NITS_SET: AtomicU32 = AtomicU32::new(0);
static METADATA_GENERATION: AtomicU64 = AtomicU64::new(0);
static METADATA_APPLIED: AtomicU64 = AtomicU64::new(0);

/// Updates the HDR display peak luminance override reported by [`display_info`].
/// `Some(n)` with `n > 0` sets an explicit peak in `100..=10000` nits; `Some(0.0)`
/// switches to auto (EDID / `MERLIN_HDR_MAX_NITS`); `None` reverts to startup env.
pub fn set_peak_nits(nits: Option<f32>) {
    store_peak(&PEAK_NITS_SET, &METADATA_GENERATION, peak_raw(nits));
}

fn peak_raw(nits: Option<f32>) -> u32 {
    match nits {
        Some(n) if n.is_finite() && n > 0.0 => n.clamp(100.0, 10_000.0).to_bits(),
        Some(n) if n == 0.0 => PEAK_NITS_AUTO,
        _ => 0,
    }
}

fn store_peak(peak: &AtomicU32, generation: &AtomicU64, raw: u32) {
    if peak.swap(raw, Ordering::Relaxed) != raw {
        generation.fetch_add(1, Ordering::Relaxed);
    }
}

fn pending_metadata(generation: &AtomicU64, applied: &AtomicU64) -> Option<u64> {
    let now = generation.load(Ordering::Relaxed);
    (applied.load(Ordering::Relaxed) != now).then_some(now)
}

fn parse_peak_env(value: Option<&str>) -> Option<f32> {
    value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n.clamp(100.0, 10_000.0))
}

fn resolve_peak_override(
    runtime_raw: u32,
    peak_nits_env: Option<f32>,
    max_nits_env: Option<f32>,
) -> Option<f32> {
    if runtime_raw == PEAK_NITS_AUTO {
        return max_nits_env;
    }
    if runtime_raw != 0 {
        return Some(f32::from_bits(runtime_raw));
    }
    peak_nits_env.or(max_nits_env)
}

fn apply_peak_override(raw: [f32; 3], override_max: Option<f32>) -> [f32; 3] {
    let [min, mut max, mut max_full] = raw;
    if let Some(m) = override_max {
        max = m;
        max_full = max_full.min(m);
    }
    [min, max, max_full]
}

fn with_peak_override(raw: [f32; 3]) -> [f32; 3] {
    static ENV_PEAKS: OnceLock<(Option<f32>, Option<f32>)> = OnceLock::new();
    let &(peak_env, max_env) = ENV_PEAKS.get_or_init(|| {
        (
            parse_peak_env(std::env::var("MERLIN_HDR_PEAK_NITS").ok().as_deref()),
            parse_peak_env(std::env::var("MERLIN_HDR_MAX_NITS").ok().as_deref()),
        )
    });
    let override_max = resolve_peak_override(PEAK_NITS_SET.load(Ordering::Relaxed), peak_env, max_env);
    apply_peak_override(raw, override_max)
}

fn output_name(desc: &DXGI_OUTPUT_DESC1) -> String {
    let end = desc
        .DeviceName
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(desc.DeviceName.len());
    String::from_utf16_lossy(&desc.DeviceName[..end])
}

/// Host output HDR should follow. Adapter 0 is the integrated GPU on a
/// hybrid desktop, so prefer any HDR-active output, then highest MaxLuminance.
fn output_desc() -> Option<DXGI_OUTPUT_DESC1> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        let mut best: Option<DXGI_OUTPUT_DESC1> = None;
        let mut adapter_index = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            let mut output_index = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                if let Ok(desc) = output.cast::<IDXGIOutput6>().and_then(|o| o.GetDesc1()) {
                    let hdr = desc.ColorSpace == pq;
                    let replace = match &best {
                        None => true,
                        Some(cur) => {
                            let cur_hdr = cur.ColorSpace == pq;
                            (hdr && !cur_hdr)
                                || (hdr == cur_hdr && desc.MaxLuminance > cur.MaxLuminance)
                        }
                    };
                    if replace {
                        best = Some(desc);
                    }
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
        best
    }
}

fn raw_display() -> Option<[f32; 3]> {
    static RAW: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *RAW.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        let Some(d) = output_desc() else {
            tracing::warn!("HDR: could not query DXGI output; falling back to SDR");
            return None;
        };
        tracing::info!(
            device = %output_name(&d),
            color_space = d.ColorSpace.0,
            min_nits = d.MinLuminance,
            max_nits = d.MaxLuminance,
            max_full_nits = d.MaxFullFrameLuminance,
            "HDR display output queried via DXGI"
        );
        if d.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            tracing::warn!(
                color_space = d.ColorSpace.0,
                "HDR: Windows display is not in HDR mode; falling back to SDR"
            );
            return None;
        }
        let min = if d.MinLuminance > 0.0 && d.MinLuminance.is_finite() {
            d.MinLuminance
        } else {
            0.001
        };
        let max = if d.MaxLuminance > 100.0 && d.MaxLuminance.is_finite() {
            d.MaxLuminance
        } else {
            1000.0
        };
        let max_full = if d.MaxFullFrameLuminance > 100.0 && d.MaxFullFrameLuminance.is_finite() {
            d.MaxFullFrameLuminance
        } else {
            max
        };
        Some([min, max, max_full])
    })
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `MERLIN_HDR=1` and the Windows display is in HDR mode (with peak override applied).
pub fn display_info() -> Option<[f32; 3]> {
    raw_display().map(with_peak_override)
}

/// HDR10 static metadata for the swap chain: BT.2020 primaries, D65, and the
/// active peak luminance so the display does not double-tonemap.
fn metadata([min, max, max_full]: [f32; 3]) -> DXGI_HDR_METADATA_HDR10 {
    let xy = |x: f64, y: f64| [(x * 50000.0).round() as u16, (y * 50000.0).round() as u16];
    let nits = |n: f32| n.clamp(0.0, 10000.0).round() as u16;
    DXGI_HDR_METADATA_HDR10 {
        RedPrimary: xy(0.708, 0.292),
        GreenPrimary: xy(0.170, 0.797),
        BluePrimary: xy(0.131, 0.046),
        WhitePoint: xy(0.3127, 0.3290),
        MaxMasteringLuminance: max.clamp(0.0, 10000.0).round() as u32,
        MinMasteringLuminance: (min.clamp(0.0, 1.0) * 10000.0).round() as u32,
        MaxContentLightLevel: nits(max),
        MaxFrameAverageLightLevel: nits(max_full),
    }
}

fn set_metadata(swap_chain: &IDXGISwapChain3) -> bool {
    let (Some(info), Ok(sc4)) = (display_info(), swap_chain.cast::<IDXGISwapChain4>()) else {
        return false;
    };
    let m = metadata(info);
    // SAFETY: live swap chain; plain integer metadata bytes.
    let set = unsafe {
        let bytes = std::slice::from_raw_parts(
            std::ptr::from_ref(&m).cast::<u8>(),
            std::mem::size_of_val(&m),
        );
        sc4.SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, Some(bytes))
    };
    if let Err(e) = &set {
        tracing::debug!(error = %e, "swap chain: HDR10 metadata not set");
    }
    set.is_ok()
}

/// Re-sends HDR10 static metadata if the peak nits override changed live via F10.
pub(crate) fn refresh_metadata_if_needed(swap_chain: &IDXGISwapChain3) {
    let Some(generation) = pending_metadata(&METADATA_GENERATION, &METADATA_APPLIED) else {
        return;
    };
    if hdr_active() && set_metadata(swap_chain) {
        tracing::info!(
            peak_nits = display_info().map(|[_, max, _]| max),
            "swap chain: HDR10 metadata updated for changed peak luminance"
        );
    }
    METADATA_APPLIED.store(generation, Ordering::Relaxed);
}

/// Configures the swap chain color space and metadata for HDR10 when `MERLIN_HDR=1` is active
/// and the back buffer is 10-bit (`DXGI_FORMAT_R10G10B10A2_UNORM`).
pub(crate) fn apply_swap_chain(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT) {
    let want_hdr = display_info().is_some() && format == DXGI_FORMAT_R10G10B10A2_UNORM;
    let cs = if want_hdr {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    let ok = unsafe { swap_chain.SetColorSpace1(cs) }.is_ok();
    HDR_ACTIVE.store(want_hdr && ok, Ordering::Relaxed);
    if want_hdr {
        if ok {
            let generation = METADATA_GENERATION.load(Ordering::Relaxed);
            set_metadata(swap_chain);
            METADATA_APPLIED.store(generation, Ordering::Relaxed);
            tracing::info!(
                paper_white = paper_white(),
                "swap chain: HDR10 (DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) active"
            );
        } else {
            tracing::warn!("swap chain: SetColorSpace1(HDR10) failed; presenting SDR");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_is_bt2020_d65_at_the_display_peak() {
        let m = metadata([0.005, 1000.0, 600.0]);
        assert_eq!(m.RedPrimary, [35400, 14600]);
        assert_eq!(m.WhitePoint, [15635, 16450]);
        assert_eq!((m.MaxMasteringLuminance, m.MinMasteringLuminance), (1000, 50));
        assert_eq!((m.MaxContentLightLevel, m.MaxFrameAverageLightLevel), (1000, 600));
    }

    #[test]
    fn output_tonemap_join_and_vignette_follow_the_launch_settings() {
        let sdr = settings_from(None, None, Some("1"), Some("0"), None, None);
        assert!(!sdr.output && !sdr.tonemap && !sdr.join && sdr.vignette_off);
        let hdr = settings_from(Some(" 1 "), None, None, None, None, None);
        assert!(hdr.output && hdr.tonemap && hdr.join && !hdr.vignette_off);
        let legacy = settings_from(Some("1"), Some("aces"), Some("0"), None, None, Some("0.0"));
        assert!(legacy.output && legacy.tonemap && !legacy.join && legacy.vignette_off);
        let native = settings_from(Some("1"), Some(" OFF "), Some("1"), None, Some("1"), None);
        assert!(native.output && !native.tonemap && !native.join && native.vignette_off);
        let explicit = settings_from(None, None, None, Some("1"), Some("1"), Some("0"));
        assert!(!explicit.vignette_off);
    }

    #[test]
    fn peak_override_prefers_runtime_then_peak_nits_then_max_nits_over_edid() {
        let edid_600 = [0.001, 600.0, 400.0];
        assert_eq!(apply_peak_override(edid_600, resolve_peak_override(0, None, None)), edid_600);
        let max_only = resolve_peak_override(0, None, parse_peak_env(Some("1000")));
        assert_eq!(apply_peak_override(edid_600, max_only), [0.001, 1000.0, 400.0]);
        let peak_wins = resolve_peak_override(0, parse_peak_env(Some("1300")), parse_peak_env(Some("1000")));
        assert_eq!(apply_peak_override(edid_600, peak_wins), [0.001, 1300.0, 400.0]);
        let rt_wins = resolve_peak_override(1400.0f32.to_bits(), parse_peak_env(Some("1300")), parse_peak_env(Some("1000")));
        assert_eq!(apply_peak_override(edid_600, rt_wins), [0.001, 1400.0, 400.0]);
        assert_eq!(resolve_peak_override(PEAK_NITS_AUTO, parse_peak_env(Some("1300")), Some(1000.0)), Some(1000.0));
    }

    #[test]
    fn metadata_generation_advances_only_on_change() {
        let (peak, generation, applied) = (AtomicU32::new(0), AtomicU64::new(0), AtomicU64::new(0));
        assert_eq!(pending_metadata(&generation, &applied), None);
        store_peak(&peak, &generation, peak_raw(Some(600.0)));
        assert_eq!(pending_metadata(&generation, &applied), Some(1));
        applied.store(1, Ordering::Relaxed);
        store_peak(&peak, &generation, peak_raw(Some(600.0)));
        assert_eq!(pending_metadata(&generation, &applied), None);
        store_peak(&peak, &generation, peak_raw(Some(0.0)));
        assert_eq!(pending_metadata(&generation, &applied), Some(2));
    }
}
