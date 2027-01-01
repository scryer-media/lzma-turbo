//! `encode_lzma_alone` announces the input size to the match finder, as
//! `LzmaEnc_MemEncode` does, so the SDK it is compared with must be told too.

use lzma_turbo::{
    LZMA_ALONE_HEADER_SIZE, LzmaEncProps, LzmaEncoder, MatchFinderKind, SliceStream,
    encode_lzma_alone,
};
use sdk_encoder::{AVAILABLE, Props};

/// Bytes from an alphabet of eight: enough distinct four-byte strings for some
/// to share a hash slot, each repeated often enough that a chain two of them
/// share is longer than the finder searches.
fn source(len: usize) -> Vec<u8> {
    let mut x = 0x2545_F491u32;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            ((x >> 29) as u8).wrapping_mul(37)
        })
        .collect()
}

#[test]
fn a_one_shot_encode_matches_the_sdk_told_the_same_size() {
    if !AVAILABLE {
        eprintln!("skipped: built without LZMA_SDK");
        return;
    }
    // Under a 256 KiB dictionary, an input below 128 KiB gets a smaller hash
    // table once its size is known.
    let src = source(60_000);
    for level in 0..5 {
        let props = LzmaEncProps::new()
            .with_level(level)
            .with_match_finder(MatchFinderKind::Hc4)
            .with_dict_size(1 << 18)
            .with_num_threads(1);
        let n = props.normalized();
        let sdk = Props {
            level: n.level as i32,
            bt_mode: n.bt_mode as i32,
            num_hash_bytes: n.num_hash_bytes as i32,
            lc: n.lc as i32,
            lp: n.lp as i32,
            pb: n.pb as i32,
            fb: n.fb,
            dict_size: n.dict_size,
            num_threads: 1,
        };
        let ours = encode_lzma_alone(&src, &props).unwrap();
        let theirs = sdk_encoder::lzma1(&src, &sdk).unwrap().unwrap();
        assert!(ours == theirs, "level {level}");

        // The size reaches the bytes for this input, so the comparison above
        // would notice if only one side were told.
        let mut unsized_out = Vec::new();
        LzmaEncoder::new(&props)
            .unwrap()
            .encode(&mut SliceStream::new(&src), &mut unsized_out)
            .unwrap();
        assert!(
            ours[LZMA_ALONE_HEADER_SIZE..] != unsized_out,
            "level {level}"
        );
    }
}
