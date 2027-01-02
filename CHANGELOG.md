# Changelog

**Test infrastructure (2026-12-04).** The interoperability suite now uses
[XZ Utils 5.8.5](https://github.com/tukaani-project/xz/releases/tag/v5.8.5)
and its 80 decoder fixtures. The reference CLI includes the optional LZMA end
marker fix for chunked input reported in
[tukaani-project/xz#260](https://github.com/tukaani-project/xz/issues/260).
Vector generation verifies both the CLI and liblzma versions and ignores
per-user XZ options so local settings cannot change the committed fixtures.

## 0.12.7 - unreleased

`ReaderMemory` carries the dictionary, the probability table and the input
buffer of a finished `Lzma2Reader` or `LzmaReader` to the next one, for
callers that decode many short streams. `Lzma2Reader::with_memory` and
`LzmaReader::with_props_and_memory` start on it, and `into_memory` on either
hands it back. The output and the errors are those of a reader with new
buffers. The memory limit is held against the buffers as they are, and one
larger than the stream needs is released when it does not fit.

`Lzma2AdaptiveDecoder::set_source` takes a source that can be read at any
offset in place of fed input. Each run is read by the thread decoding it, a
piece at a time, so a thread holds its run's output and one piece instead of
the whole run packed and unpacked, and a memory limit admits runs by that.
`take_read_error` hands back the source's own error. Fed input behaves as it
did.

An error in a run `Lzma2AdaptiveDecoder` decodes on the calling thread, a
failed read included, is reported after the output of the runs before it that
workers still have, as a worker's error is. With `drain_upto` either is
reported once the block a call stopped inside has been handed over in full.

`Lzma2AdaptiveDecoder::set_dictionary_charged` counts the dictionary of runs
decoded on the calling thread against the memory limit from when it is first
needed, so that runs decoded by workers have the whole limit until then. Fed
input is taken only up to what the dictionary leaves of the limit. Off by
default.

`Lzma2Encoder::encode_at` encodes a range of a source that can be read at any
offset. Each block thread reads its own block through the match finder's
window while compressing it, where `encode_mt` first copies the whole block.
The output is that of `encode_to_vec`. `mem_usage_per_thread_at` is the memory
estimate for it, and `take_read_error` hands back the source's own error.

The xz decoders carry their buffers from block to block. `XzReader` keeps its
dictionary and probability table across blocks and streams, releasing a
dictionary larger than `XzOptions::memory_limit`, and the block workers keep
their probability tables. `XzReader::with_memory` and `into_memory` hand a
`ReaderMemory` on to another reader, as `Lzma2Reader` and `LzmaReader` do.

`XzParallelReader::with_source` decodes an `.xz` file in a range of a source
that can be read at any offset. Each worker reads its own block, at most
256 KiB at a time, so no packed block is held, and a memory limit admits
threads by that. The output and the format errors are those of
`with_options`.

`XzEncoder::encode_at` writes a range of a source that can be read at any
offset as a whole `.xz` stream. Each block thread reads its own block through
the match finder's window where that is estimated to take less memory than
holding a copy of the block, and the blocks are copied otherwise and with
filters. The output is that of `push` and `finish`. `take_read_error` hands
back the source's own error.

`XzEncoder::set_check`, `set_filters` and `encode_at` return `Error::Param`
once a whole block has been pushed, also while it waits for the rest of its
parallel batch.

`encode_xz` and `encode_xz_mt` compress unfiltered blocks from the caller's
slice instead of copying each one first. The output is unchanged.

On WebAssembly, a guest that cannot start a thread now runs the threaded
encoders and decoders on the calling thread, with the same data. Asking
for threads there panicked in the encoders, and `XzParallelReader`,
`XzAdaptiveDecoder` and `Lzma2ParallelReader` refused valid streams.

The WebAssembly decoder copies matches of eight bytes or more a word at a
time, and the encoder takes distance slots from a leading-zero count
instead of a 16 KiB table. Without SIMD128, the binary-tree match finder
also compares matches with the bounded word reads the SIMD128 build uses.
Without SIMD128, `.xz` decodes took 18.75 to 17.98 ms for 2.8 MB of text
(7/7 pairs) and 5.71 to 4.78 ms for 2 MB of short repeats (7/7). Level 5
encodes of a repeating 64 KiB block took 124 to 117 ms (15/15 pairs), and
the same text took 6.5% fewer instructions in wasmtime 47. With SIMD128,
decoding the text took 18.69 to 17.53 ms (9/11) and encoding was unchanged.
Times are from Node 26 on M5 Max. The encoded bytes are unchanged.

## 0.12.6 - 2026-12-26

Use crc-turbo 2 for CRC-32 and CRC-64/XZ, including its vector path for long
inputs on WebAssembly with SIMD128. The `crc` feature remains optional.

On WebAssembly with SIMD128, long LZMA matches at distances 1–15 repeat
the previous pattern in 16-byte groups. The Delta decoder also uses those
groups for short distances, adding each lane's prefix sum to its history.
In Chromium 151 on M5 Max, whole XZ decodes took 3.30 to 1.60 ms for a
4 MiB mix of short repeats and 48.3 to 45.9 ms for a 4 MiB binary filtered
at distance three. Each comparison used 15 alternating pairs.

The WebAssembly SIMD128 Delta decoder also keeps distances 16–31 in
registers. Against 0.12.5, complete XZ decodes of eight-channel PCM fell
from 2.68 to 2.52 ms at distance 16 and from 4.72 to 4.55 ms at distance
24 (15 alternating pairs, Chromium 151 on M5 Max).

The WebAssembly SIMD128 encoder computes four hash-chain keys together,
uses bounded word reads for short tree comparisons and writes four
consecutive full-length matches in three vector stores. Over 12
interleaved rounds against 0.12.5 in Chromium 151 on M5 Max, median
LZMA2 encode time on 2 MiB of repeated JavaScript fell 15.5% at level 3
and 7.8% at level 6. At level 6, mixed short repeats took 20.1% less
time and a single repeated byte took 38.2% less.

The ARM64 BCJ filter converts four instructions at a time on WebAssembly
with SIMD128, including BL and ADRP. The scalar tail handles the remaining
whole instructions and leaves incomplete instructions untouched.

## 0.12.5 - 2026-12-23

Two opt-in LZMA2 encoder settings for input that barely compresses. Both are
off by default, and the default output is unchanged.

- `LzmaEncProps::with_min_chunk_saving(per_mille)` stores a chunk unless
  compressing it saves more than that many thousandths of its size. A stored
  chunk decodes at the speed of a copy.
- `LzmaEncProps::with_flat_chunk_skip(true)` stores chunks without trying to
  compress them once two in a row were stored and the next look the same,
  trying one in sixteen anyway. A skipped chunk that repeats earlier data is
  stored too, so the output can be larger than without it.

With either set the output is ordinary LZMA2 but not the SDK's bytes.

- Linux ARM64 uses the assembly binary-tree walk that macOS ARM64 already
  used, in place of the portable one. The output is unchanged.
- On Linux the decoder asks for huge pages for its dictionary, as the
  encoder does for its tables. It is advice: a system without transparent
  huge pages ignores it.

## 0.12.4 - 2026-12-16

- 32-bit x86 uses the same BCJ conversion loops as x86-64.

## 0.12.3 - 2026-12-16

32-bit targets. Nothing changes on a 64-bit target, and no public item
changed.

- With no memory limit set, the parallel LZMA2 and `.xz` decoders on a 32-bit
  target plan their workers for 1 GiB, as 7-Zip's decoders do
  (`sizeof(size_t) << 28`). The limit only narrows the parallel decode: what
  no worker has room for is decoded on one thread, never refused. A limit the
  caller sets is used as given.
- A block or run whose declared size does not fit `usize` is decoded on one
  thread in its dictionary. `XzParallelReader` plans a stream with such a
  block on one thread, and refuses it with `MemoryLimit` only where it would
  have to hold the block whole.
- The encoder's default dictionary at levels 7 to 9 is 64 MiB on a 32-bit
  target, as in 7-Zip (`sizeof(size_t) / 2`).
- The match finder returns `Error::Alloc` for a table whose size does not fit
  the address space, where the count could wrap on a 32-bit target.
- A block size near `u64::MAX` no longer overflows the encoder's thread
  planning.
- An encoder whose match finder cannot be built reports its memory per
  thread as `u64::MAX`, not the finder's share of nothing, so a memory limit
  leaves it one thread.
- Raise the crc-turbo requirement to 1.13.0, whose CRC-32 and CRC-64 use the
  CRC32 and PMULL instructions on 32-bit ARM.

## 0.12.2 - 2026-11-30

- The minimum supported Rust version is 1.95, down from 1.97.1. No code
  changed.

## 0.12.1 - 2026-11-20

Bounds on what hostile input can make a decoder hold or redo. Output bytes,
checksums and reported positions are unchanged for every valid stream; no
public item changed.

- The adaptive `.xz` decoder never hands a block over the memory limit to a
  worker, the first one included: such a block is decoded on the calling
  thread, as later ones already were.
- The `.xz` index of every stream in a file is charged against one memory
  budget as it is read, its records counted before they are allocated, so a
  file of many streams cannot hold more index than the limit allows.
- The adaptive `.xz` decoder reads an index fed in small pieces once, not
  once per piece, and returns the same error however the index is split.
- After a check failure or any other error, `XzReader` and the adaptive `.xz`
  decoder return that error again on every later call instead of decoding
  on or panicking.
- Every `.xz` block shares the caller's checksum split table rather than
  copying it.
- The memory limit is checked against the dictionary a block really
  allocates, which LZMA2 rounds up, not the size the header states.
- `bcj2::decode_to_vec` refuses an original size its streams cannot fill
  before allocating it, and an allocation failure is an error.
- The raw LZMA2 run scanner and the adaptive LZMA2 decoder queue at most
  4,096 runs ahead of those taken; `Lzma2RunScanner::feed` stops before the
  control byte that would close one more and goes on from there on the next
  call, so its return value says how much was walked.
- The threaded raw LZMA2 decoder hands a block whose input passes the
  planner's allowance (a block and a sixteenth) to the single-threaded tail
  instead of reading more input for it.
- The adaptive LZMA2 decoder charges each input piece about a hundred bytes
  of bookkeeping besides its bytes, so a stream fed a byte at a time is held
  to the limit; a piece exactly the size of the memory limit no longer fits.

## 0.12.0 - 2026-11-09

- The threaded raw LZMA2 decoders take a `WindowBacking` too, so a stream
  whose buffers are over the in-RAM limit decodes on caller memory at the
  thread count the caller set: `Lzma2ParallelDecoder::with_window` (for both
  `decode` and `decode_at`), `Lzma2ParallelReader::with_window` and
  `with_checksums_and_window`, `Lzma2AdaptiveDecoder::with_window`, and the
  positional `run::Lzma2RunDecoder::with_window`. Each worker asks the
  allocator for one buffer over the limit and keeps it for its next block or
  run; it goes back when the worker retires or the decoder drops.
  `max_windows()` says how many can be alive at once: the thread count, one
  more for the adaptive decoder's chase, and one for a run decoder. The
  limit and the ceiling apply to each worker's buffer, which holds a block or
  a run rather than only the dictionary.
- What a worker may be lent is bounded by the dictionary:
  `Lzma2Decoder::max_worker_window_len`, four times the dictionary held to
  between 1 MiB and 256 MiB, or the dictionary when larger (256 MiB for a
  64 MiB or 256 MiB dictionary, 1 GiB for 1 GiB, 1.5 GiB for 1.5 GiB; each
  of 7-Zip's threaded blocks fits). A block or run longer than that, or over
  the ceiling, is never asked for: it decodes on the single-threaded path,
  whose buffer is the dictionary alone, and `decode_at` gives back every
  window it holds before handing the stream over. The bytes lent at once
  are at most `max_windows()` times the bound.
- Lent buffers count nothing against the memory limit: `memory_estimate`,
  `Lzma2RunDecoder::memory_required_with_window` and the adaptive decoder's
  `dispatch_cost` count only what stays in RAM, so a limit that left one
  thread in RAM can keep more. `memory_required_with_window` refuses a ring
  over the ceiling as `with_window` does. The adaptive decoder's new
  `in_flight_ram_bytes` leaves lent output out; `in_flight_bytes` keeps its
  meaning, the work in the decoder, lent or not.
- `Lzma2ParallelReader` hands its output across in pieces of at most 1 MiB
  instead of copying whole blocks, so the reader's own heap is at most
  5 MiB, with or without a backing; before, it held up to five block copies
  (up to 1.25 GiB for 256 MiB blocks) that nothing counted. The new
  `Lzma2ParallelReader::memory_estimate` is the decoder's estimate plus
  those 5 MiB. Throughput is unchanged: 256 MiB with 32 MiB blocks reads in
  the same time at two and four threads, with 64 MiB less peak memory.
- An allocator failure fails the decode with its `io::ErrorKind` and is
  never retried on fewer threads or in RAM. The new `WindowAllocError`
  carries the allocator's own error: `WindowAllocError::from_io` takes it out
  of the `io::Error` from `decode`, `decode_at`, the reader and
  `Lzma2RunDecoder::with_window`, and `Lzma2AdaptiveDecoder::take_window_error`
  hands it back after the adaptive decoder fails with the new
  `Error::WindowAlloc`. A panic in the allocator fails the decode the same
  way, as an `Other` error, instead of unwinding through the decoder's
  threads. With no backing nothing changes.
- The xz decoders hand back the allocator's own error too, so every decoder
  that takes a `WindowBacking` does: `XzReader` and `XzParallelReader`
  inside the `io::Error` they return, for `WindowAllocError::from_io`, and
  `XzAdaptiveDecoder::take_window_error` after an
  `XzErrorKind::WindowAlloc`. `WindowAllocError::xz_error` gives the located
  `XzError`. Breaking: for that one failure the `io::Error` from the xz
  readers now carries a `WindowAllocError` rather than an `XzError`; its
  `io::ErrorKind` is unchanged, and a failed reader still returns the
  `XzError` on every later read.
- A block buffer shorter than its block is now an `InternalFailure` error in
  every build, not a debug assertion.
- `Lzma2Decoder::window_len`, `Lzma2Decoder::capped_window_len` and
  `LzmaProps::window_len` give the dictionary size a decoder allocates, the
  length a `WindowAllocator` is asked for.
- Breaking: `Lzma2ParallelDecoder` is no longer `Copy`, since it can hold a
  `WindowBacking`. It is still `Clone`.

## 0.11.0 - 2026-11-09

- A caller can put a large dictionary on memory of its own, a mapped
  scratch file for example, instead of RAM. A `WindowAllocator` hands out
  `WindowMemory`, and a `WindowBacking` pairs it with an in-RAM limit: a
  dictionary at or under the limit is allocated as before, and a bigger one
  is asked of the allocator and no longer counts against the memory limit.
  A ceiling, `WindowBacking::with_max_len` (4 GiB by default), refuses a
  bigger one with the memory-limit error without asking. The memory need
  not be zeroed. `LzmaReader::with_window`,
  `LzmaReader::with_props_and_window`, `Lzma2Reader::with_window` and
  `XzOptions::with_window` take one. The thread count stays the caller's:
  `XzParallelReader` and `XzAdaptiveDecoder` workers each ask for their own
  window for a block over the limit, so up to one per thread is alive at
  once, and `XzParallelReader::memory_estimate` counts only what stays in
  RAM. An allocator failure fails the decode with its `io::ErrorKind`, as
  `XzErrorKind::WindowAlloc` from the xz readers. The threaded LZMA2
  decoders take no backing and keep every buffer in RAM.
- Added `Lzma2ParallelDecoder::decode_at` and the `ReadAt` trait, for an LZMA2
  stream at a known offset in a source that can be read at any position (a
  file, a byte slice). Each worker reads its own run, found from the chunk
  headers, so no thread reads the stream for the others. `decode` reads every
  block in turn on one thread before the next block can start, and on a
  multi-block 7z archive that serial read was the longest stage of the decode.
  The output matches `decode` over the same stream. On a damaged stream it
  fails with `decode`'s error, having written every run before the damage,
  which can be more than `decode` writes. A stream it cannot split into runs,
  or that does not fit the memory limit, goes through `decode` from where the
  split stopped.
- `Lzma2ParallelDecoder` allocates its input buffers already zeroed rather than
  zeroing them afterwards, which takes a pass over every buffer off that serial
  read stage.

## 0.10.3 - 2026-11-08

- `XzParallelReader` returns its error again on every read after a
  malformed stream stops it. It used to report a clean end (`Ok(0)`) on the
  next read, which a caller that retries after an error would take for a
  whole file; `XzReader` already failed again. A source I/O error stays
  retryable, as before.
- The BT3 match finder held to one thread writes the SDK's single-threaded
  bytes again (#29). It ran the threaded finder's code inline, which adds the
  2-byte hash match only while four bytes are left rather than three, so the
  last few bytes of a stream could differ from the SDK's. The output was
  always valid; BT2, BT4 and BT5 were never affected.
- The decoder no longer reads its 20-byte input buffer through a pointer the
  call itself invalidates (#30). Miri reported this as undefined behaviour
  under Stacked Borrows. The decoder's reader tests now run in the Miri CI
  lane, each in its own job.
- Added `tests/advisories.rs`, built from hand-assembled `.xz` files, for the
  published LZMA and xz advisories that apply to this crate:
  - CVE-2026-14266 (7-Zip) and CVE-2025-31115 (liblzma's threaded decoder):
    chunks carrying more or less than the block header or index declares;
  - an index declaring a block no allocator could give;
  - CVE-2021-42374 (BusyBox unlzma): a block whose first chunk keeps the
    dictionary;
  - CVE-2026-34743 (liblzma): streams with no blocks, alone and between
    others;
  - CVE-2021-29482 (ulikunitz/xz): an index count longer than nine bytes;
  - CVE-2018-9251 and CVE-2018-14567 (libxml2): a failed reader keeps
    failing;
  - CVE-2021-28211 (EDK II): a `.lzma` stream longer than its header
    declares is refused, nothing past the declared size is handed out, and a
    retry fails again;
  - CVE-2025-58058 (ulikunitz/xz) and CVE-2017-18258 (libxml2): a `.lzma`
    header naming a huge dictionary is refused by the default limit before
    anything is allocated.

## 0.10.2 - 2026-10-20

- CRC-32 and CRC-64/XZ come from `crc-turbo` 1.11, the maintained fork of
  `crc-fast`, in place of `crc-fast` 1.10. The `crc` feature now enables
  `crc-turbo`; the `crc` module's API is unchanged and so are the checksums.
- The aarch64 guard that sent CRC-32 through `crc-fast`'s generic
  parameter-based calculator on cores without the CRC extension is removed.
  `crc-fast` ran its CRC-instruction fusion kernel without checking for that
  extension; `crc-turbo` checks it before choosing the kernel, so every CRC
  now goes through the library's own dispatch.
- On x86-64 CPUs that have VPCLMULQDQ without AVX-512 (AMD Zen 3, Intel Alder
  Lake through Arrow Lake), `crc-turbo` folds 256 bits at a time where
  `crc-fast` used its 128-bit SSE tier. `CRC_TURBO_TIER` pins the tier.
- `tools/wasm-conformance` requires `wasmtime` and `wasmtime-wasi` 48.0.7,
  which fixes RUSTSEC-2026-0378 (a panic lowering a host-created component
  stream) and RUSTSEC-2026-0379 (an aarch64 Cranelift `br_table` miscompile).
  `wasmtime` is a dependency of that test tool only and never reaches the
  published crate.

## 0.10.1 - 2026-10-17

- `Lzma2AdaptiveDecoder` no longer counts parked capacity as held. Since
  0.10.0 it parks finished output buffers and input pieces for reuse up to
  half its limit and charged them in `held_bytes()`, so a caller that gates
  its reads on `held_bytes()` saw parked buffers as committed memory and
  read the next run only after the last wave was handed over: under a
  memory limit that affords two runs, waves went 2, 1, 2, 1, 2 where 0.9.0
  fed 2, 2, 2, 2.
  - `held_bytes()` reports only what is in flight: input pieces not yet
    finished, runs out with workers, and runs landed but not yet handed
    over. The new `parked_bytes()` reports parked output buffers and
    finished input pieces waiting to be reused. The memory limit governs
    their sum, as before.
  - The decoder gives parked capacity back before it refuses input, holds
    back a run, or exceeds its limit: `set_memory_limit` sheds parked
    capacity at once when a lowered limit falls below the sum, and input
    refused for room first sheds parked output except the buffer the next
    dispatch reuses.
  - `dispatch_cost` is what a dispatch adds to `held_bytes()`: the run's
    unpacked size or the parked buffer it reuses, whichever is larger. It
    was what the dispatch added to held and parked together.
  - `AdaptiveLedger::peak_held_bytes` is the peak of held and parked
    together, the figure the limit governs.
- On Linux the encoder no longer aligns or advises huge pages for the match
  finder's window and hash and son tables when `Lzma2Encoder::set_data_limit`
  promises fewer than 8 MiB of input. With `MADV_HUGEPAGE`, the first byte
  written into each 2 MiB of a buffer faulted in all 2 MiB, so a small stream
  encoded with a large dictionary made far more of its tables resident than
  it touched. Larger limits and streams with no limit keep the huge pages,
  and a buffer kept from a small stream is advised when a larger one reuses
  it. A buffer kept from a large stream for a smaller one has the advice
  withdrawn with `MADV_NOHUGEPAGE`, so what the small stream first touches
  faults in base pages; it is kept rather than reallocated, and its padding
  stays inside what `mem_usage` reports. Output bytes are unchanged. Both take effect only when the caller sets
  a limit; a caller that sets none keeps today's padded window. For a stream
  of under about 1 MiB, the limit already shrank the window below the huge-page
  threshold.
- Bench harness: most of the gap between lzma-turbo's and xz's peak RSS on
  the single-stream decode rows (`decode/xz/p256`, `decode/lzma2-raw/p256`,
  `decode/xz-multi/p256x3`, `check/crc32`, `check/sha256`,
  `filter/decode/delta64`) was the harness, not the crate. A decode shot
  read its output 1 MiB at a time behind a 1 MiB `BufReader`, on top of the
  crate's own 64 KiB input buffer. It now reads 64 KiB at a time, as xz
  does, and hands the `xz` and raw `lzma2` readers the bare file. On an
  Apple M5 Max those rows peak at 10.3 MiB where they peaked at 11.3 MiB,
  against xz's 9.7 MiB. The crate's own allocation peak is 8,483,096 bytes
  before and after, the 8 MiB dictionary and 92 KiB. The remaining 0.6 MiB
  is outside the crate's heap.
- `XzParallelReader` decodes through the serial path when it comes down to
  one thread - asked for, all the memory limit affords, or a file of one
  block - and costs what `XzReader` does: the largest block's dictionary,
  clamped to the block, plus a 64 KiB input buffer and a probability table.
  It does so only when that costs no more than holding the largest block. A
  block header that leaves out the block's size, as a streaming `xz -9`
  writes it, asks for its whole dictionary, 64 MiB however small the block;
  such a file keeps the whole-block hold at one thread and fits every limit
  it fitted in 0.10.0. So does a stream of no blocks, which `xz` writes for
  empty input: holding it costs only the probability table, less than the
  serial reader's input buffer.
  It held a whole block's output until the block's check passed, which at
  one thread bought no speed and cost a buffer the size of the largest
  block. The hold is now an explicit opt-in, `XzOptions::verified_output`;
  without it a one-thread decode returns a block's bytes before its check is
  read and reports a failed check at the block's end. Decoded bytes are
  unchanged. On an Apple M5 Max, `decode/xz-par` at one thread peaks at
  10.4 MiB where it peaked at 26.6 MiB with 24 MiB blocks and 18.6 MiB with
  16 MiB blocks, against xz's 9.7 MiB, in the same time.
  - `XzParallelReader::memory_estimate()` at threads=1 drops to the serial
    decoder's figure where the serial path is taken, and is the 0.10.0
    figure where it is not. A caller that sizes a budget from it, or that expects
    construction to fail when one held block does not fit, sees a smaller
    estimate and a reader where it had an error. Weaver's
    `open_filesystem_xz_decoder` is one: its tests that a one-worker budget
    gets the parallel decoder at one thread, and that one byte less falls
    back to the sequential decoder, will take the parallel branch for the
    smaller budget when weaver takes this release. Set
    `with_verified_output(true)` to keep the 0.10.0 figures.
  - The estimate still grows with the thread count: one thread costs the
    serial figure or one worker, whichever is less, and more threads cost
    one worker each.

## 0.10.0 - 2026-10-16

- Breaking: every failure is a typed error of its own class, and an
  `io::Error` built from one carries it as the payload with the kind of
  its class, so `io::Error::downcast` gives it back.
  - `Error` gains `Truncated` (input ended before the stream did,
    `UnexpectedEof`) and `MemoryLimit { needed, limit }` (a reader's
    memory budget, `OutOfMemory`). The readers, `run_boundaries` and the
    parallel reader return them where they returned text errors or
    `CorruptData`. A stream that ends early is `Truncated` at every thread
    count: `LzmaReader` on a short header, and `Lzma2ParallelDecoder` and
    `Lzma2AdaptiveDecoder` on input that ends at a run boundary or before
    the end marker, used to say `CorruptData` or `UnexpectedEof` with no
    payload. A coordinator thread the system refuses to start is `Alloc`
    instead of a text error.
  - `Error::OutputEof` is removed; nothing produced it.
  - `Error::CorruptRun` and `Error::MemoryLimit`, and
    `XzErrorKind::MemoryLimit` and `XzErrorKind::TooMuchOutput`, are
    `#[non_exhaustive]`: match them with `..` and build them with
    `Error::corrupt_run`, `Error::memory_limit`, `XzErrorKind::memory_limit`
    and `XzErrorKind::too_much_output`. `XzError` is `#[non_exhaustive]`;
    build it with `XzError::at` or `XzError::in_block`.
  - `From<Error> for io::Error`: `Unsupported` for `UnsupportedProps`,
    `InvalidData` for corrupt data, `UnexpectedEof` for truncation,
    `OutOfMemory` for `Alloc` and `MemoryLimit`, `InvalidInput` for
    `Param` and `Other` for `Cancelled`, `InternalFailure`, `Read` and
    `Write`. A cancellation is not `Interrupted`, which std's read and copy
    helpers retry; `RunDecoder::decode`, which reported it as
    `Interrupted`, now reports it as `Other`. The readers and decoders map
    through it instead of calling everything `InvalidData`, the writers
    instead of calling everything `Other`, and `From<XzError>` keeps the
    class of an LZMA2 failure inside an xz block. A memory budget was
    `InvalidInput`, a `dict_prop` above 40 in `run_boundaries` was
    `InvalidInput`, and `UnsupportedProps` from a reader was `InvalidData`.
  - `XzErrorKind::Lzma` returns its `Error` from `source()` and renders as
    "xz LZMA2 layer failed" instead of repeating it, so each cause appears
    once in a `source()` chain; `XzError::source()` is its kind's.
  - `Lzma2AdaptiveDecoder::feed_shared` refuses a range outside its buffer
    with `Param` instead of `InternalFailure`, and a sink that reports more
    than it was given is `Param` instead of a text error. A panicked
    parallel-reader thread is `InternalFailure` instead of a text error,
    and the parallel reader hands back the decode thread's own error
    instead of a copy of its message.
  - `Error` implements `core::error::Error` without `std`; `Bcj2Error` and
    `CryptoError` convert to `io::Error`; `Error::is_corrupt` and
    `XzErrorKind::lzma` save matching on the variants.
  - Display: `Alloc`, `InternalFailure` and `Param` name the coder rather
    than the decoder or the encoder, since both return them.
- Build: the `test` profile drops debuginfo, split debuginfo and incremental
  compilation; a cold `cargo test --all-features --no-run` is about 19 s
  instead of 21 s on an Apple M5 Max and the test run is unchanged. Raising
  the crate or its hot dependencies to opt-level 3 was measured and left out.

## 0.9.2 - 2026-10-16

- Fix the x86-64 binary-tree match finder crashing on Intel macOS release
  builds. Its assembly used `.L` labels, which are ordinary symbols on
  Mach-O: each one began a separate atom, and the release build's dead
  stripping removed the fall-through code behind the unreferenced ones. The
  labels are now `L`, assembler-local on every object format. A CI lane runs
  the walks as an x86-64 macOS release build under Rosetta.
- Fix `Lzma2RunDecoder::decode` returning before it had delivered all the
  output its input allowed when a pending match ended at a ring wrap or at an
  output-step edge. A call that consumes all of its input and writes less
  than `max_output` now owes nothing more, as its documentation states, and
  callers need no empty-input drain calls before `finish`.
- Return the recycled output and input buffers to the parallel LZMA2 and xz
  block workers on every error path, instead of dropping them when a
  reservation was refused, a block failed to decode or a worker recovered
  from a panic.
- `kernel-ab`: `LZMA_TURBO_BT_ASM` now selects a distinct walk for every
  documented value on x86-64 and macOS ARM64, and the walk that ships when
  unset or unrecognised. The diagnostic walks, the BCJ2 cursor port and the
  match-finder origin markers used only by tests are no longer compiled into
  ordinary builds, and dead code is removed.
- Encoder and decoder tidying with no change to encoded bytes: the buffered
  and streamed single-threaded LZMA2 paths and the threaded finder's two skip
  loops are each one generic routine, `Lzma2Decoder::new` uses the shared
  dictionary-size helper, platform constants are named, and stale comments
  are corrected.
- CI: clippy on macOS and Windows as well as Linux; a weekly job runs the
  >4 GiB stream tests, now also through the parallel reader and the adaptive
  decoder, against the system `xz`; hygiene rejects binaries under `docs/`
  other than small figures. `tests/upstream_xz_generated.rs` is renamed
  `xz_generated_corpus_round_trip.rs`, since it never runs `xz`.
- CI: the `dtolnay/rust-toolchain` pins name the commit its `v1` tag points
  to, which resolves zizmor's `ref-version-mismatch` findings.

## 0.9.1 - 2026-10-11

- Accelerate macOS ARM64 binary-tree matching with the SDK's negative-offset
  traversal and bounded word comparisons. Stream ordered parallel blocks to
  opt-in byte sinks to reduce peak memory, preserving whole-block delivery
  for existing custom output sinks.
- Preserve existing `SeqOutStream::write_vec` ownership overrides during
  parallel block delivery, while built-in copying sinks retain reusable storage.
- Release surplus completed parallel encoder buffers after ordered delivery,
  retaining reusable buffers for active coders without reducing concurrency.
- On macOS, reuse small output slots and use owned anonymous mappings for
  large blocks delivered to opted-in byte sinks, avoiding resident freed-buffer
  caches while preserving custom sinks' existing Vec ownership behavior.
- Decode XZ filters into caller output with bounded carry storage, avoiding
  the private 64 KiB intermediate buffer while preserving filter tails and
  checksums. Offer contiguous LZMA2 dictionary output through borrowed reads,
  retaining ordinary reads at wrap boundaries and on unsupported inputs.
- Encode streamed parallel blocks directly into their final output buffers,
  retaining initialized storage across delivery instead of staging each chunk.
- Use the SDK's batched hash-chain updates for skipped positions and avoid
  speculative head preparation on full matches, retaining prepared heads for
  actual searches. Preserve unsigned position wrap at normalization boundaries.
- Keep continuous encodes beyond 4 GiB working with overflow checks enabled,
  preserving SDK position wrap in parser look-ahead, progress accounting and
  threaded input read-ahead without changing compressed bytes.
- Use the SDK's SSE4.1, AVX2 and ARM64 normalization kernels when a long-lived
  encoder's match positions approach their 32-bit wrap, with portable fallback.
- Use the SDK's leading-zero position-slot calculation on ARM and ARM64,
  removing the encoder's unused 16 KiB lookup table on those architectures.
- Check ARM64 CRC capability separately from AES before selecting CRC32
  instructions, using the existing generic checksum backend when unavailable.
- Keep range-coder state in registers across the SDK's complete symbol groups,
  preserving encoded bytes, carry propagation and deferred write errors.
- Preserve the SDK's cache-line separation between threaded finder owners
  and their synchronization state, avoiding false sharing from field layout.
- Align large Linux match tables, input blocks, finder windows and handoff
  buffers before huge-page advice, while retaining lazy zero allocation and
  accounting for padding in memory limits.
- Reuse XZ encoder input and output allocations, bound filtered-write scratch
  space, and avoid geometric excess when collecting parallel block output.
- Deliver streamed XZ output directly through startup and finish, with bounded
  encoder output queues and wakeups for input room or output availability.
  Preserve short-write retries and the destination's original I/O errors.
  Deliver finite and parallel XZ blocks without an aggregate output copy,
  and reuse fixed packed buffers between batches as the SDK does.
- Keep completed XZ decoder blocks within worker admission limits until
  ordered delivery, and include waiting and partially delivered adaptive
  output in input backpressure so slow earlier blocks cannot grow the queue
  with archive length.
- Bound packed-input storage to 256 KiB when the indexed XZ reader uses one
  worker, while still verifying each complete block before exposing its bytes.
  Reserve known packed-block sizes exactly in both indexed and adaptive
  dispatch, avoiding doubled buffers when later blocks are slightly larger.
- Let streamed LZMA2 block workers encode their owned input directly when
  using a single-threaded match finder, avoiding a second input window while
  preserving bit-exact output and returning the allocation after write errors.
- Allocate fresh streamed encoder blocks as initialized zeroes without
  eagerly touching unused pages when a worker reaches a short block or EOF.
- Reduce repeated-node work in the portable encoder tree walk and fetch
  independent low-hash heads before updating them, in SDK order.
- Use the register-shaped encoder tree walk on ARM64 with the default `asm`
  feature, through the normal single-threaded and threaded encoder paths.
- Decode XZ filter chains in their existing output buffer, retaining only
  unconverted tails without shifting or zero-filling each decoded chunk.
  Reduce BCJ word-load overhead and use the SDK's four-step BCJ2 copy loop
  and delta-distance-four decoding without changing encoded bytes.
- Apply the adaptive decoder's output-buffer slot limit to small runs too,
  so spare output cannot occupy the input room needed to keep workers busy.
- Release only enough spare output buffers to admit a waiting run, keeping
  the remaining buffers available without changing memory limits.
- Keep decoder output slots occupied until their bytes are delivered, so
  later runs reuse those buffers. Retain one input piece across the reader's
  handoff without exceeding its explicit memory ceiling, and collect
  completed runs without a temporary allocation.
- Prefer full-sized recycled input buffers over cut tails, and keep useful
  full buffers when smaller tails fill the spare pool's existing slot limit.
- Allocate worker probability tables on the caller before spawning a decoder
  thread; failed setup leaves no unusable worker handle behind.
- Allocate initialized decoder dictionaries without eagerly writing pages
  that the allocator already knows are zero. Allocation failure still returns
  `Error::Alloc`.
- Retain input spares for one decoder during serial LZMA2 fallback, rather
  than for configured workers that have no work, while preserving the parallel
  reuse budget when workers are active.
- Stream a complete, proven single-run LZMA2 input through its dictionary
  when that is smaller than buffering the full output. Short runs and
  multi-run streams retain their existing worker dispatch.
- Export capped LZMA2 dictionaries and incremental run decoding into a
  positional sink, with bounded memory, cancellation, partial writes and
  per-file checksum segments. Output stays provisional until run completion
  and the consumer's checksum and repair-epoch checks succeed.
- Expose the BCJ2 decoder's requested input stream so threaded consumers
  can refill it without waiting on unrelated inputs.
- Buffered LZMA2 encoding retains its completed output if the allocator
  cannot shrink the result buffer. Successful shrinking still releases the
  unused capacity without an extra output copy, for solid and parallel input.
- Adaptive read-ahead accounts for larger following runs, including a run
  still being scanned, without reserving output for the additional slots or
  exceeding the caller's memory ceiling.
- The worker-wait regression test explicitly dispatches and collects a result,
  preserving its coverage regardless of worker completion timing.

## 0.9.0 - 2026-10-10

- Reusing an LZMA encoder for an unsized stream clears the previous stream's
  size hint, preserving fresh-encoder output. Failed LZMA2 reconfiguration
  leaves the existing coder usable, and hash-chain head allocation failures
  return `Error::Alloc`. Block-thread memory estimates include retained
  streamed windows. The adaptive decoder reports its temporary allowance
  for already-buffered input without changing worker admission or exceeding
  the caller's memory ceiling.

- Streaming LZMA2 encoding takes 3.6–23% less wall time than official 7zz
  on the measured 256 MiB seeded/zero-filled T2/T4 cases on Zen 4 and
  Sapphire Rapids. Buffered encoding stays within 3% of reference wall and
  CPU time, with RSS within 3% of the matching SDK memory API; seeded T4
  buffered RSS is about 15% lower. The BT worker executes 8.5% fewer
  instructions than the official binary. These are measured configurations,
  not guarantees for every input or architecture. Full samples and rejected
  candidates remain in `docs/encoder-perf-0.9.0.md` and its companion JSON.
- Preserve bit-exact encoder output while reducing input/output copying,
  parser bounds-check overhead and threaded match-finder work. Native
  differential tests cover the x86-64 assembly; Miri covers portable unsafe
  paths, as enumerated in `AGENTS.md`.
- Make the adaptive decoder's read-ahead regression tests independent of
  worker completion timing. A deterministic dispatch test verifies that
  widening admits the fourth worker and refuses a fifth busy worker.

- The threaded match finder walks its binary tree in the shape of the SDK's
  x86-64 assembly (`LzFindOpt.asm`) on x86-64 builds with the `asm` feature.
  The walk is kept out of line and works from a cursor pointer and one tree
  base pointer, wrapping the cyclic position with a borrow as the assembly
  does, where the slice walk, inlined into the bt thread's loop, spilled each
  node's link value to the stack and read it back to form the next node's
  distance, putting a store-forwarding delay on the walk's chain of dependent
  loads. The output is byte-identical to the slice walk, which a differential
  test checks over random tables and windows; other targets keep the slice
  walk. Verified, medians of three, 7z encode of a 256 MiB payload at level 5
  against 7-Zip 26.03 (ratio = 7-Zip's time over ours): on Sapphire Rapids
  four threads go from 0.79 to 0.86 and two from 0.80 to 0.90; on Zen 4 four
  threads go from 0.78 to 0.88 and two from 0.84 to 0.95; a 64 MiB x86 code
  payload through BCJ2 at four threads goes from 0.90 to 0.96 and from 0.93
  to 0.98. One thread does not use the threaded finder and moves only within
  noise. The bt thread's instructions fall by about a fifth and its cycles by
  a tenth. The walk allocates nothing; peak memory stays within the spread
  the old walk shows from run to run (327-383 MiB at four threads, 108 MiB
  at two).
- The threaded match finder's hash thread runs one loop per hash kind,
  chosen once per block as the SDK's `GetHeads` family is, over byte tables
  with the hash mask folded in. The single loop it replaces matched on the
  kind at every position, which x86-64 builds compiled to a jump-table
  dispatch per position with each byte read bounds-checked. The heads and
  the hash table are unchanged, which a differential test checks for every
  kind. Verified on Zen 4 by fixed-period counts over 48 MiB at level 5 with
  two finder threads: the hash thread retires 0.81G user instructions
  instead of 1.87G, about 16 a position against 7-Zip 26.03's 19. The hash
  thread is not the critical path, so wall time moves within noise (single
  runs of a 256 MiB 7z encode at level 5: four threads 0.88 to 0.89 of
  7-Zip's speed, two threads 0.96 both times), while the encode's user CPU
  time falls by about 6% at both thread counts.
- `Lzma2AdaptiveDecoder` gains two setters for a caller that widens the
  decode while it runs. `set_read_ahead(threads)` keeps room under the pair
  bound for one more run's input for each thread the caller reads ahead for
  beyond the ceiling in force, and nothing more; without it the bound refused
  the input a caller had read ahead to decide whether to widen, so on a
  stream of large runs it saw one run of backlog at most and widened a thread
  at a time. `set_hand_back_waits(true)` makes a drain return
  `DrainStatus::Progress` where it would otherwise block for a worker, so the
  caller can apply a wider ceiling while it waits instead of after the next
  run lands, and finish with `wait_for_worker` when it has nothing to listen
  for. Both are off by default; what is decoded, and in what order, is
  unchanged (`tests/adaptive.rs` decodes the same stream with hand-back on
  while widening, and checks that read-ahead at or below the ceiling leaves
  `memory_limit` as it was).
- A thread under the ceiling is no longer kept idle by input read ahead
  behind the run it would take. When the read-ahead or the ceiling came down,
  input already held for the wider read-ahead counted against the next
  dispatch, so a caller that widened from three threads reading ahead for six
  to four reading ahead for four had its fourth claim refused until a run
  landed: one of four threads idle for a whole run's decode. Under the pair
  bound an idle thread now discounts the input held behind its run; the
  caller's own `memory_limit` is still never exceeded, and no further input
  is taken while the decoder is over the bound. A test feeds that state and
  asserts the fourth claim, which the accounting before this refused.
  Measured, n=1 screen on an x86-64 Linux host (Alder Lake, eight P-core
  threads), sevenz-turbo's decode bench over a 2 GiB archive of 128 MiB runs
  under its governor at a four-thread ceiling: 16.61 s becomes 14.39 s
  against 14.29 s fixed at four. Peak RSS rises with it, from 1156 to 1285
  MiB, because the input read ahead for the wider offer is now put to work
  rather than left waiting; a caller that states its ceiling (sevenz-turbo's
  `Lzma2Handle::set_max_threads`) reads ahead no further and is at 1030 MiB
  against 1036 MiB fixed. Final, n=3 on the same host with the setter:
  14.17-14.42 s at 1030-1079 MiB against 14.10-14.14 s at 1036 MiB fixed,
  where the decode before this fix took 16.59-16.69 s at 1156 MiB.
- An encoder with one match-finder thread runs the binary-tree levels about
  twice as fast. Where it used the C's single-threaded finder (a binary tree
  in normal mode on one thread, which is every level from 5 up by default),
  it now runs the threaded finder's hash and tree stages itself, a block at a
  time, on the coding thread. The hash stage takes the heads of a whole block
  in one pass, so their cache misses overlap instead of each holding up a
  tree walk: the same instructions run at about twice the instructions per
  cycle. The output is byte for byte the single-threaded finder's, which the
  end of the stream needs for the binary tree's last few positions (no
  matches with fewer bytes left than the hash reads, as `GET_MATCHES_HEADER`
  has it, where the threaded finder still reports hash matches). The finder
  holds one hash block and one match block, about 0.8 MiB more; a block
  coder reads its block in place, as the threaded finder's coders do, so the
  per-thread memory estimate no longer counts a window for it. The push
  encoders keep the single-threaded finder, whose look-ahead their queue
  bound is. Verified, medians of three on an x86-64 Linux host (Alder Lake,
  one P-core), `.xz` preset 5 on one thread, before and after against
  `7zz -txz -mmt=1` and `xz -T1`: a 16 MiB payload from 4.70 s to 2.29 s
  (7-Zip 1.99 s, xz 5.66 s), a 256 MiB payload from 93.0 s to 39.0 s (7-Zip
  39.0 s, xz 92.3 s), 4 MiB of x86 code from 1.30 s to 1.02 s (7-Zip 0.90 s)
  and a 9 MiB source tree from 3.30 s to 2.69 s (7-Zip 2.42 s), with peak RSS
  unchanged within run-to-run noise (117 MiB on the payloads, where 7-Zip
  holds 188 and 382 MiB). On Zen 4 the same rows go from 4.09 s to 2.41 s
  (7-Zip 1.87 s), 79.0 s to 43.5 s (7-Zip 41.9 s, xz 101.3 s), 0.98 s to
  0.81 s (7-Zip 0.69 s) and 2.74 s to 2.24 s (7-Zip 1.89 s), verified.
- The hash-chain levels (0 to 4) take each position's chain head a run of
  positions ahead. The C looks each head up in the big hash as it reaches
  the position, so every lookup is a cache miss the chain walk waits on;
  the heads of up to 4096 positions are now taken in one loop first, as the
  threaded finder's hash stage does for the binary tree, and the coder reads
  them back. The run stops at the finder's next limit check, so the window
  and the tables are what the C leaves at every point it can see them, and
  the output is unchanged byte for byte; the finder holds 16 KiB more. It
  pays where the tables miss the cache. Verified, medians of three
  interleaved runs of one binary on an x86-64 Linux host (Alder Lake,
  P-cores), CPU time for `.xz` of a 16 MiB payload: preset 3 from 4.18 s to
  2.97 s on one thread and from 3.80 s to 2.86 s on two; preset 1, whose
  tables mostly stay in cache there, from 1.62 s to 1.60 s on one thread
  and from 2.03 s to 1.87 s on two. On Zen 4, verified the same way:
  preset 1 from 1.48 s to 1.36 s on one thread and from 1.38 s to 1.27 s on
  two, preset 3 from 2.11 s to 1.78 s and from 2.25 s to 1.81 s. Supported,
  on a heavily loaded Apple
  Silicon host: preset 1 from 3.90 s to 2.91 s on one thread and preset 3
  from 4.96 s to 3.82 s.
- The optimal parser and the literal coder read the window through one
  borrow per position instead of fetching it from the match finder at every
  byte they compare. The output is unchanged byte for byte. It takes 1.7% of
  the encoder's instructions out at preset 5, and the cycles follow by about
  half a percent. Supported, interleaved pairs of one binary on an x86-64
  Linux host (Alder Lake, one P-core), `.xz` preset 5 on one thread: on a
  16 MiB payload, 18.02G to 17.70G instructions and 9.20G to 9.15G cycles
  (seven pairs); on 64 MiB, 73.24G to 71.97G instructions and 40.02G to
  39.80G cycles (two pairs).
- A one-thread encoder's inline match finder leaves its hash and match
  blocks to the allocator's zeroed pages instead of filling them. Each block
  is written before it is read, so a stream shorter than a block never
  touches the rest, and small streams no longer pay the 0.75 MiB the fill
  made resident. The output and the instruction count are unchanged.
  Supported, peak RSS of a 3 KiB stream on an x86-64 Linux host, smallest of
  four runs: 7808 KiB before, 7020 KiB after, against 6944 KiB with the
  single-threaded finder the inline one replaced.
- `Lzma2Encoder::set_props` and `LzmaEncoder::set_props` give a used
  encoder new settings, as `LzmaEnc_SetProps` does, so that a writer of many
  streams can keep one encoder where it built one per stream, as 7-Zip's 7z
  writer keeps one coder per write and gives it each folder's settings. The
  next stream is byte for byte what a new encoder with those settings
  writes, and the match finder keeps its window and tables while they are
  long enough for the new settings, as `MatchFinder_Create` keeps them. An
  encoder that moves between the inline and the single-threaded finder now
  keeps the window, the tables and the hand-off buffers across the switch,
  as the C's one `MFB` and its `hashBuf` stay put whichever finder
  `LzmaEnc_Alloc` picks; before, each switch freed them and allocated again.
  Verified, medians of three on an x86-64 Linux host (Alder Lake, one
  P-core), 2000 streams of 50 to 100 KiB at levels 5, 6, 7 and 9 through
  `encode_send`, identical output in every mode: a new encoder per stream
  takes 9.67 s and 25,112 KiB peak RSS; one encoder given each stream's
  settings takes 9.34 s and 21,668 KiB, against 21,036 KiB for a single
  stream.
- `Lzma2Encoder::set_data_limit` promises that each stream supplies at most
  that many bytes, so the streamed encoders size the window to the input as
  `encode_slice` sizes it to its slice. The output is unchanged byte for
  byte; a stream that supplies more fails rather than being read past the
  promise. Verified on the same host and streams: a new encoder per stream
  with the limit set takes 9.60 s and 23,284 KiB, and one encoder with new
  settings and the limit 9.45 s and 21,720 KiB.

### Fixed

- `Lzma2Encoder::encode`, `LzmaEncoder::encode` and
  `LzmaEncoder::encode_sized` no longer hang when the settings ask for two
  match-finder threads (`LzmaEncProps::with_num_threads(2)`). These take a
  stream that is not `Send`, which the threaded finder's threads cannot be
  given, yet they picked that finder and then waited for blocks no thread
  would fill. The C starts the threads in `MatchFinderMt_Create` for every
  encoder that picks the threaded finder, so it always has them to drive;
  these paths now take the finder one thread drives and write what one
  finder thread writes. `encode_send` and `encode_sized_send` still start
  the threads. Verified by tests on both encoders.

## 0.8.0 - 2026-10-09

- The adaptive LZMA2 decoder holds less memory under its own limit. A run
  pair used to count as at least 8 MiB whatever the caller read in, which put
  the bound at 66 MiB for eight threads on a stream of 1 MiB runs; it now
  counts as at least two of the caller's pieces, so a caller reading in 4 MiB
  pieces keeps the bound it had and one reading in small pieces is held to
  about a run pair per thread. The pair is reckoned over the runs the threads
  take next, not the front run alone, and the slack beyond the pairs and the
  floor of the buffer budget are the caller's piece (never under 64 KiB)
  rather than a fixed mebibyte, which took the next run's output room from a
  caller reading in small pieces and stalled it. Input parked for reuse is
  budgeted to one run's input and a piece, capped at an eighth of the limit;
  going over the limit sheds only the overshoot instead of every parked
  piece, and released pieces are read into again instead of being faulted in
  as fresh zero pages. Output buffers are sized on the thread that frees them
  rather than grown on a worker, which kept freed pages in the worker's
  allocator arena. Verified, medians of three on an x86-64 Linux host, 7z
  decode of a 1 GiB LZMA2 archive with 256 KiB dictionaries read in 256 KiB
  pieces: peak RSS at eight threads goes from 61-65 MiB to 23.3-23.4 MiB
  (7-Zip 23.8-25.0), and at two threads from 28 MiB to 10.2-10.7 MiB (7-Zip
  10.6-11.4), with decode time within half a percent of 7-Zip's or better on
  every row; a 2 GiB archive decoded on four threads goes from 14.5 s and
  1046 MiB to 14.2 s and 1036 MiB (7-Zip 14.1 s, 1036 MiB).
- The BCJ2 decoder copies each run of the main stream as one slice. It used
  to store a byte at a time through the call's streams, which kept the output
  position in memory and spent most of the conversion storing it; it now finds
  the byte that ends the run and copies up to it. The output is unchanged
  (`bcj2_parity` against the SDK, and a test that cuts the output and the main
  stream at, just before and just after a branch byte). Verified, median of
  five on an x86-64 Linux host: converting a 64 MiB x86 payload takes 68.6 ms,
  down from 82.8 ms. Verified, median of seven on an x86-64 Windows host: a
  one-thread 7z BCJ2 decode goes from 0.97 to 0.99 of 7-Zip's time with its
  filter thread off.
- The threaded match finder's binary-tree walk tests the one byte at the
  current match length before it scans, as the SDK's `GetMatchesSpecN_2` does.
  Most nodes of a walk differ at that byte, so they now cost two byte loads
  instead of a word scan over two slices, and the two bytes loaded are the
  ones that order the node. No `unsafe` is involved and the output is
  unchanged: the same bytes on the differential corpus at levels 1, 5 and 9,
  with one thread and threaded.
- `Lzma2Encoder::mem_usage_per_thread` and `threads_reduced` follow what a
  block thread allocates. A block coder with the threaded match finder reads
  its block in place and has no window, so the window is no longer counted
  for it; `encode_slice` hands its block threads the caller's slice, so it is
  reduced against the estimate without a copy of each block, which
  `encode_mt` still holds and counts. Under the same memory limit a threaded
  binary-tree encode therefore runs more block threads than before. The
  single-threaded finder's estimate, window and copy included, is unchanged.
- `Lzma2Encoder` builds its encoder once. A block size or a thread split that
  changes the settings in force used to build a second one in place of the
  one `new` had made; the settings are now applied to that one, as
  `LzmaEnc_SetProps` applies them in the SDK.
- An LZMA2 encode that knows how long its input is allocates a window no
  longer than that input needs. The SDK's window comes from the dictionary and
  a 2 MiB keep window whatever the input, which is 3 MiB for a 100-byte input
  with a 4 KiB dictionary; `encode_slice`, `encode_to_vec`, a block of the
  block-parallel coder and a `Lzma2PushEncoder` whose input ends before its
  queue has filled now take 64 KiB plus the input. Only a length that is
  certain is used - a slice, a block limit, a finished queue - never the
  `set_data_size` hint, and the output is unchanged: the window's length is
  not something the match finder's results depend on. The match finder's
  tables are still sized by the dictionary and the data-size hint, because
  those are what the bytes depend on. `Lzma2PushEncoder` allocates its window
  when it codes its first chunk rather than in `new`, which still refuses any
  setting the allocation would refuse.
- A fresh match finder asks the allocator for its window, hash and son
  tables already zeroed, where it allocated them and then wrote a zero to
  every byte. None of them needs that fill: the window is read into before
  it is read, the hash heads are cleared for every stream, and the son links
  are written before they are followed. Large fresh allocations come back as
  untouched zero pages, so a stream much smaller than the dictionary no
  longer makes the whole window and son table resident, and an encoder built
  for each small stream skips a fill the size of its tables. Output is
  unchanged. CI checks the allocation under Miri.
- On Linux the encoder advises transparent huge pages
  (`madvise(MADV_HUGEPAGE)`) for its large buffers - the match finder's
  window, hash and son tables, the threaded finder's buffers and each block
  thread's input - as the SDK's `BigAlloc` does for the same buffers. Only
  the whole 2 MiB pages inside each buffer are advised; the allocation is
  unchanged, the advice is best-effort and a kernel that refuses it changes
  nothing, and no other system is touched. The tree walk misses the cache on
  nearly every node, and huge pages take the TLB miss off each of those.
  Verified, median of three on an x86-64 Linux host with transparent huge
  pages in `madvise` mode, a 256 MiB level-5 two-block-thread encode (four
  threads): 13.51 s, down from 14.70 s (1.09x), user CPU 51.1 s from 55.0 s;
  the output is byte-identical.
- A block thread's threaded match finder starts its hash and tree threads for
  its first block and keeps them for every block after, as the SDK keeps the
  threads `MatchFinderMt_Create` starts, where it started and joined a pair
  for each block. The block is handed to the kept pair rather than to a
  fresh one. Verified, median of three on the same host and encode: 13.74 s
  against 13.55 s before (0.99x, inside the run-to-run spread of the before
  arm, 13.26-14.20 s), so it is not a speed change at eight blocks a stream;
  the output is byte-identical.
- The match finder keeps a window that is already long enough instead of
  allocating again whenever the size differs, so an encoder used for inputs of
  different sizes allocates for the largest once.
- The threaded match finder keeps its window, its tables and its two hand-off
  buffers from one block to the next. It used to allocate and zero all of them
  again for every block, about 100 MiB at level 5, while the buffers of the
  block before were still held. A stream coded in blocks on one block thread
  with a two-thread finder therefore held two encoders' worth of memory at
  each block boundary; it now holds one.
- The block-parallel LZMA2 coder keeps one coder per block thread for as long
  as the `Lzma2Encoder` lives, the first of them being the coder the one-thread
  path uses, and builds each of the others when its thread first has a block.
  A request for more block threads than the input has blocks no longer builds
  coders that never run, and a second stream allocates nothing the first
  already allocated. Dropping the `Lzma2Encoder` releases them. Under
  `set_mem_limit`, a stream keeps only the coders it is allowed: those of
  block threads it does not run are released, and a coder given other
  settings than it was built with is built again rather than keeping the
  window and tables of the larger ones.
- A block's output buffer is reserved once, at the most a block of that length
  can come to (the SDK's `destBlockSize`), instead of being grown by doubling
  as the block is written.
- `SeqOutStream::write_vec`: the block-parallel coder hands each finished
  block to the sink as the buffer it was written into. The default writes it
  through `write` and keeps the buffer for the next block; a sink that queues
  its input can take the buffer and skip the copy.
- `Lzma2Encoder::set_total_threads` with no block-thread count named now
  divides the total the way the SDK's `Lzma2EncProps_Normalize` does. The
  divisor is the match finder's thread count, and where the settings name none
  it is two for a binary-tree finder outside fast mode and one for a hash chain
  or fast mode: a total of N is N / 2 block coders with threaded finders, or N
  block coders whose finder cannot thread. It used to be N block coders with
  one-thread finders whatever the finder, and with the automatic block size it
  was one solid block on one thread whatever the total, because the automatic
  size looked at the block-thread count the caller had not set. Output changes
  only for that last combination - a total, no block threads named and
  `BLOCK_SIZE_AUTO` - which is now coded in blocks when the split comes to more
  than one block coder. A caller who names block threads, or no thread count
  at all, is split as before, and the finder's default with no total is still
  one thread. The total is not a count of operating-system
  threads: a block coder with a threaded finder runs on three, so a total of N
  over a binary tree starts about 1.5 N. Setting the total back to zero
  returns to the block-thread count `set_threads` was last given, or one; it
  used to leave one block thread whatever had been named.
- `Lzma2PushEncoder::reset` and `LzmaPushEncoder::reset` make a push encoder
  ready for another stream with new settings. The encoder keeps its queue, and
  its window and tables wherever the next stream needs no more than they
  already hold, so a caller coding many streams one after another allocates
  for the largest of them once. What is written after a reset is what a new
  encoder with those settings writes; a stream that was under way is
  abandoned.
- The threaded match finder's binary-tree walk no longer bounds-checks the
  accesses it makes once per node: the node's two sons, the two bytes at the
  current match length and the store that relinks the tree. The walk tests
  five conditions on its arguments before it starts and panics, which the bt
  thread reports as a failed stream, on a call that breaks one; its own
  distance and length tests carry them to every index. The argument is
  written out on the walk and at each `unsafe` block, and a test compares the
  walk against the checked one over tens of thousands of generated tables,
  down to one-slot cyclic buffers and positions at the normalisation and wrap
  boundaries; CI runs that comparison under Miri as well, so an access
  outside its slice fails the build. The accesses made once per position keep
  their checks, and the output is unchanged.
- `CrcFolder::range` folds a range from its first piece instead of from the
  empty checksum. Combining a piece with nothing gives the piece back, and it
  cost a whole fold to do it: a range that is exactly one piece, as each file
  of a block is when the split points are the file boundaries, now costs no
  fold, and a range of `n` pieces costs `n - 1`. On Apple M5 Max, 8192
  one-piece `u32` ranges took 61 ms at 4 KiB a piece and 131 to 138 ms at
  16 MiB a piece; they now take under 0.3 ms at either size.
- `Lzma2AdaptiveDecoder` holds what 7-Zip holds: once the runs of the
  stream are known, one run pair (its input and its output) per thread and
  two of the caller's pieces, under the default budget as under a larger
  limit; a caller's tighter limit still governs, and `memory_limit()`
  reports the figure in force. Runs already handed out count at their own
  sizes, so a stream whose runs vary keeps room for a large run still out.
  The pieces are what holding input in the caller's pieces costs over
  run-sized buffers. On Apple M5 Max, decoding a
  2 GiB archive of 16 runs went from 2691 to 1165 MiB peak RSS at 4 threads
  and from 3203 to about 2060 MiB at 8, at the same wall time as before and
  as 7-Zip.
- `Lzma2AdaptiveDecoder` no longer settles on one run out under a memory
  limit that pays for several. The input budget set aside a whole run pair
  for every thread, including the ones already out with a run and already
  charged for it; it now sets aside an output buffer only for the threads
  that have none, since a thread with a run out or a run waiting its turn
  has its buffer already. A whole piece that completes the run in hand is
  now taken whenever the limit has room for it, where the floor used to
  refuse any piece that ran more than a megabyte past the run's end. A run
  that would be refused for want of room first gets the parked capacity its
  dispatch will not reuse - every spare output buffer but the last, every
  parked input piece - when that is enough to let it through. And no more
  output buffers are parked than there are threads without one.
- `Lzma2AdaptiveDecoder` keeps a full read's input buffer when it comes back
  after a short piece, such as the tail a caller cuts at a run boundary.
  Buffers were judged against the last piece taken, so every full read after
  a tail paid a fresh allocation; they are now judged against the largest of
  the last eight pieces.
- `Lzma2AdaptiveDecoder::feed_owned` admits a piece by its allocation's
  capacity, which is what holding it costs, instead of by its length. A short
  piece in a large buffer, such as a head cut from a full read, was taken
  under a limit with room for its bytes but not its buffer, and
  `held_bytes()` went past the limit; it is now refused.
- `Lzma2AdaptiveDecoder` with chasing turned off no longer stalls when it
  refuses a piece outright with nothing out and nothing landed since, as it
  did under a limit smaller than the first run before that run's end was
  seen: `drain` decoded nothing and asked for the input it had just refused.
  The chase now decodes what is held so the rest can come in.
- `Lzma2AdaptiveDecoder` with chasing turned off no longer decodes on the
  calling thread a run it is only waiting to be fed. A parked input buffer
  counted as held made such a decoder look full, so it chased, and having
  finished that run the chase held on into the next and could decode the
  rest of the stream there. Parked input no longer counts toward that check,
  and the chase stops at a run boundary.
- `Lzma2AdaptiveDecoder` drops what it had parked once `drain` reports
  `Finished`, so `held_bytes()` is zero after the stream ends.
- `Lzma2AdaptiveDecoder::feed_owned` returns `Error::Cancelled` after
  `cancel`, including for an empty piece.
- `Lzma2AdaptiveDecoder::feed_owned` and `feed_shared` no longer take
  `held_bytes()` past `memory_limit()` by a parked input buffer. Input is
  admitted without counting what is parked, since a copy goes into a parked
  buffer; a piece handed over does not, so the parked buffer was held on top
  of it. Parked input is now dropped when keeping it would exceed the limit.
- `Lzma2AdaptiveDecoder::ledger()` returns an `AdaptiveLedger`: held bytes
  split into input pieces, runs out, runs waiting and parked buffers; runs
  out, decoding and waiting; the peak held; and dispatch refusals by cause,
  each counted once per run, with input refusals and sheds.
- `Lzma2AdaptiveDecoder::dispatch_cost(unpacked_len)`: what dispatching a run
  adds to `held_bytes()`, the arithmetic the decoder's own dispatch rule uses,
  for a caller that gates its reads on the same predicate.
- `Lzma2AdaptiveDecoder::set_memory_limit(limit)`: changes the limit
  mid-stream, so a caller with a queue of its own can give the decoder the
  budget less that queue before each feed or drain. `held_bytes()` is
  documented as excluding anything the caller holds.

## 0.7.0 - 2026-10-07

- The crate is now licensed Apache-2.0 instead of GPL-3.0-or-later, matching
  `sevenz-turbo`. Earlier releases stay under their published license.
- `LzmaEncProps::xz_preset(preset, extreme)`: the settings `xz -N` (and
  `xz -Ne`) uses, built from this encoder's own: liblzma's dictionary,
  `lc`/`lp`/`pb`, parser mode, match finder, nice length and depth from
  `lzma_lzma_preset`. `with_level` is, and stays, 7-Zip's numbering from
  `LzmaEncProps_Normalize`, which is not liblzma's: the SDK's level 1 has a
  256 KiB dictionary, a five-byte hash chain, 32 fast bytes and 16 cycles,
  where `xz -1` has 1 MiB, a four-byte hash chain, a nice length of 128 and a
  depth of 8. Measured against `xz -1` that dictionary alone looked like a
  24% ratio regression on a 30 MiB code fixture, with and without each BCJ
  filter; through `xz_preset(1, false)` the same encoder writes within 0.01%
  of `xz`'s size on every one of the eight BCJ chains and on the plain
  stream, and stays faster than `xz -T1`. The filters and the LZMA2 path they
  feed were already conformant: the converters' output is byte for byte
  liblzma's, and a filter changes nothing about how the block is encoded.
  Preset 0's three-byte hash chain has no counterpart in the SDK's match
  finder, so that preset uses the four-byte one.
- `XzWriter` and `XzEncoder`: the default single block is compressed as it
  arrives instead of held whole. Once more than a dictionary's worth of input
  has gone in, the LZMA2 encoder runs on a thread of its own, pulling the
  input through a bounded pipe, and the compressed data is written out as it
  comes; the check is computed and the BCJ and delta filters run over the
  input as it streams. That block's header leaves both sizes to the index, as
  `xz`'s single-threaded output does; its compressed data is byte for byte
  what a one-shot encode writes. Up to a dictionary the block is still held
  and written with its sizes declared, exactly as before. On a 256 MiB input
  at one thread, peak RSS falls from 723 MiB to 19 MiB at `xz -1` settings
  and from 803 MiB to 123 MiB at `xz -5` (Rust heap 875 MiB to 12.5 MiB and
  956 MiB to 109 MiB), with no loss of speed. An explicit block size, at any
  thread count, and the one-shot `encode_xz` calls write the same bytes as
  before.
- `Lzma2Writer` streams the same way past a dictionary's worth of input, and
  its output is unchanged: the bytes are `Lzma2Encoder::encode_to_vec`'s over
  the whole input. `LzmaWriter` still holds its input, because the `.lzma`
  header carries the uncompressed size.
- Where no thread can be started, both writers fall back to holding the input
  and compressing it on `finish`.
- `LzmaPushEncoder` and `Lzma2PushEncoder`: raw LZMA and solid LZMA2 encoders
  that are pushed their input in slices of any size and finished once, with
  no thread, so a `wasm32` guest or any other single-threaded writer can
  stream instead of holding its input. They run the encoder's own block loop
  (`LzmaEnc_CodeOneBlock`, one LZMA2 chunk per `Lzma2EncInt_EncodeSubblock`)
  only while a bounded queue holds more than that call can advance plus the
  match finder's look-ahead, so the finder never runs dry mid-stream; a read
  from an empty queue before `finish` is an internal failure, not the end of
  the input. Memory is the encoder's window and tables plus a 192 KiB queue
  for LZMA or one 2 MiB chunk and 64 KiB for LZMA2, whatever the input's
  length. The bytes are exactly `LzmaEncoder::encode`'s and
  `Lzma2Encoder::encode`'s over the whole input with the same settings and no
  announced size; tests compare them across lengths that straddle the queue
  depth, the look-ahead and several 2 MiB chunks, for empty input and for
  slices of one to seven bytes. The match finder is always the
  single-threaded one, which finds the same matches.
- `XzEncoder::set_block_size` (and `XzWriter`'s) called after input has gone
  in no longer loses any of it. Once the single block was streaming, input
  pushed after a new size was set was held for a block of its own and then
  left out by `finish`, which wrote a valid stream without it; the rest of
  the input now goes into the streaming block. Input held under the default
  size that is already past the new size becomes one block instead of
  underflowing the room left in it.
- `xz::filter::Converters::encode_push` and `encode_finish`: the encode
  direction of `push` and `finish`, so a filter chain can be applied to a
  block in pieces with the same result as `encode_in_place` over the whole.
- Threaded match finder (`LzmaEncProps::with_num_threads(2)`): an input longer
  than the window no longer panics the bt thread and hangs the encoder. When
  the hash thread slid the window (`MatchFinder_MoveBlock`) it rewrote the bt
  and lz threads' window indices itself, as the C does, while each of those
  threads held a `&mut` to its state across the very call the move happens
  inside; the compiled bt thread carried on from its old index and ran off
  the end of the window ("range end index ... out of range" in `match_run`).
  The move now publishes its shift and each thread applies it when it next
  enters its critical section. Reproduced through `Lzma2Encoder::encode_send`
  with an 8 MiB dictionary from about 15 MB of input and a 1 MiB dictionary at
  16 MiB; the output is again byte for byte the single-threaded finder's.
- Threaded match finder: a panic on the hash or bt thread, including one in
  the caller's input stream, is caught at the block it happened in and becomes
  an error from the encode instead of a hang, and the encoder's `CheckErrors`
  now reports the bt thread's internal failure (C: `failure_LZ_BT`), which it
  had dropped.
- `Lzma2Run::chunks` (`Lzma2RunChunks`): what a run's chunks are, by kind,
  from their headers. Stored and LZMA-coded chunks are counted and sized
  separately (packed sizes include the headers, so the two kinds add up to the
  run's `packed_len` and `unpacked_len` exactly), with the LZMA chunks that
  reset the coder state or carry new properties. A packed-to-unpacked ratio
  cannot tell data that barely compresses, which is LZMA-coded and slow to
  decode, from data that does not compress at all, which is stored and decodes
  as a copy; this can. `Lzma2Run` is a public struct with public fields, so a
  caller that builds one by hand now has a field to fill. The scanner adds a
  few integer sums per chunk header and decodes nothing more.
- Threaded match finder: a failure on the hash thread, such as a panic in the
  caller's input stream, no longer lets the encoder read past the match data
  the bt thread had published (an index out of bounds in `lz_find_mt`, seen on
  Windows CI). The hash thread signalled the failure as an orderly end of
  stream, taking back bytes earlier blocks had already promised the encoder,
  which kept consuming positions against that promise into stale ring words.
  It now sends a header no real block carries, which the bt thread turns into
  its internal-data failure (C: `failure_BT`), so the lz thread switches to
  the C's failure buffer and the encode returns an error. A test poisons the
  ring and fails the stream after one read.
- `Lzma2Encoder::mem_usage_per_thread` counts the threaded match finder.
  With `LzmaEncProps::with_num_threads(2)` the estimate was the
  single-threaded finder's: it asked the finder whether it was the threaded
  one, and the finder only becomes that in `LzmaEnc_Alloc`, after the estimate
  is taken. It now applies the C's `mtMode` rule itself and adds what
  `MatchFinderMt_Create` allocates: `hashBuf` and `btBuf` (5.0 MiB) and the
  window grown by the two enlarged keep sizes (2.1 MiB), 7,405,576 bytes per
  block coder at every dictionary size tested. `set_mem_limit` and
  `threads_reduced` therefore admit fewer block threads under the same limit
  when the threaded finder is on. A test prepares a block coder at 64 KiB,
  1 MiB and 8 MiB dictionaries with one and two finder threads and compares
  the estimate with the bytes its buffers actually hold.
- `XzWriter` and `Lzma2Writer` keep `std::io::Write`'s promise that an error
  means none of the buffer was taken. A write that failed to pass compressed
  output on had already fed its input to the encoder, so a caller retrying
  the same bytes compressed them twice, and the output it was carrying was
  lost. Pending output is now sent before new input is accepted and kept
  until the sink takes it; once input is accepted the write succeeds, and
  what the sink refuses then is retried by the next write, `flush` or
  `finish`.
- `XzEncoder`: whole blocks queued for the parallel batch under an explicit
  block size are written before a later streaming block starts, instead of
  after it. Setting the block size back to 0 with blocks queued at more than
  one thread wrote the streaming block first, out of input order.
- `crypto::SHA256_BACKEND`: which backend `Sha256` is (`"aws-lc-rs"`,
  `"rustcrypto"` or `"host"`), by the same features as the re-export.
- Benchmark harness only (`bench/lzma-turbo-bench`, `tools/lzma-bench`), no
  library change: decode shots hash their output only in a separate verify
  run, encode shots count their output without a sink copy, and xz encodes
  are timed writing to the null device with their size taken from one untimed
  run, so neither side pays a transport the other does not; a report built
  from an interrupted or incomplete run fails; the plan counts the verify and
  size runs; `--threads` replaces a profile's encode sweep; an oracle
  override that names nothing runnable is missing; `lzma-bench --shot info`
  names the SHA-256 backend; and a stale or dirty `lzma-bench`, a renamed
  `xz`, relative overrides and an overridden fixture directory are handled.

## 0.6.0 - 2026-09-22

- `mt::Lzma2AdaptiveDecoder`: input is held as the pieces it arrived in rather
  than copied into one growing buffer, so a decode under a memory limit no
  longer spends most of that limit on input and the packed copy a run used to
  be given is gone. On an archive of incompressible data - video, already
  compressed payloads - this is the difference between filling the limit with
  buffered input and decoding within it. Measured against 0.5.0 through the
  same reader, on a 1.6 GB archive of incompressible data at four threads:
  resident memory 2.76 GB to 1.50 GB, wall time unchanged at 3.2 s. An archive
  of many small runs falls from 1.02 GB resident to 45 MB, and one of large
  compressible runs at eight threads from 2.43 GB to 2.33 GB for 12% fewer
  instructions.
- `mt::Lzma2AdaptiveDecoder`: input buffers can now be handed over rather than
  copied. `feed_owned` takes a caller's buffer whole, `feed_shared` lends the
  decoder a range of one the caller keeps, and `reclaim_piece` hands an
  allocation the decode has finished with back to be filled and handed over
  again, so a reader and the decoder pass the same few buffers between them
  instead of copying at every boundary. What a caller lends stays the
  caller's; what it hands over is counted against the memory limit until the
  decoder is done with it.
- `mt::Lzma2AdaptiveDecoder`: a copied input piece is cut to a steady size, so
  the pieces of a stream recycle through the decoder instead of the allocator
  mapping and unmapping a differently-sized region for each one.
- `mt::Lzma2AdaptiveDecoder`: the input budget no longer falls back to half
  the memory limit before the first run has been scanned. It starts small and
  grows only while the decoder has nothing it can do with what it holds, which
  keeps read-ahead from banking half the limit in the first moments of a
  decode. It also grows to fit a piece handed over whole, so a caller whose
  pieces cannot be cut up is no longer refused one a little larger than that
  budget under a tight limit, which could stall a decode outright.
- `mt::Lzma2AdaptiveDecoder`: `held_bytes` reports every byte of buffer the
  decoder is holding, including what a caller has handed over and not yet had
  back. This, not `in_flight_bytes`, is the figure the memory limit is kept
  under, and dispatch is refused rather than allowed to push it over.
- `mt::Lzma2AdaptiveDecoder`: `in_flight_bytes` now counts lengths rather than
  the buffers under them - input buffered and not yet claimed, the runs
  workers are decoding, and output decoded but not yet handed over. It is a
  gauge of the work in the decoder, for a caller steering its read-ahead, and
  it is no longer the figure the memory limit governs.
- `mt::Lzma2AdaptiveDecoder` and `xz::XzAdaptiveDecoder`: `wait_for_worker`
  blocks until a worker hands back a finished run and takes it in, returning
  false at once when no run is outstanding. A caller with nothing else to do
  waits here instead of spinning on `drain`.
- `mt::Lzma2AdaptiveDecoder`: `chase_decoded_bytes` reports how much of the
  output the single-threaded chase decoded on the calling thread rather than a
  worker, so a caller that expected its runs to be threaded can see that they
  were not, and what that cost.
- `mt::Lzma2AdaptiveDecoder`: `feed` copies at most one piece per call - 4 MiB,
  or the capacity of a buffer it already had in hand - and returns how much it
  took. A caller handing it a larger slice loops until the slice is consumed,
  as the returned count has always asked it to.
- New non-default feature `adaptive-stats`: the adaptive decoder's diagnostic
  counters, printed at drop when `LZMA_ADAPTIVE_STATS` is set. Without it a
  build carries neither the counters nor the sampling that maintains them.

## 0.5.0 - 2026-09-19

- `filters::bcj2`: BCJ2, 7z's four-stream branch converter, ported in both
  directions from `C/Bcj2.c` and `C/Bcj2Enc.c`. It is not an in-place
  converter like the rest of `filters` - it splits its input into a main
  stream, a stream of absolute call targets, one of jump targets and a
  range-coded flag per branch opcode, which is how a 7z folder carries it - so
  its core is slice-driven: `Bcj2Dec::decode` takes the four input slices and
  an output window and says how much of each it took, `Bcj2Enc::encode` takes
  a source slice and four output windows, and both resume exactly where they
  stopped. `decode_to_vec` and `encode_to_streams` are the whole-buffer
  convenience over them. `no_std`, no dependency, and behind the same
  `filters` feature as `bcj` and `delta`; xz has no filter id for BCJ2, so
  there is no `xz::bcj2`.
- The encoder carries the SDK's conversion conditions, not a simplification of
  them: the relative limit (`Bcj2Enc::set_relat_limit`, default `0x0f << 24`),
  the file-size limit (`set_file_size`), the starting address (`set_ip`) and
  the three finish modes, including the block-overlap check 23.00 added so
  that a `0F 8x` marker straddling a block boundary is not converted.
- Both directions are bit-exact with the SDK. `tests/bcj2_parity.rs` compares
  all four encoded streams against a `bcj2-oracle` that `cargo xtask
  lzma-util` builds from the pinned SDK's own `Bcj2.c` and `Bcj2Enc.c`, over
  the shared corpus, generated x86-like data, every length from zero to ten,
  and a real binary; it decodes the reference encoder's streams with this
  decoder and this encoder's streams with the reference decoder; and it runs
  both directions in one-byte, seven-byte and random-sized pieces per stream
  against the one-shot result.
- The BCJ and delta converters were audited line by line against the pinned
  SDK's `Bra.c`, `Bra86.c`, `BraIA64.c` and `Delta.c`. No behavioural
  divergence was found, and `tests/filter_parity.rs` now proves that where it
  would have hidden: every converter and both directions at every length from
  zero to twice its alignment plus its lookahead, at three start offsets and
  three input alignments, and the delta filter at every length up to twice its
  distance, all against the reference.
- The readers have a memory budget, checked before anything is allocated.
  `LzmaReader::new` and `Lzma2Reader::new` refuse a header or property byte
  whose rounded dictionary, probability table and input buffer would exceed
  512 MiB, `DEFAULT_MEMORY_LIMIT`; `with_memory_limit` takes the budget
  explicitly and `u64::MAX` opts out for trusted input, and `memory_required`
  says what a header would cost. `LzmaReader::with_props` keeps its
  unrestricted policy for containers that already enforce their own limit;
  `with_props_and_memory_limit` is the checked form. The `.lzma` header is
  read from the inner reader directly, so a rejected header allocates nothing,
  and the remaining-size comparison against the caller's buffer is made in 64
  bits before it is narrowed, as `CDecoder::Read` does.

## 0.4.0 - 2026-09-19

- A `filters` feature: the BCJ and delta converters on their own, as
  `filters::bcj` and `filters::delta`, `no_std` and with no dependency. They
  used to be reachable only through `xz`, which also brings the stream layer,
  the readers and `crc-fast`; a 7z reader wants the converters and none of
  that. `xz` implies `filters` and re-exports both modules at `xz::bcj` and
  `xz::delta`, so nothing that compiled against those paths changes.
  `XzErrorKind`, which the converters' constructors return, is exported at
  the crate root in every build; `xz::error::XzErrorKind` still names it.
- The match finders extend a match eight bytes at a time. `UPDATE_maxLen`,
  `GetMatchesSpec1`, `SkipMatchesSpec` and `Hc_GetMatchesSpec` in `LzFind.c`,
  and `GetMatchesSpecN_2` in `LzFindOpt.c`, all ask the same question with
  different index arithmetic - how far do the bytes here and the bytes
  `distance` behind them agree, up to a limit - and all five asked it a byte at
  a time. `enc::match_run` asks it a word at a time: the first differing byte in
  a 64-bit XOR is the one `trailing_zeros` names, once both words are read
  little-endian, so the answer is the same byte index on every host.
- It is the same answer, so it is the same stream. The encoder stays bit-exact
  with the SDK at every setting the parity tests cover, the threaded finder
  included, and `enc::match_run`'s own tests hold it against the byte loop for
  every `(distance, start, limit)` over windows whose first difference lands on
  every offset in a word and on both sides of every word boundary.
- On an i5-1240P, encoding a 39.7 MiB tree of source and executables, medians
  of seven interleaved rounds: 8.276s to 7.178s at preset 6 (+13.3%), 10.764s
  to 9.291s at preset 9 (+13.7%), and 4.937s to 4.165s at preset 6 with two
  match-finder threads (+15.6%). On input with no long matches in it the scan
  has nothing to skip and the figure is +1.7%, never negative. The extension
  loops were 21% of the profile before and the tree walk's own cache misses are
  what is left.
- The x86 branch filter finds its next candidate a word at a time. The one
  part of `Z7_BRANCH_CONV_ST(X86)` that is a search rather than a state machine
  is the run between one `E8`/`E9` and the next, and on code the filter was not
  built for it is nearly the whole cost. The two opcodes differ only in bit 0,
  so setting bit 0 of every byte maps both onto one value and nothing else onto
  it, which turns the search into a zero-byte test over a 64-bit word. The
  state machine still runs at every hit, and the three bits of mask it carries
  between calls are untouched.
- Decoding 64.0 MiB of x86 executables through the filter on an i5-1240P,
  medians of seven interleaved rounds: 0.305s to 0.297s (+2.6%). The same
  bytes with no filter in the chain move 0.00%, which is the control.
- The delta filter adds a block at a time at wide distances. The recurrence
  only reaches back `distance` bytes, so any `distance` consecutive outputs
  depend on bytes that are already final and on nothing inside their own block;
  adding a block at a time says that as two slices that cannot overlap, and the
  add vectorizes. Below 16 the block is shorter than a vector register and the
  byte loop stays. At distance 64: 0.424s to 0.411s (+3.1%). At distance 4,
  where the byte loop still runs: +0.4%.
- Both filters are byte-for-byte what the SDK's own produce, on the SDK's own
  harness, and the x86 one is held against the four-byte loop it replaced
  directly - conversions, returns and carried state, whole and in pieces.
- `kernel-ab` is a new non-default feature that puts a cached toggle in front
  of each of the three, so the measurements above are one binary with the arm
  chosen at run time rather than two builds. It is for benchmarking and nothing
  else.

- The threaded match finder. `C/LzFindMt.c` and `C/LzFindOpt.c` are ported:
  the hash thread, the bt thread and their two ring buffers, `CMtSync`'s block
  handshake, `GetMatchesSpecN_2` and the `MixMatches*` / `MatchFinderMt*_Skip`
  family. `LzmaEncProps::with_num_threads(2)` turns it on, which is what the
  SDK's `numThreads` does: a second thread behind a *single* block, on top of
  the block parallelism below. `Lzma2Encoder::set_total_threads` is the
  SDK's `numTotalThreads`, block threads times match-finder threads, split the
  way `Lzma2EncProps_Normalize` splits it.
- It is bit-exact with the C that threads. `cargo xtask lzma-util` now also
  builds `lzma-oracle-mt`, the LZMA1 harness compiled without `Z7_ST` so that
  `LzFindMt.c` is in it, and `tests/lzma_parity.rs` runs every setting it
  covers through the threaded finder against that binary, `bigHash`
  dictionaries included. `tests/lzma2_mt_parity.rs` does the same for LZMA2
  with `mfThreads = 2` at two block sizes and two block-thread counts.
- Note that the SDK's threaded match finder does **not** always produce
  the same stream as `LzFind.c`. `Bt5_MatchFinder_GetMatches` extends its hash
  match past `numHashBytes` with `UPDATE_maxLen` and hands that length to the
  binary tree, while `MixMatches4` stops at 4 and the bt thread always starts
  from `numHashBytes - 1`; the C's own two builds differ on that. So the
  reference for this lane is the SDK built without `Z7_ST`, not the
  single-threaded oracle, and `numThreads` is a setting that can change the
  bytes.
- Streaming input needs `Send` to be given to the hash thread, so
  `LzmaEncoder::encode_send` / `encode_sized_send` and
  `Lzma2Encoder::encode_send` are the streaming entry points that can thread.
  Every memory entry point (`encode_to_vec`, `encode_xz`, `XzWriter`, ...)
  already routes through them. The existing non-`Send` `encode` is unchanged
  and always uses the single-threaded finder.
- `tools/lzma-bench --encode` takes `--mf-threads`.

- Block-parallel LZMA2. `C/MtCoder.c` and the multi-threaded paths of
  `C/Lzma2Enc.c` are ported: `Lzma2Encoder::set_block_size` divides the input
  into independent blocks the way `Lzma2EncProps_Normalize` does, and
  `set_threads` compresses them at once through the `MtCoder` port, which
  hands the finished blocks to the writer in stream order whichever thread
  produced them. The bytes do not depend on the thread count: at one block
  size, one thread and sixteen produce the same stream. Solid, single-threaded
  output stays the default, so nothing changes for existing callers.
  `XzEncoder::set_threads`, `XzWriter::set_threads` and `encode_xz_mt` do the
  same for `.xz`, where the blocks are already independent, filter chains
  included.
- `Lzma2Encoder::set_mem_limit` reduces the block-thread count until the
  estimate fits the budget, the way 7-Zip reduces `numBlockThreads_Reduced`
  for `memUsage`; the estimate is this port's own allocation arithmetic.
- Proved against the C that actually threads: `cargo xtask lzma-util` now also
  builds `lzma2-oracle-mt`, the same props-driven LZMA2 harness compiled
  without `Z7_ST` so `MtCoder.c`, `LzFindMt.c` and `Threads.c` are in it, and
  `tests/lzma2_mt_parity.rs` compares against it at four block sizes and three
  thread counts over the whole corpus. The encoder-parity CI job runs it on all
  four platforms, and the round-trip fuzz target now asserts thread invariance
  for raw LZMA2 and for filtered `.xz`.
- `tools/lzma-bench --encode` takes `--threads`, splitting at the block size
  `xz -T` would use and timing against `xz -T<n>` at the same preset.
- The trust stages the encoder was missing, all of them required in CI. No
  library code changed for any of it; every finding it would have caught is a
  finding it can catch now.
  - **Memory safety.** The `memory-safety` job now also runs the encoder's
    tests under Valgrind's memcheck, with `LZMA_TURBO_CORPUS_MAX` capping the
    generated corpus so instrumenting every instruction fits the job rather
    than widening its timeout. `tests/guard_pages.rs` gained encoder cases:
    the input ending exactly at a guard page and the output buffer against
    one, from both ends, for `LzmaEncoder`, `Lzma2Encoder` and the threaded
    match finder.
  - **Data races.** A new `thread-sanitizer` job runs the threaded match
    finder, the block coder and the threaded decoder under ThreadSanitizer on
    x86-64 Linux, on a pinned nightly with `-Zbuild-std`. It was checked to
    fail on a race before being trusted to pass.
  - **Fuzzing.** `cargo xtask fuzz` splits its budget across every target, so
    the workflow's timeout keeps its meaning as targets are added, and a new
    `fuzz-check` job builds every target on every change - `fuzz/` is its own
    workspace, so nothing else does.
  - **Differential fuzzing against the SDK's encoder.**
    `fuzz/fuzz_targets/encode_differential.rs` picks the input *and* the
    settings and demands byte identity with the C, single- and
    multi-threaded, for `.lzma`, raw LZMA2, the delta filter and the x86
    branch converter. `tools/sdk-encoder` links `LzmaEnc.c`, `Lzma2Enc.c`,
    `LzFindMt.c`, `MtCoder.c`, `Bra*.c` and `Delta.c` from the pinned,
    digest-checked checkout into the fuzz binary.
  - **External decoders everywhere.** A pinned `xz` and a pinned `7zz`
    (`cargo xtask sevenzip`, a digest-checked download like `cargo xtask sdk`)
    are installed on all four `encoder-parity` platforms, and
    `LZMA_TURBO_XZ_REQUIRE` / `LZMA_TURBO_7ZZ_REQUIRE` turn a missing tool
    from a skip into a failure.
  - **Cross-platform byte identity.** `tests/golden.manifest` records the
    SHA-256 - taken with this crate's own `crypto::Sha256` - of a handful of
    inputs at fixed settings, and every platform's `test` job checks its bytes
    against it with `cargo xtask golden --check`. Parity alone is per
    platform, and would not notice the C and this port drifting together.
  - **`enc` in the feature lanes.** The wasm job checks `enc` with the
    in-guest checks and with the host hash hooks, and the `test` job builds
    and tests the `enc` feature on its own.

- An encoder. `LzFind.c`, `LzmaEnc.c` and `Lzma2Enc.c` from the same pinned
  LZMA SDK checkout the decoder came from, ported function by function: the
  six match finders (hc4, hc5, bt2, bt3, bt4, bt5), the range encoder, the
  price tables, the optimal parser, and the LZMA2 chunk layer with its
  copy-chunk fallback. It is bit-exact with the reference: one input at one
  setting produces the bytes the C produces, and `tests/lzma_parity.rs` and
  `tests/lzma2_encoder.rs` check that against binaries built from the pinned
  sources by `cargo xtask lzma-util`. `docs/encoder.md` has the C-to-Rust map
  and what was left out - `LzFindMt.c`, multi-threaded `Lzma2Enc`,
  `directInput`, and two constants the C derives from `sizeof(size_t)` that
  are pinned to their 64-bit values so one input compresses to one output
  everywhere.
- Writers for the three containers: `encode_lzma_alone` for `.lzma`,
  `Lzma2Encoder` for a raw LZMA2 stream, and `XzEncoder`/`encode_xz` for
  `.xz` - one stream, one or more blocks that declare both of their sizes, a
  correct index and footer, and CRC-32, CRC-64/XZ, SHA-256 or no check under
  the same feature gates the reader uses. The `.xz` frame has no counterpart
  in the SDK, so it is proved by decoding instead of by parity: every check
  type at several block sizes goes back through `XzReader`,
  `XzParallelReader` and `XzAdaptiveDecoder`, and then through `xz -t`,
  `xz -dc` and `7zz t`.
- The BCJ and delta filters, in the encode direction. `Delta_Encode` from
  `C/Delta.c` and the eight branch converters from `C/Bra.c`, `C/Bra86.c` and
  `C/BraIA64.c` (x86, PPC, IA64, ARM, ARMT, SPARC, ARM64, RISC-V) are ported
  beside the decode halves they already had, keeping the same carry contract,
  so encoding a buffer in pieces gives what encoding it whole gives. The `.xz`
  writer takes a filter chain — `XzEncoder::set_filters`,
  `encode_xz_with_filters` — validates it the way the reader validates one it
  has parsed, and writes the matching block-header filter flags.
  `tests/filter_parity.rs` compares every converter with the SDK's own, in
  both directions, byte for byte.
- A decode bug the new writer exposed: a block with a filter chain whose last
  bytes fell inside a converter's carry could make `XzAdaptiveDecoder` report
  the stream as truncated. The block decoder returned "no input consumed, no
  output produced" — its signal for *needs more input* — for a step that had
  in fact made progress. `XzReader` and `XzParallelReader` were unaffected.
- `std::io::Write` adapters behind `std`: `LzmaWriter`, `Lzma2Writer` and
  `XzWriter`, the mirror of the `Read` adapters the decoder has. `XzWriter`
  really streams - it emits each block as it fills - which the other two
  cannot, because the size in their header is not known until the writer is
  closed.
- A new default feature, `enc`, which carries all of the above and requires
  `crc`. The match finder's 256-entry byte table is the standard reflected
  CRC-32 table, and it is now derived from `crate::crc` rather than built
  again from `kCrcPoly`; the hash functions over it are unchanged. Turning
  `enc` off builds the crate exactly as 0.3.4 did.
- `xz::vli` gained `encode` and `push`, the other half of `decode`.
- Tooling: `cargo xtask lzma-util` builds the reference encoder and two
  props-driven oracles from the pinned SDK sources, plus `filter-oracle` over
  the SDK's own `Bra.c`, `Bra86.c`, `BraIA64.c` and `Delta.c`; CI runs them on the same
  four-platform matrix the XZ Utils suite uses, with
  `LZMA_TURBO_LZMA_UTIL_REQUIRE=1` so a missing oracle fails rather than
  skips. `tools/lzma-bench` gained `--encode`, which compresses to `.xz` at
  each preset and times it against `xz -T1 -N` on the same data, reporting
  output size alongside throughput. `xtask` no longer carries a hand-written
  SHA-256 for checking fetched tarballs; it uses the `sha2` crate, with the
  pinned digests unchanged. A new fuzz target, `encode_round_trip`, drives
  arbitrary bytes through all three writers and back.

- The bulk checksums can be handed to the embedding host on wasm. Two new
  features, `crc-host` and `crypto-host`, route CRC-32, CRC-64/XZ and SHA-256
  through plain `fn` pointers the embedder installs at start-up
  (`lzma_turbo::hooks::install_host_hash_hooks`) instead of computing them in
  the guest. Both libraries those checks normally use are there for
  instructions wasm does not have - `crc-fast` for the carry-less multiply
  units, `sha2` for the SHA extensions - so a host that has them can checksum
  an `.xz` stream far faster than the guest can, and the guest hands it nothing
  but a byte range it already owns.

  The public API is unchanged: `crc::Crc32`, `crc::Crc64Xz`, `crc::crc32`,
  `crc::crc64_xz` and `crypto::Sha256` keep their types and their methods, so
  the readers, the block checks and the multi-threaded checksum planner pick
  the delegation up with no change of their own. The features engage on
  `wasm32` only - on a native target they are accepted and inert, so feature
  unification in a mixed workspace cannot turn a native build into a
  delegating one - and they add no dependency. Checksum *folding*
  (`crc32_combine`, `crc64_xz_combine`) is never delegated: it is arithmetic
  on two integers, not a pass over data.

  The CRC hooks are seeded resumes in the finalized domain and must chain,
  `crc32(crc32(0, a), b) == crc32(0, a ++ b)`, which is what lets the streaming
  digests carry a plain integer instead of a host object. SHA-256, which has no
  seeded-resume form, is delegated as a streaming state behind an opaque handle
  - init, clone, update, finalize, drop - so a multi-gigabyte block is hashed
  as it decodes and never buffered; this crate closes every handle it opens
  exactly once. A missing or contract-violating hook panics rather than falling
  back in-guest, which would return correct bytes at exactly the speed the
  embedding exists to avoid. `src/hooks.rs` documents all of it.

  `examples/wasm_xz_conformance.rs` is a complete reference embedding for a
  core wasm module, and `tests/wasm_host_conformance.rs` is the reference host
  for its ABI: it decodes an `.xz` of each check type in a `wasm32-wasip1`
  guest under `wasmtime` and requires the report - decoded bytes, their
  digests, and the verdict on a stream whose stored check was corrupted - to
  equal the native decoder's byte for byte, then proves a guest with no hooks
  installed panics with the documented message. `wasmtime` is a
  dev-dependency, target-gated off wasm, and never enters the crate's graph.

- `XzParallelReader` now accepts a stream with no blocks. An empty input is a
  well-formed `.xz` file - `xz` writes one, and `good-0-empty.xz` and its
  concatenated and padded variants are in XZ Utils' own test suite - but the
  block plan built from the index treated an empty plan as an index that could
  not be mapped, and the reader refused the file with `IndexMismatch` where the
  sequential reader and the adaptive decoder both returned end of file.
- A filter chain may use the same filter more than once. The chain validator
  refused a repeated id, on the claim that xz's decoder refuses one;
  `lzma_validate_chain` does no such thing - it asks for 1-4 filters, every
  non-last filter to be usable as non-last, the last one to be usable as last,
  and at most three size-changing filters - so `good-1-3delta-lzma2.xz`, three
  delta filters before LZMA2, decodes with xz and was refused here as a bad
  chain by every reader. The four-filter cap and the BCJ alignment check are
  unchanged.
- The parallel block workers now require the LZMA2 end marker. A block was
  accepted once it had consumed its compressed size and produced the
  uncompressed size the index promised, but the end-of-stream control byte is
  inside the compressed size and a stream that stops without it is corrupt
  however well its sizes line up. `bad-1-lzma2-11.xz` decoded through
  `XzParallelReader` and through the threaded `XzAdaptiveDecoder`; the
  sequential `BlockDecoder` had always refused it.
- `LzmaReader` now refuses an end marker that arrives before the declared
  uncompressed size. The marker closed the stream wherever it appeared, so
  `bad-too_big_size-with_eopm.lzma` decoded short and reported success instead
  of the data error liblzma's `eopm_is_valid` gives it.
- `LzmaReader` now verifies the end of a known-size stream however the input
  arrives. Reaching the declared size ended the read there and then, so
  `bad-too_small_size-without_eopm-1.lzma`, which carries another literal after
  that point, was caught when the reader held the whole file and missed when it
  was fed a byte at a time. The reader now asks the decoder to
  confirm the end, which is the range coder being finished or the next symbol
  being the end marker, as liblzma does.

## 0.3.4 - 2026-09-17

- `live_threads()` no longer undercounts. A worker was counted from its own
  first instruction, but a thread does not run the moment it is spawned, so
  between the spawn and the OS scheduling it the pool reported fewer live
  workers than it held handles for. On an idle machine the gap is invisible;
  on a loaded two-core runner eight workers read as six. The count now rises
  with the handle and falls when the worker returns, which is what the
  documented "equal to `spawned_threads()` until cancelled" promised.

## 0.3.3 - 2026-09-17

0.3.2 was tagged and never reached crates.io; this carries its change too.

- An `.xz` block that declares no uncompressed size and runs past
  `max_unpack_bytes` (or the block cap) now fails with `TooMuchOutput`. It was
  reported as corrupt LZMA data: once the allowance was used up, LZMA2 was
  asked to read the end marker, failed on the chunk that followed instead, and
  that failure was returned as it stood. A single-threaded `xz` writes such
  blocks, so a caller hitting its own limit was told its file was broken.
- The committed test vectors are now marked binary, which fixes the Windows
  test lane. Git decides text from bytes by looking for a zero byte, and one
  small vector's uncompressed source file happens to have none, so a Windows
  checkout rewrote its three line endings and the file arrived three bytes
  longer than the stream it was compressed from. Every test that compared the
  two failed, on the assembly loop and on the portable one alike. The library
  was never affected - it decodes those streams correctly on every platform -
  but the Windows lane had therefore never been green, and nothing in the
  release gate ran the tests anywhere but Linux. The release workflow now
  runs the Windows and macOS lanes as well, and publishing waits for them.

## 0.3.2 - 2026-09-17

- The `aarch64` decode loop's assembly file now purges every macro it defines.
  Its macros are named after x86 mnemonics, and one of them, `shl`, is also a
  NEON instruction. An assembler macro outlives the file that defined it, so
  under LTO it shadowed `shl` in other crates' assembly and their build failed
  with "too many positional arguments". Seen on `aarch64-unknown-linux`; the
  decoder itself is unchanged.

## 0.3.1 - 2026-09-17

The crate is published as `lzma-turbo`. It was briefly on crates.io as
`lzma-fast`, with the same contents as 0.3.0; that name is
withdrawn. Only the crate and library names changed: replace `lzma_fast` with
`lzma_turbo` in paths and `lzma-fast` with `lzma-turbo` in manifests.

## 0.3.0 - 2026-09-17

The `.xz` container, behind the new default `xz` feature. 0.2.0's entry is
kept below as it stands: that work is unreleased, but the container is a
second public surface of its own size - a module, a reader, a filter set and a
dozen error variants - and versioning it separately keeps the two stories
apart for anyone reading the history.

- `xz::XzReader`: a `Read` adapter over an `.xz` file. Reads every stream in
  the file by default, as `xz -d` does, and verifies the stream header and
  footer, every block header's CRC-32 *before* believing any field in it, the
  declared compressed and uncompressed sizes, each block's check, the block
  and stream padding, and the index - against a running fold of the blocks
  rather than a list of them, so a stream of a million blocks costs the same
  state as a stream of one. `with_memory_limit`, `with_checks`,
  `allow_unverifiable` and `single_stream` on the reader; everything else on
  `xz::XzOptions`. A reserved bit set in the stream flags or in a block
  header's flags is an error, not something to skip past: 7-Zip 22.01 accepted
  both (CVE-2022-47112 for the stream flags, CVE-2022-47111 for the block
  flags), and a decoder that does not know what a flag means cannot know it
  parsed the rest of the header correctly.
- Filters: LZMA2, delta, and the eight BCJ converters (x86, ARM, ARM-Thumb,
  ARM64, PowerPC, SPARC, IA-64, RISC-V), each with the optional four-byte
  start-offset property, in chains of up to four in the order the format
  allows. Ported from `C/Bra.c`, `C/Bra86.c`, `C/BraIA64.c` and `C/Delta.c`,
  and public as `xz::bcj` and `xz::delta` so that other container code in this
  workspace can use them directly. The chain hands each stage a bounds-checked
  slice of the caller's buffer and counts what the stage says it wrote, so the
  class of CVE-2026-14266 (7-Zip before 26.02: the XZ mixer's running count of
  filtered output outran the destination buffer, a heap overflow) is not
  expressible here.
- Checks: none, CRC-32, CRC-64/XZ and SHA-256 (the last behind `crypto` or
  `native-crypto`). A stream whose check this build cannot compute is an error
  unless the caller opts in with `allow_unverifiable`, so unchecked bytes are
  never returned silently. The check is computed by whoever decoded the block,
  through the same `ChecksumPlan` machinery the LZMA2 workers use, and the
  caller's own split points are computed in the same pass.
- `xz::XzParallelReader`: block-parallel decoding of a seekable `.xz` file,
  ported in spirit from `C/XzDecMt.c`. The index of every stream is read
  first, so every block's offset and both its sizes are known before anything
  is decoded: blocks are scheduled directly, a worker's output buffer is also
  its dictionary, and the thread count is *degraded to fit* the caller's
  memory limit rather than the decode failing halfway through.
  `memory_estimate`, `threads`, `block_count` and `uncompressed_size` report
  what it will cost and what it will produce. Concatenated streams and stream
  padding are handled by walking the file's footers backwards. The source has
  to be `Read + Seek` but not `Send`; it is only ever read on the caller's
  thread.
- `xz::XzAdaptiveDecoder`: decoding an `.xz` file that is still arriving.
  Input is fed rather than read and output is drained as `(offset, bytes)`, so
  a caller chasing a download can write what it gets by position. Each block
  decides its own mode: a block whose header declares both its sizes and whose
  bytes have all arrived goes to a worker whole, and everything else - the
  tail being written, and any block whose header declares no compressed size -
  is chased on the caller's thread as it arrives. Blocks are consumed in file
  order and the chase runs only when no worker is outstanding, so output is
  always in order. `set_threads` takes effect at the next block, and
  `in_flight_bytes` reports what is held.
- `xz::XzAdaptiveDecoder::drain_upto(limit, sink)`: as `drain`, but stops once
  the sink has been handed `limit` bytes and keeps the rest of the block it was
  in the middle of for the next call. A caller implementing `Read` over the
  decoder can hand it the caller's own buffer instead of spilling whole blocks
  into one of its own, which makes its memory a function of what is in flight
  rather than of what has been fed.
- `xz::stream_table` and `xz::block_table`: every stream, and every block,
  located from the indexes of a seekable file without decoding anything.
  `block_table` is the whole file's block list in file order with output
  offsets relative to the file, which is what a caller deciding whether to
  widen a decode wants to see before it commits. `XzParallelReader` now uses
  `stream_table` rather than its own copy of the walk.
- `xz::probe`, `xz::single_stream_block_count` and
  `xz::is_single_stream_multi_block`: structural gates over the footer and
  index that decode nothing, for a caller choosing between a sequential and a
  parallel decode.
- `xz::XzIndex` and `xz::read_stream_index_ending_at`: the index of a stream,
  parsed from its footer, with per-block file offsets and sizes.
- `xz::XzError` carries the stream, the block and the file offset of every
  failure, and converts to `std::io::Error`.
- Every allocation the container makes is bounded before it is made, and a
  block's dictionary is clamped to the block's own declared uncompressed size,
  which is usually far below the dictionary the stream declares. The limits
  are listed in `docs/security.md`.

### LZMA2, asked for by the `sevenz-turbo` fork

- `Lzma2AdaptiveDecoder` no longer decodes on the calling thread while a worker
  is outstanding, and `set_chase(false)` turns the chase off for a caller whose
  input is already on disk. The chase decoder serialises the whole decoder
  while it holds the cursor - no worker may claim a run - and that is only the
  right trade when there is nothing else in flight, which is the
  arriving-stream case it was built for. For a stream already on disk it cost
  the fork a measured 1.50x against the same decoder's own parallel path, and
  measuring it here showed why the no-worker rule alone is not enough: fed in
  pieces smaller than a run, the chase takes every run before a worker can see
  it, and the decode never threads at all (21.7 s at one thread, 23.9 s at
  eight). With chasing off the decoder waits for the rest of the run instead,
  and the curve comes back. Off is advisory, not absolute: a run too large for
  the memory limit, a run the chase has already started, a single-threaded
  decoder, and everything after `end_of_input` are still decoded inline,
  because nothing else would decode them.
- `Lzma2AdaptiveDecoder::drain_upto(limit, sink)`, as on `XzAdaptiveDecoder`
  above and for the same reason.
- `lzma_turbo::run_boundaries(source, dict_prop)`: the runs of an LZMA2 stream
  in a `Read + Seek` source, found by seeking past chunk payloads rather than
  reading them, with the source's position restored. `Lzma2RunScanner` answers
  this for bytes as they arrive; this answers it for bytes already on disk.
  `Lzma2RunScanner::payload_remaining` and `skip_payload` are the two methods
  that make skipping possible, and are public for callers driving the scanner
  over their own source.
- `Lzma2ParallelReader`'s `Read + Send + 'static` bound is documented rather
  than removed: the reader is moved onto a thread that outlives the call, so a
  scoped thread cannot serve it. `docs/porting.md` has the table of which
  driver to use for a borrowed source.

### Fixed

- A block whose decode was interrupted by an earlier block's error is no
  longer decoded at all. Its `pre_code` was skipped - which is what lends the
  coder's buffer to the decoder as its dictionary - while the code loop ran
  anyway, so the block decoded into an empty dictionary: a panic in the
  portable loop and a store through a dangling pointer in the assembly one.
  Seen as a segfault on macOS and as `STATUS_ACCESS_VIOLATION` on
  windows-msvc, on corrupt input only, and reproduced in a no-assembly build
  on both.
- A bounded `drain_upto` no longer reports a truncated LZMA2 stream as
  finished. The chase decoder can stop mid-chunk when the caller's budget runs
  out; with the end marker as the next input byte, the input cursor reached
  the end of the stream with a chunk still owing output, and that was taken
  for a clean end. The stream now ends only where the chase decoder is between
  chunks. Found by fuzzing the new drain budget.
- `Lzma2AdaptiveDecoder` fed far ahead of a stream of small runs no longer
  spends its time moving its own input. The consumed front of the input buffer
  was dropped after every dispatched run, which moves everything behind it:
  with a gigabyte fed and 1 MiB runs - what `7zz -mx1` writes for data that
  does not compress - that was most of a gigabyte moved a thousand times. It is
  now dropped once it is half the buffer, or when `feed` needs the room. A
  1 GiB archive of that shape through the `sevenz-turbo` reader at 18 threads:
  4.6 s before, 1.3 s after, against 1.1 s for `7zz t`.

Packaging: the crate is the repository root (it was `crates/lzma-turbo`), and
its archive carries the library, the README, the changelog and the license
only. The tests share a helper with the benchmark tool and read repository
fixtures, so they run from a checkout.

## 0.2.0 (unreleased)

- Multi-threaded LZMA2 decoding behind the `std` feature, ported from
  `C/Lzma2DecMt.c` and the generic `C/MtDec.c` ring of worker threads:
  `Lzma2ParallelDecoder`, `Lzma2ParallelReader`, `Lzma2MtOptions` and
  `mt_memory_estimate`. A stream with no dictionary resets, or a run larger
  than the block budget, falls back to the single-threaded decoder for that
  region without buffering it.
- `Lzma2AdaptiveDecoder`: LZMA2 decoding for a stream that is still arriving.
  Input is fed rather than read and never blocks, output is polled as
  `(offset, bytes)` blocks in order or as decoded, the thread count can be
  changed mid-stream and takes effect at the next run boundary, memory in
  flight is accounted and bounded, and the decode can be cancelled. Worker
  threads are created at the first dispatch and parked, not torn down, across
  a mode change.
- Worker-side checksums for both threaded decoders: `Checksum::{None, Crc32,
  Crc64Xz, Sha256}` with `ChecksumPlan`, `Lzma2ParallelDecoder::decode_checksummed`,
  `Lzma2ParallelReader::with_checksums` / `take_checks` / `take_segments` and
  `Lzma2AdaptiveDecoder::set_checksum` / `take_checks`. Each worker checksums
  the block it produced before it queues for the write token, so the work is
  parallel; a checksum computed by the consumer as it drains runs inside the
  ring's one serialised section instead, which measured at 16% of an
  eight-thread decode. The caller passes the absolute unpacked offsets where
  its own boundaries fall (a 7z folder's sub-streams, say) and gets one CRC
  per piece between them, in a single pass. SHA-256 is per whole block and
  ignores split points, because it cannot be folded. Behind `crc`, with
  SHA-256 additionally behind `crypto` or `native-crypto`; opting out of all
  of it leaves the decode paths exactly as they were.
- `crc::CrcFolder`, `crc::Foldable`, `crc::crc32_combine` and
  `crc::crc64_xz_combine`: fold the checksums of pieces of a stream, pushed in
  any order, into the checksum of any contiguous range they tile, without
  re-reading a byte. Available without `std`.
- Measured against 7-Zip on a gigabyte: the parallel decoder is within a few
  per cent of `7zz t -mmt=N` across the whole thread curve on both aarch64
  macOS and x86_64 Linux, and 1.6x to 12x faster than lzma-rust2's
  `Lzma2ReaderMt` at every thread count. See `docs/perf-log.md`.
- `Lzma2RunScanner` and `Lzma2Run`: incremental, public discovery of the
  independently decodable runs in an LZMA2 stream, costing O(chunks) and no
  decoding.
- `Error::CorruptRun` locates corruption by run index and output offset, and
  `Error::Cancelled` reports a cancelled decode.
- Removed `crypto::Aes256Cbc` and `crypto::sevenz_key`, and with them the
  `aes` and `cbc` dependencies. The crate is LZMA, LZMA2 and xz; 7z archives
  — the header, folders, coder graphs, BCJ and delta filters, AES-256 and the
  `7zAes.c` key derivation — are a separate crate's job, a fork of
  `sevenz-rust2` that depends on this one. `crypto` now provides SHA-256
  alone, which is what an xz stream with check type 10 needs.
- Crypto backends swapped round, and both checks turned on by default:
  `crypto` (now default) is SHA-256 over `aws-lc-rs`, and the new
  `native-crypto` is the RustCrypto `sha2` one, taking precedence when both
  are enabled so that opting out of the C build cannot be undone by another
  crate in the graph. The `aws-lc` feature name is gone. `crc` is also default
  now, because every xz stream carries a check and two of the three check
  types are CRC-32 and CRC-64/XZ. `--no-default-features` still builds as
  `no_std` + `alloc` with none of it, and nothing in `src/lzma/` or
  `src/lzma2/` can reach any of it either way.
- `Lzma2Dec_Parse` is ported as `lzma2::parse`, and the LZMA2 chunk-header
  state machine it shares with the decoder is factored out into `lzma2::frame`
  so the parser and the decoder cannot drift apart.

## 0.1.0 (unreleased)

- LZMA1 and LZMA2 decoding, ported function by function from Igor Pavlov's
  `C/LzmaDec.c` and `C/Lzma2Dec.c` (LZMA SDK 26.03, public domain): the C fast
  loop, the `LzmaDec_TryDummy` careful path, `LzmaDec_WriteRem`,
  `LzmaDec_DecodeToDic` / `DecodeToBuf`, `LzmaProps_Decode`, and the LZMA2
  chunk framing with its prop, state and dictionary resets.
- `LzmaDecoder`, `Lzma2Decoder`, `LzmaProps`, `LzmaAloneHeader`, and the
  `LzmaReader` / `Lzma2Reader` `std::io::Read` adapters behind the default
  `std` feature. The crate also builds `--no-default-features` as `no_std` +
  `alloc`.
- The `asm` feature (on by default): the hand-written decode loops from the
  SDK's `Asm/arm64/LzmaDecOpt.S` and `Asm/x86/LzmaDecOpt.asm`, translated line
  by line into Rust `naked_asm!` and used on `aarch64` and `x86_64`. Every
  other target, and `--no-default-features --features std`, get the portable
  Rust port of the C loop, which stays the differential reference for the
  assembly.
- Optional support for what a container reader around LZMA needs: `crc` gives
  CRC-32 and CRC-64/XZ from `crc-fast`, and `crypto` gives SHA-256 with a
  choice of backend. The features are additive, and with both crypto backends
  compiled a test requires them to agree. (See 0.2.0 for the backend and
  default-feature layout these ended up with.)
- No dependencies in the decoder itself, no C and no build script: the assembly is `core::arch`
  inline assembly in the crate itself. Decode only.
