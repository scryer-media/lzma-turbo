//! Arbitrary bytes as an `.xz` file or a raw LZMA2 or LZMA stream, decoded on
//! the buffers an earlier stream left behind and on new ones.
//!
//! The property is agreement: the same bytes, cut into the same reads, and
//! the same error. A difference means something the earlier stream left in
//! the dictionary, the probability table or the input buffer was read.
#![no_main]

use std::io::{self, Read};

use libfuzzer_sys::fuzz_target;
use lzma_turbo::xz::{XzOptions, XzReader};
use lzma_turbo::{Lzma2Reader, LzmaProps, LzmaReader, ReaderMemory};

/// Bound on the output compared.
const MAX_OUT: usize = 1 << 22;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    // Cap the dictionary so the fuzzer cannot drive a multi-gigabyte alloc.
    let dict_prop = data[1] % 27;
    // The earlier stream's dictionary: smaller, the same, or larger.
    let left = match data[0] % 3 {
        0 => 0,
        1 => dict_prop,
        _ => 20,
    };
    let stream = &data[2..];

    // The file says what it is, so every input is tried as one.
    let opts = XzOptions::default().with_memory_limit(8 << 20);
    same(
        Ok(XzReader::with_options(stream, opts.clone())),
        Ok(XzReader::with_memory(stream, opts, used(left))),
    );

    if data[0] & 0x80 == 0 {
        let fresh = Lzma2Reader::with_memory_limit(stream, dict_prop, u64::MAX);
        let reused = Lzma2Reader::with_memory(stream, dict_prop, u64::MAX, used(left));
        same(fresh, reused);
    } else {
        let Some((head, stream)) = stream.split_at_checked(5) else {
            return;
        };
        let Ok(props) = LzmaProps::parse(head.try_into().unwrap()) else {
            return;
        };
        if props.dict_size() > (1 << 24) {
            return;
        }
        let size = (data[0] & 0x40 != 0).then_some(u64::from(data[1]) * 97);
        let fresh = LzmaReader::with_props(stream, props, size);
        let reused =
            LzmaReader::with_props_and_memory(stream, props, size, u64::MAX, used(left));
        same(fresh, reused);
    }
});

/// What a stream of stored bytes, none of them zero, leaves behind.
fn used(dict_prop: u8) -> ReaderMemory {
    let mut packed = Vec::new();
    for i in 0..3 {
        packed.extend_from_slice(&[if i == 0 { 1 } else { 2 }, 0xFF, 0xFF]);
        packed.extend_from_slice(&[0xA5; 1 << 16]);
    }
    packed.push(0);
    let mut r = Lzma2Reader::new(packed.as_slice(), dict_prop).unwrap();
    io::copy(&mut r, &mut io::sink()).unwrap();
    r.into_memory()
}

fn same<A: Read, B: Read>(fresh: io::Result<A>, reused: io::Result<B>) {
    let (Ok(mut fresh), Ok(mut reused)) = (fresh, reused) else {
        panic!("a reader was refused under no limit");
    };
    let (mut a, mut b) = (vec![0u8; 4096], vec![0u8; 4096]);
    let mut total = 0;
    while total < MAX_OUT {
        match (fresh.read(&mut a), reused.read(&mut b)) {
            (Ok(n), Ok(m)) => {
                assert_eq!(a[..n], b[..m], "reused buffers changed the output");
                if n == 0 {
                    return;
                }
                total += n;
            }
            (Err(x), Err(y)) => {
                assert_eq!((x.kind(), x.to_string()), (y.kind(), y.to_string()));
                return;
            }
            (x, y) => panic!("new buffers gave {x:?}, reused ones {y:?}"),
        }
    }
}
