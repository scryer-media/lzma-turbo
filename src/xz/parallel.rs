//! Block-parallel decoding of a seekable `.xz` file.
//!
//! C: `C/XzDecMt.c`. The idea is the same - one thread reads blocks and hands
//! them out, workers decode whole blocks, the output is reassembled in order -
//! but the scheduling is simpler here because the index is read first: every
//! block's offset, compressed size and uncompressed size are known before a
//! byte is decoded, so there is no need for 7-Zip's "parse ahead and hope"
//! path or for its block-size guessing. The trade is that this reader needs a
//! seekable source; a pipe gets [`super::XzReader`], which is sequential.
//!
//! Memory is the other reason the index comes first. A worker costs its
//! block's output buffer (which is also its dictionary) plus the block as it
//! sits in the file, and the index says how big the largest of those is, so
//! the thread count can be *degraded to fit* the caller's limit instead of the
//! decode failing halfway through.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::io::{self, Read, Seek, SeekFrom};

use super::XzOptions;
use super::block::{BlockHeader, MAX_BLOCK_HEADER_SIZE, header_size_from_first_byte};
use super::check::BlockCheck;
use super::error::{XzError, XzErrorKind, XzResult};
use super::index::{MetaBudget, XzStreamIndex, stream_table_charged};
use super::pool::{BlockFail, PIECE, XzDone, XzJob, XzPool};
use super::reader::{Failed, XzReader};
use super::source::XzSource;
use super::stream::CheckType;
use crate::buffer::DicBuf;
use crate::mt::ReadAt;

/// What a worker costs besides its buffers: the LZMA2 probability table, which
/// is `1846 + (0x300 << (lc + lp))` sixteen-bit entries at the maximum
/// `lc + lp` LZMA2 allows, rounded up.
const PROBS_BYTES: u64 = 32 << 10;

/// One block of the file, as the index describes it.
#[derive(Debug, Clone, Copy)]
struct Plan {
    stream: u64,
    block_in_stream: u64,
    file_offset: u64,
    unpacked_offset: u64,
    unpacked_len: u64,
    unpadded_size: u64,
    padded_size: u64,
    check: CheckType,
}

/// A `Read` adapter that decodes an `.xz` file's blocks in parallel.
///
/// Construction reads the index of every stream in the file, which is where
/// all the structural validation happens: a file this cannot map is refused
/// here, before any thread is started, and the caller falls back to
/// [`super::XzReader`]. Decoding then reads blocks in file order, hands them
/// to workers, and reassembles the output in order.
///
/// The source has to be `Read + Seek`, but not `Send`: it is only ever read on
/// the caller's own thread. [`XzParallelReader::with_source`] takes one that
/// can be read at any offset from any thread instead, and then each worker
/// reads the block it decodes, in pieces, so no block is in memory packed.
///
/// When the decode comes down to one thread - asked for, all the memory limit
/// affords, or a file of one block - it runs as [`super::XzReader`] does, in
/// each block's dictionary, and costs what that does, unless that dictionary
/// costs more than holding the block. Bytes of a block are then returned
/// before its check is read. [`XzOptions::verified_output`] keeps the
/// whole-block hold at one thread too.
///
/// With [`XzOptions::window`], a held block whose uncompressed size is over
/// the backing's in-RAM limit is decoded on caller memory: the worker that
/// takes the block asks the allocator for a window of the block's size, and
/// the window is dropped once the block has been read out. The thread count
/// is the caller's, so up to [`XzParallelReader::threads`] windows are alive
/// at once; an allocator refusal fails the decode with
/// [`XzErrorKind::WindowAlloc`], the allocator's own error inside, as
/// [`XzOptions::window`] describes. A block over the backing's ceiling is
/// refused here with [`XzErrorKind::MemoryLimit`].
///
/// # Example
///
/// ```no_run
/// use std::fs::File;
/// use std::io::Read;
/// use lzma_turbo::xz::{XzOptions, XzParallelReader, XzReader};
///
/// # fn main() -> std::io::Result<()> {
/// let file = File::open("big.tar.xz")?;
/// let opts = XzOptions::default().with_threads(8).with_memory_limit(1 << 30);
/// let mut out = Vec::new();
/// match XzParallelReader::with_options(file, opts) {
///     Ok(mut r) => r.read_to_end(&mut out)?,
///     // Not a shape that can be decoded in parallel - a pipe-written file
///     // with no usable index, say. The sequential reader takes anything.
///     Err(_) => XzReader::new(File::open("big.tar.xz")?).read_to_end(&mut out)?,
/// };
/// # Ok(())
/// # }
/// ```
pub struct XzParallelReader<R: Read + Seek> {
    /// The source, while blocks are read from it here. A serial decode owns
    /// it instead.
    src: Option<R>,
    /// The source again, for the workers to read their own blocks from.
    at: Option<XzSource>,
    /// The decode, when one thread runs it as [`XzReader`] does.
    serial: Option<Box<XzReader<R>>>,
    opts: XzOptions,
    blocks: Vec<Plan>,
    /// Where `src` is positioned, so a contiguous run of blocks is read
    /// without a seek between them.
    pos: u64,
    next_dispatch: usize,
    next_emit: u64,
    pool: XzPool,
    threads: usize,
    in_flight: usize,
    ready: BTreeMap<u64, XzDone>,
    /// The block being handed to the caller.
    current: Option<(DicBuf, usize, usize)>,
    spare_out: Vec<Vec<u8>>,
    spare_in: Vec<Vec<u8>>,
    /// The probability table a one-thread held decode carries from block to
    /// block.
    probs: Vec<u16>,
    checks: Vec<BlockCheck>,
    total_out: u64,
    per_worker: u64,
    /// The malformed-stream error that stopped delivery. Every later read
    /// returns it again: a clean end after a failure would read as a whole
    /// file to a caller that retries. A source read by the workers latches
    /// its own errors here too: the block that failed has left the queue.
    failed: Option<Failed>,
}

impl<R: Read + Seek> XzParallelReader<R> {
    /// Maps the file and prepares to decode it with the default options.
    ///
    /// # Errors
    ///
    /// Any structural error in any stream's footer, index or header, and
    /// [`XzErrorKind::MemoryLimit`] if even one worker would not fit.
    pub fn new(src: R) -> XzResult<Self> {
        Self::with_options(src, XzOptions::default())
    }

    /// As [`XzParallelReader::new`], with options.
    ///
    /// # Errors
    ///
    /// As [`XzParallelReader::new`], plus [`XzErrorKind::TooMuchOutput`] if
    /// the index says the file decodes to more than the caller allows - which
    /// is known here, before anything is decoded.
    pub fn with_options(src: R, opts: XzOptions) -> XzResult<Self> {
        Self::build(src, None, opts)
    }

    /// `at`, when the workers are to read their own blocks, is `src` again.
    fn build(mut src: R, at: Option<XzSource>, opts: XzOptions) -> XzResult<Self> {
        // The indexes and the block plan built from them are charged to one
        // running total against the memory limit, as they are allocated.
        let mut budget = MetaBudget::new(opts.memory_limit);
        let streams = stream_table_charged(&mut src, &mut budget)?;
        let blocks = plan_blocks(&streams, &opts, &mut budget)?;

        // A block on caller memory costs its packed bytes alone: the memory
        // limit bounds what the decoder allocates itself.
        let largest_out = blocks
            .iter()
            .filter(|b| !lent(&opts, b.unpacked_len))
            .map(|b| b.unpacked_len)
            .max()
            .unwrap_or(0);
        let largest_in = blocks.iter().map(|b| b.padded_size).max().unwrap_or(0);
        // A worker that reads its own block holds one piece of it at a time.
        let largest_in = match at {
            Some(_) => largest_in.min(PIECE as u64),
            None => largest_in,
        };
        let per_worker = largest_out
            .checked_add(largest_in)
            .and_then(|v| v.checked_add(PROBS_BYTES))
            .ok_or_else(|| XzError::at(XzErrorKind::SizeMismatch, 0, 0))?;
        let want = if opts.threads == 0 {
            std::thread::available_parallelism().map_or(1, |n| n.get())
        } else {
            opts.threads
        };
        // Degrade rather than fail: the decode runs with as many workers as
        // the limit pays for, down to one.
        let budget = crate::mt::mt_memory_budget(opts.memory_limit);
        let affordable = usize::try_from(budget / per_worker.max(1)).unwrap_or(usize::MAX);
        // A block no slice on this target can hold is never held: the
        // decode runs on one thread, in the blocks' dictionaries.
        let holdable = isize::try_from(largest_out).is_ok();
        let threads = if holdable && crate::mt::can_start_threads() {
            want.min(affordable).min(blocks.len()).max(1)
        } else {
            1
        };

        // One thread gains nothing from holding a whole block: it decodes in
        // the block's dictionary instead, as `XzReader` does, and costs what
        // that does. C: `XzDecMt_Decode_ST`, which streams. Holding the block
        // until its check passes is the caller's to ask for. A dictionary
        // bigger than the held block keeps the hold, so one thread never
        // costs more than one worker and the estimate grows with threads.
        let serial = if threads == 1 && !opts.verified_output {
            serial_cost(&mut src, &blocks, per_worker, opts.window.as_ref())
        } else {
            None
        };
        if let Some(needed) = serial {
            if needed > opts.memory_limit {
                return Err(XzError::at(
                    XzErrorKind::MemoryLimit {
                        needed,
                        limit: opts.memory_limit,
                    },
                    0,
                    0,
                ));
            }
            let start = streams.first().map_or(0, |s| s.stream_offset);
            src.seek(SeekFrom::Start(start))
                .map_err(|_| XzError::at(XzErrorKind::TruncatedInput, 0, start))?;
            // The index has been read whole, so the streams it maps are the
            // file's: the serial reader reads every one of them.
            let serial = XzReader::with_options(src, opts.clone().with_concatenated(true));
            return Ok(XzParallelReader {
                src: None,
                at: None,
                serial: Some(Box::new(serial)),
                opts,
                blocks,
                pos: u64::MAX,
                next_dispatch: 0,
                next_emit: 0,
                pool: XzPool::new(),
                threads: 1,
                in_flight: 0,
                ready: BTreeMap::new(),
                current: None,
                spare_out: Vec::new(),
                spare_in: Vec::new(),
                probs: Vec::new(),
                checks: Vec::new(),
                total_out: 0,
                per_worker: needed,
                failed: None,
            });
        }
        // A held block over the window's ceiling is refused before anything
        // is decoded, and the allocator is never asked for it.
        if let Some(window) = &opts.window
            && let Some(b) = blocks.iter().find(|b| {
                lent(&opts, b.unpacked_len)
                    && !usize::try_from(b.unpacked_len).is_ok_and(|len| window.admits(len))
            })
        {
            return Err(XzError::in_block(
                XzErrorKind::MemoryLimit {
                    needed: b.unpacked_len,
                    limit: window.max_len(),
                },
                b.stream,
                b.block_in_stream,
                b.file_offset,
            ));
        }
        if per_worker > opts.memory_limit {
            return Err(XzError::at(
                XzErrorKind::MemoryLimit {
                    needed: per_worker,
                    limit: opts.memory_limit,
                },
                0,
                0,
            ));
        }
        if !holdable {
            return Err(XzError::at(
                XzErrorKind::MemoryLimit {
                    needed: largest_out,
                    limit: isize::MAX as u64,
                },
                0,
                0,
            ));
        }

        Ok(XzParallelReader {
            src: Some(src),
            at,
            serial: None,
            opts,
            blocks,
            pos: u64::MAX,
            next_dispatch: 0,
            next_emit: 0,
            pool: XzPool::new(),
            threads,
            in_flight: 0,
            ready: BTreeMap::new(),
            current: None,
            spare_out: Vec::new(),
            spare_in: Vec::new(),
            probs: Vec::new(),
            checks: Vec::new(),
            total_out: 0,
            per_worker,
            failed: None,
        })
    }

    /// How many worker threads this decode will use, after degrading to fit
    /// the memory limit.
    #[must_use]
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// What the decode will cost at its peak, in bytes: one block's output
    /// buffer, one block's compressed bytes and one probability table per
    /// worker, sized by the largest block in the file. Only bytes in RAM
    /// count: a block whose buffer goes on [`XzOptions::window`] memory adds
    /// its compressed bytes and nothing for its output. With
    /// [`XzParallelReader::with_source`] a worker holds at most 256 KiB of
    /// its block's compressed bytes, and that is what is counted for them.
    ///
    /// A one-thread decode without [`XzOptions::verified_output`] holds no
    /// block when that is cheaper: it costs the largest block's dictionary,
    /// clamped to the block as [`XzReader`] clamps it, plus its input buffer
    /// and probability table. When that would be more than one worker - a
    /// header that leaves out the block's size asks for its whole dictionary -
    /// the decode holds the block as before. Either way one thread costs no
    /// more than one worker, so the estimate grows with the thread count.
    #[must_use]
    pub fn memory_estimate(&self) -> u64 {
        self.per_worker.saturating_mul(self.threads as u64)
    }

    /// How many blocks the file has, across every stream.
    #[must_use]
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// What the index says the file decodes to.
    #[must_use]
    pub fn uncompressed_size(&self) -> u64 {
        self.blocks.iter().map(|b| b.unpacked_len).sum()
    }

    /// The per-block checks computed so far, in block order. Only collected
    /// when the options carry a [`crate::ChecksumPlan`].
    #[must_use]
    pub fn block_checks(&self) -> &[BlockCheck] {
        match &self.serial {
            Some(serial) => serial.block_checks(),
            None => &self.checks,
        }
    }

    /// Gives the underlying source back.
    pub fn into_inner(self) -> R {
        match self.serial {
            Some(serial) => serial.into_inner(),
            None => self.src.expect("a source or a serial decode"),
        }
    }

    /// The source, which blocks are read from here unless a serial decode
    /// owns it.
    fn src(&mut self) -> &mut R {
        self.src.as_mut().expect("read by the serial decode")
    }

    /// Reads one block's bytes, unless its worker is to read them, and hands
    /// the block to a worker.
    fn dispatch_one(&mut self) -> io::Result<()> {
        let plan = self.blocks[self.next_dispatch];
        let bytes = match self.at {
            Some(_) => self.spare_in.pop().unwrap_or_default(),
            None => self.read_packed(&plan)?,
        };

        // Grow the pool only as far as there is work for it.
        if self.pool.spawned() < self.threads {
            self.pool.grow();
        }
        let unpacked_len = held_len(&plan)?;
        let (out, window) = self.block_buf(unpacked_len);
        let job = XzJob {
            index: self.next_dispatch as u64,
            stream: plan.stream,
            block_in_stream: plan.block_in_stream,
            file_offset: plan.file_offset,
            unpacked_offset: plan.unpacked_offset,
            unpacked_len,
            unpadded_size: plan.unpadded_size,
            bytes,
            src: self.at.clone(),
            check: plan.check,
            verify: self.opts.verify_checks,
            plan: self.opts.plan.clone(),
            out,
            window,
            window_err: None,
        };
        self.pool
            .dispatch(job)
            .map_err(|k| io::Error::from(XzError::at(k, plan.stream, plan.file_offset)))?;
        self.next_dispatch += 1;
        self.in_flight += 1;
        Ok(())
    }

    /// One block as it sits in the file, in a recycled buffer.
    fn read_packed(&mut self, plan: &Plan) -> io::Result<Vec<u8>> {
        if self.pos != plan.file_offset {
            self.src().seek(SeekFrom::Start(plan.file_offset))?;
            self.pos = plan.file_offset;
        }
        let want = usize::try_from(plan.padded_size).map_err(|_| {
            io::Error::from(XzError::at(
                XzErrorKind::SizeMismatch,
                plan.stream,
                plan.file_offset,
            ))
        })?;
        let mut bytes = self.spare_in.pop().unwrap_or_default();
        bytes.clear();
        // The index gives the exact bound. Geometric growth here can retain
        // a second packed block when the next block is only a few bytes larger.
        bytes.try_reserve_exact(want).map_err(|_| {
            io::Error::from(XzError::at(
                XzErrorKind::MemoryLimit {
                    needed: plan.padded_size,
                    limit: self.opts.memory_limit,
                },
                plan.stream,
                plan.file_offset,
            ))
        })?;
        bytes.resize(want, 0u8);
        self.src().read_exact(&mut bytes)?;
        self.pos += plan.padded_size;
        Ok(bytes)
    }

    /// The buffer a block's job carries: a recycled one for a block that
    /// stays in RAM, or nothing and the backing for one whose worker asks
    /// the allocator for its own window.
    fn block_buf(&mut self, unpacked_len: usize) -> (DicBuf, Option<crate::WindowBacking>) {
        match &self.opts.window {
            Some(window) if window.covers(unpacked_len) => {
                (DicBuf::default(), Some(window.clone()))
            }
            _ => (
                DicBuf::Owned(self.spare_out.pop().unwrap_or_default()),
                None,
            ),
        }
    }

    /// Makes sure the next block in output order is in hand.
    fn advance(&mut self) -> io::Result<bool> {
        if self.threads == 1 && self.next_dispatch < self.blocks.len() {
            // C: XzDecMt_Decode_ST uses bounded input on the caller thread.
            // Preserve indexed, whole-block verification before adoption.
            let plan = self.blocks[self.next_dispatch];
            if self.pos != plan.file_offset {
                self.src().seek(SeekFrom::Start(plan.file_offset))?;
            }
            self.pos = u64::MAX;
            let unpacked_len = held_len(&plan)?;
            let (out, window) = self.block_buf(unpacked_len);
            let mut job = XzJob {
                index: self.next_dispatch as u64,
                stream: plan.stream,
                block_in_stream: plan.block_in_stream,
                file_offset: plan.file_offset,
                unpacked_offset: plan.unpacked_offset,
                unpacked_len,
                unpadded_size: plan.unpadded_size,
                bytes: self.spare_in.pop().unwrap_or_default(),
                src: None,
                check: plan.check,
                verify: self.opts.verify_checks,
                plan: self.opts.plan.clone(),
                out,
                window,
                window_err: None,
            };
            let src = self.src.as_mut().expect("read by the serial decode");
            let checks = match super::pool::decode_block_reader(&mut job, src, &mut self.probs) {
                Ok(checks) => checks,
                Err(error) => {
                    // As in the worker path, malformed blocks stop delivery.
                    // A source I/O error remains retryable with a fresh seek,
                    // but for a source read by position, which fails alike
                    // at every thread count.
                    self.failed = match self.at {
                        Some(_) => Some(Failed::keep(&error)),
                        None => super::error::located(&error).map(Failed::Xz),
                    };
                    return Err(error);
                }
            };
            self.pos = plan.file_offset + plan.padded_size;
            self.next_dispatch += 1;
            self.adopt(XzDone {
                index: job.index,
                stream: job.stream,
                block_in_stream: job.block_in_stream,
                file_offset: job.file_offset,
                unpacked_len: job.unpacked_len,
                res: Ok(()),
                out: job.out,
                lent: job.window.is_some(),
                bytes: job.bytes,
                checks,
                window_err: None,
            })?;
            return Ok(true);
        }
        loop {
            if let Some(done) = self.ready.remove(&self.next_emit) {
                return self.adopt(done).map(|()| true);
            }
            // Completed blocks waiting for order still own both buffers.
            // Release their admission slot only when adopted, not collected;
            // otherwise a slow earlier block permits an archive-sized backlog.
            while self.in_flight + self.ready.len() < self.threads
                && self.next_dispatch < self.blocks.len()
            {
                self.dispatch_one()?;
            }
            if self.in_flight == 0 {
                // Nothing outstanding and nothing left to send: the file is
                // decoded.
                return Ok(false);
            }
            let Some(done) = self.pool.collect() else {
                return Err(io::Error::from(XzError::at(
                    XzErrorKind::Lzma(crate::Error::InternalFailure),
                    0,
                    0,
                )));
            };
            self.in_flight -= 1;
            self.ready.insert(done.index, done);
        }
    }

    /// Takes a finished block as the current output, or reports why it failed.
    fn adopt(&mut self, done: XzDone) -> io::Result<()> {
        let XzDone {
            index: _,
            stream,
            block_in_stream,
            file_offset,
            unpacked_len,
            res,
            out,
            lent: _,
            bytes,
            checks,
            window_err,
        } = done;
        self.spare_in.push(bytes);
        if let Err(fail) = res {
            out.recycle_into(&mut self.spare_out);
            let error = match fail {
                BlockFail::Xz(kind) => {
                    let at = XzError::in_block(kind, stream, block_in_stream, file_offset);
                    super::error::to_io(at, window_err)
                }
                BlockFail::Read(error) => error,
            };
            self.failed = Some(Failed::keep(&error));
            return Err(error);
        }
        if let Some(c) = checks
            && !self.opts.plan.is_none()
        {
            self.checks.push(c);
        }
        self.next_emit += 1;
        self.current = Some((out, 0, unpacked_len));
        Ok(())
    }
}

impl XzParallelReader<XzSource> {
    /// A decode of the `.xz` file that is the `len` bytes of `source` at
    /// `offset`, whose workers each read their own block, in pieces of at
    /// most 256 KiB, while they decode it.
    ///
    /// [`XzParallelReader::with_options`] reads each block whole on the
    /// caller's thread and hands it over, so up to
    /// [`XzParallelReader::threads`] packed blocks are in memory. Here none
    /// is, and [`XzOptions::memory_limit`] may pay for more threads. The
    /// output and the format errors are the same. Offsets in errors count
    /// from `offset`.
    ///
    /// `len` must be exact: an xz file is mapped from its end. Only the
    /// bytes in that range are read, and some of them more than once: the
    /// indexes first, then the blocks.
    ///
    /// An error of the source's own stops delivery at the block it hit,
    /// after every block before it, and every later read returns one of the
    /// same kind. A source that ends before `len` does is one:
    /// [`io::ErrorKind::UnexpectedEof`].
    ///
    /// # Errors
    ///
    /// As [`XzParallelReader::with_options`]. A source error while the
    /// indexes are read, a range that ends past what an offset can say among
    /// them, is [`XzErrorKind::TruncatedInput`].
    ///
    /// # Example
    ///
    /// ```no_run
    /// use std::fs::File;
    /// use std::io::Read;
    /// use std::sync::Arc;
    /// use lzma_turbo::xz::{XzOptions, XzParallelReader};
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let file = File::open("big.tar.xz")?;
    /// let len = file.metadata()?.len();
    /// let opts = XzOptions::default().with_threads(8).with_memory_limit(1 << 30);
    /// let mut reader = XzParallelReader::with_source(Arc::new(file), 0, len, opts)?;
    /// let mut out = Vec::new();
    /// reader.read_to_end(&mut out)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_source(
        source: Arc<dyn ReadAt + Send + Sync>,
        offset: u64,
        len: u64,
        opts: XzOptions,
    ) -> XzResult<Self> {
        if offset.checked_add(len).is_none() {
            return Err(XzError::at(XzErrorKind::TruncatedInput, 0, 0));
        }
        let source = XzSource::new(source, offset, len);
        Self::build(source.clone(), Some(source), opts)
    }
}

impl<R: Read + Seek> Read for XzParallelReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if let Some(failed) = &self.failed {
            return Err(failed.again());
        }
        if out.is_empty() {
            return Ok(0);
        }
        if let Some(serial) = self.serial.as_mut() {
            return match serial.read(out) {
                Ok(n) => {
                    self.total_out += n as u64;
                    Ok(n)
                }
                Err(error) => {
                    // As with whole blocks, a malformed stream stops delivery
                    // and a source I/O error may be retried.
                    self.failed = super::error::located(&error).map(Failed::Xz);
                    Err(error)
                }
            };
        }
        loop {
            if let Some((buf, pos, len)) = self.current.as_mut() {
                if *pos < *len {
                    let n = (*len - *pos).min(out.len());
                    out[..n].copy_from_slice(&buf[*pos..*pos + n]);
                    *pos += n;
                    self.total_out += n as u64;
                    return Ok(n);
                }
                // A lent window is dropped here, before the next block is
                // dispatched, so the windows alive never exceed the threads.
                let (buf, _, _) = self.current.take().expect("current");
                buf.recycle_into(&mut self.spare_out);
            }
            if !self.advance()? {
                return Ok(0);
            }
        }
    }
}

/// What decoding `blocks` one after another in their dictionaries costs at its
/// peak: the largest dictionary any block's header asks for, clamped as
/// [`XzReader`] clamps it, plus the reader's input buffer and a probability
/// table. Reads each block's header, which the index does not carry.
///
/// `None` once the cost passes `cap`, what a held block costs: a header that
/// leaves out the block's size gets the whole advertised dictionary, which
/// for `xz -9` is 64 MiB however small the block, and a stream of no blocks
/// holds nothing but the probability table. Also `None` for a header that
/// cannot be read, which the held decode then reports at that block.
///
/// A dictionary that goes on `window`'s memory, as [`XzReader`] puts it
/// there, counts nothing: the cost is what stays in RAM.
fn serial_cost<R: Read + Seek>(
    src: &mut R,
    blocks: &[Plan],
    cap: u64,
    window: Option<&crate::WindowBacking>,
) -> Option<u64> {
    let fixed = super::reader::BUF as u64 + PROBS_BYTES;
    if fixed > cap {
        return None;
    }
    let mut dict = 0u64;
    let mut header = [0u8; MAX_BLOCK_HEADER_SIZE];
    for plan in blocks {
        src.seek(SeekFrom::Start(plan.file_offset)).ok()?;
        src.read_exact(&mut header[..1]).ok()?;
        let size = header_size_from_first_byte(header[0])?;
        src.read_exact(&mut header[1..size]).ok()?;
        let parsed = BlockHeader::parse(&header[..size]).ok()?;
        // The dictionary as `XzReader` allocates it, rounded up, which is
        // also what it checks against the memory limit.
        let block_dict =
            super::blockdec::dict_props(parsed.chain.dict_prop, parsed.uncompressed_size)
                .ok()?
                .dic_buf_size();
        if window.is_some_and(|w| w.covers(block_dict)) {
            continue;
        }
        dict = dict.max(block_dict as u64);
        if dict.saturating_add(fixed) > cap {
            return None;
        }
    }
    Some(dict + fixed)
}

/// A held block's length as its buffer's: `with_options` refused every
/// held block that a slice on this target cannot hold.
fn held_len(plan: &Plan) -> io::Result<usize> {
    usize::try_from(plan.unpacked_len).map_err(|_| {
        io::Error::from(XzError::at(
            XzErrorKind::Lzma(crate::Error::InternalFailure),
            plan.stream,
            plan.file_offset,
        ))
    })
}

/// Whether a block's held buffer goes on the options' window memory.
fn lent(opts: &XzOptions, unpacked_len: u64) -> bool {
    opts.window
        .as_ref()
        .is_some_and(|w| unpacked_len > w.in_memory_limit())
}

/// Turns the indexes into the block list, checking the caller's caps against
/// what the index says before anything is decoded.
fn plan_blocks(
    streams: &[XzStreamIndex],
    opts: &XzOptions,
    budget: &mut MetaBudget,
) -> XzResult<Vec<Plan>> {
    let count = streams
        .iter()
        .try_fold(0usize, |n, s| n.checked_add(s.index.records.len()))
        .ok_or_else(|| XzError::at(XzErrorKind::IndexMismatch, 0, 0))?;
    let mut blocks = Vec::new();
    budget
        .reserve(&mut blocks, count)
        .map_err(|k| XzError::at(k, 0, 0))?;
    let mut unpacked_offset = 0u64;
    let mut total = 0u64;
    for (stream_no, s) in streams.iter().enumerate() {
        let stream = stream_no as u64;
        let entries = s
            .index
            .blocks_charged(s.stream_offset, budget)
            .map_err(|k| XzError::at(k, stream, s.stream_offset))?
            .ok_or_else(|| XzError::at(XzErrorKind::IndexMismatch, stream, s.stream_offset))?;
        for (i, e) in entries.iter().enumerate() {
            let unpacked_len = e.record.uncompressed_size;
            if e.record.uncompressed_size > opts.max_block_size {
                return Err(XzError::in_block(
                    XzErrorKind::TooMuchOutput {
                        limit: opts.max_block_size,
                    },
                    stream,
                    i as u64,
                    e.file_offset,
                ));
            }
            total = total
                .checked_add(e.record.uncompressed_size)
                .ok_or_else(|| XzError::at(XzErrorKind::SizeMismatch, stream, e.file_offset))?;
            if let Some(cap) = opts.max_unpack_bytes
                && total > cap
            {
                return Err(XzError::in_block(
                    XzErrorKind::TooMuchOutput { limit: cap },
                    stream,
                    i as u64,
                    e.file_offset,
                ));
            }
            let padded_size = e
                .record
                .padded_size()
                .ok_or_else(|| XzError::at(XzErrorKind::IndexMismatch, stream, e.file_offset))?;
            blocks.push(Plan {
                stream,
                block_in_stream: i as u64,
                file_offset: e.file_offset,
                unpacked_offset,
                unpacked_len,
                unpadded_size: e.record.unpadded_size,
                padded_size,
                check: s.header.flags.check,
            });
            unpacked_offset += e.record.uncompressed_size;
        }
        // The located entries were only read to build the plan.
        budget.release_items::<super::index::XzBlockEntry>(entries.capacity());
        // A stream whose check this build cannot compute is refused here for
        // the same reason the sequential reader refuses it: unchecked bytes
        // are never returned by accident.
        let check = s.header.flags.check;
        if opts.verify_checks && !check.is_verifiable() && !opts.allow_unverifiable {
            return Err(XzError::at(
                XzErrorKind::UnsupportedCheck,
                stream,
                s.stream_offset,
            ));
        }
    }
    // A stream with no blocks at all is well formed - `xz` writes one for an
    // empty input - so an empty plan is a file that decodes to nothing, not a
    // file this reader cannot map. C: `XzDecMt_Decode`, whose block loop runs
    // zero times and still returns `SZ_OK`.
    Ok(blocks)
}

#[cfg(all(test, feature = "enc"))]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// `file`, a one-block stream, with its index saying the block decodes
    /// to `unpacked` bytes.
    #[cfg(feature = "enc")]
    fn claiming(file: &[u8], unpacked: u64) -> Vec<u8> {
        use crate::crc::crc32;
        let footer = &file[file.len() - 12..];
        let index_size = (u32::from_le_bytes(footer[4..8].try_into().unwrap()) as usize + 1) * 4;
        let mut streams =
            stream_table_charged(&mut Cursor::new(file), &mut MetaBudget::new(u64::MAX)).unwrap();
        let record = streams[0].index.records.pop().unwrap();
        let mut index = alloc::vec![0x00u8, 1];
        for mut v in [record.unpadded_size, unpacked] {
            while v >= 0x80 {
                index.push((v as u8) | 0x80);
                v >>= 7;
            }
            index.push(v as u8);
        }
        while index.len() % 4 != 0 {
            index.push(0);
        }
        index.extend_from_slice(&crc32(&index).to_le_bytes());
        let mut out = file[..file.len() - 12 - index_size].to_vec();
        out.extend_from_slice(&index);
        let mut tail = ((index.len() / 4 - 1) as u32).to_le_bytes().to_vec();
        tail.extend_from_slice(&footer[8..10]);
        out.extend_from_slice(&crc32(&tail).to_le_bytes());
        out.extend_from_slice(&tail);
        out.extend_from_slice(b"YZ");
        out
    }

    /// A block the index says is larger than a 32-bit `usize` is planned
    /// whole, not refused while the index is read.
    #[cfg(feature = "enc")]
    #[test]
    fn a_block_past_the_address_space_is_planned_whole() {
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(4096);
        let one = crate::encode_xz(&[7; 4096], &props, CheckType::Crc64, 4096).unwrap();
        let file = claiming(&one, 5 << 30);
        let mut budget = MetaBudget::new(u64::MAX);
        let streams = stream_table_charged(&mut Cursor::new(&file), &mut budget).unwrap();
        let blocks = plan_blocks(&streams, &XzOptions::default(), &mut budget).unwrap();
        assert_eq!(blocks[0].unpacked_len, 5 << 30);
    }

    /// Four streams of one 400 MiB block: given no limit, a 32-bit target
    /// holds the two 1 GiB pays for, a 64-bit one all four. A caller's limit
    /// is the caller's on either.
    #[cfg(feature = "enc")]
    #[test]
    fn with_no_limit_a_32_bit_target_holds_what_one_gib_pays_for() {
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(4096);
        let one = crate::encode_xz(&[7; 4096], &props, CheckType::Crc64, 4096).unwrap();
        let file = claiming(&one, 400 << 20).repeat(4);
        let threads = |opts: XzOptions| {
            XzParallelReader::with_options(Cursor::new(&file), opts.with_threads(4))
                .unwrap()
                .threads()
        };
        let unlimited = if usize::BITS == 64 { 4 } else { 2 };
        assert_eq!(threads(XzOptions::default()), unlimited);
        assert_eq!(threads(XzOptions::default().with_memory_limit(2 << 30)), 4);
    }

    /// On a 32-bit target such a block is decoded on one thread in its
    /// dictionary, and refused with a typed error when it must be held.
    #[cfg(all(feature = "enc", target_pointer_width = "32"))]
    #[test]
    fn a_block_past_the_address_space_is_never_held() {
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(4096);
        let one = crate::encode_xz(&[7; 4096], &props, CheckType::Crc64, 4096).unwrap();
        let file = claiming(&one, 5 << 30);
        let opts = XzOptions::default().with_threads(4);
        let r = XzParallelReader::with_options(Cursor::new(&file), opts.clone()).unwrap();
        assert_eq!(r.threads(), 1);
        let mut held = opts;
        held.verified_output = true;
        let err = XzParallelReader::with_options(Cursor::new(&file), held)
            .err()
            .unwrap();
        assert!(matches!(
            err.kind,
            XzErrorKind::MemoryLimit { needed, .. } if needed == 5 << 30
        ));
    }

    #[test]
    fn bounded_single_worker_input_preserves_verified_delivery() {
        struct ShortReads {
            source: Cursor<Vec<u8>>,
            calls: usize,
            largest: usize,
        }
        impl Read for ShortReads {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                self.calls += 1;
                self.largest = self.largest.max(bytes.len());
                if self.calls.is_multiple_of(7) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let n = bytes.len().min(997);
                self.source.read(&mut bytes[..n])
            }
        }
        impl Seek for ShortReads {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.source.seek(position)
            }
        }
        let mut state = 0x12345678u32;
        let plain: Vec<u8> = (0..1_100_003)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(4096);
        let archive = crate::encode_xz(&plain, &props, CheckType::Crc64, 400_001).unwrap();
        let source = ShortReads {
            source: Cursor::new(archive.clone()),
            calls: 0,
            largest: 0,
        };
        let mut reader = XzParallelReader::with_options(
            source,
            XzOptions::default()
                .with_threads(1)
                .with_verified_output(true),
        )
        .unwrap();
        let first = reader.blocks[0];
        reader.src().largest = 0;
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, plain);
        assert!(reader.src().largest <= 256 << 10);
        assert!(reader.spare_in.iter().all(|b| b.capacity() <= 256 << 10));
        assert_eq!(reader.pool.spawned(), 0);
        // A slightly larger packed block must not double reusable storage.
        let mut queued = XzParallelReader::with_options(
            Cursor::new(&archive),
            XzOptions::default().with_threads(2),
        )
        .unwrap();
        let packed = first.padded_size as usize;
        queued.spare_in.push(Vec::with_capacity(packed - 1));
        queued.dispatch_one().unwrap();
        let done = queued.pool.collect().unwrap();
        done.res.unwrap();
        assert_eq!(done.bytes.capacity(), packed);
        let start = first.file_offset as usize;
        let header_size = super::super::block::header_size_from_first_byte(archive[start]).unwrap();
        // Both an early end marker and a corrupt check must expose no bytes
        // of the failed block, exactly as the buffered worker does.
        for at in [start + header_size, start + first.padded_size as usize - 1] {
            let mut bad = archive.clone();
            if at == start + header_size {
                bad[at] = 0;
            } else {
                bad[at] ^= 0x80;
            }
            let mut errors = Vec::new();
            for threads in [1, 2] {
                let mut r = XzParallelReader::with_options(
                    Cursor::new(&bad),
                    XzOptions::default()
                        .with_threads(threads)
                        .with_verified_output(true),
                )
                .unwrap();
                let mut output = Vec::new();
                let error = r.read_to_end(&mut output).unwrap_err();
                assert!(output.is_empty());
                let error = *error.get_ref().unwrap().downcast_ref::<XzError>().unwrap();
                errors.push(error.kind);
                let again = r.read(&mut [0; 1]).unwrap_err();
                assert_eq!(
                    again.get_ref().unwrap().downcast_ref::<XzError>(),
                    Some(&error)
                );
            }
            assert_eq!(errors[0], errors[1]);
        }
    }

    #[test]
    fn one_thread_decodes_serially_unless_verified_output_is_asked_for() {
        let mut state = 0x9e3779b9u32;
        let plain: Vec<u8> = (0..700_001)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % 7) as u8
            })
            .collect();
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(1 << 16);
        let one = crate::encode_xz(&plain, &props, CheckType::Crc64, 200_000).unwrap();
        // Two streams with padding between them, as `xz` concatenates.
        let mut archive = one.clone();
        archive.extend_from_slice(&[0; 4]);
        archive.extend_from_slice(&one);
        let mut both = plain.clone();
        both.extend_from_slice(&plain);

        let estimate = |opts: XzOptions| {
            XzParallelReader::with_options(Cursor::new(&archive), opts)
                .unwrap()
                .memory_estimate()
        };
        let serial = estimate(XzOptions::default().with_threads(1));
        let held = estimate(
            XzOptions::default()
                .with_threads(1)
                .with_verified_output(true),
        );
        let mut reader = XzParallelReader::with_options(
            Cursor::new(&archive),
            XzOptions::default().with_threads(1),
        )
        .unwrap();
        assert!(reader.serial.is_some());
        assert_eq!(reader.threads(), 1);
        // The block's dictionary, clamped to the block, plus the reader's
        // input buffer and probabilities: well under one held block.
        assert_eq!(
            serial,
            (1 << 16) + super::super::reader::BUF as u64 + PROBS_BYTES
        );
        assert!(serial < held);
        let mut last = serial;
        for threads in [2, 4] {
            let next = estimate(XzOptions::default().with_threads(threads));
            assert!(next >= last, "{threads} threads cost less than fewer");
            last = next;
        }
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, both);
        assert_eq!(reader.pool.spawned(), 0);
        assert_eq!(reader.into_inner().position(), archive.len() as u64);

        // The serial figure is the limit it is held to.
        let refused = XzParallelReader::with_options(
            Cursor::new(&archive),
            XzOptions::default()
                .with_threads(1)
                .with_memory_limit(serial - 1),
        )
        .err()
        .expect("a limit below the serial cost");
        assert_eq!(
            refused.kind,
            XzErrorKind::MemoryLimit {
                needed: serial,
                limit: serial - 1,
            }
        );
        XzParallelReader::with_options(
            Cursor::new(&archive),
            XzOptions::default()
                .with_threads(1)
                .with_memory_limit(serial),
        )
        .unwrap();

        // A corrupt check fails the decode and the reader stays failed, as a
        // held decode does: every later read returns the error again. Bytes
        // before the check have been delivered.
        let mut bad = archive.clone();
        let first = reader_blocks(&archive)[0];
        let at = first.file_offset as usize + first.padded_size as usize - 1;
        bad[at] ^= 0x80;
        let mut r =
            XzParallelReader::with_options(Cursor::new(&bad), XzOptions::default().with_threads(1))
                .unwrap();
        let mut output = Vec::new();
        let error = r.read_to_end(&mut output).unwrap_err();
        assert!(error.get_ref().unwrap().is::<XzError>());
        assert!(output.len() as u64 <= first.unpacked_len);
        let again = r.read(&mut [0; 1]).unwrap_err();
        assert_eq!(
            again.get_ref().unwrap().downcast_ref::<XzError>(),
            error.get_ref().unwrap().downcast_ref::<XzError>()
        );
    }

    #[test]
    fn one_thread_holds_the_block_when_its_header_asks_for_more_dictionary() {
        let plain: Vec<u8> = (0..300_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(1 << 16);
        let mut archive = crate::encode_xz(&plain, &props, CheckType::Crc64, 0).unwrap();
        // Rewrite the one block's header as a streaming `xz -9` writes it: no
        // sizes, a 64 MiB dictionary. The header keeps its length, so the
        // index still holds.
        let first = reader_blocks(&archive)[0];
        let start = first.file_offset as usize;
        let size = super::super::block::header_size_from_first_byte(archive[start]).unwrap();
        let header = &mut archive[start..start + size];
        header[1..].fill(0);
        header[2..5].copy_from_slice(&[0x21, 0x01, 28]);
        let crc = crate::crc::crc32(&header[..size - 4]);
        header[size - 4..].copy_from_slice(&crc.to_le_bytes());
        let parsed = BlockHeader::parse(header).unwrap();
        assert_eq!(parsed.uncompressed_size, None);
        assert_eq!(super::super::blockdec::dict_bytes(28, None), 64 << 20);

        let open = |opts: XzOptions| XzParallelReader::with_options(Cursor::new(&archive), opts);
        let held = open(
            XzOptions::default()
                .with_threads(1)
                .with_verified_output(true),
        )
        .unwrap()
        .memory_estimate();
        assert!(held < 1 << 20);
        // A limit that pays for the held block but not the dictionary.
        let mut reader = open(XzOptions::default().with_threads(1).with_memory_limit(held))
            .expect("one thread fits where one worker does");
        assert!(reader.serial.is_none());
        assert_eq!(reader.memory_estimate(), held);
        for threads in [2, 4] {
            let more = open(XzOptions::default().with_threads(threads)).unwrap();
            assert!(more.memory_estimate() >= held);
        }
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, plain);
    }

    #[test]
    fn one_thread_holds_an_empty_stream_for_no_more_than_its_probabilities() {
        let archive =
            crate::encode_xz(&[], &crate::LzmaEncProps::new(), CheckType::Crc64, 0).unwrap();
        let open = |opts: XzOptions| XzParallelReader::with_options(Cursor::new(&archive), opts);
        let held = open(
            XzOptions::default()
                .with_threads(1)
                .with_verified_output(true),
        )
        .unwrap();
        assert!(held.blocks.is_empty(), "xz writes no block for empty input");
        assert_eq!(held.memory_estimate(), PROBS_BYTES);
        let serial = PROBS_BYTES + super::super::reader::BUF as u64;
        // Unlimited, and under a limit between the hold and the serial
        // reader, one thread costs what the hold does.
        for limit in [u64::MAX, PROBS_BYTES, serial - 1] {
            let mut reader = open(
                XzOptions::default()
                    .with_threads(1)
                    .with_memory_limit(limit),
            )
            .expect("an empty stream fits what its hold costs");
            assert!(reader.serial.is_none());
            assert_eq!(reader.memory_estimate(), held.memory_estimate());
            let mut output = Vec::new();
            reader.read_to_end(&mut output).unwrap();
            assert!(output.is_empty());
        }
    }

    fn reader_blocks(archive: &[u8]) -> Vec<Plan> {
        XzParallelReader::with_options(Cursor::new(archive), XzOptions::default().with_threads(2))
            .unwrap()
            .blocks
    }

    #[test]
    fn completed_out_of_order_blocks_keep_their_memory_admission_slots() {
        struct ReadProbe {
            source: Cursor<Vec<u8>>,
            armed: bool,
            reads: usize,
        }
        impl Read for ReadProbe {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                if self.armed {
                    self.reads += 1;
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "unexpected read-ahead",
                    ));
                }
                self.source.read(bytes)
            }
        }
        impl Seek for ReadProbe {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.source.seek(position)
            }
        }
        let props = crate::LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(4096);
        let archive = crate::encode_xz(&[7; 256], &props, CheckType::Crc64, 64).unwrap();
        let source = ReadProbe {
            source: Cursor::new(archive),
            armed: false,
            reads: 0,
        };
        let mut reader =
            XzParallelReader::with_options(source, XzOptions::default().with_threads(3)).unwrap();
        assert_eq!(reader.blocks.len(), 4);
        // Reproduce the scheduler state deterministically: block zero remains
        // in flight while one and two have completed. All three buffer slots
        // are occupied, so block three must not even read its packed input.
        reader.in_flight = 1;
        reader.next_dispatch = 3;
        for index in [1, 2] {
            let plan = reader.blocks[index];
            reader.ready.insert(
                index as u64,
                XzDone {
                    index: index as u64,
                    stream: plan.stream,
                    block_in_stream: plan.block_in_stream,
                    file_offset: plan.file_offset,
                    unpacked_len: held_len(&plan).unwrap(),
                    res: Ok(()),
                    out: DicBuf::default(),
                    lent: false,
                    bytes: Vec::new(),
                    checks: None,
                    window_err: None,
                },
            );
        }
        reader.src().armed = true;
        // This scheduler fixture intentionally has no real worker. After
        // refusing read-ahead it reports that no worker can supply block zero.
        let error = reader.advance().unwrap_err();
        assert_eq!(
            reader.src().reads,
            0,
            "completed output lost its admission slot"
        );
        assert_eq!(error.kind(), io::ErrorKind::Other);
        let error = error.downcast::<XzError>().expect("an XzError payload");
        assert_eq!(error.kind.lzma(), Some(crate::Error::InternalFailure));
        assert_eq!(reader.next_dispatch, 3);
        assert_eq!(reader.ready.len(), 2);
    }
}
