//! `LARP_HEAP_NONUNIFORM`: keeps the descriptor heap index of chosen programs per lane
//! (`NonUniformResourceIndex`).
//!
//! A descriptor index joined after a per-lane branch can be a slot in some lanes and zero
//! in others. On RX 6000 cards sharing one value across the wave can select an incompatible
//! view and fault. The workaround is program-specific: forcing every dynamic index can
//! crash the driver on other generations of Radeon hardware.

use super::super::{bitcode::V, by_hash};
use std::sync::OnceLock;

/// Projected decals.
const DECAL: u64 = 0x3e28_ebd6_128b_d351;
/// Indirect lighting.
const LIGHTING: u64 = 0x3e7c_51f5_a390_d0f0;

/// Unset, empty, `off`: no program (the translation is as without the switch). `on`: the
/// decals and the indirect lighting. Otherwise a comma-separated list of 16-digit hashes.
fn parse(value: &str) -> Vec<u64> {
    let value = value.trim().to_ascii_lowercase();
    match value.as_str() {
        "" | "off" | "0" | "none" | "false" | "no" => Vec::new(),
        "on" | "1" | "true" | "yes" => vec![DECAL, LIGHTING],
        list => list
            .split(',')
            .map(str::trim)
            .filter_map(|item| {
                let digits = item.strip_prefix("0x").unwrap_or(item);
                (digits.len() == 16 && digits.bytes().all(|b| b.is_ascii_hexdigit()))
                    .then(|| u64::from_str_radix(digits, 16).ok())
                    .flatten()
            })
            .filter(|&hash| hash != 0)
            .collect(),
    }
}

fn programs() -> &'static [u64] {
    static PROGRAMS: OnceLock<Vec<u64>> = OnceLock::new();
    PROGRAMS.get_or_init(|| parse(&std::env::var("LARP_HEAP_NONUNIFORM").unwrap_or_default()))
}

/// Whether the handle of `index` is marked per lane: as the caller said, or, for a
/// non-constant index of a chosen program, always.
pub(crate) fn for_index(index: V, per_lane: bool) -> bool {
    if per_lane || matches!(index, V::Const(_)) {
        return per_lane;
    }
    let programs = programs();
    !programs.is_empty() && programs.contains(&by_hash::current_hash())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OTHER: u64 = 0x1234_5678_90ab_cdef;

    #[test]
    fn off_unless_asked() {
        for value in ["", " ", "off", "0", "junk", "3e28ebd6"] {
            assert!(parse(value).is_empty(), "{value:?}");
        }
    }

    #[test]
    fn on_picks_decals_and_lighting_and_a_list_picks_its_own() {
        assert_eq!(parse(" On "), vec![DECAL, LIGHTING]);
        assert_eq!(parse("0X3E7C51F5A390D0F0, garbage, 0000000000000000"), vec![LIGHTING]);
        assert_eq!(parse("1234567890abcdef"), vec![OTHER]);
    }
}
