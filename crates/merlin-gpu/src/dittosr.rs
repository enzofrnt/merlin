//! DittoSR upscaling in place of the title's FidelityFX upscaler: the fourth
//! answer of [`crate::dlss`], isolated on its own FidelityFX API handle so
//! AMD FSR ([`crate::fsr`]) and DittoSR coexist and switch live via F10.
//!
//! Loaded dynamically from `amd_fidelityfx_dx12.dll` (or
//! `amd_fidelityfx_loader_dx12.dll`) in `MERLIN_DITTOSR_PATH` (or
//! `<exe_dir>\dittosr` / `<exe_dir>\..\dittosr` when unset).

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::Interface;

use crate::ffx::{self, Header};
use crate::object::This;

/// `ffxCreateContextDescUpscale`.
#[repr(C)]
#[derive(Clone, Copy)]
struct CreateUpscale {
    header: Header,
    flags: u32,
    max_render: [u32; 2],
    max_upscale: [u32; 2],
    message: Option<Message>,
}

/// `ffxCreateContextDescUpscaleVersion`.
#[repr(C)]
struct UpscaleVersion {
    header: Header,
    version: u32,
}

type Message = unsafe extern "C" fn(kind: u32, text: *const u16);

/// `ffxDispatchDescUpscale` (booleans as bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct DispatchUpscale {
    header: Header,
    command_list: *mut c_void,
    resources: [ffx::Resource; 7],
    jitter: [f32; 2],
    vectors_scale: [f32; 2],
    render: [u32; 2],
    upscale: [u32; 2],
    sharpen: u8,
    sharpness: f32,
    frame_ms: f32,
    pre_exposure: f32,
    reset: u8,
    planes: [f32; 2],
    fov: f32,
    meters: f32,
    flags: u32,
}

const OUTPUT: usize = 6;
const REQUIRED: [usize; 3] = [0, 1, 2];

const DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const MV_JITTERED: u32 = 1 << 2;
const DEPTH_INVERTED: u32 = 1 << 3;

const DITTOSR_ZONE: &str = "layer: DittoSR upscale to the output size";

static API: OnceLock<ffx::Api> = OnceLock::new();
static PREPARED: OnceLock<Result<String, String>> = OnceLock::new();
static RUNNING: Mutex<Option<String>> = Mutex::new(None);

static CREATED: AtomicU64 = AtomicU64::new(0);
static DESTROYED: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);

fn find_dll_in(dir: &Path) -> Option<String> {
    for name in ["amd_fidelityfx_dx12.dll", "amd_fidelityfx_loader_dx12.dll"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn default_dittosr_folder() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let at = exe.parent()?;
    [Some(at), at.parent(), at.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
        .map(|d| d.join("dittosr"))
        .find(|d| find_dll_in(d).is_some())
        .map(|d| d.to_string_lossy().into_owned())
}

fn load() -> Result<String, String> {
    crate::host::host().ok_or("no host D3D12 device")?;
    let folder = std::env::var("MERLIN_DITTOSR_PATH")
        .ok()
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty())
        .or_else(default_dittosr_folder)
        .ok_or("MERLIN_DITTOSR_PATH unset and no dittosr\\amd_fidelityfx_dx12.dll found beside the executable")?;
    let path = find_dll_in(Path::new(&folder))
        .ok_or_else(|| format!("no amd_fidelityfx_dx12.dll or amd_fidelityfx_loader_dx12.dll in {folder}"))?;
    let api = ffx::load_api(&path)?;
    let _ = API.set(api);
    let upscalers: Vec<String> = API
        .get()
        .map(|a| ffx::versions_on(a, ffx::CREATE_UPSCALE).into_iter().map(|(_, name)| name).collect())
        .unwrap_or_default();
    let label = if upscalers.is_empty() {
        "none reported".to_owned()
    } else {
        upscalers.join(", ")
    };
    Ok(format!("DittoSR provider {path}; upscaler versions {label}"))
}

/// Loads DittoSR's isolated FidelityFX provider once.
pub fn prepare() -> Result<String, String> {
    PREPARED.get_or_init(load).clone()
}

/// Whether DittoSR can answer in this run.
pub fn ready() -> bool {
    PREPARED.get().is_some_and(Result::is_ok)
}

/// Strips verbose API parentheticals and any leading `"DittoSR"` brand prefix
/// so HUD rows and status lines stay concise (e.g. `"DittoSR (FSR 3.1.5 API) 0.7.1"` -> `"0.7.1"`).
pub(crate) fn clean_version(raw: &str) -> String {
    let mut no_parens = String::with_capacity(raw.len());
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => no_parens.push(ch),
            _ => {}
        }
    }
    let collapsed = no_parens.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = if collapsed.len() >= 7 && collapsed[..7].eq_ignore_ascii_case("dittosr") {
        collapsed[7..].trim_start_matches([' ', '-', '_'])
    } else {
        collapsed.as_str()
    };
    let out = stripped.trim();
    if out.is_empty() {
        raw.trim().to_owned()
    } else {
        out.to_owned()
    }
}

/// The DittoSR version string that answers, if ready.
pub fn version() -> Option<String> {
    let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner()).clone();
    running
        .or_else(|| {
            if !ready() {
                return None;
            }
            API.get()
                .and_then(|api| ffx::versions_on(api, ffx::CREATE_UPSCALE).into_iter().next().map(|v| v.1))
                .or_else(|| Some("0.7.1".to_owned()))
        })
        .map(|v| clean_version(&v))
}

struct Runtime {
    context: Mutex<ffx::Context>,
}

// SAFETY: handle used strictly under `context` lock and destroyed on drop.
unsafe impl Send for Runtime {}
// SAFETY: as above.
unsafe impl Sync for Runtime {}

impl Drop for Runtime {
    fn drop(&mut self) {
        let Some(api) = API.get() else { return };
        let context = self.context.get_mut().unwrap_or_else(|e| e.into_inner());
        // SAFETY: live context created via `api.create`.
        let result = unsafe { (api.destroy)(context, std::ptr::null()) };
        if result != ffx::OK {
            tracing::warn!(result, "DittoSR: a context could not be destroyed");
        }
        DESTROYED.fetch_add(1, Relaxed);
    }
}

pub(crate) struct Context {
    runtime: Option<Arc<Runtime>>,
}

unsafe extern "C" fn message(kind: u32, text: *const u16) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if text.is_null() || SAID.fetch_add(1, Relaxed) >= 50 {
        return;
    }
    let mut len = 0;
    // SAFETY: terminated UTF-16 string valid for the callback.
    while unsafe { text.add(len).read() } != 0 {
        len += 1;
    }
    // SAFETY: `len` code units verified above.
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    let kind = if kind == 0 { "error" } else { "warning" };
    tracing::warn!(kind, "DittoSR: {}", text.trim_end());
}

fn title_version(desc: *const u8) -> Option<u32> {
    // SAFETY: description chain starts with Header.
    let mut next = unsafe { desc.cast::<Header>().read_unaligned() }.next;
    for _ in 0..8 {
        if next.is_null() {
            return None;
        }
        // SAFETY: chain node header.
        let header = unsafe { next.read_unaligned() };
        if header.kind == ffx::CREATE_UPSCALE_VERSION {
            // SAFETY: UpscaleVersion matches the header kind.
            return Some(unsafe { next.cast::<UpscaleVersion>().read_unaligned() }.version);
        }
        next = header.next;
    }
    None
}

pub(crate) fn create(desc: *const u8) -> (Context, u32) {
    let _zone = merlin_tracy::zone!("upscaler: DittoSR context");
    // SAFETY: CreateUpscale description from the title.
    let title = unsafe { desc.cast::<CreateUpscale>().read_unaligned() };
    let refused = |why: &str, result: u32| {
        REFUSED.fetch_add(1, Relaxed);
        tracing::error!(
            result,
            "DittoSR: the title's upscaler context was not made: {why}; its dispatches record nothing"
        );
        (Context { runtime: None }, if result == ffx::OK { ffx::ERROR } else { result })
    };
    let Some(api) = API.get() else { return refused("no DittoSR provider", ffx::ERROR) };
    let Some(mut backend) = ffx::backend() else { return refused("no host device", ffx::ERROR) };
    let version = title_version(desc);
    let mut version_desc = UpscaleVersion {
        header: Header::new(ffx::CREATE_UPSCALE_VERSION),
        version: version.unwrap_or(0),
    };
    if version.is_some() {
        backend.header.next = &mut version_desc.header;
    }
    let mut create = CreateUpscale {
        header: Header { kind: ffx::CREATE_UPSCALE, next: &mut backend.header },
        flags: title.flags,
        max_render: title.max_render,
        max_upscale: title.max_upscale,
        message: Some(message as Message),
    };
    let mut context: ffx::Context = std::ptr::null_mut();
    if let Some(host) = crate::host::host() {
        host.log_video_memory("right before the DittoSR context is made");
    }
    // SAFETY: live description chain for the duration of the call.
    let result = unsafe { (api.create)(&mut context, &mut create.header, std::ptr::null()) };
    if let Some(host) = crate::host::host() {
        host.log_video_memory("right after the DittoSR context is made");
    }
    if result != ffx::OK || context.is_null() {
        return refused("the provider refused it", result);
    }
    CREATED.fetch_add(1, Relaxed);
    let running = ffx::provider_on(api, &mut context);
    tracing::info!(
        flags = format_args!("{:#x}", title.flags),
        max_render = format_args!("{}x{}", title.max_render[0], title.max_render[1]),
        max_upscale = format_args!("{}x{}", title.max_upscale[0], title.max_upscale[1]),
        runs = running.as_deref().unwrap_or("?"),
        "DittoSR: the title's upscaler context made"
    );
    *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) = running;
    (Context { runtime: Some(Arc::new(Runtime { context: Mutex::new(context) })) }, ffx::OK)
}

pub(crate) fn query(ctx: &Context, desc: *mut u8) -> Option<u32> {
    let runtime = ctx.runtime.as_ref()?;
    let api = API.get()?;
    // SAFETY: title description header.
    let kind = unsafe { desc.cast::<Header>().read_unaligned() }.kind;
    let size = match kind {
        ffx::QUERY_UPSCALE_JITTER_PHASE_COUNT => 0x20,
        ffx::QUERY_UPSCALE_JITTER_OFFSET => 0x28,
        ffx::QUERY_UPSCALE_GPU_MEMORY => 0x18,
        _ => return None,
    };
    let mut copy = [0u64; 5];
    // SAFETY: copy `size` bytes (<= 40) from title description.
    unsafe { std::ptr::copy_nonoverlapping(desc.cast_const(), copy.as_mut_ptr().cast::<u8>(), size) };
    copy[1] = 0;
    let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: live context and description of the declared kind.
    Some(unsafe { (api.query)(&mut *context, copy.as_mut_ptr().cast()) })
}

fn legacy_state(state: u32) -> u32 {
    const MAP: [(u32, u32); 9] = [
        (ffx::STATE_UNORDERED_ACCESS, 0x8),
        (ffx::STATE_COMPUTE_READ, 0x40),
        (1 << 3, 0x80),
        (1 << 4, 0x800),
        (1 << 5, 0x400),
        (1 << 6, 0x200),
        (1 << 8, 0x4),
        (1 << 9, 0x10),
        (1 << 0, 0),
    ];
    MAP.iter().filter(|(bit, _)| state & bit != 0).fold(0, |s, (_, legacy)| s | legacy)
}

fn once_failed(what: &str, result: u32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            result,
            "DittoSR: a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

pub(crate) fn dispatch(ctx: &Context, ctx_flags: u32, desc: *const u8, title_list: This) -> u32 {
    let _zone = merlin_tracy::zone!("upscaler: DittoSR dispatch");
    // SAFETY: DispatchUpscale description from the title.
    let title = unsafe { desc.cast::<DispatchUpscale>().read_unaligned() };
    let Some(api) = API.get() else { return ffx::ERROR };
    let Some(runtime) = ctx.runtime.clone() else {
        SKIPPED.fetch_add(1, Relaxed);
        return ffx::ERROR;
    };
    let mut code = ffx::ERROR;
    let mut ran = false;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        let named = title.resources.map(|r| r.resource as This);
        let needs = |i: usize| if i == OUTPUT { ffx::STATE_UNORDERED_ACCESS } else { ffx::STATE_COMPUTE_READ };
        let moved: Vec<(usize, u32, u32)> = (0..7)
            .filter(|&i| !named[i].is_null() && crate::resource::host_side(named[i]).is_some())
            .filter(|&i| title.resources[i].state & needs(i) == 0)
            .map(|i| (i, legacy_state(title.resources[i].state), legacy_state(needs(i))))
            .collect();
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, from, to);
        }
        let host: Vec<_> = (0..7)
            .map(|i| match i {
                OUTPUT => crate::dlss::output_resource(list, named[i]),
                _ => crate::dlss::input_resource(list, named[i]),
            })
            .collect();
        let missing: Vec<usize> = REQUIRED.into_iter().chain([OUTPUT]).filter(|&i| host[i].is_none()).collect();
        let mut result = None;
        if missing.is_empty() {
            let mut d = title;
            d.header.next = std::ptr::null_mut();
            d.command_list = list.list.as_raw();
            for (i, resource) in d.resources.iter_mut().enumerate() {
                let stated = if moved.iter().any(|m| m.0 == i) { needs(i) } else { title.resources[i].state };
                *resource = match host[i] {
                    Some(h) => ffx::resource(h, stated),
                    None => ffx::Resource::NONE,
                };
            }
            let sharpness = crate::sharpen::strength();
            d.sharpen = u8::from(sharpness > 0.0);
            d.sharpness = sharpness;
            let mut context = runtime.context.lock().unwrap_or_else(|e| e.into_inner());
            crate::cardzones::own(list, DITTOSR_ZONE);
            // SAFETY: live context, open host command list, live host resources.
            result = Some(unsafe { (api.dispatch)(&mut *context, &d.header) });
        } else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    missing = ?missing,
                    "DittoSR: a dispatch recorded nothing; required resource(s) lack a host copy (said once; counted)"
                );
            }
        }
        for &(i, from, to) in &moved {
            crate::barriers::title_transition(list, named[i] as usize, u32::MAX, to, from);
        }
        let Some(result) = result else { return };
        state.after_foreign(list);
        list.hold(Box::new(runtime.clone()));
        if result != ffx::OK {
            once_failed("dispatching", result);
            return;
        }
        EVALUATED.fetch_add(1, Relaxed);
        code = ffx::OK;
        crate::dlssfg::dispatched(
            list,
            title_list,
            &crate::dlssfg::Dispatched {
                depth: named[1],
                vectors: named[2],
                render: title.render,
                upscale: title.upscale,
                vectors_scale: title.vectors_scale,
                jitter: title.jitter,
                reset: title.reset != 0,
                planes: title.planes,
                fov: title.fov,
                depth_inverted: ctx_flags & DEPTH_INVERTED != 0,
                vectors_jittered: ctx_flags & MV_JITTERED != 0,
                vectors_at_output: ctx_flags & DISPLAY_RESOLUTION_MV != 0,
            },
        );
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
    }
    code
}

#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) -> String {
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    format!(
        "DittoSR {:.2} dispatched, {:.2} failed, {:.2} skipped; since start {} contexts made, {} destroyed, {} refused",
        per(&EVALUATED),
        per(&FAILED),
        per(&SKIPPED),
        CREATED.load(Relaxed),
        DESTROYED.load(Relaxed),
        REFUSED.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::clean_version;

    #[test]
    fn clean_version_strips_api_parenthetical_and_prefix() {
        assert_eq!(clean_version("DittoSR (FSR 3.1.5 API) 0.7.1"), "0.7.1");
        assert_eq!(clean_version("0.7.1"), "0.7.1");
        assert_eq!(clean_version("DittoSR 0.8.0"), "0.8.0");
    }
}
