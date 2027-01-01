//! A report of what this crate decodes and encodes, for comparing a
//! WebAssembly build with the native one.
//!
//! It reads every `.xz` and `.lzma` stream in a fixture directory, in name
//! order, and prints one line each: the decoded length and its SHA-256, or
//! the refusal a caller would see. With the `enc` feature it then encodes
//! each `src_*.bin` to `.xz` and to `.lzma` and prints the SHA-256 of the
//! encoded bytes, which the encoder guarantees are the same on every
//! platform, and does the same through the threaded encoders and decoders,
//! which run on the calling thread where no other can be started. Nothing is delegated to a host: the checks are computed in the
//! module, so the program runs under a plain `wasmtime` or Node.
//!
//! CI builds it natively and for `wasm32-wasip1`, `wasm32-wasip2` and
//! `wasm32-unknown-emscripten`, and requires every report to equal the
//! native one byte for byte.
//!
//! Build (the feature set every lane uses):
//!   cargo build --release -p lzma-turbo --no-default-features \
//!     --features std,asm,crc,native-crypto,xz,enc \
//!     --target wasm32-wasip2 --example wasm_portable_check
//!
//! Run:
//!   wasmtime run --dir tests/data::/fixtures wasm_portable_check.wasm /fixtures

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use lzma_turbo::crypto::Sha256;
use lzma_turbo::{LzmaReader, XzReader};

fn fingerprint(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hash = Sha256::new();
    for chunk in bytes.chunks(4096) {
        hash.update(chunk);
    }
    let mut text = String::with_capacity(64);
    for byte in hash.finalize() {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The fixture names with this extension, sorted: directory order differs
/// between hosts and the report must not.
fn names(root: &Path, extension: &str) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        if Path::new(name).extension().is_some_and(|e| e == extension) {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn decoded(result: std::io::Result<Vec<u8>>) -> String {
    match result {
        Ok(bytes) => format!("{} bytes sha256 {}", bytes.len(), fingerprint(&bytes)),
        Err(error) => format!("refused: {error}"),
    }
}

fn decode_xz(stream: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    XzReader::new(stream).read_to_end(&mut out)?;
    Ok(out)
}

fn decode_lzma(stream: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    LzmaReader::new(stream)?.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(feature = "enc")]
fn encode_rows(root: &Path, lines: &mut Vec<String>) -> std::io::Result<()> {
    use lzma_turbo::xz::CheckType;
    use lzma_turbo::{LzmaEncProps, encode_lzma_alone, encode_xz};

    for name in names(root, "bin")? {
        let source = std::fs::read(root.join(&name))?;
        for level in [1, 6] {
            let props = LzmaEncProps::new()
                .with_level(level)
                .with_dict_size(1 << 20);
            let xz = match encode_xz(&source, &props, CheckType::Crc64, 1 << 16) {
                Ok(bytes) => format!("{} bytes sha256 {}", bytes.len(), fingerprint(&bytes)),
                Err(error) => format!("refused: {error}"),
            };
            lines.push(format!("encode | {name} | level {level} | xz | {xz}"));
            let lzma = match encode_lzma_alone(&source, &props) {
                Ok(bytes) => format!("{} bytes sha256 {}", bytes.len(), fingerprint(&bytes)),
                Err(error) => format!("refused: {error}"),
            };
            lines.push(format!("encode | {name} | level {level} | lzma | {lzma}"));
        }
        lines.push(format!("threads | {name} | {}", threaded(&source)?));
    }
    Ok(())
}

/// A source read by position, which worker threads can share.
#[cfg(feature = "enc")]
struct Held(Vec<u8>);

#[cfg(feature = "enc")]
impl lzma_turbo::ReadAt for Held {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.0.as_slice().read_at(buf, offset)
    }
}

/// A round trip that asks for threads at every step, from input that is
/// handed over and from input that is read by position.
#[cfg(feature = "enc")]
fn threaded(source: &[u8]) -> std::io::Result<String> {
    use lzma_turbo::xz::CheckType;
    use lzma_turbo::{
        DrainStatus, Lzma2AdaptiveDecoder, Lzma2Encoder, Lzma2MtOptions, Lzma2ParallelDecoder,
        Lzma2ParallelReader, LzmaEncProps, MatchFinderKind, XzEncoder, XzOptions, XzParallelReader,
        encode_lzma_alone, encode_xz_mt,
    };
    use std::io::Cursor;
    use std::sync::Arc;

    let props = LzmaEncProps::new()
        .with_dict_size(1 << 16)
        .with_num_threads(2);
    let lzma = encode_lzma_alone(source, &props)?;
    // BT3 is the one finder whose matches near the end of the
    // input depend on whether threads were asked for.
    let bt3 = props.with_match_finder(MatchFinderKind::Bt3);
    let bt3 = encode_lzma_alone(source, &bt3)?;
    let xz = encode_xz_mt(source, &props, CheckType::Crc64, 1 << 16, &[], 4)?;
    let mut encoder = Lzma2Encoder::new(&props)?;
    encoder.set_block_size(1 << 16);
    encoder.set_threads(4);
    let lzma2 = encoder.encode_to_vec(source)?;

    let len = source.len() as u64;
    let mut lzma2_at = Vec::new();
    encoder.encode_at(source, 0, len, &mut lzma2_at)?;
    // The binary tree compresses a copy of a short block. The hash chains of
    // the low levels have a window anyway, so there each block is read by the
    // thread that compresses it.
    let fast = props.with_level(1);
    let long = source.repeat(16);
    let mut xz_at = true;
    for (input, props, block_size) in [(source, props, 1 << 16), (&long, fast, 1 << 19)] {
        let mut xz_encoder = XzEncoder::new(&props)?;
        xz_encoder.set_check(CheckType::Crc64)?;
        xz_encoder.set_block_size(block_size);
        xz_encoder.set_threads(4);
        let mut out = Vec::new();
        xz_encoder.encode_at(input, 0, input.len() as u64, &mut out)?;
        xz_at &= out == encode_xz_mt(input, &props, CheckType::Crc64, block_size, &[], 4)?;
    }

    let mut from_xz = true;
    for verified in [false, true] {
        let options = XzOptions::default()
            .with_threads(4)
            .with_verified_output(verified);
        let mut out = Vec::new();
        XzParallelReader::with_options(Cursor::new(&xz), options.clone())?.read_to_end(&mut out)?;
        from_xz &= out == source;
        let mut out = Vec::new();
        XzParallelReader::with_source(Arc::new(Held(xz.clone())), 0, xz.len() as u64, options)?
            .read_to_end(&mut out)?;
        from_xz &= out == source;
    }
    let options = Lzma2MtOptions {
        threads: 4,
        ..Lzma2MtOptions::default()
    };
    let mut from_lzma2 = Vec::new();
    Lzma2ParallelReader::new(Cursor::new(lzma2.clone()), encoder.properties(), &options)?
        .read_to_end(&mut from_lzma2)?;
    let packed = lzma2.len() as u64;
    let mut from_lzma2_at = Vec::new();
    Lzma2ParallelDecoder::new(encoder.properties(), &options)?.decode_at(
        lzma2.as_slice(),
        0,
        packed,
        &mut from_lzma2_at,
    )?;
    let mut decoder = Lzma2AdaptiveDecoder::new(encoder.properties(), &options)?;
    decoder.set_source(Arc::new(Held(lzma2.clone())), 0, packed, 4096)?;
    // The pieces carry their offsets, and need not come in order.
    let mut from_lzma2_source = vec![0; source.len()];
    let mut decoded = 0;
    while decoder.drain(|offset, bytes| {
        let start = offset as usize;
        from_lzma2_source[start..start + bytes.len()].copy_from_slice(bytes);
        decoded += bytes.len();
    })? != DrainStatus::Finished
    {
        decoder.wait_for_worker();
    }
    Ok(format!(
        "lzma {} bt3 {} xz {} lzma2 {} by position {} {} read back {} {} {} {}",
        fingerprint(&lzma),
        fingerprint(&bt3),
        fingerprint(&xz),
        fingerprint(&lzma2),
        xz_at,
        lzma2_at == lzma2,
        from_xz,
        from_lzma2 == source,
        from_lzma2_at == source,
        decoded == source.len() && from_lzma2_source == source
    ))
}

fn report(root: &Path) -> std::io::Result<Vec<String>> {
    let mut lines = Vec::new();
    for name in names(root, "xz")? {
        let stream = std::fs::read(root.join(&name))?;
        lines.push(format!("decode | {name} | {}", decoded(decode_xz(&stream))));
    }
    for name in names(root, "lzma")? {
        let stream = std::fs::read(root.join(&name))?;
        lines.push(format!(
            "decode | {name} | {}",
            decoded(decode_lzma(&stream))
        ));
    }
    #[cfg(feature = "enc")]
    encode_rows(root, &mut lines)?;
    Ok(lines)
}

fn main() {
    let root = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/fixtures"));
    let lines = match report(&root) {
        Ok(lines) => lines,
        Err(error) => {
            eprintln!("wasm_portable_check: {}: {error}", root.display());
            std::process::exit(2);
        }
    };
    let mut stdout = std::io::stdout();
    for line in &lines {
        let _ = writeln!(stdout, "{line}");
    }
    let _ = writeln!(stdout, "rows={}", lines.len());
    // Flush explicitly rather than rely on exit-time flushing: the report is
    // the result.
    let _ = stdout.flush();
}
