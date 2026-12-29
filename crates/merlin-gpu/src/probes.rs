//! Bounded stride-64 paint SRVs for ray-tracing resolve compute passes.
//!
//! Some fallback buffers have only a single element and rely on out-of-bounds
//! reads returning zero. Under whole-heap addressing, out-of-range reads pull
//! stale frame memory; folding those stride-64 entries into `slot_bits` gives
//! them exact bounds without altering shader caches or draw paths.

use std::sync::OnceLock;

fn parse_paint_bounded_env(raw: Option<&str>) -> bool {
    !raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no" | "none"
        )
    })
}

pub(crate) fn rt_paint_bounded_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("MERLIN_RT_PAINT_BOUNDED").ok();
        let on = parse_paint_bounded_env(raw.as_deref());
        tracing::info!(on, "bounded stride-64 RT paint SRVs (MERLIN_RT_PAINT_BOUNDED)");
        on
    })
}

/// Table entries in ray-tracing resolve passes (identified by binding both
/// stride-68 and stride-116 SRVs) whose stride-64 SRVs require exact bounds.
pub(crate) fn ended_entries(
    used: &[merlin_shader::UsedResource],
    slot: u8,
) -> impl Iterator<Item = u32> + '_ {
    let list = |u: &merlin_shader::UsedResource, stride: u32| {
        u.kind == merlin_shader::ResourceType::Srv && u.stride == stride
    };
    let looks_up_hits = [68, 116]
        .iter()
        .all(|&stride| used.iter().any(|u| list(u, stride)));
    used.iter()
        .filter(move |u| looks_up_hits && u.slot == slot && list(u, 64))
        .map(|u| u.table_offset_dwords / 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_lookups_give_their_64_byte_records_an_end() {
        use merlin_shader::ResourceType::{Srv, Uav};
        let list = |kind, slot, entry: u32, stride| merlin_shader::UsedResource {
            kind,
            root: merlin_shader::RootType::Table,
            table_offset_dwords: entry * 8,
            lower_bound: 200 + entry,
            stride,
            dwords: 8,
            user_data: 0,
            slot,
        };
        let entries = |used: &[merlin_shader::UsedResource], slot| {
            ended_entries(used, slot).collect::<Vec<_>>()
        };
        let resolve = [
            list(Srv, 1, 3, 68),
            list(Srv, 1, 4, 116),
            list(Srv, 1, 7, 64),
            list(Srv, 1, 30, 64),
            list(Uav, 1, 12, 64),
            list(Srv, 1, 15, 4),
            list(Srv, 0, 2, 64),
        ];
        assert_eq!(entries(&resolve, 1), vec![7, 30]);
        assert_eq!(entries(&resolve, 0), vec![2]);
        assert!(entries(&resolve[1..], 1).is_empty());
    }

    #[test]
    fn bounded_paint_defaults_on_and_allows_disable() {
        assert!(parse_paint_bounded_env(None));
        assert!(parse_paint_bounded_env(Some("1")));
        for off in ["0", "off", "FALSE", "no", "none"] {
            assert!(!parse_paint_bounded_env(Some(off)), "{off}");
        }
    }
}
