//! Native mod DLL/ASI loader and MFG Unlocker loader for `xbox`.
//!
//! - `MERLIN_MFG_UNLOCKER=1` or `MERLIN_MFG_UNLOCKER_DLL=<path>`: loads MFG Unlocker (`winmm.dll`)
//!   before the D3D12 device or Streamline initializes, unlocking DLSS Frame Generation / MFG
//!   on RTX 30-series GPUs.
//! - Built-in `mods\` loader: loads every `.dll` / `.asi` in `<merlin-root>\mods`, `<exe-dir>\mods`,
//!   and `%LOCALAPPDATA%\xbox\mods` (deduplicated by filename). Set `MERLIN_NO_MODS=1` to disable.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

static MFG_LOADED: AtomicBool = AtomicBool::new(false);

pub fn mfg_loaded() -> bool {
    MFG_LOADED.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn load_library(path: &Path) -> Result<(), u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 path.
    let handle = unsafe { LoadLibraryW(wide.as_ptr()) };
    if handle.is_null() {
        Err(unsafe { GetLastError() })
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn load_library(_path: &Path) -> Result<(), u32> {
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
        Ok(()) => {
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
            Ok(()) => {
                tracing::info!(mod_name = %name, path = %dll.display(), "mod loaded");
                eprintln!("Mod {name} loaded ({}).", dll.display());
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
