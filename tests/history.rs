#![cfg(feature = "enc")]
use lzma_turbo::{Lzma2Reader, crc::crc32, encode_lzma2_with_history};
use std::io::{self, Read, Write};
const D: usize = 1 << 22;

fn check(data: &[u8], width: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let info = encode_lzma2_with_history(&mut &data[..], &mut out, width, D).unwrap();
    assert_eq!(info, (data.len() as u64, crc32(data)));
    let mut decoded = Vec::new();
    Lzma2Reader::new(out.as_slice(), 20)
        .unwrap()
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded.len(), data.len());
    assert!(decoded == data);
    out
}

#[test]
fn repeated_prefix_survives_job_boundaries() {
    let mut data = vec![0; D * 3 + 137];
    let mut x = 13279u32;
    for c in &mut data[..65536] {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *c = x as u8
    }
    for i in 1..12 {
        let p = i * (1 << 20);
        data.copy_within(..65536, p);
        data[p..p + 8].copy_from_slice(&(p as u64).to_le_bytes());
    }
    let one = check(&data, 1);
    assert!(one.len() < 80000, "lost history: {} bytes", one.len());
    assert_eq!(check(&data, 4), one);
}

#[test]
fn alternating_paths_and_odd_distances() {
    let mut data = vec![0; D * 3];
    for (i, x) in data[D..D * 2].iter_mut().enumerate() {
        *x = (i.wrapping_mul(12345) >> 9) as u8;
    }
    let mut x = 74363u32;
    for c in &mut data[D * 2..D * 2 + 271039] {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *c = x as u8
    }
    for i in D * 2 + 271039..data.len() {
        data[i] = data[i - 271039]
    }
    check(&data, 2);
    for n in [0, 1, 31, 32, 64, 256, 274, 65536, 65537] {
        check(&data[..n], 1);
    }
}
#[test]
fn reject_invalid_limits_and_propagate_io() {
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }
    for (w, b) in [(0, D), (5, D), (1, D - 1), (4, usize::MAX)] {
        assert_eq!(
            encode_lzma2_with_history(&mut Broken, &mut Broken, w, b)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        )
    }
    let mut src = io::repeat(0).take(D as u64).chain(Broken);
    assert_eq!(
        encode_lzma2_with_history(&mut src, &mut io::sink(), 2, D)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    let mut src = io::repeat(0).take(4 * D as u64);
    assert_eq!(
        encode_lzma2_with_history(&mut src, &mut Broken, 2, D)
            .unwrap_err()
            .kind(),
        io::ErrorKind::StorageFull
    );
}
