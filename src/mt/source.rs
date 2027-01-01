//! Input read by position, for a decoder that would otherwise be fed.
//!
//! A run handed to a worker as input already in memory is held whole until
//! the worker is done with it, so a thread costs its run twice over: packed
//! and unpacked. A source that can be read at any offset need not be held at
//! all. The decoder walks the chunk headers by position, and whoever decodes
//! a run reads it a piece at a time into one buffer, so a thread costs its
//! run's output and a piece.

use alloc::vec::Vec;
use std::io;
use std::sync::Arc;

use super::at::{ReadAt, SCAN_READ, fill_at};
use crate::buffer::zeroed_vec;
use crate::error::Error;
use crate::lzma2::scan::{Lzma2Run, Lzma2RunScanner};

/// Why a read gave nothing to decode, with the source's own error behind an
/// [`Error::Read`].
pub(crate) type ReadStop = (Error, Option<io::Error>);

/// One run's packed bytes, for a worker to read.
pub(crate) struct RunRead {
    source: Arc<dyn ReadAt + Send + Sync>,
    at: u64,
    left: u64,
    /// The one piece held. It goes back with the run.
    buf: Vec<u8>,
    /// The source's error, when reading the run failed.
    pub(crate) err: Option<io::Error>,
}

impl RunRead {
    /// The run's next bytes and whether they are its last, or nothing once
    /// it has all been read.
    pub(crate) fn next(&mut self) -> Result<Option<(&[u8], bool)>, Error> {
        if self.left == 0 {
            return Ok(None);
        }
        let want = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(self.buf.len());
        match fill_at(&*self.source, &mut self.buf[..want], self.at) {
            Ok(n) if n == want => {}
            Ok(_) => return Err(Error::Truncated),
            Err(e) => {
                self.err = Some(e);
                return Err(Error::Read);
            }
        }
        self.at += want as u64;
        self.left -= want as u64;
        Ok(Some((&self.buf[..want], self.left == 0)))
    }
}

/// The source of a whole stream, and the piece buffers it is read into.
pub(crate) struct RunSource {
    source: Arc<dyn ReadAt + Send + Sync>,
    /// Where in the source the stream starts, and where it may not go past.
    start: u64,
    end: u64,
    /// The length of every buffer below.
    piece: usize,
    /// Set when a chunk header could not be read or is not one. No run is
    /// found from there on, and the calling thread decodes what is left, which
    /// stops at the same place with the error a decode in order gives.
    pub(crate) unscannable: bool,
    /// The buffers out with workers.
    out: usize,
    spare: Vec<Vec<u8>>,
    /// What the calling thread is decoding from: empty, or a buffer whose
    /// first `held_len` bytes are the stream's from `held_at`.
    held: Vec<u8>,
    held_at: u64,
    held_len: usize,
}

impl RunSource {
    pub(crate) fn new(
        source: Arc<dyn ReadAt + Send + Sync>,
        start: u64,
        len: u64,
        piece: usize,
    ) -> Self {
        RunSource {
            source,
            start,
            end: start.saturating_add(len),
            piece,
            unscannable: false,
            out: 0,
            spare: Vec::new(),
            held: Vec::new(),
            held_at: 0,
            held_len: 0,
        }
    }

    /// What a decoder holds of a run's input at once.
    pub(crate) fn piece(&self) -> u64 {
        self.piece as u64
    }

    /// The buffers a decoder is reading into.
    pub(crate) fn in_use(&self) -> u64 {
        (self.out as u64) * self.piece() + self.held.len() as u64
    }

    /// The buffers waiting for the next run.
    pub(crate) fn parked(&self) -> u64 {
        self.spare.len() as u64 * self.piece()
    }

    /// What the next run's buffer adds to what is held.
    pub(crate) fn growth(&self) -> u64 {
        if self.spare.is_empty() {
            self.piece()
        } else {
            0
        }
    }

    /// Walks one chunk header further, stepping over its payload by position.
    /// Fails where the headers cannot be followed.
    pub(crate) fn step(&self, scanner: &mut Lzma2RunScanner) -> Result<(), ()> {
        let at = self.start.checked_add(scanner.in_position()).ok_or(())?;
        let room = self.end.saturating_sub(at);
        let skip = scanner.payload_remaining();
        if skip != 0 {
            if skip > room {
                return Err(());
            }
            scanner.skip_payload(skip);
            return Ok(());
        }
        let mut buf = [0u8; SCAN_READ];
        let want = usize::try_from(room).unwrap_or(usize::MAX).min(SCAN_READ);
        let n = self.read_some(&mut buf[..want], at).map_err(|_| ())?;
        scanner.feed(&buf[..n]).map(|_| ()).map_err(|_| ())
    }

    /// One read of at least a byte.
    fn read_some(&self, buf: &mut [u8], at: u64) -> Result<usize, ReadStop> {
        if buf.is_empty() {
            return Err((Error::Truncated, None));
        }
        loop {
            match self.source.read_at(buf, at) {
                Ok(0) => return Err((Error::Truncated, None)),
                Ok(n) if n <= buf.len() => return Ok(n),
                Ok(_) => return Err((Error::Read, Some(io::ErrorKind::InvalidData.into()))),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err((Error::Read, Some(e))),
            }
        }
    }

    fn take_buf(&mut self) -> Result<Vec<u8>, Error> {
        match self.spare.pop() {
            Some(b) => Ok(b),
            None => zeroed_vec(self.piece),
        }
    }

    /// Hands `run` to a worker, with a buffer to read it into.
    pub(crate) fn claim(&mut self, run: Lzma2Run) -> Result<RunRead, Error> {
        let buf = self.take_buf()?;
        self.out += 1;
        Ok(RunRead {
            source: Arc::clone(&self.source),
            at: self.start + run.in_offset,
            left: run.packed_len,
            buf,
            err: None,
        })
    }

    /// Takes a worker's buffer back, and keeps it while there are fewer than
    /// `slots`.
    pub(crate) fn give_back(&mut self, read: RunRead, slots: usize) {
        self.out -= 1;
        if self.out + self.spare.len() < slots {
            self.spare.push(read.buf);
        }
    }

    /// Makes the stream's bytes at `offset` available to [`Self::bytes_at`].
    pub(crate) fn fill(&mut self, offset: u64) -> Result<(), ReadStop> {
        if self.bytes_at(offset).is_some() {
            return Ok(());
        }
        self.held_len = 0;
        if self.held.is_empty() {
            self.held = self.take_buf().map_err(|e| (e, None))?;
        }
        let at = self
            .start
            .checked_add(offset)
            .ok_or((Error::Truncated, None))?;
        let want = usize::try_from(self.end.saturating_sub(at))
            .unwrap_or(usize::MAX)
            .min(self.piece);
        let mut buf = core::mem::take(&mut self.held);
        let read = self.read_some(&mut buf[..want], at);
        self.held = buf;
        self.held_len = read?;
        self.held_at = offset;
        Ok(())
    }

    /// The bytes at `offset` that [`Self::fill`] left.
    pub(crate) fn bytes_at(&self, offset: u64) -> Option<&[u8]> {
        let skip = usize::try_from(offset.checked_sub(self.held_at)?).ok()?;
        self.held[..self.held_len]
            .get(skip..)
            .filter(|b| !b.is_empty())
    }

    /// Parks the calling thread's buffer: a worker has the next run.
    pub(crate) fn rest(&mut self) {
        self.held_len = 0;
        if !self.held.is_empty() {
            self.spare.push(core::mem::take(&mut self.held));
        }
    }

    /// Frees parked buffers until `want` bytes have gone or none is left,
    /// but for the one the next run takes unless `all` is set.
    pub(crate) fn shed(&mut self, want: u64, all: bool) -> u64 {
        let keep = usize::from(!all);
        let mut shed = 0;
        while shed < want && self.spare.len() > keep {
            self.spare.pop();
            shed += self.piece();
        }
        shed
    }

    /// Forgets every buffer: the decode is over, and no worker will hand one
    /// back.
    pub(crate) fn clear(&mut self) {
        self.out = 0;
        self.spare.clear();
        self.held = Vec::new();
        self.held_len = 0;
    }
}
