//! Native mod DLL/ASI loader and MFG Unlocker loader for `xbox`.
//!
//! - `MERLIN_MFG_UNLOCKER=1` or `MERLIN_MFG_UNLOCKER_DLL=<path>`: loads MFG Unlocker (`winmm.dll`)
//!   before the D3D12 device or Streamline initializes, unlocking DLSS Frame Generation / MFG
//!   on RTX 30-series GPUs.
//! - Built-in `mods\` loader: loads every `.dll` / `.asi` in `<merlin-root>\mods`, `<exe-dir>\mods`,
//!   and `%LOCALAPPDATA%\xbox\mods` (deduplicated by filename). Set `MERLIN_NO_MODS=1` to disable.

use std::collections::HashSet;
use std::ffi::c_void;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static MFG_LOADED: AtomicBool = AtomicBool::new(false);

const VIRAGE_PORT_HEADER_VERSION: u32 = 1;

#[repr(C)]
struct VirageTitleInfo {
    struct_size: u32,
    version: u32,
    image_base: *mut c_void,
    image_size: u64,
    exe_path: *const u16,
}
const _: () = assert!(std::mem::size_of::<VirageTitleInfo>() == 32);

type VirageExpectTitleMappedFn = unsafe extern "C" fn(u32) -> i32;
type VirageOnTitleMappedFn = unsafe extern "C" fn(*const VirageTitleInfo) -> i32;
type ViragePreExitCallback = unsafe extern "C" fn(u32, *mut c_void);
type VirageSetPreExitCallbackFn =
    unsafe extern "C" fn(Option<ViragePreExitCallback>, *mut c_void) -> i32;

static TITLE_MAPPED_HOOKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

unsafe extern "C" fn virage_pre_exit(exit_code: u32, _ctx: *mut c_void) {
    tracing::info!(exit_code, "mod pre-exit callback: flushing caches, pad, and stdio");
    merlin_hle::modules::gameinput::shutdown();
    merlin_hle::screenshots::flush();
    merlin_hle::gpu_pipeline::save_pipeline_cache();
    merlin_hle::modules::dstorage::shutdown();
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}

pub fn mfg_loaded() -> bool {
    MFG_LOADED.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn load_library(path: &Path) -> Result<*mut c_void, u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 path.
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    if handle.is_null() {
        Err(unsafe { GetLastError() })
    } else {
        Ok(handle)
    }
}

#[cfg(windows)]
fn register_title_lifecycle_exports(handle: *mut c_void, mod_name: &str) {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    // SAFETY: `handle` is a live module returned by `LoadLibraryW`, and symbol names are NUL-terminated.
    unsafe {
        let on_mapped = GetProcAddress(handle, c"virage_on_title_mapped".as_ptr().cast());
        let Some(on_mapped) = on_mapped else {
            return;
        };
        if let Some(expect) = GetProcAddress(handle, c"virage_expect_title_mapped".as_ptr().cast())
        {
            let expect_fn: VirageExpectTitleMappedFn = std::mem::transmute(expect);
            let rc = expect_fn(VIRAGE_PORT_HEADER_VERSION);
            tracing::info!(mod_name, rc, "registered virage_expect_title_mapped callback mode");
        }
        if let Some(set_pre_exit) =
            GetProcAddress(handle, c"virage_set_pre_exit_callback".as_ptr().cast())
        {
            let set_fn: VirageSetPreExitCallbackFn = std::mem::transmute(set_pre_exit);
            let rc = set_fn(Some(virage_pre_exit), std::ptr::null_mut());
            tracing::info!(mod_name, rc, "registered virage_set_pre_exit_callback");
        }
        TITLE_MAPPED_HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(on_mapped as usize);
    }
}

#[cfg(not(windows))]
fn register_title_lifecycle_exports(_handle: *mut c_void, _mod_name: &str) {}

/// Notifies any loaded benchmark/mod DLLs implementing `virage_on_title_mapped`
/// after MERLIN has mapped and patched the title image, before any title code or
/// TLS callback runs (`sdk/virage.h`).
pub fn notify_title_mapped(image_base: usize, image_size: u64) {
    let callbacks: Vec<usize> = TITLE_MAPPED_HOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect();
    if callbacks.is_empty() {
        return;
    }
    let info = VirageTitleInfo {
        struct_size: std::mem::size_of::<VirageTitleInfo>() as u32,
        version: VIRAGE_PORT_HEADER_VERSION,
        image_base: image_base as *mut c_void,
        image_size,
        exe_path: std::ptr::null(),
    };
    for addr in callbacks {
        // SAFETY: `addr` was obtained from `GetProcAddress(..., "virage_on_title_mapped")`
        // on a pinned/loaded module and matches the `sdk/virage.h` C ABI.
        let func: VirageOnTitleMappedFn = unsafe { std::mem::transmute(addr) };
        let status = unsafe { func(&raw const info) };
        tracing::info!(status, image_base = format_args!("{image_base:#x}"), image_size, "virage_on_title_mapped completed");
    }
}

#[cfg(not(windows))]
fn load_library(_path: &Path) -> Result<*mut c_void, u32> {
    Err(0)
}

fn find_mfg_dll() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("MERLIN_MFG_UNLOCKER_DLL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return Some(explicit);
    }
    let enabled = std::env::var("MERLIN_MFG_UNLOCKER").is_ok_and(|v| v.trim() == "1");
    if !enabled {
        return None;
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            candidates.push(bin_dir.join("mfg").join("winmm.dll"));
            if let Some(root) = bin_dir.parent() {
                candidates.push(root.join("mfg").join("winmm.dll"));
            }
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        candidates.push(local.join("xbox").join("mfg").join("winmm.dll"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Loads MFG Unlocker before D3D12 / Streamline initialization when requested.
pub fn load_mfg() {
    let Some(dll) = find_mfg_dll() else {
        if std::env::var("MERLIN_MFG_UNLOCKER").is_ok_and(|v| v.trim() == "1") {
            tracing::warn!(
                "MERLIN_MFG_UNLOCKER=1 set, but winmm.dll was not found in mfg\\, %LOCALAPPDATA%\\xbox\\mfg\\, or %LOCALAPPDATA%\\MERLIN\\mfg\\"
            );
        }
        return;
    };
    match load_library(&dll) {
        Ok(_) => {
            MFG_LOADED.store(true, Ordering::Relaxed);
            tracing::info!(path = %dll.display(), "MFG Unlocker loaded (Backspace opens its menu)");
            eprintln!("MFG Unlocker loaded ({}). Backspace opens its menu.", dll.display());
        }
        Err(code) => {
            tracing::warn!(path = %dll.display(), error = code, "MFG Unlocker failed to load");
            eprintln!("MFG Unlocker did not load (Windows error {code}): running without it.");
        }
    }
}

/// Resolves which mod directories to scan. When `MERLIN_MODS_DIR` is set and
/// non-empty, it is returned exclusively so benchmark runs never load unrelated
/// user mods from default folders.
fn resolve_mod_dirs(
    mods_dir_env: Option<&str>,
    exe: Option<&Path>,
    local_appdata: Option<&Path>,
) -> Vec<PathBuf> {
    if let Some(explicit) = mods_dir_env.map(str::trim).filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(explicit)];
    }
    let mut dirs = Vec::new();
    if let Some(exe) = exe
        && let Some(bin_dir) = exe.parent()
    {
        if let Some(root) = bin_dir.parent() {
            dirs.push(root.join("mods"));
        }
        dirs.push(bin_dir.join("mods"));
    }
    if let Some(local) = local_appdata {
        dirs.push(local.join("xbox").join("mods"));
    }
    dirs
}

/// Loads `.dll` and `.asi` mods from `MERLIN_MODS_DIR` (exclusively when set),
/// or from `<merlin-root>\mods`, `<exe-dir>\mods`, and `%LOCALAPPDATA%\xbox\mods`.
pub fn load_mods() {
    if std::env::var("MERLIN_NO_MODS").is_ok_and(|v| v.trim() == "1") {
        return;
    }
    let explicit = std::env::var("MERLIN_MODS_DIR").ok();
    let exe = std::env::current_exe().ok();
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let dirs = resolve_mod_dirs(explicit.as_deref(), exe.as_deref(), local.as_deref());

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut dlls: Vec<PathBuf> = Vec::new();

    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("dll") || ext.eq_ignore_ascii_case("asi")
                    })
            })
            .collect();
        found.sort();
        for path in found {
            if let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) {
                if seen_names.insert(file_name) {
                    dlls.push(path);
                }
            }
        }
    }

    for dll in dlls {
        let name = dll
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        match load_library(&dll) {
            Ok(handle) => {
                tracing::info!(mod_name = %name, path = %dll.display(), "mod loaded");
                eprintln!("Mod {name} loaded ({}).", dll.display());
                register_title_lifecycle_exports(handle, &name);
            }
            Err(code) => {
                tracing::warn!(mod_name = %name, path = %dll.display(), error = code, "mod failed to load");
                eprintln!("Mod {name} did not load (Windows error {code}): running without it.");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::resolve_mod_dirs;
    use std::path::{Path, PathBuf};

    #[test]
    fn explicit_mods_dir_is_exclusive() {
        let dirs = resolve_mod_dirs(
            Some(r"D:\isolated\mods"),
            Some(Path::new(r"D:\merlin\runner\bin\merlin.exe")),
            Some(Path::new(r"C:\Users\Test\AppData\Local")),
        );
        assert_eq!(dirs, vec![PathBuf::from(r"D:\isolated\mods")]);
    }

    #[test]
    fn empty_or_missing_mods_dir_uses_defaults() {
        let dirs = resolve_mod_dirs(
            Some("   "),
            Some(Path::new(r"D:\merlin\runner\bin\merlin.exe")),
            Some(Path::new(r"C:\Users\Test\AppData\Local")),
        );
        assert_eq!(dirs.len(), 3);
        assert_eq!(dirs[0], PathBuf::from(r"D:\merlin\runner\mods"));
        assert_eq!(dirs[1], PathBuf::from(r"D:\merlin\runner\bin\mods"));
        assert_eq!(dirs[2], PathBuf::from(r"C:\Users\Test\AppData\Local\xbox\mods"));
    }
}
