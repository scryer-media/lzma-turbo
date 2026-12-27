//! SIMD128 operations for short-distance recurrences.

use core::arch::wasm32::{u64x2, v128};

/// Lay out the preceding block's last `distance` bytes in cyclic order.
/// This accounts for phase changes when the distance does not divide 16.
#[inline]
pub(crate) fn repeat_mask(distance: usize) -> v128 {
    const MASKS: [[u8; 16]; 16] = {
        let mut masks = [[0; 16]; 16];
        let mut d = 1;
        while d < 16 {
            let mut lane = 0;
            while lane < 16 {
                masks[d][lane] = (16 - d + lane % d) as u8;
                lane += 1;
            }
            d += 1;
        }
        masks
    };
    let bytes = &MASKS[distance];
    u64x2(
        u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..].try_into().unwrap()),
    )
}
