//! The xz paths that read a source by position, and the ones that carry
//! buffers over: each must give the bytes and the errors of the path that
//! does neither.
#![cfg(all(feature = "enc", feature = "xz"))]

mod common;

use std::io::{self, Cursor, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lzma_turbo::xz::bcj::BcjKind;
use lzma_turbo::xz::{
    CheckType, FILTER_DELTA, FilterFlags, XzErrorKind, XzOptions, XzParallelReader, XzReader,
    XzSource,
};
use lzma_turbo::{Error, LzmaEncProps, ReadAt, ReaderMemory, XzEncoder, encode_xz_mt};

use common::pseudo_random;

const THREADS: &[usize] = &[1, 2, 3, 8];

/// A source in memory the workers can share.
struct Held(Vec<u8>);

impl ReadAt for Held {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.0.as_slice().read_at(buf, offset)
    }
}

/// Bytes that reach past `bad` fail; the rest read as they are.
struct Failing {
    data: Vec<u8>,
    bad: u64,
}

impl ReadAt for Failing {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset <= self.bad && self.bad < offset + buf.len() as u64 {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the disk left"));
        }
        self.data.as_slice().read_at(buf, offset)
    }
}

type Outcome = (Vec<u8>, Option<(io::ErrorKind, String)>);

fn drain(mut r: impl Read) -> Outcome {
    let mut out = Vec::new();
    let err = r.read_to_end(&mut out).err();
    if let Some(first) = &err {
        // A failure stays one: a retry is not told the file ended.
        let again = r.read(&mut [0; 16]).expect_err("a later read succeeded");
        assert_eq!(again.kind(), first.kind());
    }
    (out, err.map(|e| (e.kind(), e.to_string())))
}

fn at(data: &[u8], opts: XzOptions) -> Result<XzParallelReader<XzSource>, lzma_turbo::xz::XzError> {
    // Inside a larger source, whose other bytes are no part of the file.
    let mut framed = vec![0xA5; 37];
    framed.extend_from_slice(data);
    framed.extend_from_slice(b"what follows the range is never read");
    XzParallelReader::with_source(Arc::new(Held(framed)), 37, data.len() as u64, opts)
}

/// What the reader that is handed packed blocks gives against the one whose
/// workers read them, whole blocks at every thread count.
fn same_both_ways(data: &[u8], opts: &XzOptions, what: &str) -> Option<Outcome> {
    let opts = opts.clone().with_verified_output(true);
    let fed = XzParallelReader::with_options(Cursor::new(data), opts.clone());
    let at = at(data, opts);
    match (fed, at) {
        (Ok(fed), Ok(at)) => {
            assert!(at.threads() >= fed.threads(), "{what}: fewer threads");
            let want = drain(fed);
            assert_eq!(drain(at), want, "{what}");
            Some(want)
        }
        (Err(a), Err(b)) => {
            assert_eq!(a.to_string(), b.to_string(), "{what}");
            None
        }
        (a, b) => panic!("{what}: fed {:?}, at {:?}", a.err(), b.err()),
    }
}

fn mixed(len: usize) -> Vec<u8> {
    let noise = pseudo_random(len, 7);
    (0..len)
        .map(|i| match (i / 3000) % 3 {
            0 => b"some text that repeats, more or less; "[i % 38],
            1 => noise[i],
            _ => (i / 64) as u8,
        })
        .collect()
}

fn props(level: u32) -> LzmaEncProps {
    LzmaEncProps::xz_preset(level, false).expect("a preset")
}

fn chains() -> Vec<Vec<FilterFlags>> {
    vec![
        vec![],
        vec![FilterFlags::new(FILTER_DELTA, &[2]).expect("delta")],
        vec![FilterFlags::new(BcjKind::X86.filter_id(), &[]).expect("x86")],
    ]
}

fn xz(data: &[u8], check: CheckType, block: u64, chain: &[FilterFlags]) -> Vec<u8> {
    encode_xz_mt(data, &props(1), check, block, chain, 2).expect("encode")
}

/// Three streams of differing blocks, checks and filters, with padding
/// between them and after them.
fn several_streams() -> (Vec<u8>, Vec<u8>) {
    let (mut file, mut plain) = (Vec::new(), Vec::new());
    for (i, check) in [CheckType::Crc32, CheckType::Crc64, CheckType::None]
        .into_iter()
        .enumerate()
    {
        let data = mixed(70_000 + i * 31_111);
        file.extend(xz(&data, check, 20_000 << i, &chains()[i]));
        file.extend(vec![0; i * 4]);
        plain.extend(data);
    }
    (file, plain)
}

#[test]
fn workers_reading_their_blocks_give_the_same_file() {
    let data = mixed(300_000);
    for chain in chains() {
        for check in [
            CheckType::None,
            CheckType::Crc32,
            CheckType::Crc64,
            #[cfg(feature = "crypto")]
            CheckType::Sha256,
        ] {
            for block in [0, 9_973, 65_536] {
                let file = xz(&data, check, block, &chain);
                for &threads in THREADS {
                    let what = format!("{check:?} blocks {block} threads {threads}");
                    let opts = XzOptions::default().with_threads(threads);
                    let got = same_both_ways(&file, &opts, &what).expect("maps");
                    assert_eq!(got, (data.clone(), None), "{what}");
                    // And streaming, where one thread does that.
                    let got = drain(at(&file, opts).expect("maps"));
                    assert_eq!(got, (data.clone(), None), "{what}");
                }
            }
        }
    }
}

#[test]
fn blocks_longer_than_a_piece_and_streams_that_follow() {
    // Packed blocks of several pieces each, and a last one that is short.
    let data = pseudo_random(2_000_000, 3);
    let file = xz(&data, CheckType::Crc64, 700_000, &[]);
    let (many, plain) = several_streams();
    for &threads in THREADS {
        let opts = XzOptions::default().with_threads(threads);
        let got = same_both_ways(&file, &opts, "long").expect("maps");
        assert_eq!(got, (data.clone(), None));
        let got = same_both_ways(&many, &opts, "streams").expect("maps");
        assert_eq!(got, (plain.clone(), None));
    }
}

#[test]
fn a_file_is_read_by_position() {
    let data = mixed(200_000);
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("xz_at_source.xz");
    let file = xz(&data, CheckType::Crc64, 30_000, &[]);
    std::fs::write(&path, &file).expect("write");
    let source = Arc::new(std::fs::File::open(&path).expect("open"));
    let opts = XzOptions::default().with_threads(4);
    let r = XzParallelReader::with_source(source, 0, file.len() as u64, opts).expect("maps");
    assert_eq!(drain(r), (data, None));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn damage_and_truncation_are_reported_alike() {
    let data = mixed(9_000);
    let mut file = xz(&data, CheckType::Crc32, 2_500, &[]);
    file.extend([0; 4]);
    file.extend(xz(&data[..1_000], CheckType::Crc64, 600, &chains()[1]));
    let mut refused = [0usize; 2];
    for threads in [1, 3] {
        let opts = XzOptions::default().with_threads(threads);
        for i in 0..file.len() {
            let mut bad = file.clone();
            bad[i] ^= 0x41;
            match same_both_ways(&bad, &opts, &format!("byte {i} threads {threads}")) {
                None => refused[0] += 1,
                Some((_, err)) => refused[1] += usize::from(err.is_some()),
            }
            same_both_ways(&file[..i], &opts, &format!("cut {i} threads {threads}"));
        }
    }
    assert!(refused.iter().all(|&n| n > 0), "{refused:?}");
}

#[test]
fn a_limit_pays_for_no_fewer_threads_and_holds() {
    // Noise, so that a packed block is as long as its output.
    let data = pseudo_random(6 << 20, 5);
    let file = xz(&data, CheckType::Crc64, 1 << 20, &[]);
    let mut more = false;
    for limit in [1u64 << 20, 1_200_000, 3 << 20, 5 << 20, 9 << 20, 64 << 20] {
        let opts = XzOptions::default()
            .with_threads(6)
            .with_memory_limit(limit);
        let fed = XzParallelReader::with_options(Cursor::new(&file), opts.clone());
        let by_position = at(&file, opts);
        if let Ok(fed) = &fed {
            let by_position = by_position.as_ref().expect("needs no more");
            assert!(by_position.threads() >= fed.threads());
            more |= by_position.threads() > fed.threads();
        }
        match by_position {
            Ok(r) => {
                assert!(r.memory_estimate() <= limit, "limit {limit}");
                assert_eq!(drain(r), (data.clone(), None), "limit {limit}");
            }
            Err(e) => assert!(
                matches!(e.kind, XzErrorKind::MemoryLimit { .. }),
                "limit {limit}: {e}"
            ),
        }
    }
    assert!(more, "no limit paid for more threads");
}

#[test]
fn a_source_that_fails_does_so_in_order_and_for_good() {
    let data = pseudo_random(400_000, 9);
    let block = 50_000usize;
    let file = xz(&data, CheckType::Crc32, block as u64, &[]);
    for &threads in THREADS {
        let opts = XzOptions::default()
            .with_threads(threads)
            .with_verified_output(true);
        // In the middle of the file, whose packed blocks are as long as what
        // they hold: the fourth block.
        let source = Failing {
            bad: 3 * block as u64 + 20_000,
            data: file.clone(),
        };
        let r = XzParallelReader::with_source(Arc::new(source), 0, file.len() as u64, opts.clone())
            .expect("the index reads");
        let (out, err) = drain(r);
        assert!(out == data[..3 * block], "threads {threads}: {}", out.len());
        assert_eq!(
            err,
            Some((io::ErrorKind::TimedOut, "the disk left".into())),
            "threads {threads}"
        );

        // While the index is read.
        let source = Failing {
            bad: file.len() as u64 - 1,
            data: file.clone(),
        };
        let e = XzParallelReader::with_source(Arc::new(source), 0, file.len() as u64, opts)
            .err()
            .expect("no footer");
        assert!(matches!(e.kind, XzErrorKind::TruncatedInput), "{e}");
    }
}

#[test]
fn a_source_that_misreports_is_refused() {
    /// Says it read one byte more than there was room for, once it has been
    /// told to.
    struct Liar(Vec<u8>, AtomicUsize);
    impl ReadAt for Liar {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            let n = self.0.as_slice().read_at(buf, offset)?;
            if self.1.load(Ordering::Relaxed) != 0 {
                return Ok(buf.len() + 1);
            }
            Ok(n)
        }
    }
    /// Panics once it has been told to.
    struct Panics(Vec<u8>, AtomicUsize);
    impl ReadAt for Panics {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            assert_eq!(self.1.load(Ordering::Relaxed), 0, "told to");
            self.0.as_slice().read_at(buf, offset)
        }
    }
    let data = mixed(50_000);
    let file = xz(&data, CheckType::Crc32, 9_000, &[]);
    let len = file.len() as u64;
    let opts = |threads| {
        XzOptions::default()
            .with_threads(threads)
            .with_verified_output(true)
    };
    for threads in [1, 4] {
        let source = Arc::new(Liar(file.clone(), AtomicUsize::new(0)));
        let r = XzParallelReader::with_source(source.clone(), 0, len, opts(threads)).expect("maps");
        source.1.store(1, Ordering::Relaxed);
        let (out, err) = drain(r);
        assert!(out.is_empty());
        assert_eq!(err.expect("refused").0, io::ErrorKind::InvalidData);
    }
    let source = Arc::new(Panics(file.clone(), AtomicUsize::new(0)));
    let r = XzParallelReader::with_source(source.clone(), 0, len, opts(4)).expect("maps");
    source.1.store(1, Ordering::Relaxed);
    let (out, err) = drain(r);
    assert!(out.is_empty() && err.is_some());

    // A range no offset can reach the end of, and one longer than the source.
    for (offset, len) in [(u64::MAX, 2), (1, u64::MAX), (0, len + 4)] {
        let source = Arc::new(Held(file.clone()));
        assert!(XzParallelReader::with_source(source, offset, len, opts(2)).is_err());
    }
}

/// Reads `file` on `memory` and on new buffers, holds the two to the same
/// result, and returns what the first left.
fn reused(file: &[u8], opts: &XzOptions, memory: ReaderMemory, what: &str) -> ReaderMemory {
    let mut r = XzReader::with_memory(file, opts.clone(), memory);
    let got = drain(&mut r);
    assert_eq!(
        got,
        drain(XzReader::with_options(file, opts.clone())),
        "{what}"
    );
    r.into_memory()
}

#[test]
fn a_reader_on_kept_memory_reads_the_same_file() {
    let data = mixed(120_000);
    let (many, _) = several_streams();
    let whole = xz(&data, CheckType::Crc64, 0, &[]);
    let mut damaged = whole.clone();
    let middle = damaged.len() / 2;
    damaged[middle] ^= 0x10;
    let files = [
        ("one block", whole.clone()),
        ("small blocks", xz(&data, CheckType::Crc32, 5_000, &[])),
        (
            "delta",
            xz(&data[..9_000], CheckType::Crc64, 4_000, &chains()[1]),
        ),
        ("x86", xz(&data, CheckType::None, 33_000, &chains()[2])),
        ("streams", many),
        ("no data", xz(&[], CheckType::Crc64, 0, &[])),
        ("damaged", damaged),
        ("cut", whole[..middle].to_vec()),
        ("nothing", Vec::new()),
    ];
    for limit in [u64::MAX, 1 << 20, 64 << 10, 1_000] {
        let opts = XzOptions::default().with_memory_limit(limit);
        let mut memory = ReaderMemory::default();
        for (a, first) in &files {
            for (b, second) in &files {
                let what = format!("{b} after {a}, limit {limit}");
                memory = reused(first, &opts, memory, &what);
                memory = reused(second, &opts, memory, &what);
            }
        }
        // And on what a reader with no limit left.
        let left = reused(&whole, &XzOptions::default(), ReaderMemory::default(), "");
        let left = reused(&files[1].1, &opts, left, "a smaller limit");
        if limit < 64 << 10 {
            // The input buffer and the table remain; the dictionary went.
            assert!(left.capacity_bytes() < 120_000, "{}", left.capacity_bytes());
        }
    }
}

fn pushed(data: &[u8], make: impl Fn() -> XzEncoder) -> Vec<u8> {
    let mut enc = make();
    for piece in data.chunks(10_007) {
        enc.push(piece).expect("push");
    }
    enc.finish().expect("finish");
    enc.take_output()
}

#[test]
fn encoding_by_position_writes_what_pushing_writes() {
    let data = mixed(300_000);
    let mut framed = vec![0xA5; 11];
    framed.extend_from_slice(&data);
    framed.extend([0x5A; 9]);
    for (level, dict) in [(0, 0), (1, 1 << 16), (5, 1 << 16), (6, 1 << 18)] {
        let mut props = props(level);
        if dict != 0 {
            props = props.with_dict_size(dict);
        }
        for chain in chains() {
            for (block, len) in [
                (0, 300_000),
                (130_000, 300_000),
                (150_000, 300_000),
                (50_001, 200_000),
                (1 << 20, 300_000),
                (1 << 16, 1),
                (1 << 16, 0),
            ] {
                for threads in [1, 3] {
                    let make = || {
                        let mut enc = XzEncoder::new(&props).expect("props");
                        enc.set_check(CheckType::Crc64).expect("check");
                        enc.set_filters(&chain).expect("filters");
                        enc.set_block_size(block);
                        enc.set_threads(threads);
                        enc
                    };
                    let what = format!(
                        "level {level} filters {} block {block} len {len} threads {threads}",
                        chain.len()
                    );
                    let want = pushed(&data[..len], make);
                    let mut enc = make();
                    let mut got = Vec::new();
                    enc.encode_at(framed.as_slice(), 11, len as u64, &mut got)
                        .unwrap_or_else(|e| panic!("{what}: {e}"));
                    assert!(got == want, "{what}: the bytes differ");
                    assert!(enc.take_read_error().is_none());
                    assert!(enc.take_output().is_empty());
                    assert_eq!(drain(XzReader::new(&got[..])).0, &data[..len], "{what}");
                    // One slice, which declares a solid block's sizes, and
                    // so is another header where the writer streams one.
                    if block != 0 {
                        let slice = encode_xz_mt(
                            &data[..len],
                            &props,
                            CheckType::Crc64,
                            block,
                            &chain,
                            threads,
                        )
                        .expect("slice");
                        assert!(slice == want, "{what}: the slice's bytes differ");
                    }
                }
            }
        }
    }
}

/// Blocks longer than a binary tree's window, which are read through it
/// where shorter ones are copied.
#[test]
fn long_blocks_encode_by_position_to_the_same_bytes() {
    let data = mixed(14 << 20);
    for finder_threads in [1, 2] {
        let props = props(5)
            .with_dict_size(1 << 16)
            .with_num_threads(finder_threads);
        for threads in [1, 3] {
            let what = format!("finder threads {finder_threads} threads {threads}");
            let make = || {
                let mut enc = XzEncoder::new(&props).expect("props");
                enc.set_block_size(6 << 20);
                enc.set_threads(threads);
                enc
            };
            let want = pushed(&data, make);
            let mut got = Vec::new();
            make()
                .encode_at(data.as_slice(), 0, data.len() as u64, &mut got)
                .expect("encode");
            assert!(got == want, "{what}: the bytes differ");
            assert!(drain(XzReader::new(&got[..])) == (data.clone(), None));

            let source = Failing {
                data: data.clone(),
                bad: 7 << 20,
            };
            let mut enc = make();
            let r = enc.encode_at(&source, 0, data.len() as u64, &mut Vec::new());
            assert_eq!(r, Err(Error::Read), "{what}");
            let own = enc.take_read_error().expect("the source's error");
            assert_eq!(own.kind(), io::ErrorKind::TimedOut, "{what}");
        }
    }
}

#[test]
fn encoding_by_position_reports_the_source() {
    let data = mixed(400_000);
    // Level 1 reads these blocks through its window, level 6 copies them, and
    // no block size streams one.
    for (level, block) in [(1, 100_000), (6, 100_000), (6, 0)] {
        let props = props(level).with_dict_size(1 << 16);
        for threads in [1, 4] {
            let make = || {
                let mut enc = XzEncoder::new(&props).expect("props");
                enc.set_block_size(block);
                enc.set_threads(threads);
                enc
            };
            let what = format!("level {level} block {block} threads {threads}");
            let mut enc = make();
            let source = Failing {
                data: data.clone(),
                bad: 250_000,
            };
            let r = enc.encode_at(&source, 0, 400_000, &mut Vec::new());
            assert_eq!(r, Err(Error::Read), "{what}");
            let own = enc.take_read_error().expect("the source's error");
            assert_eq!(own.kind(), io::ErrorKind::TimedOut, "{what}");
            assert!(enc.take_read_error().is_none());
            // Over: nothing more can be written to a stream cut short.
            let r = enc.encode_at(&source, 0, 10, &mut Vec::new());
            assert_eq!(r, Err(Error::Param), "{what}");

            let mut enc = make();
            let r = enc.encode_at(data.as_slice(), 1, 400_000, &mut Vec::new());
            assert_eq!(r, Err(Error::Truncated), "{what}");
            assert!(enc.take_read_error().is_none(), "{what}");

            let mut enc = make();
            let r = enc.encode_at(data.as_slice(), 2, u64::MAX, &mut Vec::new());
            assert_eq!(r, Err(Error::Param), "{what}");
            // Nothing was written, so the stream can still be.
            let mut out = Vec::new();
            enc.encode_at(data.as_slice(), 0, 400_000, &mut out)
                .expect("a range that is there");
            assert_eq!(drain(XzReader::new(&out[..])), (data.clone(), None));

            let mut enc = make();
            enc.push(b"begun").expect("push");
            let r = enc.encode_at(data.as_slice(), 0, 10, &mut Vec::new());
            assert_eq!(r, Err(Error::Param), "{what}");
        }
    }
}

/// A block that has been pushed and waits for the rest of its batch has
/// started the stream as much as one that has been written.
#[test]
fn a_queued_block_starts_the_stream() {
    let data = mixed(150_000);
    // Level 1 reads blocks through its window, level 6 copies them.
    for level in [1, 6] {
        let props = props(level).with_dict_size(1 << 16);
        let make = || {
            let mut enc = XzEncoder::new(&props).expect("props");
            enc.set_block_size(50_000);
            enc.set_threads(4);
            enc
        };
        let mut enc = make();
        enc.push(&data[..50_000]).expect("push");
        let mut out = Vec::new();
        let r = enc.encode_at(&data[50_000..], 0, 100_000, &mut out);
        assert_eq!(r, Err(Error::Param), "level {level}");
        assert!(out.is_empty(), "level {level}");
        assert_eq!(enc.set_check(CheckType::None), Err(Error::Param));
        assert_eq!(enc.set_filters(&[]), Err(Error::Param));

        // Refused, and nothing lost: the pushes go on.
        enc.push(&data[50_000..]).expect("push");
        enc.finish().expect("finish");
        assert!(enc.take_output() == pushed(&data, make), "level {level}");
    }
}
