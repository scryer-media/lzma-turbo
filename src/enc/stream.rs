//! The input a match finder pulls from.
//!
//! C: `ISeqInStream` in `C/7zTypes.h`, which `CMatchFinder` calls through
//! `p->stream`. The C keeps the pointer in the struct; the port passes it in
//! as a parameter instead, because a borrow held in the struct would put a
//! lifetime on `CLzmaEnc` and on everything that owns one.
//!
//! # Deviation: `directInput` through the threaded/inline finder
//!
//! `MatchFinder_SET_DIRECT_INPUT_BUF` lets the C point `p->buffer` straight at
//! the caller's bytes and never allocate a window. This port does that for
//! block-threaded LZMA2 and solid buffered LZMA2 through the threaded or
//! inline finder (`crate::enc::lz_find_mt::run_block`). A streamed MT input
//! block can also transfer its owned Vec to the single-threaded finder for
//! the duration of encoding. Borrowed single-threaded inputs and custom
//! blocks larger than one GiB retain a window filled from [`SliceStream`].
//!
//! The two find the same matches. The two modes differ only in how much input is
//! visible at once, and that reaches nothing a match depends on:
//! `MatchFinder_SetLimits` derives `lenLimit` from the available bytes but
//! clamps it to `matchMaxLen` while more than `keepSizeAfter` remain, which
//! both modes satisfy until the same last bytes of the data; `posLimit` only
//! decides *when* `MatchFinder_CheckLimits` runs, and that function moves the
//! window, reads, wraps `cyclicBufferPos` at exactly `cyclicBufferSize` and
//! normalizes only at a `pos` wrap over 2^32 — none of which changes the
//! positions a match is found at. What does differ is `expectedDataSize`,
//! which sizes the hash table and so does change the output;
//! `LzmaEnc_MemPrepare` sets it from the source length and so does
//! [`crate::enc::LzmaEncoder::encode_slice`].

use crate::error::Error;

/// A byte source the match finder reads its window from.
///
/// C: `ISeqInStream`. Returning `Ok(0)` is the C's "size == 0" end of stream.
pub trait SeqInStream {
    /// Reads into `buf`, returning how many bytes were written. `Ok(0)` means
    /// the stream has ended.
    ///
    /// # Errors
    ///
    /// Whatever the source reports; the encoder turns it into
    /// [`Error::Read`] and stops.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error>;
}

/// A [`SeqInStream`] over a slice already in memory.
///
/// C: the `directInput` mode of `CMatchFinder`, as a stream.
pub struct SliceStream<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> SliceStream<'a> {
    /// Wraps `data`.
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        SliceStream { data, pos: 0 }
    }
}

impl SeqInStream for SliceStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let n = buf.len().min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// C: `CLimitedSeqInStream` in `C/Lzma2Enc.c`, which caps one LZMA2 block's
/// worth of input and records whether the real stream ended inside it.
///
/// Generic over the inner stream so that a `Send` one stays `Send`: the
/// threaded match finder's hash thread takes the *limited* stream, not the
/// caller's, and can only do so when it can be sent. The C has no analogue -
/// `mf->stream` is a pointer either way.
pub(crate) struct LimitedSeqInStream<'s, S: SeqInStream + ?Sized = dyn SeqInStream> {
    pub(crate) real_stream: &'s mut S,
    pub(crate) limit: u64,
    pub(crate) processed: u64,
    pub(crate) finished: bool,
}

impl<'s, S: SeqInStream + ?Sized> LimitedSeqInStream<'s, S> {
    /// C: `LimitedSeqInStream_Init`, plus the assignment of `realStream`.
    pub(crate) fn new(real_stream: &'s mut S) -> Self {
        LimitedSeqInStream {
            real_stream,
            limit: u64::MAX,
            processed: 0,
            finished: false,
        }
    }

    /// C: `LimitedSeqInStream_Init` with a fresh limit, which is what
    /// `Lzma2Enc_EncodeMt1` does at the top of every block.
    pub(crate) fn reset(&mut self, limit: u64) {
        self.limit = limit;
        self.processed = 0;
        self.finished = false;
    }
}

impl<S: SeqInStream + ?Sized> SeqInStream for LimitedSeqInStream<'_, S> {
    /// C: `LimitedSeqInStream_Read`.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let mut size2 = buf.len();
        if self.limit != u64::MAX {
            let rem = self.limit - self.processed;
            if size2 as u64 > rem {
                size2 = rem as usize;
            }
        }
        if size2 != 0 {
            size2 = self.real_stream.read(&mut buf[..size2])?;
            self.finished = size2 == 0;
            self.processed += size2 as u64;
        }
        Ok(size2)
    }
}

/// The input of a stream its caller promised would supply at most `left`
/// more bytes ([`crate::enc::Lzma2Encoder::set_data_limit`]). The window is
/// sized to that promise, so a stream that breaks it is refused with
/// [`Error::Param`] rather than read past: once `left` bytes have come
/// through, the next read asks the real stream for one byte, and the end of
/// the stream is the only answer that passes.
///
/// C: none; the C's window never depends on the input's length.
pub(crate) struct CappedInStream<'s, S: SeqInStream + ?Sized> {
    inner: &'s mut S,
    left: u64,
}

impl<'s, S: SeqInStream + ?Sized> CappedInStream<'s, S> {
    pub(crate) fn new(inner: &'s mut S, limit: u64) -> Self {
        CappedInStream { inner, left: limit }
    }
}

impl<S: SeqInStream + ?Sized> SeqInStream for CappedInStream<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(Error::Param),
            };
        }
        let n = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let got = self.inner.read(&mut buf[..n])?;
        self.left -= got as u64;
        Ok(got)
    }
}

/// A range of a source read by position, for block threads that read their
/// own blocks ([`crate::enc::Lzma2Encoder::encode_at`]).
///
/// C: none; the C's `inStream` is sequential.
#[cfg(feature = "std")]
pub(crate) struct AtInput<'a> {
    source: &'a (dyn crate::mt::ReadAt + Sync),
    offset: u64,
    pub(crate) len: u64,
    /// Why the first failed read failed. A match finder reports any failure
    /// of its input as [`Error::Read`], so what it was is kept here.
    stop: std::sync::Mutex<Option<(Error, Option<std::io::Error>)>>,
}

#[cfg(feature = "std")]
impl<'a> AtInput<'a> {
    /// `offset + len` must not overflow.
    pub(crate) fn new(source: &'a (dyn crate::mt::ReadAt + Sync), offset: u64, len: u64) -> Self {
        AtInput {
            source,
            offset,
            len,
            stop: std::sync::Mutex::new(None),
        }
    }

    /// The `len` bytes at `at` in the range, which must lie inside it.
    pub(crate) fn block(&self, at: u64, len: u64) -> AtStream<'_> {
        debug_assert!(at.checked_add(len).is_some_and(|end| end <= self.len));
        AtStream {
            from: self,
            at: self.offset + at,
            left: len,
            tap: None,
        }
    }

    /// Why a read failed, if one did.
    pub(crate) fn into_stop(self) -> Option<(Error, Option<std::io::Error>)> {
        self.stop.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    fn fail(&self, err: Error, source: Option<std::io::Error>) -> Error {
        self.stop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert((err, source));
        err
    }
}

/// What is shown the bytes an [`AtStream`] reads.
pub(crate) type Tap<'a> = &'a mut (dyn FnMut(&[u8]) + Send + 'a);

/// One block of an [`AtInput`]. Each byte is read once, in order.
#[cfg(feature = "std")]
pub(crate) struct AtStream<'a> {
    from: &'a AtInput<'a>,
    at: u64,
    pub(crate) left: u64,
    /// Shown every byte, once and in order, as it is read: the check an xz
    /// block carries is over its input.
    pub(crate) tap: Option<Tap<'a>>,
}

#[cfg(feature = "std")]
impl SeqInStream for AtStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let want = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        if want == 0 {
            return Ok(0);
        }
        loop {
            match self.from.source.read_at(&mut buf[..want], self.at) {
                // The range was given as `len` bytes long; an end inside it
                // is not the end of the input.
                Ok(0) => return Err(self.from.fail(Error::Truncated, None)),
                Ok(n) if n <= want => {
                    self.at += n as u64;
                    self.left -= n as u64;
                    if let Some(tap) = &mut self.tap {
                        tap(&buf[..n]);
                    }
                    return Ok(n);
                }
                Ok(_) => {
                    let err = std::io::ErrorKind::InvalidData.into();
                    return Err(self.from.fail(Error::Read, Some(err)));
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(self.from.fail(Error::Read, Some(e))),
            }
        }
    }
}

/// A stream that is never read.
///
/// The threaded match finder takes the real input over for the length of a
/// block - its hash thread is the only reader - so the encoder's own
/// `code_one_block` argument has nothing left to read. Reaching it would mean
/// the match finder asked the lz thread for bytes, which it never does; the
/// end-of-stream answer is the safe one if it ever did.
#[cfg(feature = "std")]
pub(crate) struct NoStream;

#[cfg(feature = "std")]
impl SeqInStream for NoStream {
    fn read(&mut self, _buf: &mut [u8]) -> Result<usize, Error> {
        Ok(0)
    }
}

/// The output a range encoder flushes into.
///
/// C: `ISeqOutStream`. The C returns a short write to signal failure; this
/// returns an error instead.
pub trait SeqOutStream {
    /// Writes all of `data`.
    ///
    /// # Errors
    ///
    /// Whatever the sink reports; the encoder turns it into [`Error::Write`].
    fn write(&mut self, data: &[u8]) -> Result<(), Error>;

    /// Allows an ordered block to arrive through multiple [`Self::write`]
    /// calls while it is encoded, instead of one [`Self::write_buffer`].
    ///
    /// Byte-stream sinks may opt in to avoid a complete staging allocation.
    /// The default preserves whole-block delivery and existing ownership
    /// overrides. Opting in preserves byte order but permits partial output
    /// before a later encoder error, as in single-block streaming encoding.
    fn supports_streamed_blocks(&self) -> bool {
        false
    }

    /// Writes all of `data` and leaves it empty.
    ///
    /// A sink that queues what it is given can take the allocation
    /// ([`core::mem::take`]) instead of copying it. The default copies through
    /// [`SeqOutStream::write`] and leaves `data` its capacity. Block-threaded
    /// encoding uses [`Self::write_buffer`], whose default delegates here.
    ///
    /// C: `ISeqOutStream` has nothing like it; `Lzma2Enc_MtCallback_Write`
    /// passes the block's buffer to `ISeqOutStream_Write` and keeps it.
    ///
    /// # Errors
    ///
    /// As [`SeqOutStream::write`]. `data` is in an unspecified state after an
    /// error.
    fn write_vec(&mut self, data: &mut alloc::vec::Vec<u8>) -> Result<(), Error> {
        self.write(data)?;
        data.clear();
        Ok(())
    }

    /// Writes the produced prefix of an initialized block buffer.
    ///
    /// C: `Lzma2Enc_MtCallback_Write` keeps the whole allocation while passing
    /// only `packSize` to the sink. Keeping the initialized tail lets the
    /// next block encode directly into it without zeroing it again. A sink
    /// may transfer ownership and return any initialized replacement buffer;
    /// only `data[..written]` is output. The default truncates to that prefix
    /// and delegates to [`Self::write_vec`], preserving existing ownership
    /// overrides. Copying sinks can override this method to retain the
    /// initialized tail as well as the allocation.
    ///
    /// # Errors
    ///
    /// As [`Self::write`], or [`Error::Param`] if the prefix is out of bounds.
    /// The buffer is in an unspecified state after an error.
    fn write_buffer(
        &mut self,
        data: &mut alloc::vec::Vec<u8>,
        written: usize,
    ) -> Result<(), Error> {
        if written > data.len() {
            return Err(Error::Param);
        }
        data.truncate(written);
        self.write_vec(data)
    }
}

impl SeqOutStream for alloc::vec::Vec<u8> {
    fn supports_streamed_blocks(&self) -> bool {
        true
    }

    fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        self.try_reserve(data.len()).map_err(|_| Error::Alloc)?;
        self.extend_from_slice(data);
        Ok(())
    }

    fn write_buffer(
        &mut self,
        data: &mut alloc::vec::Vec<u8>,
        written: usize,
    ) -> Result<(), Error> {
        self.write(data.get(..written).ok_or(Error::Param)?)
    }
}
