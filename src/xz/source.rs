//! An `.xz` file in a range of a source that is read at an offset.

use alloc::sync::Arc;
use std::io::{self, Read, Seek, SeekFrom};

use crate::mt::ReadAt;

/// A range of a [`ReadAt`] source as a `Read + Seek` of its own, which is
/// what [`XzParallelReader::with_source`](super::XzParallelReader::with_source)
/// reads.
///
/// Positions count from the start of the range, and nothing outside it is
/// read. Each clone has its own position over the same source.
#[derive(Clone)]
pub struct XzSource {
    source: Arc<dyn ReadAt + Send + Sync>,
    start: u64,
    len: u64,
    pos: u64,
}

impl core::fmt::Debug for XzSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("XzSource")
            .field("start", &self.start)
            .field("len", &self.len)
            .field("pos", &self.pos)
            .finish_non_exhaustive()
    }
}

impl XzSource {
    /// The `len` bytes of `source` at `offset`, positioned at the first.
    #[must_use]
    pub fn new(source: Arc<dyn ReadAt + Send + Sync>, offset: u64, len: u64) -> Self {
        XzSource {
            source,
            start: offset,
            len,
            pos: 0,
        }
    }

    pub(crate) fn set_pos(&mut self, pos: u64) {
        self.pos = pos;
    }
}

impl Read for XzSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.len.saturating_sub(self.pos);
        let want = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let at = self
            .start
            .checked_add(self.pos)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let n = self.source.read_at(&mut buf[..want], at)?;
        // The source is the caller's code: what it says it read is checked.
        if n > want {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the source reported more bytes than it was asked for",
            ));
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for XzSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let to = match pos {
            SeekFrom::Start(to) => Some(to),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
        };
        self.pos = to.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}
