#![no_main]
use libfuzzer_sys::fuzz_target;
use lzma_turbo::{Lzma2Reader, crc::crc32, encode_lzma2_with_history};
use std::io::Read;

fuzz_target!(|data: &[u8]| {
    let Some((&mode, bytes)) = data.split_first() else {
        return;
    };
    if bytes.is_empty() || bytes.len() > 65536 {
        return;
    }
    let n = match mode & 7 {
        0 => (1 << 22) + usize::from(mode),
        1..=3 => bytes.len() * 8,
        _ => bytes.len(),
    };
    let plain: Vec<u8> = bytes.iter().copied().cycle().take(n).collect();
    let mut packed = Vec::new();
    let stats = encode_lzma2_with_history(&mut plain.as_slice(), &mut packed, 2, 1 << 22).unwrap();
    assert_eq!(stats, (n as u64, crc32(&plain)));
    let mut copy = Vec::new();
    Lzma2Reader::new(packed.as_slice(), 20)
        .unwrap()
        .take(n as u64 + 1)
        .read_to_end(&mut copy)
        .unwrap();
    assert!(plain == copy);
});
