//! `std::io::Read` adapters over the decoders.
//!
//! C: `C/Util/Lzma/LzmaUtil.c`'s `Decode2` streaming loop, expressed as a
//! `Read` implementation instead of a push loop.

use std::io::{self, Read};

use crate::error::{Error, FinishMode, Status};
use crate::lzma::{LzmaDecoder, LzmaProps};
use crate::lzma_alone::{LZMA_ALONE_HEADER_SIZE, LzmaAloneHeader};
use crate::lzma2::Lzma2Decoder;
use crate::window::WindowBacking;

/// Input buffer size for the adapters. Large enough that the per-call overhead
/// of the decoder entry point disappears against the work it does.
pub(crate) const IN_BUF_SIZE: usize = 1 << 16;

fn to_io(e: Error) -> io::Error {
    e.into()
}

/// The memory-limit error for a dictionary over the window's ceiling, which
/// the allocator is never asked for.
fn refuse_over_ceiling(window: &WindowBacking, size: usize) -> io::Result<()> {
    if window.admits(size) {
        Ok(())
    } else {
        Err(to_io(Error::memory_limit(size as u64, window.max_len())))
    }
}

/// The buffers of a finished [`LzmaReader`], [`Lzma2Reader`] or
/// [`XzReader`](crate::XzReader), for the next one.
///
/// A reader allocates a dictionary, a probability table and a 64 KiB input
/// buffer. A caller decoding many short streams, as a container of small
/// members is, can hand them from one reader to the next instead:
///
/// ```
/// use std::io::Read;
/// use lzma_turbo::{Lzma2Reader, ReaderMemory};
///
/// // Two raw LZMA2 streams of one stored chunk each.
/// let streams: [&[u8]; 2] = [&[1, 0, 1, b'h', b'i', 0], &[1, 0, 1, b'y', b'o', 0]];
/// let mut memory = ReaderMemory::default();
/// let mut out = String::new();
/// for stream in streams {
///     let mut reader = Lzma2Reader::with_memory(stream, 0, u64::MAX, memory)?;
///     reader.read_to_string(&mut out)?;
///     memory = reader.into_memory();
/// }
/// assert_eq!(out, "hiyo");
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// Any of these readers takes what any of them left, whatever its
/// properties were and however its decode ended. The output and the errors
/// are those of a reader with new buffers: nothing an earlier stream left in
/// them can be read through a later one. The bytes do stay in memory until
/// they are overwritten or this is dropped.
#[derive(Default)]
pub struct ReaderMemory {
    pub(crate) dic: Vec<u8>,
    pub(crate) probs: Vec<u16>,
    pub(crate) input: Box<[u8]>,
}

impl core::fmt::Debug for ReaderMemory {
    // The sizes, not the bytes an earlier stream decoded to.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ReaderMemory")
            .field("capacity_bytes", &self.capacity_bytes())
            .finish()
    }
}

impl ReaderMemory {
    /// The bytes allocated here: zero for a new one.
    #[must_use]
    pub fn capacity_bytes(&self) -> u64 {
        self.dic.capacity() as u64
            + (self.probs.capacity() * size_of::<u16>()) as u64
            + self.input.len() as u64
    }

    /// Releases what a stream of `props` cannot use, then, the dictionary
    /// first, what it would use but that is larger than it needs, until the
    /// buffers it will decode with are within `memory_limit`.
    ///
    /// The limit is held against the capacities kept and not the lengths
    /// the stream needs. A stream whose own needs pass it is refused with
    /// the error a reader with new buffers gives.
    fn fit(mut self, props: LzmaProps, memory_limit: u64) -> io::Result<Self> {
        let required = memory_required(props);
        if required > memory_limit {
            return Err(to_io(Error::memory_limit(required, memory_limit)));
        }
        let (dic, probs) = (props.dic_buf_size(), num_probs(props));
        if self.dic.len() < dic {
            self.dic = Vec::new();
        }
        if self.probs.len() < probs {
            self.probs = Vec::new();
        }
        if self.input.len() != IN_BUF_SIZE {
            self.input = Box::default();
        }
        // What the reader will hold: each buffer kept, or the new one.
        let will_hold = |m: &Self| {
            m.dic.capacity().max(dic) as u64
                + (m.probs.capacity().max(probs) * size_of::<u16>()) as u64
                + IN_BUF_SIZE as u64
        };
        if will_hold(&self) > memory_limit && self.dic.capacity() > dic {
            self.dic = Vec::new();
        }
        if will_hold(&self) > memory_limit {
            self.probs = Vec::new();
        }
        Ok(self)
    }
}

/// The probabilities a stream of `props` needs room for.
fn num_probs(props: LzmaProps) -> usize {
    crate::lzma::consts::lzma_props_get_num_probs(props.lc(), props.lp())
}

/// The bytes a reader of a stream of `props` allocates.
fn memory_required(props: LzmaProps) -> u64 {
    props.dic_buf_size() as u64 + (num_probs(props) * size_of::<u16>()) as u64 + IN_BUF_SIZE as u64
}

struct Source<R> {
    inner: R,
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    eof: bool,
}

impl<R: Read> Source<R> {
    fn new(inner: R) -> Self {
        Self::with_buf(inner, Box::default())
    }

    /// Reads into `buf` if it is an input buffer, and into a new one if not.
    /// Its contents are never looked at: `len` says what has been read.
    fn with_buf(inner: R, buf: Box<[u8]>) -> Self {
        let buf = if buf.len() == IN_BUF_SIZE {
            buf
        } else {
            vec![0u8; IN_BUF_SIZE].into_boxed_slice()
        };
        Source {
            inner,
            buf,
            pos: 0,
            len: 0,
            eof: false,
        }
    }

    /// Ensures at least one buffered byte if the underlying reader has any.
    fn fill(&mut self) -> io::Result<()> {
        if self.pos == self.len && !self.eof {
            self.pos = 0;
            self.len = 0;
            let n = self.inner.read(&mut self.buf)?;
            if n == 0 {
                self.eof = true;
            }
            self.len = n;
        }
        Ok(())
    }
}

/// Streaming LZMA1 decoder over any [`Read`].
pub struct LzmaReader<R> {
    src: Source<R>,
    dec: LzmaDecoder,
    remaining: Option<u64>,
    /// Set once the declared uncompressed size has been produced. The stream
    /// is not finished then: it still has to be shown to *end* there, which
    /// [`LzmaReader::check_end`] does before `done`.
    size_reached: bool,
    done: bool,
}

impl<R: Read> LzmaReader<R> {
    /// Default reader allocation budget: 512 MiB. This bounds decoder buffers,
    /// not the decoded output or memory owned by the input reader.
    pub const DEFAULT_MEMORY_LIMIT: u64 = 512 * 1024 * 1024;

    /// Bytes requested for the rounded dictionary, probability table and input
    /// buffer. Allocator bookkeeping and caller-owned memory are excluded.
    pub fn memory_required(props: LzmaProps) -> u64 {
        memory_required(props)
    }

    /// Checks the budget, counting the dictionary only when it is in RAM,
    /// then builds the decoder: on the window's memory when the window
    /// covers the dictionary, on its own allocation otherwise.
    fn decoder(
        props: LzmaProps,
        memory_limit: u64,
        window: Option<&WindowBacking>,
    ) -> io::Result<LzmaDecoder> {
        let size = props.dic_buf_size();
        let window = window.filter(|w| w.covers(size));
        if let Some(w) = window {
            refuse_over_ceiling(w, size)?;
        }
        let mut required = Self::memory_required(props);
        if window.is_some() {
            required -= size as u64;
        }
        if required > memory_limit {
            return Err(to_io(Error::memory_limit(required, memory_limit)));
        }
        match window {
            Some(w) => LzmaDecoder::with_caller_dic(props, w.allocate(size)?),
            None => LzmaDecoder::new(props),
        }
        .map_err(to_io)
    }

    /// Reads a 13-byte `.lzma` header from `inner` and prepares to decode the
    /// rest of the stream.
    ///
    /// # Errors
    ///
    /// Fails if the header is truncated, unsupported, or exceeds
    /// [`Self::DEFAULT_MEMORY_LIMIT`]. Use [`Self::with_memory_limit`] to
    /// explicitly permit a larger dictionary.
    pub fn new(inner: R) -> io::Result<Self> {
        Self::with_memory_limit(inner, Self::DEFAULT_MEMORY_LIMIT)
    }

    /// Reads a `.lzma` header and checks the buffer budget before allocating.
    /// `u64::MAX` explicitly opts out for trusted input. Output size is not bounded.
    ///
    /// # Errors
    /// Returns an error for an invalid header, an exceeded budget or allocation failure.
    pub fn with_memory_limit(inner: R, memory_limit: u64) -> io::Result<Self> {
        Self::open(inner, memory_limit, None)
    }

    /// As [`Self::with_memory_limit`], with a dictionary over the window's
    /// in-RAM limit on the window's allocator. The dictionary then counts
    /// nothing against `memory_limit`.
    ///
    /// # Errors
    /// As [`Self::with_memory_limit`], and the allocator's error if it
    /// cannot provide the dictionary.
    pub fn with_window(inner: R, memory_limit: u64, window: WindowBacking) -> io::Result<Self> {
        Self::open(inner, memory_limit, Some(&window))
    }

    fn open(mut inner: R, memory_limit: u64, window: Option<&WindowBacking>) -> io::Result<Self> {
        let mut header = [0u8; LZMA_ALONE_HEADER_SIZE];
        // The source ending inside the header is a truncated stream; an error
        // the source raises is its own, whatever its kind.
        let mut filled = 0;
        while filled < header.len() {
            match inner.read(&mut header[filled..]) {
                Ok(0) => return Err(to_io(Error::Truncated)),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let header = LzmaAloneHeader::parse(&header).map_err(to_io)?;
        let dec = Self::decoder(header.props, memory_limit, window)?;
        Ok(LzmaReader {
            src: Source::new(inner),
            dec,
            remaining: header.uncompressed_size,
            size_reached: header.uncompressed_size == Some(0),
            done: false,
        })
    }

    /// Builds a reader over a raw LZMA1 stream with properties supplied out of
    /// band, as a 7z coder does.
    ///
    /// # Errors
    ///
    /// Fails if the decoder cannot be allocated. This low-level constructor
    /// keeps its unrestricted allocation policy for container callers that
    /// already enforce their own limits. For untrusted properties use
    /// [`Self::with_props_and_memory_limit`].
    pub fn with_props(
        inner: R,
        props: LzmaProps,
        uncompressed_size: Option<u64>,
    ) -> io::Result<Self> {
        Self::with_props_and_memory_limit(inner, props, uncompressed_size, u64::MAX)
    }

    /// Builds a raw LZMA1 reader after checking its buffer allocation budget.
    ///
    /// # Errors
    /// Returns an error before allocation if the budget would be exceeded.
    pub fn with_props_and_memory_limit(
        inner: R,
        props: LzmaProps,
        uncompressed_size: Option<u64>,
        memory_limit: u64,
    ) -> io::Result<Self> {
        Self::with_props_in(inner, props, uncompressed_size, memory_limit, None)
    }

    /// As [`Self::with_props_and_memory_limit`], with a dictionary over the
    /// window's in-RAM limit on the window's allocator. The dictionary then
    /// counts nothing against `memory_limit`.
    ///
    /// # Errors
    /// As [`Self::with_props_and_memory_limit`], and the allocator's error if
    /// it cannot provide the dictionary.
    pub fn with_props_and_window(
        inner: R,
        props: LzmaProps,
        uncompressed_size: Option<u64>,
        memory_limit: u64,
        window: WindowBacking,
    ) -> io::Result<Self> {
        Self::with_props_in(inner, props, uncompressed_size, memory_limit, Some(&window))
    }

    /// As [`Self::with_props_and_memory_limit`], on the buffers of a reader
    /// that has finished.
    ///
    /// A buffer too small for this stream is released and replaced.
    /// `memory_limit` is held against the buffers as they are: one larger
    /// than this stream needs is kept while they fit together, and released
    /// for one the size it needs when they do not.
    ///
    /// # Errors
    /// As [`Self::with_props_and_memory_limit`]. The buffers are released on
    /// an error.
    pub fn with_props_and_memory(
        inner: R,
        props: LzmaProps,
        uncompressed_size: Option<u64>,
        memory_limit: u64,
        memory: ReaderMemory,
    ) -> io::Result<Self> {
        let ReaderMemory { dic, probs, input } = memory.fit(props, memory_limit)?;
        Ok(LzmaReader {
            dec: LzmaDecoder::with_used_buffers(props, dic, probs).map_err(to_io)?,
            src: Source::with_buf(inner, input),
            remaining: uncompressed_size,
            size_reached: uncompressed_size == Some(0),
            done: false,
        })
    }

    /// Ends the decode, wherever it stands, and hands back its buffers for
    /// the next reader. The source is dropped. A dictionary from a
    /// [`WindowBacking`] goes back to its allocator instead.
    #[must_use]
    pub fn into_memory(self) -> ReaderMemory {
        let (dic, probs) = self.dec.into_buffers();
        ReaderMemory {
            dic,
            probs,
            input: self.src.buf,
        }
    }

    fn with_props_in(
        inner: R,
        props: LzmaProps,
        uncompressed_size: Option<u64>,
        memory_limit: u64,
        window: Option<&WindowBacking>,
    ) -> io::Result<Self> {
        let dec = Self::decoder(props, memory_limit, window)?;
        Ok(LzmaReader {
            src: Source::new(inner),
            dec,
            remaining: uncompressed_size,
            size_reached: uncompressed_size == Some(0),
            done: false,
        })
    }

    /// Checks that the stream really ends where the declared size said it
    /// would, once that many bytes have been produced.
    ///
    /// C: liblzma's `lzma_decode` in `lzma_decoder.c`. Reaching a known
    /// uncompressed size is not the end of the stream by itself: the range
    /// coder is normalised and `rc_is_finished` closes the stream, and
    /// otherwise - `eopm_is_valid` - the next symbol has to be the end
    /// marker, while a literal or a match that would produce more output is
    /// `LZMA_DATA_ERROR`. Here that is one more decode call with no room for
    /// output and [`FinishMode::End`], which is what makes `LzmaDec` take its
    /// `checkEndMarkNow` path, and it has to happen however the input
    /// arrives: a reader fed a byte at a time reaches the size in a call that
    /// ran out of input long before the following symbol was seen.
    fn check_end(&mut self) -> io::Result<()> {
        loop {
            self.src.fill()?;
            let input = &self.src.buf[self.src.pos..self.src.len];
            let progress = self
                .dec
                .decode(input, &mut [], FinishMode::End)
                .map_err(to_io)?;
            self.src.pos += progress.read;
            if matches!(
                progress.status,
                Status::FinishedWithMark | Status::MaybeFinishedWithoutMark
            ) {
                self.size_reached = false;
                self.done = true;
                return Ok(());
            }
            // No progress and nothing more to come, or nothing taken from
            // input that is there: the end cannot be established.
            if progress.read == 0 && (self.src.eof || self.src.pos < self.src.len) {
                return Err(to_io(Error::Truncated));
            }
        }
    }
}

// C: CDecoder::Read compares the 64-bit remainder before narrowing it.
fn output_window(remaining: Option<u64>, capacity: usize) -> (usize, FinishMode) {
    match remaining {
        Some(r) if r <= capacity as u64 => (r as usize, FinishMode::End),
        _ => (capacity, FinishMode::Any),
    }
}

impl<R: Read> Read for LzmaReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        if self.size_reached {
            self.check_end()?;
            return Ok(0);
        }
        let mut written = 0usize;
        while written == 0 {
            self.src.fill()?;
            let input = &self.src.buf[self.src.pos..self.src.len];

            let (limit, finish) = output_window(self.remaining, out.len());

            let progress = self
                .dec
                .decode(input, &mut out[..limit], finish)
                .map_err(to_io)?;
            self.src.pos += progress.read;
            written = progress.written;
            if let Some(r) = self.remaining.as_mut() {
                *r -= written as u64;
                if *r == 0 {
                    self.size_reached = true;
                }
            }

            match progress.status {
                Status::FinishedWithMark => {
                    // C: `eopm_is_valid` in liblzma's `lzma_decoder.c`. The
                    // end marker closes a stream of unknown size, or one whose
                    // declared size has just been reached; arriving with output
                    // still owed makes the stream corrupt, not finished.
                    if self.remaining.is_some_and(|r| r > 0) {
                        return Err(to_io(Error::CorruptData));
                    }
                    self.size_reached = false;
                    self.done = true;
                }
                Status::NeedsMoreInput if self.src.eof && progress.read == 0 && written == 0 => {
                    return Err(to_io(Error::Truncated));
                }
                _ => {}
            }

            if written == 0 && self.done {
                break;
            }
            if written == 0 && self.size_reached {
                self.check_end()?;
                break;
            }
            if written == 0 && progress.read == 0 && self.src.eof {
                self.done = true;
                break;
            }
        }
        Ok(written)
    }
}

/// Streaming LZMA2 decoder over any [`Read`].
pub struct Lzma2Reader<R> {
    src: Source<R>,
    dec: Lzma2Decoder,
    done: bool,
}

impl<R: Read> Lzma2Reader<R> {
    /// Builds a reader over a raw LZMA2 stream, given the single
    /// dictionary-size property byte that xz and 7z carry for it.
    ///
    /// # Errors
    ///
    /// Fails if the property byte is invalid, the default memory budget is
    /// exceeded, or allocation fails.
    pub fn new(inner: R, dict_prop: u8) -> io::Result<Self> {
        Self::with_memory_limit(inner, dict_prop, Self::DEFAULT_MEMORY_LIMIT)
    }

    /// Default decoder allocation budget, matching [`LzmaReader`].
    pub const DEFAULT_MEMORY_LIMIT: u64 = LzmaReader::<R>::DEFAULT_MEMORY_LIMIT;

    /// Rounded dictionary, maximum LZMA2 probability table and input-buffer bytes.
    ///
    /// # Errors
    /// Returns an error for an invalid dictionary property.
    pub fn memory_required(dict_prop: u8) -> io::Result<u64> {
        if dict_prop > 40 {
            return Err(to_io(crate::Error::UnsupportedProps));
        }
        let dict_size = crate::lzma2::frame::dic_size_from_prop_full(dict_prop);
        let props =
            LzmaProps::new(crate::lzma2::frame::LZMA2_LCLP_MAX, 0, 0, dict_size).map_err(to_io)?;
        Ok(LzmaReader::<R>::memory_required(props))
    }

    /// Checks the memory budget before allocating a raw LZMA2 decoder.
    /// `u64::MAX` explicitly permits unrestricted allocation for trusted input.
    ///
    /// # Errors
    /// Returns an error for invalid properties, an exceeded budget or allocation failure.
    pub fn with_memory_limit(inner: R, dict_prop: u8, memory_limit: u64) -> io::Result<Self> {
        Self::open(inner, dict_prop, memory_limit, None)
    }

    /// As [`Self::with_memory_limit`], with a dictionary over the window's
    /// in-RAM limit on the window's allocator. The dictionary then counts
    /// nothing against `memory_limit`.
    ///
    /// # Errors
    /// As [`Self::with_memory_limit`], and the allocator's error if it
    /// cannot provide the dictionary.
    pub fn with_window(
        inner: R,
        dict_prop: u8,
        memory_limit: u64,
        window: WindowBacking,
    ) -> io::Result<Self> {
        Self::open(inner, dict_prop, memory_limit, Some(&window))
    }

    /// As [`Self::with_memory_limit`], on the buffers of a reader that has
    /// finished.
    ///
    /// A buffer too small for this stream is released and replaced.
    /// `memory_limit` is held against the buffers as they are: one larger
    /// than this stream needs is kept while they fit together, and released
    /// for one the size it needs when they do not.
    ///
    /// # Errors
    /// As [`Self::with_memory_limit`]. The buffers are released on an error.
    pub fn with_memory(
        inner: R,
        dict_prop: u8,
        memory_limit: u64,
        memory: ReaderMemory,
    ) -> io::Result<Self> {
        let props = Lzma2Decoder::capped_props(dict_prop, u32::MAX).map_err(to_io)?;
        let ReaderMemory { dic, probs, input } = memory.fit(props, memory_limit)?;
        Ok(Lzma2Reader {
            dec: Lzma2Decoder::with_used_buffers(props, dic, probs).map_err(to_io)?,
            src: Source::with_buf(inner, input),
            done: false,
        })
    }

    /// Ends the decode, wherever it stands, and hands back its buffers for
    /// the next reader. The source is dropped. A dictionary from a
    /// [`WindowBacking`] goes back to its allocator instead.
    #[must_use]
    pub fn into_memory(self) -> ReaderMemory {
        let (dic, probs) = self.dec.into_buffers();
        ReaderMemory {
            dic,
            probs,
            input: self.src.buf,
        }
    }

    fn open(
        inner: R,
        dict_prop: u8,
        memory_limit: u64,
        window: Option<&WindowBacking>,
    ) -> io::Result<Self> {
        let mut required = Self::memory_required(dict_prop)?;
        let prop = Lzma2Decoder::capped_props(dict_prop, u32::MAX).map_err(to_io)?;
        let size = prop.dic_buf_size();
        let window = window.filter(|w| w.covers(size));
        if let Some(w) = window {
            refuse_over_ceiling(w, size)?;
            required -= size as u64;
        }
        if required > memory_limit {
            return Err(to_io(Error::memory_limit(required, memory_limit)));
        }
        let dec = match window {
            Some(w) => Lzma2Decoder::with_caller_dic(prop, w.allocate(size)?),
            None => Lzma2Decoder::new(dict_prop),
        }
        .map_err(to_io)?;
        Ok(Lzma2Reader {
            src: Source::new(inner),
            dec,
            done: false,
        })
    }
}

impl<R: Read> Lzma2Reader<R> {
    /// Performs one `Read`-equivalent operation without copying its output.
    ///
    /// `None` means the requested read could cross the dictionary boundary;
    /// neither input nor decoder state has changed, so the caller can use
    /// [`Read::read`] instead. The callback sees the same complete successful
    /// read, including its chunk boundary, before the dictionary can be reused.
    /// It may validate that span before passing it to an output sink.
    ///
    /// # Errors
    /// Returns the same source and decoding errors as `read`, without calling
    /// the callback for a failed read. Callback errors pass through after the
    /// successful read has been consumed. Recovery after a decoding error or
    /// a callback panic is not guaranteed.
    pub fn read_borrowed<F>(&mut self, max: usize, sink: &mut F) -> Option<io::Result<usize>>
    where
        F: FnMut(&[u8]) -> io::Result<()> + ?Sized,
    {
        if self.done || max == 0 {
            return Some(Ok(0));
        }
        let pos = self.dec.dic_pos();
        let size = self.dec.dic_buf_size();
        let available = if pos == size { size } else { size - pos };
        if max > available {
            return None;
        }
        Some(self.read_contiguous(max, sink))
    }

    fn read_contiguous<F>(&mut self, max: usize, sink: &mut F) -> io::Result<usize>
    where
        F: FnMut(&[u8]) -> io::Result<()> + ?Sized,
    {
        loop {
            self.src.fill()?;
            self.dec.wrap_dic_pos();
            let start = self.dec.dic_pos();
            let mut used = 0;
            // C: Lzma2Dec_DecodeToBuf, with its copy omitted. Preserve the
            // extra decode step after partial output and commit input only
            // after the complete read succeeds, exactly as Read does.
            let status = loop {
                let before = self.dec.dic_pos();
                let (read, status) = self
                    .dec
                    .decode_block(
                        start + max,
                        &self.src.buf[self.src.pos + used..self.src.len],
                        FinishMode::Any,
                    )
                    .map_err(to_io)?;
                used += read;
                if self.dec.dic_pos() == before || self.dec.dic_pos() - start == max {
                    break status;
                }
            };
            self.src.pos += used;
            let end = self.dec.dic_pos();
            if status == Status::FinishedWithMark {
                self.done = true;
            }
            if end != start {
                sink(self.dec.dic_slice(start, end))?;
                return Ok(end - start);
            }
            if self.done {
                return Ok(0);
            }
            if used == 0 && self.src.eof {
                return Err(to_io(Error::Truncated));
            }
        }
    }
}

impl<R: Read> Read for Lzma2Reader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        let mut written = 0usize;
        while written == 0 {
            self.src.fill()?;
            let input = &self.src.buf[self.src.pos..self.src.len];
            let progress = self
                .dec
                .decode(input, out, FinishMode::Any)
                .map_err(to_io)?;
            self.src.pos += progress.read;
            written = progress.written;

            if progress.status == Status::FinishedWithMark {
                self.done = true;
            }
            if written == 0 {
                if self.done {
                    break;
                }
                if progress.read == 0 && self.src.eof {
                    return Err(to_io(Error::Truncated));
                }
            }
        }
        Ok(written)
    }
}

#[cfg(test)]
mod borrowed_read_tests {
    use super::*;

    fn stored(bytes: &[u8]) -> Vec<u8> {
        let mut packed = Vec::new();
        for (index, chunk) in bytes.chunks(65536).enumerate() {
            packed.push(if index == 0 { 1 } else { 2 });
            packed.extend_from_slice(&((chunk.len() - 1) as u16).to_be_bytes());
            packed.extend_from_slice(chunk);
        }
        packed.push(0);
        packed
    }

    struct Fragmented<'a> {
        bytes: &'a [u8],
        cap: usize,
        interrupt: bool,
    }

    impl Read for Fragmented<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.interrupt {
                self.interrupt = false;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = out.len().min(self.cap).min(self.bytes.len());
            out[..n].copy_from_slice(&self.bytes[..n]);
            self.bytes = &self.bytes[n..];
            Ok(n)
        }
    }

    /// Borrowed reads match plain reads, chunk for chunk and error for
    /// error, from a source that hands out at most `cap` bytes a call. One
    /// test per source cap and dictionary property, so that each is its own
    /// Miri CI job: as one test they took 26 minutes under Miri, and a 3-byte
    /// cap still takes about 12.
    fn check_borrowed_reads(cap: usize, prop: u8) {
        let data: Vec<u8> = (0..140_000).map(|i| (i * 29) as u8).collect();
        let packed = stored(&data);
        for truncate in [0, 1, 41] {
            let input = &packed[..packed.len() - truncate];
            let source = || Fragmented {
                bytes: input,
                cap,
                interrupt: true,
            };
            let mut oracle = Lzma2Reader::new(source(), prop).unwrap();
            let mut candidate = Lzma2Reader::new(source(), prop).unwrap();
            let mut calls = 0;
            loop {
                let max = [0, 1, 4093, 65536, 7][calls % 5];
                calls += 1;
                let mut expected = vec![0; max];
                let result = oracle.read(&mut expected);
                let before = (
                    candidate.src.pos,
                    candidate.src.len,
                    candidate.src.inner.bytes.len(),
                    candidate.dec.dic_pos(),
                );
                let mut got = Vec::new();
                let borrowed = candidate.read_borrowed(max, &mut |bytes| {
                    got.extend_from_slice(bytes);
                    Ok(())
                });
                let actual = match borrowed {
                    Some(result) => result,
                    None => {
                        assert_eq!(
                            before,
                            (
                                candidate.src.pos,
                                candidate.src.len,
                                candidate.src.inner.bytes.len(),
                                candidate.dec.dic_pos()
                            )
                        );
                        let mut buf = vec![0; max];
                        candidate
                            .read(&mut buf)
                            .inspect(|&n| got.extend_from_slice(&buf[..n]))
                    }
                };
                match (result, actual) {
                    (Ok(n), Ok(m)) => {
                        assert_eq!(n, m);
                        assert_eq!(&expected[..n], got);
                        if n == 0 && max != 0 {
                            break;
                        }
                    }
                    (Err(a), Err(b)) => {
                        assert_eq!(a.kind(), b.kind());
                        assert_eq!(a.to_string(), b.to_string());
                        assert!(got.is_empty());
                        if a.kind() != io::ErrorKind::Interrupted {
                            break;
                        }
                    }
                    pair => panic!("different outcomes: {pair:?}"),
                }
            }
        }
    }

    #[test]
    fn borrowed_reads_preserve_read_chunks_errors_and_unsupported_state_cap_3_prop_0() {
        check_borrowed_reads(3, 0);
    }

    #[test]
    fn borrowed_reads_preserve_read_chunks_errors_and_unsupported_state_cap_3_prop_16() {
        check_borrowed_reads(3, 16);
    }

    #[test]
    fn borrowed_reads_preserve_read_chunks_errors_and_unsupported_state_cap_997_prop_0() {
        check_borrowed_reads(997, 0);
    }

    #[test]
    fn borrowed_reads_preserve_read_chunks_errors_and_unsupported_state_cap_997_prop_16() {
        check_borrowed_reads(997, 16);
    }

    #[test]
    fn borrowed_reads_preserve_read_chunks_errors_and_unsupported_state_cap_65536_prop_0() {
        check_borrowed_reads(65536, 0);
    }

    #[test]
    fn borrowed_reads_preserve_read_chunks_errors_and_unsupported_state_cap_65536_prop_16() {
        check_borrowed_reads(65536, 16);
    }

    #[test]
    fn borrowed_callback_errors_commit_only_the_completed_read() {
        let packed = stored(b"abcdefghij");
        let mut reader = Lzma2Reader::new(packed.as_slice(), 0).unwrap();
        let error = reader
            .read_borrowed(4, &mut |_| Err(io::Error::other("sink marker")))
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), "sink marker");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"efghij");
    }

    #[cfg(feature = "enc")]
    #[test]
    fn borrowed_compressed_reads_engage_and_preserve_reset_and_error_chunks() {
        use crate::enc::{LzmaEncProps, encode_lzma2};
        let data: Vec<u8> = (0..17003)
            .map(|i| ((i / 97 + i % 19) % 251) as u8)
            .collect();
        let props = LzmaEncProps {
            dict_size: 1 << 16,
            num_threads: 1,
            ..LzmaEncProps::default()
        };
        let (prop, first) = encode_lzma2(&data, &props).unwrap();
        assert!(
            first[0] >= 0xe0,
            "fixture must contain compressed data with dictionary reset"
        );
        let mut joined = first[..first.len() - 1].to_vec();
        joined.extend_from_slice(&first);
        let mut damaged = joined.clone();
        damaged[first.len() - 1] = 3;
        let truncated = joined[..joined.len() - 8].to_vec();
        for (case, input) in [joined, damaged, truncated].into_iter().enumerate() {
            for cap in [3, 65536] {
                let source = || Fragmented {
                    bytes: &input,
                    cap,
                    interrupt: false,
                };
                let mut oracle = Lzma2Reader::new(source(), prop).unwrap();
                let mut candidate = Lzma2Reader::new(source(), prop).unwrap();
                let mut engaged = 0;
                let mut all = Vec::new();
                loop {
                    let mut expected = vec![0; 17003];
                    let result = oracle.read(&mut expected);
                    let mut got = Vec::new();
                    let actual = candidate
                        .read_borrowed(expected.len(), &mut |bytes| {
                            engaged += 1;
                            got.extend_from_slice(bytes);
                            Ok(())
                        })
                        .expect("both reset streams fit the dictionary");
                    match (result, actual) {
                        (Ok(n), Ok(m)) => {
                            assert_eq!(n, m);
                            assert_eq!(&expected[..n], got);
                            all.extend_from_slice(&got);
                            if n == 0 {
                                break;
                            }
                        }
                        (Err(a), Err(b)) => {
                            assert_eq!(a.kind(), b.kind());
                            assert_eq!(a.to_string(), b.to_string());
                            assert!(got.is_empty());
                            break;
                        }
                        pair => panic!("compressed outcomes differ: {pair:?}"),
                    }
                }
                if case == 0 {
                    assert!(engaged > 0);
                    assert_eq!(all, data.repeat(2));
                }
            }
        }
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn lzma2_reader_checks_budget_before_allocation() {
        let required = Lzma2Reader::<&[u8]>::memory_required(0).unwrap();
        assert!(required > 4096 + IN_BUF_SIZE as u64);
        assert!(Lzma2Reader::with_memory_limit(&[][..], 0, required - 1).is_err());
        let mut reader = Lzma2Reader::with_memory_limit(&[0][..], 0, required).unwrap();
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert!(output.is_empty());
        assert!(Lzma2Reader::new(&[][..], 40).is_err());
        assert!(Lzma2Reader::with_memory_limit(&[][..], 41, u64::MAX).is_err());
    }

    #[test]
    fn remaining_size_is_compared_without_narrowing() {
        assert_eq!(
            output_window(Some((1u64 << 32) + 1), 2),
            (2, FinishMode::Any)
        );
        assert_eq!(output_window(Some(2), 2), (2, FinishMode::End));
        assert_eq!(output_window(Some(1), 2), (1, FinishMode::End));
        assert_eq!(output_window(None, 2), (2, FinishMode::Any));
    }

    #[test]
    fn reader_budget_includes_rounding_and_probabilities() {
        let props = LzmaProps::new(3, 0, 2, 4097).unwrap();
        let required = LzmaReader::<&[u8]>::memory_required(props);
        assert!(required > 8192 + IN_BUF_SIZE as u64);
        assert!(
            LzmaReader::with_props_and_memory_limit(&[][..], props, None, required - 1).is_err()
        );
        assert!(LzmaReader::with_props_and_memory_limit(&[][..], props, None, required).is_ok());
        let more_probs = LzmaProps::new(4, 0, 2, 4097).unwrap();
        assert!(
            LzmaReader::with_props_and_memory_limit(&[][..], more_probs, None, required).is_err()
        );
    }

    #[test]
    fn maximum_dictionary_is_rejected_without_allocation() {
        let props = LzmaProps::new(3, 0, 2, u32::MAX).unwrap();
        assert!(LzmaReader::<&[u8]>::memory_required(props) >= u64::from(u32::MAX));
        assert!(
            LzmaReader::with_props_and_memory_limit(
                &[][..],
                props,
                None,
                LzmaReader::<&[u8]>::DEFAULT_MEMORY_LIMIT
            )
            .is_err()
        );
    }

    #[test]
    fn limited_header_reader_preserves_decoded_bytes() {
        let bytes = include_bytes!("../tests/data/text.lc4pb1.lzma");
        let mut expected = Vec::new();
        LzmaReader::new(bytes.as_slice())
            .unwrap()
            .read_to_end(&mut expected)
            .unwrap();
        let mut actual = Vec::new();
        LzmaReader::with_memory_limit(bytes.as_slice(), LzmaReader::<&[u8]>::DEFAULT_MEMORY_LIMIT)
            .unwrap()
            .read_to_end(&mut actual)
            .unwrap();
        assert_eq!(actual, expected);
        assert!(!actual.is_empty());
        assert!(LzmaReader::with_memory_limit(bytes.as_slice(), 0).is_err());
    }
}

#[cfg(test)]
mod reuse_tests {
    use super::*;

    /// A stream of every kind the readers meet, read to its end or its error.
    #[derive(Clone, Copy)]
    enum Stream<'a> {
        Lzma2(u8, &'a [u8]),
        Lzma(LzmaProps, Option<u64>, &'a [u8]),
    }

    type Outcome = (Vec<usize>, Vec<u8>, Option<(io::ErrorKind, String)>);

    /// Reads in a fixed step, keeping where each read was cut.
    fn outcome(reader: &mut dyn Read) -> Outcome {
        let mut cuts = Vec::new();
        let mut out = Vec::new();
        // Short, so that what was decoded before an error is seen.
        let mut buf = vec![0u8; 13];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return (cuts, out, None),
                Ok(n) => {
                    cuts.push(n);
                    out.extend_from_slice(&buf[..n]);
                }
                Err(e) => return (cuts, out, Some((e.kind(), e.to_string()))),
            }
        }
    }

    impl Stream<'_> {
        fn fresh(self) -> Outcome {
            match self {
                Stream::Lzma2(prop, data) => {
                    outcome(&mut Lzma2Reader::with_memory_limit(data, prop, u64::MAX).unwrap())
                }
                Stream::Lzma(props, size, data) => {
                    outcome(&mut LzmaReader::with_props(data, props, size).unwrap())
                }
            }
        }

        fn required(self) -> u64 {
            match self {
                Stream::Lzma2(prop, _) => Lzma2Reader::<&[u8]>::memory_required(prop).unwrap(),
                Stream::Lzma(props, ..) => LzmaReader::<&[u8]>::memory_required(props),
            }
        }

        fn reused(self, limit: u64, memory: ReaderMemory) -> io::Result<(Outcome, ReaderMemory)> {
            Ok(match self {
                Stream::Lzma2(prop, data) => {
                    let mut r = Lzma2Reader::with_memory(data, prop, limit, memory)?;
                    (outcome(&mut r), r.into_memory())
                }
                Stream::Lzma(props, size, data) => {
                    let mut r =
                        LzmaReader::with_props_and_memory(data, props, size, limit, memory)?;
                    (outcome(&mut r), r.into_memory())
                }
            })
        }
    }

    /// Memory in which every byte an earlier stream could have left is set.
    fn dirty(dic: usize, probs: usize) -> ReaderMemory {
        ReaderMemory {
            dic: vec![0xA5; dic],
            probs: vec![0xFFFF; probs],
            input: vec![0xA5; IN_BUF_SIZE].into_boxed_slice(),
        }
    }

    const LZMA: &[u8] = include_bytes!("../tests/data/text.lc4pb1.lzma");

    fn lzma(data: &[u8]) -> Stream<'_> {
        let header = LzmaAloneHeader::parse(data[..13].try_into().unwrap()).unwrap();
        Stream::Lzma(header.props, header.uncompressed_size, &data[13..])
    }

    /// Stored chunks, then an LZMA chunk that names no properties, which a
    /// stream may not hold before one that does.
    const NO_PROPS: &[u8] = &[
        1, 0, 1, b'h', b'i', 0x80, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// A match at a distance no byte has been written at: a stream that
    /// reads what an earlier one left if the distance is not checked against
    /// what this one has produced.
    #[test]
    fn what_an_earlier_stream_left_is_never_read() {
        // Garbage payloads: most of them decode some literals and then ask
        // for a match further back than the output goes.
        let props = LzmaProps::new(3, 0, 2, 1 << 16).unwrap();
        let mut seed = 0x9E37_79B9u32;
        let mut decoded_then_refused = 0;
        for _ in 0..64 {
            let mut data = vec![0u8; 512];
            for b in &mut data[1..] {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *b = (seed >> 24) as u8;
            }
            // Below the code a first rep match would need.
            data[1] &= 0x7F;
            let stream = Stream::Lzma(props, None, &data);
            let clean = ReaderMemory {
                dic: vec![0; 1 << 17],
                ..dirty(0, 20_000)
            };
            let (from_zeroes, _) = stream.reused(u64::MAX, clean).unwrap();
            let (from_dirt, _) = stream.reused(u64::MAX, dirty(1 << 17, 20_000)).unwrap();
            assert_eq!(from_zeroes, from_dirt);
            assert_eq!(from_zeroes, stream.fresh());
            decoded_then_refused += usize::from(!from_dirt.1.is_empty() && from_dirt.2.is_some());
        }
        assert!(
            decoded_then_refused > 0,
            "no stream got past its first read"
        );
    }

    #[test]
    fn reused_memory_gives_what_new_memory_gives() {
        let stored: &[u8] = &[1, 0, 4, 1, 2, 3, 4, 5, 2, 0, 1, 6, 7, 0];
        let mut damaged = LZMA.to_vec();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0x55;
        let streams = [
            lzma(LZMA),
            Stream::Lzma2(0, stored),
            Stream::Lzma2(16, stored),
            lzma(&LZMA[..LZMA.len() - 7]),
            Stream::Lzma2(0, &stored[..stored.len() - 1]),
            lzma(&damaged),
            Stream::Lzma2(3, NO_PROPS),
            Stream::Lzma2(0, &[3, 0, 0]),
            lzma(LZMA),
            Stream::Lzma2(1, &[0]),
        ];
        // Each stream on what every other kind of stream left.
        let mut memory = ReaderMemory::default();
        for first in streams {
            for second in streams {
                let (_, left) = first.reused(u64::MAX, memory).unwrap();
                let (got, left) = second.reused(u64::MAX, left).unwrap();
                assert_eq!(got, second.fresh());
                memory = left;
            }
        }
    }

    #[test]
    fn a_reader_that_fits_allocates_nothing() {
        let stream = lzma(LZMA);
        let (_, memory) = stream.reused(u64::MAX, ReaderMemory::default()).unwrap();
        assert_eq!(memory.capacity_bytes(), stream.required());
        let at = |m: &ReaderMemory| (m.dic.as_ptr(), m.probs.as_ptr(), m.input.as_ptr());
        let before = at(&memory);
        let (_, memory) = Stream::Lzma2(0, &[0]).reused(u64::MAX, memory).unwrap();
        assert_eq!(at(&memory), before, "a smaller stream replaced a buffer");
        let (_, memory) = stream.reused(u64::MAX, memory).unwrap();
        assert_eq!(at(&memory), before, "the same stream replaced a buffer");
    }

    #[test]
    fn the_limit_is_held_against_what_is_kept() {
        let small = Stream::Lzma2(0, &[1, 0, 0, 7, 0]);
        let required = small.required();
        // More dictionary than the stream needs, over and then within the
        // limit; then a larger probability table.
        let big = || dirty(1 << 20, 14_272);
        let (_, m) = small.reused(required, big()).unwrap();
        assert_eq!(m.capacity_bytes(), required);
        let (_, m) = small.reused(u64::MAX, big()).unwrap();
        assert_eq!(m.dic.len(), 1 << 20);
        let (_, m) = small.reused(required, dirty(1 << 12, 1 << 20)).unwrap();
        assert_eq!(m.capacity_bytes(), required);
        let (_, m) = small.reused(required, dirty(1 << 20, 1 << 20)).unwrap();
        assert_eq!(m.capacity_bytes(), required);

        // Refused, with the error new memory is refused with, when the
        // stream itself needs more.
        let kept = small.reused(required - 1, big()).err().unwrap();
        let new = Lzma2Reader::with_memory_limit(&[0][..], 0, required - 1)
            .err()
            .unwrap();
        assert_eq!(
            (kept.kind(), kept.to_string()),
            (new.kind(), new.to_string())
        );
        assert!(Lzma2Reader::with_memory(&[0][..], 41, u64::MAX, big()).is_err());
    }
}
