//! The LZMA2 encoder: bit-exactness against the reference, and round trips
//! back through this crate's own LZMA2 decoders.
//!
//! The reference side needs `cargo xtask lzma-util`, exactly as
//! `tests/lzma_parity.rs` does, and skips with a message when it is missing
//! unless `LZMA_TURBO_LZMA_UTIL_REQUIRE` is set.

#![cfg(all(feature = "std", feature = "enc"))]

mod corpus;

use std::{
    io::{Read, Write},
    process::Command,
};

use corpus::{corpus, max_len, mixed, tempdir, tool};
use lzma_turbo::{Lzma2Encoder, Lzma2Reader, Lzma2Writer, LzmaEncProps, MatchFinderKind};

/// The arguments `lzma2-oracle` takes, in its order.
fn oracle_args(props: &LzmaEncProps) -> Vec<String> {
    let n = props.normalized();
    [
        n.level,
        n.bt_mode,
        n.num_hash_bytes,
        n.lc,
        n.lp,
        n.pb,
        n.fb,
        n.dict_size,
    ]
    .iter()
    .map(u32::to_string)
    .collect()
}

fn settings() -> Vec<LzmaEncProps> {
    let mut out = Vec::new();
    for level in [0, 1, 5, 6, 9] {
        out.push(LzmaEncProps::new().with_level(level));
    }
    for kind in [
        MatchFinderKind::Hc4,
        MatchFinderKind::Hc5,
        MatchFinderKind::Bt2,
        MatchFinderKind::Bt3,
        MatchFinderKind::Bt4,
        MatchFinderKind::Bt5,
    ] {
        out.push(
            LzmaEncProps::new()
                .with_level(6)
                .with_match_finder(kind)
                .with_dict_size(1 << 18),
        );
    }
    // lc + lp must stay within LZMA2's limit of 4.
    for (lc, lp, pb) in [(0, 0, 0), (0, 4, 0), (4, 0, 4), (2, 2, 1)] {
        out.push(
            LzmaEncProps::new()
                .with_level(5)
                .with_lclppb(lc, lp, pb)
                .with_dict_size(1 << 16),
        );
    }
    out
}

#[test]
fn lzma2_round_trips_through_the_decoder() {
    for props in settings() {
        for (name, src) in corpus() {
            let mut enc = Lzma2Encoder::new(&props).expect("encoder");
            let encoded = enc.encode_to_vec(&src).expect("encode");
            let mut reader =
                Lzma2Reader::new(std::io::Cursor::new(&encoded), enc.properties()).expect("reader");
            let mut out = Vec::new();
            reader.read_to_end(&mut out).expect("decode");
            assert!(out == src, "round trip lost bytes on {name}");
        }
    }
}

/// A minimum chunk saving changes which chunks are stored and nothing else:
/// the stream still decodes to the input, at any threshold, on one thread
/// and on several, and a threshold nothing can meet stores every chunk.
/// An encoder given the chunk settings after it was built writes what one
/// built with them writes, and stops when they are taken away again.
#[test]
fn lzma2_chunk_settings_follow_set_props() {
    let base = LzmaEncProps::new().with_level(1);
    for (name, src) in corpus() {
        for props in [
            base.with_min_chunk_saving(1000),
            base.with_min_chunk_saving(10).with_flat_chunk_skip(true),
        ] {
            let plain = Lzma2Encoder::new(&base)
                .expect("encoder")
                .encode_to_vec(&src)
                .expect("encode");
            let fresh = Lzma2Encoder::new(&props)
                .expect("encoder")
                .encode_to_vec(&src)
                .expect("encode");
            let mut reused = Lzma2Encoder::new(&base).expect("encoder");
            reused.set_props(&props).expect("set_props");
            assert!(
                reused.encode_to_vec(&src).expect("encode") == fresh,
                "{name}: on"
            );
            reused.set_props(&base).expect("set_props");
            assert!(
                reused.encode_to_vec(&src).expect("encode") == plain,
                "{name}: off"
            );
        }
    }
}

#[test]
fn lzma2_with_a_minimum_chunk_saving_round_trips() {
    let decode = |encoded: &[u8], prop: u8| {
        let mut reader = Lzma2Reader::new(std::io::Cursor::new(encoded), prop).expect("reader");
        let mut out = Vec::new();
        reader.read_to_end(&mut out).expect("decode");
        out
    };
    for base in [1, 5].map(|level| LzmaEncProps::new().with_level(level)) {
        for (name, src) in corpus() {
            let mut plain = Lzma2Encoder::new(&base).expect("encoder");
            let sdk = plain.encode_to_vec(&src).expect("encode");
            let mut last = sdk.len();
            for per_mille in [1, 50, 500, 1000] {
                let props = base.with_min_chunk_saving(per_mille);
                let mut enc = Lzma2Encoder::new(&props).expect("encoder");
                let encoded = enc.encode_to_vec(&src).expect("encode");
                assert!(
                    decode(&encoded, enc.properties()) == src,
                    "{name} at {per_mille}"
                );
                assert!(
                    encoded.len() >= last,
                    "{name}: a higher bar made it smaller"
                );
                last = encoded.len();
                if per_mille == 1000 {
                    let mut at = 0;
                    while encoded[at] != 0 {
                        assert!(encoded[at] <= 2, "{name}: a chunk was compressed");
                        let len = u16::from_be_bytes([encoded[at + 1], encoded[at + 2]]);
                        at += 3 + usize::from(len) + 1;
                    }
                    assert_eq!(at + 1, encoded.len(), "{name}");
                }

                let (prop, threaded) =
                    lzma_turbo::encode_lzma2_mt(&src, &props, 1 << 20, 3).expect("encode");
                assert!(
                    decode(&threaded, prop) == src,
                    "{name} at {per_mille}, threaded"
                );
            }
        }
    }
}

/// Skipping chunks that look like the stored ones before them loses no
/// bytes, whether the input is all noise, noise around text, or the same
/// noise twice, and stores noise in about its own length.
#[test]
fn lzma2_with_the_flat_chunk_skip_round_trips() {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut random = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    };
    let all_noise = random(3 << 20);
    let mut around_text = random(1 << 20);
    around_text.extend(b"ember vale ".iter().cycle().take(1 << 20));
    around_text.extend(random((1 << 20) + 4099));
    let mut twice = random(2 << 20);
    twice.extend_from_within(..);

    for level in [1, 5] {
        for bar in [0, 10] {
            let props = LzmaEncProps::new()
                .with_level(level)
                .with_min_chunk_saving(bar)
                .with_flat_chunk_skip(true);
            for (name, src) in [
                ("noise", &all_noise),
                ("text", &around_text),
                ("twice", &twice),
            ] {
                let mut enc = Lzma2Encoder::new(&props).expect("encoder");
                let one = enc.encode_to_vec(src).expect("encode");
                let (prop, many) =
                    lzma_turbo::encode_lzma2_mt(src, &props, 1 << 20, 3).expect("encode");
                let (_, alone) =
                    lzma_turbo::encode_lzma2_mt(src, &props, 1 << 20, 1).expect("encode");
                assert!(many == alone, "{name}: the thread count changed the bytes");
                for (encoded, prop) in [(&one, enc.properties()), (&many, prop)] {
                    let mut out = Vec::new();
                    Lzma2Reader::new(std::io::Cursor::new(encoded), prop)
                        .expect("reader")
                        .read_to_end(&mut out)
                        .expect("decode");
                    assert!(&out == src, "{name} at level {level}, bar {bar}");
                    assert!(
                        encoded.len() < src.len() + (src.len() >> 10) + 16,
                        "{name} at level {level}, bar {bar}: {} from {}",
                        encoded.len(),
                        src.len()
                    );
                }
            }
            let mut enc = Lzma2Encoder::new(&props).expect("encoder");
            let text = enc.encode_to_vec(&around_text).expect("encode");
            assert!(
                text.len() < (2 << 20) + (1 << 16),
                "the text was not compressed"
            );
        }
    }
}

#[test]
fn lzma2_rejects_lc_plus_lp_above_four() {
    let props = LzmaEncProps::new().with_lclppb(4, 1, 2);
    assert!(Lzma2Encoder::new(&props).is_err());
    assert!(Lzma2Encoder::new(&LzmaEncProps::new().with_lclppb(4, 0, 2)).is_ok());
}

#[test]
fn lzma2_matches_the_reference_encoder() {
    let Some(oracle) = tool("lzma2-oracle") else {
        return;
    };
    let dir = tempdir("lzma2-parity");
    let src_path = dir.join("in.bin");
    let ref_path = dir.join("ref.lzma2");

    let settings = settings();
    let mut compared = 0usize;
    for (name, src) in corpus() {
        std::fs::write(&src_path, &src).unwrap();
        for props in &settings {
            let status = Command::new(&oracle)
                .args(oracle_args(props))
                .arg(&src_path)
                .arg(&ref_path)
                .status()
                .expect("run the reference LZMA2 encoder");
            assert!(status.success(), "reference failed on {name}");

            let mut enc = Lzma2Encoder::new(props).expect("encoder");
            enc.set_data_size(src.len() as u64);
            let mut got = vec![enc.properties()];
            let mut input = lzma_turbo::SliceStream::new(&src);
            enc.encode(&mut input, &mut got).expect("encode");

            let expected = std::fs::read(&ref_path).unwrap();
            assert!(
                expected == got,
                "not bit-exact on {name}: reference {} bytes, ours {} bytes",
                expected.len(),
                got.len()
            );
            compared += 1;
        }
    }
    assert!(compared > 0);
    eprintln!("compared {compared} LZMA2 streams against the reference");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Lzma2Writer` holds its input up to the dictionary and streams past it,
/// and either way writes what a one-shot encode of the whole input writes:
/// past the dictionary the data size no longer reaches the bytes. The
/// two-thread match finder takes the streamed input across threads too.
#[test]
fn lzma2_writer_streams_the_one_shot_bytes() {
    let base = LzmaEncProps::new().with_level(1).with_dict_size(1 << 18);
    let dict = base.normalized().dict_size as usize;
    let data = mixed(0x5eed_0006, (3 << 20).min(max_len()));
    let bt_mt = LzmaEncProps::new()
        .with_level(5)
        .with_dict_size(1 << 18)
        .with_num_threads(2);
    for (props, what) in [(base, "hc4"), (bt_mt, "bt4, two finder threads")] {
        for len in [0, 1000, dict, dict + 1, data.len()] {
            let len = len.min(data.len());
            let mut w = Lzma2Writer::new(Vec::new(), &props).expect("writer");
            for chunk in data[..len].chunks(65_521) {
                w.write_all(chunk).expect("write");
            }
            let streamed = w.finish().expect("finish");
            let want = Lzma2Encoder::new(&props)
                .expect("encoder")
                .encode_to_vec(&data[..len])
                .expect("encode");
            assert!(streamed == want, "{what}, {len} bytes");
        }
    }
}

/// A sink that, while armed, refuses every third write, and takes only part
/// of the others.
struct Flaky {
    out: Vec<u8>,
    calls: usize,
    armed: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Write for Flaky {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.calls += 1;
        if self.armed.get() && self.calls.is_multiple_of(3) {
            return Err(std::io::Error::other("refused"));
        }
        let n = buf.len().min(4000);
        self.out.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `Write` says an error means none of the buffer was written, so a caller
/// may retry the same bytes. The writer used to take them into the encoder
/// and only then fail to pass the output on, so the retry compressed them
/// twice; and a refused write lost the output it was carrying.
///
/// The sink is refused only while input goes in, and some output is certain
/// to come back then whatever the threads' timing: the input channel holds
/// two chunks, so the last writes wait on the encoder having read, and so
/// having written, most of four megabytes.
#[test]
fn lzma2_writer_takes_nothing_from_a_write_that_fails() {
    let props = LzmaEncProps::new().with_level(1).with_dict_size(1 << 16);
    let data = mixed(0x5eed_0007, (4 << 20).min(max_len()));
    let armed = std::rc::Rc::new(std::cell::Cell::new(true));
    let mut w = Lzma2Writer::new(
        Flaky {
            out: Vec::new(),
            calls: 0,
            armed: std::rc::Rc::clone(&armed),
        },
        &props,
    )
    .expect("writer");
    let mut refused = 0;
    for chunk in data.chunks(10_000) {
        loop {
            match w.write(chunk) {
                Ok(n) => {
                    assert_eq!(n, chunk.len(), "a short write");
                    break;
                }
                Err(_) => refused += 1,
            }
        }
    }
    while w.flush().is_err() {
        refused += 1;
    }
    armed.set(false);
    let prop = w.properties();
    let sink = w.finish().expect("finish");
    assert!(refused > 0, "the sink never refused a write");
    let mut back = Vec::new();
    Lzma2Reader::new(std::io::Cursor::new(&sink.out), prop)
        .expect("reader")
        .read_to_end(&mut back)
        .expect("decode");
    assert!(back == data, "the retried writes changed the stream");
}
