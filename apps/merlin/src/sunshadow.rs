//! Live sun shadow sharpness patch (`MERLIN_SUN_SHADOW_SHARPNESS` / F10 setting).

use std::sync::atomic::{AtomicU32, Ordering};

use merlin_hle::sunreach;
use merlin_loader::DetourError;

const AT: [usize; 2] = [0x97_feb0, 0x97_eb10];
const WAS: usize = 0x615_be20;
const LEN: usize = 8;

type Code = [u8; LEN];

fn multiply_by(at: usize, constant: usize) -> Option<Code> {
    let far = i32::try_from(constant as i64 - (at + LEN) as i64).ok()?;
    let [a, b, c, d] = far.to_le_bytes();
    Some([0xc5, 0xfa, 0x59, 0x05, a, b, c, d])
}

fn matches(base: usize, size: usize, at: usize, bytes: &[u8]) -> bool {
    if at.checked_add(bytes.len()).is_none_or(|end| end > size) {
        return false;
    }
    // SAFETY: inside the mapped image (checked against `size`).
    unsafe { std::slice::from_raw_parts((base + at) as *const u8, bytes.len()) == bytes }
}

pub fn install(base: usize, size: usize) {
    // SAFETY: verified whole instructions before title code runs.
    let patch = |at: usize, old: &Code, new: &Code| unsafe { merlin_loader::patch(at, old, new) };
    match hook(base, size, patch) {
        Ok(float) => {
            sunreach::placed(float);
            if let Ok(raw) = std::env::var("MERLIN_SUN_SHADOW_SHARPNESS") {
                if let Some(val) = sunreach::parse_sharpness(&raw) {
                    sunreach::ask(Some(val));
                }
            }
            tracing::info!("title patch: sun shadow sharpness active (MERLIN_SUN_SHADOW_SHARPNESS / settings)");
        }
        Err(why) => tracing::info!("title patch: sun shadow sharpness skipped: {why}"),
    }
}

fn hook(
    base: usize,
    size: usize,
    patch: impl Fn(usize, &Code, &Code) -> Result<(), DetourError>,
) -> Result<&'static AtomicU32, String> {
    let (Some(first_was), Some(second_was)) = (multiply_by(AT[0], WAS), multiply_by(AT[1], WAS)) else {
        return Err("title constant is out of reach".into());
    };
    if !matches(base, size, AT[0], &first_was)
        || !matches(base, size, AT[1], &second_was)
        || !matches(base, size, WAS, &sunreach::TITLE.to_le_bytes())
    {
        return Err("unexpected title bytes (different build)".into());
    }
    let cell = merlin_loader::near_data(base + AT[0], 4096).map_err(|e| e.to_string())?;
    let (Some(first), Some(second)) = (multiply_by(base + AT[0], cell), multiply_by(base + AT[1], cell)) else {
        return Err("constant cell out of reach".into());
    };
    // SAFETY: page-aligned, writable, and never freed (`near_data`).
    let float: &'static AtomicU32 = unsafe { AtomicU32::from_ptr(cell as *mut u32) };
    float.store(sunreach::TITLE, Ordering::Release);
    patch(base + AT[0], &first_was, &first).map_err(|e| format!("title+{:#x} not patched: {e}", AT[0]))?;
    if let Err(e) = patch(base + AT[1], &second_was, &second) {
        let restored = match patch(base + AT[0], &first, &first_was) {
            Ok(()) => "restored".to_owned(),
            Err(e) => format!("not restored: {e}"),
        };
        return Err(format!("title+{:#x} not patched: {e}; title+{:#x} {restored}", AT[1], AT[0]));
    }
    Ok(float)
}
