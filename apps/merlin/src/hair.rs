//! Enables strand-hair sun tile shadows regardless of `rt_local_shadows`.
//!
//! On by default (`MERLIN_HAIR_TILE_SHADOWS=off` or `0` leaves the title code
//! untouched). Expected bytes are verified before patching so any other title
//! build is left alone.

const BIT28_AT: usize = 0x3b_10a5;
const BIT28: [u8; 35] = [
    0x80, 0x3d, 0x34, 0x9a, 0x9c, 0x08, 0x00, 0x74, 0x1a, 0x8a, 0x0d, 0x75, 0x8b, 0x9a, 0x08, 0x0a,
    0x0d, 0x6e, 0x8b, 0x9a, 0x08, 0x8b, 0x45, 0xf0, 0x0f, 0xb6, 0xc9, 0x83, 0xe1, 0x01, 0xc1, 0xe1,
    0x1c, 0xeb, 0x05,
];
const SET_BIT28: [u8; 15] = [
    0x8b, 0x45, 0xf0, 0xb9, 0x00, 0x00, 0x00, 0x10, 0xeb, 0x1e, 0x0f, 0x1f, 0x44, 0x00, 0x00,
];

fn matches(base: usize, size: usize, at: usize, bytes: &[u8]) -> bool {
    if at.checked_add(bytes.len()).is_none_or(|end| end > size) {
        return false;
    }
    // SAFETY: inside the mapped image (checked against `size`).
    unsafe { std::slice::from_raw_parts((base + at) as *const u8, bytes.len()) == bytes }
}

/// Applies the hair tile shadow patch before title code executes.
pub fn install(base: usize, size: usize) {
    let mode = std::env::var("MERLIN_HAIR_TILE_SHADOWS").unwrap_or_default();
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "no" => tracing::info!(
            "title patch: hair tile shadows left untouched (MERLIN_HAIR_TILE_SHADOWS=off)"
        ),
        "" | "on" | "1" | "true" | "yes" => tracing::info!("title patch: {}", hair_tile_shadows(base, size)),
        other => {
            tracing::warn!("title patch: MERLIN_HAIR_TILE_SHADOWS={other} is not known (on, off); on");
            tracing::info!("title patch: {}", hair_tile_shadows(base, size));
        }
    }
}

fn hair_tile_shadows(base: usize, size: usize) -> String {
    if !matches(base, size, BIT28_AT, &BIT28) {
        return "hair tile shadows skipped: unexpected title bytes (different build)".into();
    }
    // SAFETY: verified instruction block before title threads start.
    if let Err(e) =
        unsafe { merlin_loader::patch(base + BIT28_AT, &BIT28[..SET_BIT28.len()], &SET_BIT28) }
    {
        return format!("hair tile shadows: title+{BIT28_AT:#x} not patched: {e}");
    }
    "hair tile shadows enabled (MERLIN_HAIR_TILE_SHADOWS=off disables)".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_lands_at_block_end() {
        let after_jmp = BIT28_AT + 10;
        assert_eq!(SET_BIT28[8], 0xeb);
        assert_eq!(after_jmp + SET_BIT28[9] as usize, 0x3b_10cd);
        assert_eq!(BIT28[33], 0xeb);
        assert_eq!(BIT28_AT + BIT28.len() + BIT28[34] as usize, 0x3b_10cd);
    }

    #[test]
    fn other_bytes_are_left_alone() {
        let image = vec![0xccu8; 0x40_0000];
        let base = image.as_ptr() as usize;
        assert!(hair_tile_shadows(base, image.len()).contains("skipped"));
        assert!(hair_tile_shadows(base, 0x3b_10c0).contains("skipped"));
    }
}
