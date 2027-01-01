//! The LZMA2 encoder.
//!
//! C: `CLzma2Enc` in `C/Lzma2Enc.c` — `Lzma2EncInt_EncodeSubblock`,
//! `Lzma2Enc_EncodeMt1`, `Lzma2EncProps_Normalize`, `Lzma2Enc_WriteProperties`
//! and, behind [`Lzma2Encoder::set_threads`], `Lzma2Enc_Encode2`'s `MtCoder`
//! path over [`crate::enc::mt_coder`].
//!
//! An LZMA2 stream is a series of *blocks*, each a run of chunks that opens by
//! resetting the dictionary and so decodes without reference to anything
//! before it. `blockSize` is how much input one block may cover, and its two
//! sentinels are the C's: [`BLOCK_SIZE_SOLID`] for one block over everything —
//! the default, and what this encoder did before threads existed — and
//! [`BLOCK_SIZE_AUTO`] for the size `Lzma2EncProps_Normalize` derives from the
//! dictionary.
//!
//! Blocks are the only parallelism the format has, and the output does not
//! depend on how many threads produced them: for one `(props, blockSize)` the
//! bytes are the same at one thread and at sixteen. `docs/encoder.md` says how
//! that is proved.

use alloc::vec::Vec;

#[cfg(feature = "std")]
use crate::enc::lz_find_mt;
use crate::enc::lzma_enc::LzmaEnc;
use crate::enc::props::LzmaEncProps;
#[cfg(feature = "std")]
use crate::enc::stream::{AtInput, AtStream, NoStream};
use crate::enc::stream::{
    CappedInStream, LimitedSeqInStream, SeqInStream, SeqOutStream, SliceStream,
};
use crate::error::Error;

#[cfg(feature = "std")]
use crate::buffer::{DARWIN_MEDIUM_MAX, release_large, shrink_result};
#[cfg(feature = "std")]
use crate::enc::mt_coder::{BLOCKS_MAX, MtCoder, MtCoderCallback, MtInput, THREADS_MAX};
#[cfg(feature = "std")]
use std::sync::Mutex;
#[cfg(feature = "std")]
use std::sync::atomic::{AtomicUsize, Ordering};

/// C: `LZMA2_CONTROL_LZMA`.
const CONTROL_LZMA: u8 = 1 << 7;
/// C: `LZMA2_CONTROL_COPY_NO_RESET`.
const CONTROL_COPY_NO_RESET: u8 = 2;
/// C: `LZMA2_CONTROL_COPY_RESET_DIC`.
const CONTROL_COPY_RESET_DIC: u8 = 1;
/// C: `LZMA2_CONTROL_EOF`.
pub(crate) const CONTROL_EOF: u8 = 0;

/// C: `LZMA2_PACK_SIZE_MAX`, which is also `LZMA2_COPY_CHUNK_SIZE`.
const PACK_SIZE_MAX: usize = 1 << 16;
/// C: `LZMA2_UNPACK_SIZE_MAX`, which is also `LZMA2_KEEP_WINDOW_SIZE`.
pub(crate) const UNPACK_SIZE_MAX: u32 = 1 << 21;
/// C: `LZMA2_CHUNK_SIZE_COMPRESSED_MAX`.
const CHUNK_SIZE_COMPRESSED_MAX: usize = (1 << 16) + 16;

/// C: `LZMA2_ENC_PROPS_BLOCK_SIZE_SOLID`. One block for the whole input.
pub const BLOCK_SIZE_SOLID: u64 = u64::MAX;
/// C: `LZMA2_ENC_PROPS_BLOCK_SIZE_AUTO`. The size [`auto_block_size`] derives
/// from the dictionary.
pub const BLOCK_SIZE_AUTO: u64 = 0;

/// The largest thread count [`Lzma2Encoder::set_threads`] will take. Without
/// `std` there are no threads at all and the encoder is always solid.
#[cfg(feature = "std")]
const THREADS_LIMIT: usize = THREADS_MAX;
#[cfg(not(feature = "std"))]
const THREADS_LIMIT: usize = 1;

/// C: `LZMA2_DIC_SIZE_FROM_PROP(p)`.
const fn dic_size_from_prop(p: u32) -> u32 {
    (2 | (p & 1)) << (p / 2 + 11)
}

/// The block size `Lzma2EncProps_Normalize` derives from a dictionary size.
///
/// C: the `LZMA2_ENC_PROPS_BLOCK_SIZE_AUTO` arm of `Lzma2EncProps_Normalize` —
/// four dictionaries, held between 1 MiB and 256 MiB, never below the
/// dictionary itself, rounded up to a whole megabyte.
#[must_use]
pub const fn auto_block_size(dict_size: u32) -> u64 {
    const K_MIN_SIZE: u64 = 1 << 20;
    const K_MAX_SIZE: u64 = 1 << 28;
    let mut block_size = (dict_size as u64) << 2;
    if block_size < K_MIN_SIZE {
        block_size = K_MIN_SIZE;
    }
    if block_size > K_MAX_SIZE {
        block_size = K_MAX_SIZE;
    }
    if block_size < dict_size as u64 {
        block_size = dict_size as u64;
    }
    block_size += K_MIN_SIZE - 1;
    block_size &= !(K_MIN_SIZE - 1);
    block_size
}

/// C: `CLzma2EncInt`, one block coder. The threaded path keeps one of these
/// per thread (`me->coders[coderIndex]`); the single-threaded path has one.
pub(crate) struct Lzma2EncInt {
    enc: alloc::boxed::Box<LzmaEnc>,
    /// C: `p->propsByte`, captured by `Lzma2EncInt_InitStream`.
    props_byte: u8,
    dict_size: u32,
    /// C: `p->needInitState`.
    need_init_state: bool,
    /// C: `p->needInitProp`.
    need_init_prop: bool,
    /// C: `p->srcPos`, the block's uncompressed position.
    src_pos: u64,
    /// C: `me->tempBufLzma`.
    temp: Vec<u8>,
    /// [`LzmaEncProps::with_min_chunk_saving`], in thousandths.
    min_chunk_saving: u16,
    /// [`LzmaEncProps::with_flat_chunk_skip`].
    flat_chunk_skip: bool,
    /// How many chunks in a row were stored, up to [`FLAT_AFTER`].
    stored_run: u8,
    /// How many chunks were skipped since one was last tried.
    skipped_run: u8,
}

/// Stored chunks in a row before the next is judged without being tried.
const FLAT_AFTER: u8 = 2;
/// Chunks skipped before one is tried whatever it looks like.
const FLAT_RETRY: u8 = 15;

impl Lzma2EncInt {
    /// C: `LzmaEnc_Create` plus `Lzma2EncInt_InitStream`'s property capture.
    pub(crate) fn new(props: &LzmaEncProps) -> Result<Self, Error> {
        let mut enc = alloc::boxed::Box::new(LzmaEnc::new()?);
        enc.set_props(props)?;
        let props_byte = enc.write_properties()[0];
        let dict_size = enc.dict_size;

        Ok(Lzma2EncInt {
            enc,
            props_byte,
            dict_size,
            need_init_state: true,
            need_init_prop: true,
            src_pos: 0,
            // C: tempBufLzma is allocated only for outStream; outBuf
            // destinations encode directly into their caller's storage.
            temp: Vec::new(),
            min_chunk_saving: props.min_chunk_saving,
            flat_chunk_skip: props.flat_chunk_skip,
            stored_run: 0,
            skipped_run: 0,
        })
    }

    /// Passes over the next chunk untried when the ones before it were
    /// stored and it looks no different, and returns the stored chunk's
    /// header and length; `None` when the chunk is to be tried.
    fn skip_flat_chunk(
        &mut self,
        input: &mut dyn SeqInStream,
    ) -> Result<Option<([u8; 3], usize)>, Error> {
        if !self.flat_chunk_skip || self.stored_run < FLAT_AFTER || self.skipped_run >= FLAT_RETRY {
            self.skipped_run = 0;
            return Ok(None);
        }
        let len = self.enc.skip_flat_block(input, PACK_SIZE_MAX as u32)?;
        if len == 0 {
            self.skipped_run = 0;
            return Ok(None);
        }
        self.skipped_run += 1;
        let control = if self.src_pos == 0 {
            CONTROL_COPY_RESET_DIC
        } else {
            CONTROL_COPY_NO_RESET
        };
        self.src_pos += u64::from(len);
        let header = [control, ((len - 1) >> 8) as u8, (len - 1) as u8];
        Ok(Some((header, len as usize)))
    }

    /// Whether a chunk of `unpack_size` bytes that packed to `pack_size`
    /// is stored instead. C: `packSize + 2 >= unpackSize`, which is what
    /// this is when no minimum saving was asked for.
    fn does_not_pay(&self, pack_size: usize, unpack_size: u32) -> bool {
        let unpack_size = unpack_size as usize;
        let wanted = unpack_size * usize::from(self.min_chunk_saving) / 1000;
        pack_size + wanted.max(2) >= unpack_size
    }

    /// C: `LzmaEnc_SetProps` on the encoder this coder already has, and
    /// `Lzma2EncInt_InitStream`'s property capture again. The next block is
    /// encoded as a coder built with `props` would encode it: every setting
    /// the encoder keeps comes from `LzmaEnc_SetProps`, and everything else
    /// is set up again by the `LzmaEnc_Alloc` and `LzmaEnc_Init` that open
    /// each block.
    pub(crate) fn set_props(&mut self, props: &LzmaEncProps) -> Result<(), Error> {
        self.enc.set_props(props)?;
        self.props_byte = self.enc.write_properties()[0];
        self.dict_size = self.enc.dict_size;
        self.min_chunk_saving = props.min_chunk_saving;
        self.flat_chunk_skip = props.flat_chunk_skip;
        Ok(())
    }

    /// Whether the block loop's `LzmaEnc_Alloc` would accept the settings,
    /// without allocating.
    pub(crate) fn check_alloc(&mut self) -> Result<(), Error> {
        self.enc.check_alloc(UNPACK_SIZE_MAX)
    }

    /// Whether one thread may run the threaded finder inline; see
    /// [`LzmaEnc::inline_finder`].
    pub(crate) fn set_inline_finder(&mut self, on: bool) {
        self.enc.inline_finder = on;
    }

    /// Whether the finder in use runs inline.
    #[cfg(test)]
    pub(crate) fn finder_is_inline(&self) -> bool {
        self.enc.mf.is_inline()
    }

    /// How many times the match finder has allocated a window or its tables.
    #[cfg(test)]
    pub(crate) fn finder_allocs(&mut self) -> u32 {
        self.enc.mf.cfg().allocs
    }
}

/// How one LZMA2 block's subblock loop is run.
///
/// C has nothing here: its threaded match finder keeps `mf->stream` as a
/// pointer and reads it from the hash thread whatever the caller passed. This
/// port hands the hash thread the *stream itself*, inside a
/// `std::thread::scope`, so that the borrow is checked - and a stream can only
/// be handed over when it is [`Send`]. The two impls are what that distinction
/// costs: one for an input that can be sent, one for an input that cannot and
/// therefore never has a finder thread read it; its finder, the
/// single-threaded or the inline one, reads it on the coding thread.
pub(crate) trait DriveBlock {
    /// Runs `coder`'s subblock loop over this block.
    ///
    /// # Errors
    ///
    /// Whatever the encoder or the streams return.
    fn drive(&mut self, coder: &mut Lzma2EncInt, out: &mut dyn SeqOutStream) -> Result<(), Error>;
}

impl<'b> DriveBlock for LimitedSeqInStream<'_, dyn SeqInStream + 'b> {
    fn drive(&mut self, coder: &mut Lzma2EncInt, out: &mut dyn SeqOutStream) -> Result<(), Error> {
        coder.subblock_loop(self, out)
    }
}

impl<'b> DriveBlock for LimitedSeqInStream<'_, dyn SeqInStream + Send + 'b> {
    fn drive(&mut self, coder: &mut Lzma2EncInt, out: &mut dyn SeqOutStream) -> Result<(), Error> {
        #[cfg(feature = "std")]
        if let Some(sh) = coder.enc.mt_handle() {
            // C: the window between `MatchFinderMt_Create` and
            // `MatchFinderMt_ReleaseStream`. The hash thread reads this block's
            // input; the encoder's own stream argument is never touched, which
            // is what `NoStream` says.
            return lz_find_mt::with_threads(&sh, self, || coder.subblock_loop(&mut NoStream, out));
        }
        coder.subblock_loop(self, out)
    }
}

impl Lzma2EncInt {
    /// C: `Lzma2EncInt_InitBlock`.
    fn init_block(&mut self) {
        self.src_pos = 0;
        self.need_init_state = true;
        self.need_init_prop = true;
        // A block is judged on its own chunks, so the bytes do not depend
        // on which coder had the block before it.
        self.stored_run = 0;
        self.skipped_run = 0;
    }

    /// The head of [`Self::encode_mt1_stream`]'s block loop for a
    /// [`BLOCK_SIZE_SOLID`] block whose length was never announced: what the
    /// push encoder starts its one block with. `data_limit` is the promise
    /// [`LzmaEnc::set_data_limit`] documents, which sizes the window and
    /// nothing else.
    pub(crate) fn begin_solid(&mut self, data_limit: u64) -> Result<(), Error> {
        self.init_block();
        self.enc.set_data_size(u64::MAX);
        self.enc.set_data_limit(data_limit);
        self.enc.prepare(UNPACK_SIZE_MAX)
    }

    /// C: `p->srcPos`, how much of the block has been encoded.
    pub(crate) fn src_pos(&self) -> u64 {
        self.src_pos
    }

    /// C: `Lzma2Enc_EncodeMt1`'s `inStream` path, the whole loop over blocks.
    ///
    /// `expected_data_size` is `me->expectedDataSize` and `finished` is the C's
    /// argument of that name: whether the end-of-stream control byte belongs at
    /// the end. `data_limit` is the most `input` can supply, `u64::MAX` when
    /// only the stream knows; see [`LzmaEnc::set_data_limit`].
    fn encode_mt1_stream<S>(
        &mut self,
        input: &mut S,
        out: &mut dyn SeqOutStream,
        block_size: u64,
        expected_data_size: u64,
        data_limit: u64,
        finished: bool,
    ) -> Result<(), Error>
    where
        S: SeqInStream + ?Sized,
        for<'a> LimitedSeqInStream<'a, S>: DriveBlock,
    {
        let mut unpack_total = 0u64;
        let mut limited = LimitedSeqInStream::new(input);
        loop {
            self.init_block();
            limited.reset(block_size);

            // C: `expected = me->expectedDataSize - unpackTotal`, clamped to
            // the block. It only sizes the hash table, but it does change the
            // bytes, so the memory path must agree with it.
            let mut expected = u64::MAX;
            if expected_data_size != u64::MAX && expected_data_size >= unpack_total {
                expected = expected_data_size - unpack_total;
            }
            if block_size != BLOCK_SIZE_SOLID && expected > block_size {
                expected = block_size;
            }
            self.enc.set_data_size(expected);
            // What this block can be given: the rest of the input, and never
            // more than `limited` lets through.
            let mut limit = data_limit.saturating_sub(unpack_total);
            if block_size != BLOCK_SIZE_SOLID {
                limit = limit.min(block_size);
            }
            self.enc.set_data_limit(limit);
            self.enc.prepare(UNPACK_SIZE_MAX)?;

            limited.drive(self, out)?;

            if self.src_pos != limited.processed {
                return Err(Error::InternalFailure);
            }
            unpack_total += self.src_pos;

            if limited.finished {
                if finished {
                    out.write(&[CONTROL_EOF])?;
                }
                return Ok(());
            }
        }
    }

    // C: Lzma2Enc_EncodeMt1's direct-input block, owned by MtCoder. The fast
    // finder temporarily owns this buffer, so it needs no second input window.
    #[cfg(feature = "std")]
    fn encode_mt1_owned<O: Mt1Output + ?Sized>(
        &mut self,
        src: &mut super::lz_find::MatchWindow,
        out: &mut O,
        finished: bool,
    ) -> Result<(), Error> {
        if src.len() > super::lzma_enc::OWNED_BLOCK_MAX {
            return self.encode_mt1_mem(src, out, finished);
        }
        let len = src.len();
        self.init_block();
        self.enc.set_data_limit(len as u64);
        self.enc.mem_prepare_owned(len, UNPACK_SIZE_MAX)?;
        match self.enc.mt_block_handle()? {
            Some(sh) => {
                lz_find_mt::run_block(&sh, src, || O::subblocks(self, &mut NoStream, out))?;
            }
            None => {
                self.enc.exchange_owned_input(src);
                let result = O::subblocks(self, &mut NoStream, out);
                // Return the same allocation on errors as well as success.
                self.enc.exchange_owned_input(src);
                result?;
            }
        }
        if self.src_pos != len as u64 {
            return Err(Error::InternalFailure);
        }
        if finished {
            out.write_eof()?;
        }
        Ok(())
    }

    /// One whole block read by position, through the finder's window.
    ///
    /// The block's length is what [`Self::encode_mt1_mem`] would announce, so
    /// the bytes are the ones it writes, but the window holds the dictionary
    /// and some look-ahead rather than the block.
    #[cfg(feature = "std")]
    fn encode_mt1_at<O: Mt1Output + ?Sized>(
        &mut self,
        src: &mut AtStream<'_>,
        out: &mut O,
        finished: bool,
    ) -> Result<(), Error> {
        let len = src.left;
        self.init_block();
        self.enc.set_data_size(len);
        self.enc.set_data_limit(len);
        self.enc.prepare(UNPACK_SIZE_MAX)?;
        match self.enc.mt_handle() {
            Some(sh) => {
                lz_find_mt::with_threads(&sh, src, || O::subblocks(self, &mut NoStream, out))?;
            }
            None => O::subblocks(self, src, out)?,
        }
        if self.src_pos != len {
            return Err(Error::InternalFailure);
        }
        if finished {
            out.write_eof()?;
        }
        Ok(())
    }

    /// C: `Lzma2Enc_EncodeMt1`'s `inData` path, which is what the `MtCoder`
    /// callback drives: `src` is already at most one block, so the C's loop
    /// over blocks runs once. With a [`MemoryOutput`] it is the C's `outBuf`
    /// form, and chunks are coded straight into the destination.
    #[cfg(feature = "std")]
    fn encode_mt1_mem<O: Mt1Output + ?Sized>(
        &mut self,
        src: &[u8],
        out: &mut O,
        finished: bool,
    ) -> Result<(), Error> {
        self.init_block();
        // C: `LzmaEnc_MemPrepare`, whose `MatchFinder_SET_DIRECT_INPUT_BUF`
        // also sets `expectedDataSize` from the block's length — which is what
        // makes this byte for byte what the stream path above produces for the
        // same block. A threaded finder takes the `directInput` as well and
        // reads the block in place; the single-threaded one reads it through
        // its window, `SliceStream` standing in; see `crate::enc::stream`.
        self.enc.set_data_limit(src.len() as u64);
        self.enc
            .mem_prepare_direct(src.len() as u64, UNPACK_SIZE_MAX)?;
        match self.enc.mt_block_handle()? {
            // The finder's threads are kept from block to block, as the C
            // keeps them, and the block is their window: nothing is copied.
            Some(sh) => {
                lz_find_mt::run_block(&sh, src, || O::subblocks(self, &mut NoStream, out))?;
            }
            None => O::subblocks(self, &mut SliceStream::new(src), out)?,
        }
        if self.src_pos != src.len() as u64 {
            return Err(Error::InternalFailure);
        }
        if finished {
            out.write_eof()?;
        }
        Ok(())
    }

    #[cfg(feature = "std")]
    fn subblock_loop_into(
        &mut self,
        input: &mut dyn SeqInStream,
        out: &mut MemoryOutput<'_>,
    ) -> Result<(), Error> {
        while self.encode_subblock_into(input, out)? != 0 {}
        Ok(())
    }

    /// C: `Lzma2EncInt_EncodeSubblock`'s `outBuf` form. Compressed data
    /// lands after its header in the final allocation. A stored chunk
    /// overwrites that attempt, as in the C, without a staging allocation.
    #[cfg(feature = "std")]
    fn encode_subblock_into(
        &mut self,
        input: &mut dyn SeqInStream,
        out: &mut MemoryOutput<'_>,
    ) -> Result<usize, Error> {
        let header_size = 5 + usize::from(self.need_init_prop);
        let start = out.written;
        let remaining = out.data.len() - start;
        if remaining < header_size {
            return Err(Error::Write);
        }
        if let Some((chunk, len)) = self.skip_flat_chunk(input)? {
            let at = self.enc.get_cur_buf() - len;
            out.write(&chunk)?;
            out.write(&self.enc.window()[at..at + len])?;
            return Ok(out.written - start);
        }
        let mut unpack_size = UNPACK_SIZE_MAX;
        self.enc.save_state();
        let (pack_size, overflowed) = self.enc.code_one_mem_block(
            input,
            self.need_init_state,
            &mut out.data[start + header_size..],
            PACK_SIZE_MAX,
            &mut unpack_size,
        )?;
        if unpack_size == 0 {
            return Ok(0);
        }
        if overflowed || self.does_not_pay(pack_size, unpack_size) || pack_size > PACK_SIZE_MAX {
            self.stored_run = (self.stored_run + 1).min(FLAT_AFTER);
            let mut remaining = unpack_size;
            let mut at = self.enc.get_cur_buf() - unpack_size as usize;
            while remaining != 0 {
                let u = remaining.min(PACK_SIZE_MAX as u32);
                let control = if self.src_pos == 0 {
                    CONTROL_COPY_RESET_DIC
                } else {
                    CONTROL_COPY_NO_RESET
                };
                out.write(&[control, ((u - 1) >> 8) as u8, (u - 1) as u8])?;
                out.write(&self.enc.window()[at..at + u as usize])?;
                at += u as usize;
                remaining -= u;
                self.src_pos += u64::from(u);
            }
            self.enc.restore_state();
            return Ok(out.written - start);
        }
        let u = unpack_size - 1;
        let pm = (pack_size - 1) as u32;
        let mode: u8 = if self.src_pos == 0 {
            3
        } else if self.need_init_state {
            if self.need_init_prop { 2 } else { 1 }
        } else {
            0
        };
        let header = &mut out.data[start..start + header_size];
        header[0] = CONTROL_LZMA | (mode << 5) | ((u >> 16) & 0x1F) as u8;
        header[1] = (u >> 8) as u8;
        header[2] = u as u8;
        header[3] = (pm >> 8) as u8;
        header[4] = pm as u8;
        if self.need_init_prop {
            header[5] = self.props_byte;
        }
        out.written += header_size + pack_size;
        self.stored_run = 0;
        self.need_init_prop = false;
        self.need_init_state = false;
        self.src_pos += u64::from(unpack_size);
        Ok(header_size + pack_size)
    }

    /// C: the `for (;;) { Lzma2EncInt_EncodeSubblock(...) }` loop both
    /// `Lzma2Enc_EncodeMt1` paths run over one block.
    fn subblock_loop(
        &mut self,
        input: &mut dyn SeqInStream,
        out: &mut dyn SeqOutStream,
    ) -> Result<(), Error> {
        loop {
            let pack_size = self.encode_subblock(input, out)?;
            if pack_size == 0 {
                return Ok(());
            }
        }
    }

    /// C: `Lzma2EncInt_EncodeSubblock`, in the `outStream` form. Returns how
    /// many bytes it wrote, which is zero when the block is finished.
    pub(crate) fn encode_subblock(
        &mut self,
        input: &mut dyn SeqInStream,
        out: &mut dyn SeqOutStream,
    ) -> Result<usize, Error> {
        if let Some((chunk, len)) = self.skip_flat_chunk(input)? {
            let at = self.enc.get_cur_buf() - len;
            out.write(&chunk)?;
            out.write(&self.enc.window()[at..at + len])?;
            return Ok(3 + len);
        }
        let lz_header_size = 5 + usize::from(self.need_init_prop);
        let mut unpack_size = UNPACK_SIZE_MAX;

        self.enc.save_state();
        if self.temp.is_empty() {
            self.temp
                .try_reserve_exact(CHUNK_SIZE_COMPRESSED_MAX)
                .map_err(|_| Error::Alloc)?;
            self.temp.resize(CHUNK_SIZE_COMPRESSED_MAX, 0);
        }
        let res = self.enc.code_one_mem_block(
            input,
            self.need_init_state,
            &mut self.temp[..CHUNK_SIZE_COMPRESSED_MAX - lz_header_size],
            PACK_SIZE_MAX,
            &mut unpack_size,
        );
        // C: an output overflow is not an error here — it is the signal to
        // store the chunk instead.
        let (pack_size, overflowed) = res?;

        if unpack_size == 0 {
            return Ok(0);
        }

        // C: the chunk did not pay for itself (or did not fit), so store it.
        if overflowed || self.does_not_pay(pack_size, unpack_size) || pack_size > (1 << 16) {
            self.stored_run = (self.stored_run + 1).min(FLAT_AFTER);
            let mut written = 0usize;
            let mut remaining = unpack_size;
            // C: `LzmaEnc_GetCurBuf(p->enc) - unpackSize`.
            let mut at = self.enc.get_cur_buf() - unpack_size as usize;
            while remaining != 0 {
                let u = remaining.min(PACK_SIZE_MAX as u32);
                let control = if self.src_pos == 0 {
                    CONTROL_COPY_RESET_DIC
                } else {
                    CONTROL_COPY_NO_RESET
                };
                out.write(&[control, ((u - 1) >> 8) as u8, (u - 1) as u8])?;
                out.write(&self.enc.window()[at..at + u as usize])?;
                at += u as usize;
                remaining -= u;
                self.src_pos += u64::from(u);
                written += 3 + u as usize;
            }
            self.enc.restore_state();
            return Ok(written);
        }

        let u = unpack_size - 1;
        let pm = (pack_size - 1) as u32;
        // C: 3 resets the dictionary, 2 resets state and properties, 1 resets
        // state only, 0 continues.
        let mode: u8 = if self.src_pos == 0 {
            3
        } else if self.need_init_state {
            if self.need_init_prop { 2 } else { 1 }
        } else {
            0
        };

        let mut header = [0u8; 6];
        header[0] = CONTROL_LZMA | (mode << 5) | ((u >> 16) & 0x1F) as u8;
        header[1] = (u >> 8) as u8;
        header[2] = u as u8;
        header[3] = (pm >> 8) as u8;
        header[4] = pm as u8;
        if self.need_init_prop {
            header[5] = self.props_byte;
        }
        out.write(&header[..lz_header_size])?;
        out.write(&self.temp[..pack_size])?;

        self.stored_run = 0;
        self.need_init_prop = false;
        self.need_init_state = false;
        self.src_pos += u64::from(unpack_size);
        Ok(lz_header_size + pack_size)
    }
}

/// An LZMA2 encoder: blocks of LZMA2 chunks, ending in the end-of-stream
/// control byte.
///
/// C: `CLzma2EncHandle` driven by `Lzma2Enc_Encode2`.
pub struct Lzma2Encoder {
    props: LzmaEncProps,
    /// C: `me->coders[0]`, the coder the single-threaded path uses.
    pub(crate) coder: Lzma2EncInt,
    dict_size: u32,
    /// C: `props.blockSize`.
    block_size: u64,
    /// C: `props.numBlockThreads_Max`.
    threads: usize,
    /// The block thread count [`Lzma2Encoder::set_threads`] was last given,
    /// 1 if it never was: what `threads` goes back to when the total is
    /// cleared.
    named_threads: usize,
    /// C: `props.numTotalThreads`, or 0 when the caller has not set one.
    total_threads: usize,
    /// The memory the block threads may take together, `u64::MAX` for no
    /// limit.
    mem_limit: u64,
    /// C: `me->expectedDataSize`.
    expected_data_size: u64,
    /// The most a streamed input may supply, `u64::MAX` when the caller
    /// cannot say; see [`Lzma2Encoder::set_data_limit`].
    data_limit: u64,
    /// What [`Lzma2Encoder::coder`] was built with, so that a change of block
    /// size can be noticed.
    coder_props: LzmaEncProps,
    /// Whether [`Lzma2Encoder::coder`] has been given other settings since it
    /// was built, and so may hold a window and tables larger than its
    /// settings need.
    coder_reconfigured: bool,
    /// C: `me->coders[1..]`, the coders of the block threads after the first;
    /// [`Lzma2Encoder::coder`] is the first thread's, as `me->coders[0]` is.
    /// Each is built when its thread first takes a block, and is kept from
    /// then on - window, tables and all - for every later block and stream.
    #[cfg(feature = "std")]
    block_coders: Vec<Mutex<Option<Lzma2EncInt>>>,
    /// The settings every coder in `block_coders` has.
    #[cfg(feature = "std")]
    block_coder_props: LzmaEncProps,
    /// Whether a coder in `block_coders` has been given other settings since
    /// it was built, as `coder_reconfigured` is for the first.
    #[cfg(feature = "std")]
    block_coders_reconfigured: bool,
    /// The source's own error behind the [`Error::Read`] that
    /// [`Lzma2Encoder::encode_at`] last failed with. `AssertUnwindSafe` keeps
    /// the encoder's auto traits: it is only held and handed back.
    #[cfg(feature = "std")]
    read_err: core::panic::AssertUnwindSafe<Option<std::io::Error>>,
}

/// Where a block thread's input is, for the memory it costs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(feature = "std"), allow(dead_code))] // Streams only.
enum BlockInput {
    /// Read from a stream into a buffer of the thread's own.
    Copied,
    /// A piece of the caller's slice.
    Slice,
    /// Read by position through the finder's window.
    #[cfg(feature = "std")]
    At,
}

/// A whole stream that is one block, for [`Lzma2Encoder::encode_solid_with`].
#[cfg(feature = "std")]
enum SolidInput<'s, 'a> {
    Slice(&'s [u8]),
    #[cfg_attr(not(feature = "xz"), allow(dead_code))]
    At(&'s mut AtStream<'a>),
}

#[cfg(feature = "std")]
impl SolidInput<'_, '_> {
    /// The block's length, if a buffer can have it.
    fn len(&self) -> Option<usize> {
        match self {
            SolidInput::Slice(src) => Some(src.len()),
            SolidInput::At(src) => usize::try_from(src.left).ok(),
        }
    }

    fn encode<O: Mt1Output + ?Sized>(
        self,
        coder: &mut Lzma2EncInt,
        out: &mut O,
    ) -> Result<(), Error> {
        match self {
            SolidInput::Slice(src) => coder.encode_mt1_mem(src, out, true),
            SolidInput::At(src) => coder.encode_mt1_at(src, out, true),
        }
    }
}

/// A source behind a reference, as one that can be made a trait object
/// whatever `S` is.
#[cfg(feature = "std")]
pub(crate) struct ByRef<'s, S: ?Sized>(pub(crate) &'s S);

#[cfg(feature = "std")]
impl<S: crate::mt::ReadAt + ?Sized> crate::mt::ReadAt for ByRef<'_, S> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.0.read_at(buf, offset)
    }
}

impl Lzma2Encoder {
    /// C: `Lzma2Enc_Create` plus `Lzma2Enc_SetProps`.
    ///
    /// # Errors
    ///
    /// [`Error::Param`] if a setting is out of range — including `lc + lp`
    /// above 4, which LZMA2 does not allow — and [`Error::Alloc`] on
    /// allocation failure.
    pub fn new(props: &LzmaEncProps) -> Result<Self, Error> {
        // C: `Lzma2Enc_SetProps` refuses lc + lp above `LZMA2_LCLP_MAX`,
        // which is what an LZMA2 decoder is allowed to allocate for.
        props.check_lclp_for_lzma2()?;
        let coder = Lzma2EncInt::new(props)?;
        let dict_size = coder.dict_size;
        Ok(Lzma2Encoder {
            props: *props,
            coder,
            dict_size,
            block_size: BLOCK_SIZE_SOLID,
            threads: 1,
            named_threads: 1,
            total_threads: 0,
            mem_limit: u64::MAX,
            expected_data_size: u64::MAX,
            data_limit: u64::MAX,
            coder_props: *props,
            coder_reconfigured: false,
            #[cfg(feature = "std")]
            block_coders: Vec::new(),
            #[cfg(feature = "std")]
            block_coder_props: *props,
            #[cfg(feature = "std")]
            block_coders_reconfigured: false,
            #[cfg(feature = "std")]
            read_err: core::panic::AssertUnwindSafe(None),
        })
    }

    /// The LZMA settings a block is actually encoded with.
    ///
    /// C: the `reduceSize` dance at the top of `Lzma2EncProps_Normalize` — a
    /// block smaller than the file is all the dictionary a block coder can
    /// ever see, so `LzmaEncProps_Normalize` is told to shrink the dictionary
    /// to it. A solid or automatic block size leaves the settings alone, which
    /// is why `Lzma2Encoder::new` can normalize before the block size is
    /// known.
    /// C: the `t1` / `t2` / `t3` arithmetic at the head of
    /// `Lzma2EncProps_Normalize`, as `(match finder threads, block threads)`.
    ///
    /// A caller who names block threads, or no thread count at all, gets one
    /// finder thread unless the settings ask for two: this port's default for
    /// `lzmaProps.numThreads` is 1 (see [`LzmaEncProps::with_num_threads`]).
    ///
    /// A caller who gives only a total has left the split to the encoder, and
    /// gets the C's: `t1n`, the finder's thread count, is the one the settings
    /// name, or 2 where they name none and the finder can take a thread of its
    /// own, and the total is divided by it. So a total of N over a binary tree
    /// in normal mode is N / 2 block coders, each with a threaded finder, and
    /// a total of N over a hash chain, or in fast mode, is N block coders.
    fn split_threads(&self) -> (usize, usize) {
        // C: `t1` is the raw setting, still -1 when the caller never named
        // one.
        let mut t1 = self.props.num_threads;
        let mut t2 = self.threads;
        let t3 = self.total_threads;

        if t3 == 0 {
            t2 = t2.max(1);
        } else if t2 == 0 {
            // C: `t1n`, `lzmaProps.numThreads` after a normalize of its own:
            // `(btMode && algo) ? 2 : 1` where the caller named none. The C
            // also divides by a count named for a finder that cannot thread;
            // here that finder counts as the one thread it runs on, and a
            // count above two as the two a finder can use.
            let mut normal = self.props;
            normal.normalize();
            let threaded_finder = normal.bt_mode != 0 && normal.algo != 0;
            let t1n: i32 = if !threaded_finder {
                1
            } else if t1 <= 0 {
                2
            } else {
                t1.min(2)
            };
            t2 = t3 / t1n as usize;
            if t2 == 0 {
                t1 = 1;
                t2 = t3;
            } else {
                t1 = t1n;
            }
            t2 = t2.min(THREADS_LIMIT);
        } else if t1 <= 0 {
            t1 = (t3 / t2).max(1) as i32;
        }
        // No total, or block threads named and the total spent on them: the
        // port's default of one finder thread.
        let mf = if t1 <= 0 { 1 } else { t1 };
        (mf.clamp(1, 2) as usize, t2.clamp(1, THREADS_LIMIT))
    }

    fn effective_props(&self) -> LzmaEncProps {
        let mut p = self.props;
        // C: `p->lzmaProps.numThreads = t1` before `LzmaEncProps_Normalize`.
        p.num_threads = self.split_threads().0 as i32;
        let bs = self.block_size;
        if bs != BLOCK_SIZE_SOLID
            && bs != BLOCK_SIZE_AUTO
            && (bs < p.reduce_size || p.reduce_size == u64::MAX)
        {
            p.reduce_size = bs;
        }
        p
    }

    /// Gives the single-threaded coder the settings
    /// [`Lzma2Encoder::effective_props`] resolves to, if the block size or the
    /// thread split has changed them since it last had them.
    ///
    /// C: `Lzma2Enc_SetProps` followed by `Lzma2EncInt_InitStream`, which
    /// calls `LzmaEnc_SetProps` on the encoder `Lzma2Enc_Create` made. The
    /// encoder is not built again: [`Lzma2Encoder::new`] built the only one.
    ///
    /// Under a memory limit it is, when it has been given other settings: a
    /// coder keeps the window and tables of the largest settings it has
    /// streamed with, and the limit pays for what these settings need, not
    /// for that.
    pub(crate) fn sync_coder(&mut self) -> Result<(), Error> {
        let want = self.effective_props();
        if (want != self.coder_props || self.coder_reconfigured) && self.mem_limit != u64::MAX {
            // Build first: allocation failure must leave both the live coder
            // and its settings intact so set_props can roll back its input.
            let replacement = Lzma2EncInt::new(&want)?;
            self.coder = replacement;
            self.dict_size = self.coder.dict_size;
            self.coder_props = want;
            self.coder_reconfigured = false;
        } else if want != self.coder_props {
            self.coder.set_props(&want)?;
            self.dict_size = self.coder.dict_size;
            self.coder_props = want;
            self.coder_reconfigured = true;
        }
        Ok(())
    }

    /// C: `Lzma2Enc_SetProps` on a handle that has been used: `props` in place
    /// of the settings [`Lzma2Encoder::new`] was given. The block size, the
    /// thread counts, the memory limit, the data size and the data limit stay
    /// as they are, and so does everything the encoder has allocated; the
    /// next stream is written byte for byte as a new encoder with these
    /// settings would write it.
    ///
    /// This is what an archiver writing many streams wants in place of a new
    /// encoder each time, as 7-Zip's 7z writer builds one coder per write
    /// and gives it each folder's settings: the match finder keeps its window
    /// and tables while they are large enough for the new settings, as the
    /// C's `MatchFinder_Create` keeps them, and allocates only when they are
    /// not.
    ///
    /// # Errors
    ///
    /// As [`Lzma2Encoder::new`], with the encoder left as it was.
    pub fn set_props(&mut self, props: &LzmaEncProps) -> Result<(), Error> {
        props.check_lclp_for_lzma2()?;
        let old = core::mem::replace(&mut self.props, *props);
        // `LzmaEnc_SetProps` checks every setting before it takes any, so a
        // refusal has changed nothing in the coder either.
        if let Err(err) = self.sync_coder() {
            self.props = old;
            return Err(err);
        }
        Ok(())
    }

    /// The single LZMA2 property byte, as the `.xz` filter and the 7z coder
    /// carry it.
    ///
    /// C: `Lzma2Enc_WriteProperties`.
    #[must_use]
    pub fn properties(&self) -> u8 {
        let dict_size = self.dict_size();
        let mut i = 0u32;
        while i < 40 {
            if dict_size <= dic_size_from_prop(i) {
                break;
            }
            i += 1;
        }
        i as u8
    }

    /// The dictionary size the property byte rounds up to, with the block
    /// size's effect on it applied.
    #[must_use]
    pub fn dict_size(&self) -> u32 {
        self.effective_props().normalized().dict_size
    }

    /// C: `Lzma2Enc_SetDataSize`.
    pub fn set_data_size(&mut self, expected: u64) {
        self.expected_data_size = expected;
    }

    /// Promises that each stream given to [`Lzma2Encoder::encode`],
    /// [`Lzma2Encoder::encode_send`] or [`Lzma2Encoder::encode_mt`] supplies
    /// at most `limit` bytes, until another limit is set; `u64::MAX`, the
    /// default, makes no promise.
    ///
    /// The window is then no longer than such a stream needs, as
    /// [`Lzma2Encoder::encode_slice`] sizes it to its slice, and the output is
    /// unchanged byte for byte. Unlike [`Lzma2Encoder::set_data_size`], which
    /// is a hint that sizes the hash table and so changes the output, this
    /// changes no byte; a stream that supplies more than the limit fails, as
    /// one whose read fails does, rather than being read past it.
    ///
    /// C: none. The C sizes the window from the dictionary whatever the
    /// input.
    pub fn set_data_limit(&mut self, limit: u64) {
        self.data_limit = limit;
    }

    /// How much input one block may cover.
    ///
    /// C: `props.blockSize`. [`BLOCK_SIZE_SOLID`] is the default and is one
    /// block for the whole input; [`BLOCK_SIZE_AUTO`] is [`auto_block_size`]
    /// of the dictionary.
    pub fn set_block_size(&mut self, block_size: u64) {
        self.block_size = block_size;
    }

    /// The block size in force, with the sentinels resolved.
    ///
    /// C: `p->blockSize` after `Lzma2EncProps_Normalize`.
    #[must_use]
    pub fn block_size(&self) -> u64 {
        match self.block_size {
            BLOCK_SIZE_AUTO => {
                // C: `t2 <= 1`, the block threads the split above arrives at,
                // which for a caller who gave only a total is not a number
                // they set.
                if self.split_threads().1 <= 1 {
                    // C: "if there is no block multi-threading, we use SOLID
                    // block".
                    BLOCK_SIZE_SOLID
                } else {
                    auto_block_size(self.dict_size())
                }
            }
            other => other,
        }
    }

    /// How many threads may compress blocks at once.
    ///
    /// C: `props.numBlockThreads_Max`. One is the default and is the
    /// single-threaded path, byte for byte as before block threads existed.
    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads.clamp(1, THREADS_LIMIT);
        self.named_threads = self.threads;
    }

    /// The total thread budget, block threads times match-finder threads.
    ///
    /// C: `props.numTotalThreads`. With this set and
    /// [`Lzma2Encoder::set_threads`] left alone, `Lzma2EncProps_Normalize`
    /// divides the budget: `numBlockThreads_Max = numTotalThreads /
    /// numThreads`. Setting it to zero goes back to "derive it from the block
    /// thread count", the one [`Lzma2Encoder::set_threads`] was last given.
    ///
    /// The divisor is the match finder's thread count: the one
    /// [`LzmaEncProps::with_num_threads`] named, or, where none was named, two
    /// for a binary-tree finder outside fast mode and one for a hash chain or
    /// for fast mode, whose finder cannot take a thread of its own. A total of
    /// `N` is therefore `N / 2` block coders with threaded finders in the
    /// first case and `N` block coders in the second. Blocks are only coded in
    /// parallel when a block size is set ([`Lzma2Encoder::set_block_size`]);
    /// under the default, one solid block, the total buys the threaded finder
    /// and nothing more.
    ///
    /// The total is not a count of operating-system threads. The C counts a
    /// threaded finder as two, and it runs on three - the coder, the hash
    /// thread and the tree thread - so a total of `N` over a binary tree
    /// starts about `1.5 N` threads.
    pub fn set_total_threads(&mut self, threads: usize) {
        self.total_threads = threads;
        self.threads = if threads != 0 { 0 } else { self.named_threads };
    }

    /// A ceiling on the memory the block threads may take together.
    ///
    /// C: the reduction 7-Zip applies for `mt` when `memUsage` is set — the
    /// thread count comes down until the estimate fits, and never below one.
    pub fn set_mem_limit(&mut self, bytes: u64) {
        self.mem_limit = bytes;
    }

    /// What one block thread is estimated to need, in bytes.
    ///
    /// The estimate is this port's own allocation arithmetic — the match
    /// finder's window and reference tables, the encoder's literal probability
    /// arrays, and the block's output buffer — not a formula taken from
    /// 7-Zip's C++.
    ///
    /// It follows what a block thread allocates. A block coder reads its
    /// block in place, so with the threaded or inline match finder only a
    /// window retained from an earlier streamed input is counted, alongside
    /// its tables and hand-off buffers. The single-threaded finder always
    /// reads through a window, which is counted. The figure is the
    /// one for [`Lzma2Encoder::encode_mt`], whose block threads each hold a
    /// copy of the block they read from the stream;
    /// [`Lzma2Encoder::encode_slice`] hands them the caller's slice instead,
    /// and is reduced against this figure less that copy.
    #[must_use]
    pub fn mem_usage_per_thread(&mut self) -> u64 {
        self.block_thread_mem(BlockInput::Copied)
    }

    /// [`Lzma2Encoder::mem_usage_per_thread`] for
    /// [`Lzma2Encoder::encode_at`], whose block threads hold no copy of their
    /// block, only the match finder's window on it.
    #[cfg(feature = "std")]
    #[must_use]
    pub fn mem_usage_per_thread_at(&mut self) -> u64 {
        self.block_thread_mem(BlockInput::At)
    }

    /// What one block thread is estimated to need when its blocks come from
    /// `input`: `MtCoder` makes a copy of each for a stream, and none for a
    /// slice or a positional source.
    fn block_thread_mem(&mut self, input: BlockInput) -> u64 {
        let block = match self.block_size() {
            BLOCK_SIZE_SOLID => u64::from(self.dict_size()),
            other => other,
        };
        self.block_mem(input, block)
    }

    /// Whether a thread whose whole stream is one block of `len` bytes is
    /// estimated to need less memory reading the block by position than
    /// holding a copy of it: the finder's window and hand-off buffers against
    /// the copy. The xz writer, whose blocks are such streams, decides with
    /// it.
    #[cfg(all(feature = "std", feature = "xz"))]
    pub(crate) fn solid_at_is_smaller(&mut self, len: u64) -> bool {
        self.block_mem(BlockInput::At, len) < self.block_mem(BlockInput::Copied, len)
    }

    /// [`Self::block_thread_mem`] for a block of `block` bytes.
    fn block_mem(&mut self, input: BlockInput, block: u64) -> u64 {
        // C: `destBlockSize` in `Lzma2Enc_Encode2`, plus the block's own copy
        // of the input that `MtCoder` holds when it reads a stream.
        let copy = if input == BlockInput::Copied {
            usize::try_from(block)
                .ok()
                .and_then(|len| super::lz_find::MatchWindow::padded_len(len).ok())
                .map_or(u64::MAX, |len| len as u64)
        } else {
            0
        };
        // C: `Lzma2Enc_Encode2` refuses a `destBlockSize` that wraps; as a
        // figure of memory it is all there is.
        let bufs = block
            .checked_add((block >> 10) + 16)
            .map_or(u64::MAX, |dest| dest.saturating_add(copy));
        let _ = self.sync_coder();
        // A block coder prepares with `mem_prepare_direct`, which only the
        // threaded and inline finders (and so only `std`) take up.
        // One that reads by position goes through the window, and is counted
        // with the one it would have for a block of any length.
        #[cfg(feature = "std")]
        let direct = input != BlockInput::At;
        #[cfg(not(feature = "std"))]
        let direct = false;
        self.coder.enc.mem_usage_for(direct).saturating_add(bufs)
    }

    /// The thread count after the memory limit and the number of blocks have
    /// been applied, for [`Lzma2Encoder::encode_mt`];
    /// [`Lzma2Encoder::encode_slice`] can fit one block's input copy more
    /// per thread under the same limit.
    ///
    /// C: `numBlockThreads_Reduced`.
    #[must_use]
    pub fn threads_reduced(&mut self) -> usize {
        self.threads_reduced_for(BlockInput::Copied)
    }

    /// [`Lzma2Encoder::threads_reduced`] against
    /// [`Self::block_thread_mem`]`(input)`.
    fn threads_reduced_for(&mut self, input: BlockInput) -> usize {
        if self.block_size() == BLOCK_SIZE_SOLID {
            // C: a solid block is one block, so it is one thread.
            return 1;
        }
        #[cfg(feature = "std")]
        if !crate::mt::can_start_threads() {
            return 1;
        }
        let mut t = self.split_threads().1;
        if self.mem_limit != u64::MAX {
            let per = self.block_thread_mem(input).max(1);
            let fits = usize::try_from(self.mem_limit / per).unwrap_or(usize::MAX);
            t = t.min(fits.max(1));
        }
        // C: "if (numBlocks < t2) t2r = numBlocks", once the data size is
        // known.
        if self.expected_data_size != u64::MAX {
            let num_blocks = self.expected_data_size.div_ceil(self.block_size()).max(1);
            if num_blocks < t as u64 {
                t = num_blocks as usize;
            }
        }
        t.max(1)
    }

    /// Encode `input` into `out` as one LZMA2 stream.
    ///
    /// C: `Lzma2Enc_Encode2`'s `outStream` path, which is single-threaded
    /// whatever [`Lzma2Encoder::set_threads`] says: the C's `MtCoder` path
    /// takes its input as memory. [`Lzma2Encoder::encode_slice`] is the one
    /// that threads. The match finder runs on this thread too, whatever
    /// [`LzmaEncProps::with_num_threads`] says, because a stream that is not
    /// `Send` cannot be given to its threads; [`Lzma2Encoder::encode_send`]
    /// is the one that starts them.
    ///
    /// # Errors
    ///
    /// Whatever the streams return, or [`Error::Alloc`].
    pub fn encode(
        &mut self,
        input: &mut dyn SeqInStream,
        out: &mut dyn SeqOutStream,
    ) -> Result<(), Error> {
        self.sync_coder()?;
        let block_size = self.block_size();
        let data_limit = self.data_limit;
        let mut capped = CappedInStream::new(input, data_limit);
        // A stream that is not `Send` cannot be given to the threaded
        // finder's threads, so this stream is coded with the finder one
        // thread drives; see `LzmaEnc::finder_threads`.
        self.coder.enc.finder_threads = false;
        let res = self.coder.encode_mt1_stream(
            &mut capped as &mut dyn SeqInStream,
            out,
            block_size,
            self.expected_data_size,
            data_limit,
            true,
        );
        self.coder.enc.finder_threads = true;
        res
    }

    /// [`Lzma2Encoder::encode`] for an input that can be handed to the
    /// threaded match finder.
    ///
    /// Same bytes, same C: the only difference is that `Send` lets
    /// `LzmaEncProps::with_num_threads(2)` actually start the finder's
    /// threads.
    ///
    /// # Errors
    ///
    /// As [`Lzma2Encoder::encode`].
    pub fn encode_send(
        &mut self,
        input: &mut (dyn SeqInStream + Send),
        out: &mut dyn SeqOutStream,
    ) -> Result<(), Error> {
        let data_limit = self.data_limit;
        let mut capped = CappedInStream::new(input, data_limit);
        self.encode_send_limited(&mut capped, out, data_limit)
    }

    /// [`Lzma2Encoder::encode_send`] for an input known to supply at most
    /// `data_limit` bytes. The bytes are the same; the window is no longer
    /// than that input needs.
    fn encode_send_limited(
        &mut self,
        input: &mut (dyn SeqInStream + Send),
        out: &mut dyn SeqOutStream,
        data_limit: u64,
    ) -> Result<(), Error> {
        self.sync_coder()?;
        let block_size = self.block_size();
        self.coder.encode_mt1_stream(
            input,
            out,
            block_size,
            self.expected_data_size,
            data_limit,
            true,
        )
    }

    /// Encode a slice into one LZMA2 stream.
    ///
    /// C: `Lzma2Enc_Encode2` with `inData`, which is where the `MtCoder` path
    /// lives. With more than one thread and a block size other than
    /// [`BLOCK_SIZE_SOLID`] the blocks are compressed in parallel; the bytes
    /// are the same either way.
    ///
    /// # Errors
    ///
    /// Whatever the output stream returns, or [`Error::Alloc`].
    /// The sink must be [`Send`] because with more than one thread the worker
    /// that finished a block is the one that writes it, in order. C: the same
    /// `ISeqOutStream` is reached from `Lzma2Enc_MtCallback_Write` on whichever
    /// thread holds the write turn. Each block reaches the sink whole,
    /// through [`SeqOutStream::write_vec`], which a sink may override to keep
    /// the block's buffer instead of copying it.
    ///
    /// The encoder keeps each block thread's coder, with its window and
    /// tables, for the next block and the next stream; dropping the encoder
    /// is what releases them.
    pub fn encode_slice(
        &mut self,
        src: &[u8],
        out: &mut (dyn SeqOutStream + Send),
    ) -> Result<(), Error> {
        self.sync_coder()?;
        #[cfg(feature = "std")]
        {
            let threads = self.threads_reduced_for(BlockInput::Slice);
            if threads > 1 {
                return self.encode_slice_mt(src, out, threads);
            }
        }
        let mut input = SliceStream::new(src);
        self.encode_send_limited(&mut input, out, src.len() as u64)
    }

    /// Encode a slice into a fresh `Vec`.
    ///
    /// # Errors
    ///
    /// [`Error::Alloc`] if the output could not be grown.
    pub fn encode_to_vec(&mut self, src: &[u8]) -> Result<Vec<u8>, Error> {
        self.set_data_size(src.len() as u64);
        #[cfg(feature = "std")]
        {
            self.sync_coder()?;
            let threads = self.threads_reduced_for(BlockInput::Slice);
            if threads > 1 {
                return self.encode_slice_mt_to_vec(src, threads);
            }
            if self.block_size() == BLOCK_SIZE_SOLID {
                return self.encode_solid_to_vec(src);
            }
        }
        let mut out = Vec::new();
        self.encode_slice(src, &mut out)?;
        Ok(out)
    }

    /// C: `Lzma2Enc_EncodeMt1` with memory input and a bounded destination.
    #[cfg(feature = "std")]
    fn encode_solid_to_vec(&mut self, src: &[u8]) -> Result<Vec<u8>, Error> {
        // `encode_to_vec` synced the coder already.
        let (mut storage, written) = self.encode_solid_synced(src, Vec::new())?;
        storage.truncate(written);
        Ok(shrink_result(storage))
    }

    /// C: XzEnc_MtCallback_Code retains its fixed-size destination between
    /// blocks. Keep its initialized storage separately from the packed size;
    /// shrinking each result would discard that reusable destination.
    #[cfg(feature = "std")]
    pub(crate) fn encode_solid_reusing(
        &mut self,
        src: &[u8],
        storage: Vec<u8>,
    ) -> Result<(Vec<u8>, usize), Error> {
        self.sync_coder()?;
        self.encode_solid_synced(src, storage)
    }

    /// As [`Lzma2Encoder::encode_solid_reusing`], reading the block by
    /// position through the finder's window. The bytes are the same.
    #[cfg(all(feature = "std", feature = "xz"))]
    pub(crate) fn encode_solid_at(
        &mut self,
        src: &mut AtStream<'_>,
        storage: Vec<u8>,
    ) -> Result<(Vec<u8>, usize), Error> {
        self.sync_coder()?;
        self.encode_solid_with(SolidInput::At(src), storage)
    }

    /// [`Lzma2Encoder::encode_solid_reusing`] once `sync_coder` has run.
    #[cfg(feature = "std")]
    fn encode_solid_synced(
        &mut self,
        src: &[u8],
        storage: Vec<u8>,
    ) -> Result<(Vec<u8>, usize), Error> {
        self.encode_solid_with(SolidInput::Slice(src), storage)
    }

    #[cfg(feature = "std")]
    fn encode_solid_with(
        &mut self,
        src: SolidInput<'_, '_>,
        mut storage: Vec<u8>,
    ) -> Result<(Vec<u8>, usize), Error> {
        let capacity = src
            .len()
            .and_then(|len| len.checked_add(len >> 10))
            .and_then(|size| size.checked_add(16));
        if capacity.is_none_or(|size| storage.len() < size) {
            let replacement = capacity.and_then(|size| super::lz_find::zeroed_vec::<u8>(size).ok());
            let Some(replacement) = replacement else {
                // Preserve the public memory API's highly compressible-input
                // fallback when a worst-case contiguous reservation fails.
                let mut out = Vec::new();
                src.encode(&mut self.coder, &mut out)?;
                let written = out.len();
                return Ok((out, written));
            };
            storage = replacement;
        }
        let mut out = MemoryOutput {
            data: &mut storage,
            written: 0,
        };
        src.encode(&mut self.coder, &mut out)?;
        let written = out.written;
        Ok((storage, written))
    }

    /// C: `Lzma2Enc_MtCallback_Code`'s bounded memory destinations, laid out
    /// in one allocation so `Lzma2Enc_MtCallback_Write` can compact in place.
    #[cfg(feature = "std")]
    fn encode_slice_mt_to_vec(&mut self, src: &[u8], threads: usize) -> Result<Vec<u8>, Error> {
        let block_size = usize::try_from(self.block_size()).map_err(|_| Error::Param)?;
        let blocks = src.len().div_ceil(block_size).max(1);
        let stride = block_size.checked_add((block_size >> 10) + 16);
        let capacity = stride.and_then(|stride| {
            let last = src.len() - blocks.saturating_sub(1) * block_size;
            let tail = last.checked_add((last >> 10) + 16)?;
            blocks
                .saturating_sub(1)
                .checked_mul(stride)?
                .checked_add(tail)
        });
        let Some((stride, mut storage)) = stride.zip(capacity).and_then(|(stride, capacity)| {
            super::lz_find::zeroed_vec::<u8>(capacity)
                .ok()
                .map(|storage| (stride, storage))
        }) else {
            // A worst-case contiguous reservation may not fit the address
            // space even when the actual compressed output would fit.
            let mut out = VecOutput(Vec::new());
            self.encode_slice_mt(src, &mut out, threads)?;
            return Ok(out.0);
        };
        // The existing zeroed allocator leaves untouched gaps nonresident
        // when the allocator supplies fresh pages, including compressible input.
        let mut sizes = Vec::new();
        sizes.try_reserve_exact(blocks).map_err(|_| Error::Alloc)?;
        {
            let mut regions = Vec::new();
            regions
                .try_reserve_exact(blocks)
                .map_err(|_| Error::Alloc)?;
            for data in storage.chunks_mut(stride) {
                regions.push(Mutex::new(MemoryOutput { data, written: 0 }));
            }
            let expected_data_size = self.expected_data_size;
            let mut unused = Vec::new();
            let coders = self.mt_callback(&mut unused, threads)?;
            let callback = MemoryMtCallback {
                coders: &coders,
                regions,
                input_start: src.as_ptr().addr(),
                block_size,
            };
            MtCoder {
                block_size,
                num_threads_max: threads,
                expected_data_size,
                input: MtInput::Data(src),
                callback: &callback,
            }
            .code()?;
            for region in &callback.regions {
                sizes.push(region.lock().unwrap_or_else(|e| e.into_inner()).written);
            }
        }
        let mut written = 0;
        for (index, size) in sizes.into_iter().enumerate() {
            let start = index * stride;
            storage.copy_within(start..start + size, written);
            written += size;
        }
        storage.truncate(written);
        // Release the trailing block regions as well as their reservation.
        Ok(shrink_result(storage))
    }

    /// Encode a stream with block threads.
    ///
    /// C: `Lzma2Enc_Encode2`'s `inStream` argument reaching `MtCoder`, which
    /// reads one block at a time on whichever thread holds the read token.
    ///
    /// Unlike [`Lzma2Encoder::encode_slice`], this does not in general produce
    /// what [`Lzma2Encoder::encode`] produces for the same input: a block read
    /// from a stream is encoded knowing its own length, whereas the
    /// single-threaded loop tells the encoder the block size until the stream
    /// runs out, and the expected data size changes how the match finder's
    /// hash table is sized. Give [`Lzma2Encoder::set_data_size`] the real
    /// length and the two agree. Either way the output is deterministic for a
    /// given `(props, block size, data size)` and does not depend on the
    /// thread count.
    ///
    /// # Errors
    ///
    /// Whatever the streams return, or [`Error::Alloc`].
    #[cfg(feature = "std")]
    pub fn encode_mt(
        &mut self,
        input: &mut (dyn SeqInStream + Send),
        out: &mut (dyn SeqOutStream + Send),
    ) -> Result<(), Error> {
        self.sync_coder()?;
        let threads = self.threads_reduced();
        if threads <= 1 {
            return self.encode_send(input, out);
        }
        let mut capped = CappedInStream::new(input, self.data_limit);
        self.run_mt(MtInput::Stream(Mutex::new(&mut capped)), out, threads)
    }

    /// Encode the `len` bytes at `offset` in `source` into one LZMA2 stream.
    ///
    /// The bytes are those [`Lzma2Encoder::encode_to_vec`] gives for the same
    /// input, whatever the thread count; [`Lzma2Encoder::set_data_size`] and
    /// [`Lzma2Encoder::set_data_limit`] are not needed and are ignored. Blocks
    /// are compressed in parallel as [`Lzma2Encoder::encode_slice`] compresses
    /// them and reach `out` in order.
    ///
    /// What differs from [`Lzma2Encoder::encode_mt`] is what a thread holds. A
    /// stream can only be read in order, so there each thread first reads its
    /// whole block into a buffer. Here it reads its block while compressing
    /// it, through the match finder's window, whose length follows the
    /// dictionary and not the block;
    /// [`Lzma2Encoder::mem_usage_per_thread_at`] is the estimate, and the one
    /// [`Lzma2Encoder::set_mem_limit`] is held against. A caller whose input
    /// is already in memory as one slice should give
    /// [`Lzma2Encoder::encode_slice`] that instead.
    ///
    /// `source` is read from several threads at once. Each byte of the range
    /// is read once, and the bytes of one block in order, so a source may
    /// account for what it hands out.
    ///
    /// # Errors
    ///
    /// [`Error::Param`] if `offset + len` overflows, [`Error::Truncated`] if
    /// the source ends inside the range, [`Error::Read`] if it fails, with its
    /// own error left for [`Lzma2Encoder::take_read_error`], whatever the
    /// output stream returns, or [`Error::Alloc`].
    #[cfg(feature = "std")]
    pub fn encode_at<S: crate::mt::ReadAt + Sync + ?Sized>(
        &mut self,
        source: &S,
        offset: u64,
        len: u64,
        out: &mut (dyn SeqOutStream + Send),
    ) -> Result<(), Error> {
        self.read_err.0 = None;
        if offset.checked_add(len).is_none() {
            return Err(Error::Param);
        }
        self.sync_coder()?;
        let source = ByRef(source);
        let from = AtInput::new(&source, offset, len);
        // The length is known, so every thread count announces it.
        let announced = core::mem::replace(&mut self.expected_data_size, len);
        let res = self.encode_range(&from, out);
        self.expected_data_size = announced;
        match (res, from.into_stop()) {
            (Err(Error::Read), Some((err, source))) => {
                self.read_err.0 = source;
                Err(err)
            }
            (res, _) => res,
        }
    }

    /// [`Lzma2Encoder::encode_at`] once the coder and the data size are set.
    #[cfg(feature = "std")]
    fn encode_range(
        &mut self,
        from: &AtInput<'_>,
        out: &mut (dyn SeqOutStream + Send),
    ) -> Result<(), Error> {
        let threads = self.threads_reduced_for(BlockInput::At);
        if threads > 1 {
            return self.run_mt(MtInput::At(from), out, threads);
        }
        self.encode_send_limited(&mut from.block(0, from.len), out, from.len)
    }

    /// The source's own error behind the [`Error::Read`] that
    /// [`Lzma2Encoder::encode_at`] last failed with, once; `None` after any
    /// other result, or when it has been taken.
    #[cfg(feature = "std")]
    pub fn take_read_error(&mut self) -> Option<std::io::Error> {
        self.read_err.0.take()
    }

    /// C: the `p->props.numBlockThreads_Reduced > 1` arm of
    /// `Lzma2Enc_Encode2`.
    #[cfg(feature = "std")]
    fn encode_slice_mt(
        &mut self,
        src: &[u8],
        out: &mut (dyn SeqOutStream + Send),
        threads: usize,
    ) -> Result<(), Error> {
        self.run_mt(MtInput::Data(src), out, threads)
    }

    /// The body both threaded entry points share: line up the per-thread
    /// coders and the per-block output buffers, then hand them to `MtCoder`.
    #[cfg(feature = "std")]
    fn run_mt(
        &mut self,
        input: MtInput<'_>,
        out: &mut (dyn SeqOutStream + Send),
        threads: usize,
    ) -> Result<(), Error> {
        let block_size = usize::try_from(self.block_size()).map_err(|_| Error::Param)?;
        let expected_data_size = self.expected_data_size;
        let cb = self.mt_callback(out, threads)?;
        MtCoder {
            block_size,
            num_threads_max: threads,
            expected_data_size,
            input,
            callback: &cb,
        }
        .code()
    }

    /// What `MtCoder` drives for one stream on `threads` block threads.
    #[cfg(feature = "std")]
    fn mt_callback<'o>(
        &'o mut self,
        out: &'o mut (dyn SeqOutStream + Send),
        threads: usize,
    ) -> Result<Lzma2MtCallback<'o>, Error> {
        let props = self.coder_props;

        // C: `me->coders[i]`, one per block thread. `Lzma2Enc_EncodeMt1`
        // creates a coder's `CLzmaEnc` the first time that coder is given a
        // block, and so does this: a slot is empty until then. The ones an
        // earlier stream built are given this stream's settings, as
        // `Lzma2EncInt_InitStream` gives them.
        if self.block_coder_props != props {
            for slot in &mut self.block_coders {
                if let Some(coder) = slot.get_mut().unwrap_or_else(|e| e.into_inner()) {
                    coder.set_props(&props)?;
                    self.block_coders_reconfigured = true;
                }
            }
            self.block_coder_props = props;
        }
        // Under a memory limit, what the coders hold has to be what the limit
        // paid for: `threads` coders of these settings. The coders of threads
        // this stream does not run are released, and so is every coder that
        // was given other settings, which may hold the window and tables of
        // larger ones; their threads build them again.
        if self.mem_limit != u64::MAX {
            self.block_coders.truncate(threads.saturating_sub(1));
            if self.block_coders_reconfigured {
                for slot in &mut self.block_coders {
                    *slot.get_mut().unwrap_or_else(|e| e.into_inner()) = None;
                }
                self.block_coders_reconfigured = false;
            }
        }
        let more = threads
            .saturating_sub(1)
            .saturating_sub(self.block_coders.len());
        self.block_coders
            .try_reserve_exact(more)
            .map_err(|_| Error::Alloc)?;
        for _ in 0..more {
            self.block_coders.push(Mutex::new(None));
        }

        // C: `me->outBufs[i]`, one per block in flight, passed to `MtCoder`
        // by index. They are behind mutexes here, and each is given its
        // length by the block thread that first writes into it.
        let mut out_bufs = Vec::new();
        out_bufs
            .try_reserve_exact(BLOCKS_MAX)
            .map_err(|_| Error::Alloc)?;
        for _ in 0..BLOCKS_MAX {
            out_bufs.push(Mutex::new(BlockOutput::default()));
        }

        let direct_ordered = out.supports_streamed_blocks() && {
            #[cfg(feature = "kernel-ab")]
            {
                std::env::var_os("LZMA_TURBO_ORDERED_DIRECT").is_some_and(|v| v == "1")
            }
            #[cfg(not(feature = "kernel-ab"))]
            {
                cfg!(all(target_arch = "aarch64", target_os = "macos"))
            }
        };
        #[allow(unused_mut)]
        let mut output_retention = OutputRetention::new(threads);
        #[cfg(all(target_os = "macos", not(miri)))]
        {
            output_retention.mapped_output = direct_ordered;
        }
        Ok(Lzma2MtCallback {
            first: Mutex::new(&mut self.coder),
            rest: &self.block_coders,
            props,
            out_bufs,
            output_retention,
            direct_ordered,
            out: Mutex::new(out),
        })
    }
}

/// The owned output of `encode_to_vec`. C: the memory-output destination of
/// `Lzma2Enc_MtCallback_Write`. Rust can keep the first block's allocation
/// instead of copying it into a second allocation while retaining both.
#[cfg(feature = "std")]
struct VecOutput(Vec<u8>);

#[cfg(feature = "std")]
impl SeqOutStream for VecOutput {
    fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        self.0.write(data)
    }

    fn write_vec(&mut self, data: &mut Vec<u8>) -> Result<(), Error> {
        if self.0.is_empty() {
            core::mem::swap(&mut self.0, data);
        } else {
            self.0.write(data)?;
            data.clear();
        }
        Ok(())
    }

    fn write_buffer(&mut self, data: &mut Vec<u8>, written: usize) -> Result<(), Error> {
        if written > data.len() {
            return Err(Error::Param);
        }
        if self.0.is_empty() {
            core::mem::swap(&mut self.0, data);
            self.0.truncate(written);
            Ok(())
        } else {
            self.0.write(&data[..written])
        }
    }
}

/// C: the bounded `outBuf` destination of `Lzma2Enc_EncodeMt1`.
#[cfg(feature = "std")]
struct MemoryOutput<'a> {
    data: &'a mut [u8],
    written: usize,
}

#[cfg(feature = "std")]
impl SeqOutStream for MemoryOutput<'_> {
    fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        let end = self.written.checked_add(data.len()).ok_or(Error::Write)?;
        let dest = self.data.get_mut(self.written..end).ok_or(Error::Write)?;
        dest.copy_from_slice(data);
        self.written = end;
        Ok(())
    }
}

/// Where `Lzma2Enc_EncodeMt1` puts one block: the C's `outBuf` (a
/// [`MemoryOutput`], chunks coded in place) or its `outStream` (staged in the
/// coder's chunk buffer, then written).
#[cfg(feature = "std")]
trait Mt1Output {
    /// C: the `Lzma2EncInt_EncodeSubblock` loop over one block.
    fn subblocks(
        coder: &mut Lzma2EncInt,
        input: &mut dyn SeqInStream,
        out: &mut Self,
    ) -> Result<(), Error>;
    /// The stream's end marker.
    fn write_eof(&mut self) -> Result<(), Error>;
}

#[cfg(feature = "std")]
impl Mt1Output for MemoryOutput<'_> {
    fn subblocks(
        coder: &mut Lzma2EncInt,
        input: &mut dyn SeqInStream,
        out: &mut Self,
    ) -> Result<(), Error> {
        coder.subblock_loop_into(input, out)
    }

    fn write_eof(&mut self) -> Result<(), Error> {
        self.write(&[CONTROL_EOF])
    }
}

macro_rules! stream_mt1_output {
    ($($t:ty),*) => {$(
        #[cfg(feature = "std")]
        impl Mt1Output for $t {
            fn subblocks(
                coder: &mut Lzma2EncInt,
                input: &mut dyn SeqInStream,
                out: &mut Self,
            ) -> Result<(), Error> {
                coder.subblock_loop(input, out)
            }

            fn write_eof(&mut self) -> Result<(), Error> {
                self.write(&[CONTROL_EOF])
            }
        }
    )*};
}
stream_mt1_output!(dyn SeqOutStream + '_, dyn SeqOutStream + Send + '_, Vec<u8>);

/// C: `Lzma2Enc_MtCallback_Code`, with disjoint destinations in the owned
/// result. `Write` has no copy to do; the caller compacts after workers join.
#[cfg(feature = "std")]
struct MemoryMtCallback<'a, 'o> {
    coders: &'a Lzma2MtCallback<'o>,
    regions: Vec<Mutex<MemoryOutput<'a>>>,
    input_start: usize,
    block_size: usize,
}

#[cfg(feature = "std")]
impl MtCoderCallback for MemoryMtCallback<'_, '_> {
    fn code(&self, coder_index: usize, _: usize, src: &[u8], finished: bool) -> Result<(), Error> {
        let offset = src
            .as_ptr()
            .addr()
            .checked_sub(self.input_start)
            .ok_or(Error::InternalFailure)?;
        if !offset.is_multiple_of(self.block_size) {
            return Err(Error::InternalFailure);
        }
        let region = self
            .regions
            .get(offset / self.block_size)
            .ok_or(Error::InternalFailure)?;
        let mut dest = region.lock().unwrap_or_else(|e| e.into_inner());
        self.coders.with_coder(coder_index, |coder| {
            coder.encode_mt1_mem(src, &mut *dest, finished)
        })
    }

    fn write(&self, _: usize) -> Result<(), Error> {
        Ok(())
    }
}

/// C: one `outBuf` and its `packSize`. The initialized allocation is kept
/// independently of its output length, including across synchronous delivery.
#[cfg(feature = "std")]
#[derive(Default)]
struct BlockOutput {
    data: Vec<u8>,
    written: usize,
    #[cfg(all(target_os = "macos", not(miri)))]
    mapped: Option<super::mapped_output::MappedOutput>,
}

/// Keep ordinary coder buffer reuse, but not a completed backlog's high-water
/// allocation count. Unlike the SDK's permanent per-slot outBuf, a delivered
/// surplus can be released without restricting blocks in flight or writers.
#[cfg(feature = "std")]
struct OutputRetention {
    allocated: AtomicUsize,
    coders: usize,
    #[cfg(all(target_os = "macos", not(miri)))]
    mapped_output: bool,
}

#[cfg(feature = "std")]
impl OutputRetention {
    fn new(coders: usize) -> Self {
        Self {
            allocated: AtomicUsize::new(0),
            coders,
            #[cfg(all(target_os = "macos", not(miri)))]
            mapped_output: false,
        }
    }
}

#[cfg(feature = "std")]
impl BlockOutput {
    fn encode(
        &mut self,
        input_len: usize,
        retention: &OutputRetention,
        code: impl FnOnce(&mut MemoryOutput<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // C: `destBlockSize`; enough for every stored-chunk header and EOF.
        // calloc-backed initialization avoids faulting the unused tail.
        let room = input_len
            .checked_add((input_len >> 10) + 16)
            .ok_or(Error::Alloc)?;
        #[cfg(all(target_os = "macos", not(miri)))]
        if retention.mapped_output
            && self.data.capacity() == 0
            && (room > DARWIN_MEDIUM_MAX || self.mapped.is_some())
        {
            if self.mapped.as_ref().is_none_or(|data| data.len() < room) {
                let replacement = super::mapped_output::MappedOutput::new(room)?;
                if self.mapped.is_none() {
                    retention.allocated.fetch_add(1, Ordering::Relaxed);
                }
                self.mapped = Some(replacement);
            }
            let mut out = MemoryOutput {
                data: self.mapped.as_mut().unwrap().bytes_mut(),
                written: 0,
            };
            let result = code(&mut out);
            self.written = out.written;
            return result;
        }
        if self.data.len() < room {
            let was_empty = self.data.capacity() == 0;
            self.data = super::lz_find::zeroed_vec(room)?;
            if was_empty {
                retention.allocated.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut out = MemoryOutput {
            data: &mut self.data,
            written: 0,
        };
        let result = code(&mut out);
        self.written = out.written;
        result
    }

    fn write(
        &mut self,
        retention: &OutputRetention,
        out: &mut (dyn SeqOutStream + Send),
    ) -> Result<(), Error> {
        #[cfg(all(target_os = "macos", not(miri)))]
        if let Some(mapped) = self.mapped.as_ref() {
            // Only opted-in byte sinks select mapped storage. Existing Vec
            // ownership overrides continue through write_buffer below.
            // Bounded writes also keep a copying bridge from staging another
            // whole block while this mapping is still live.
            let result = mapped.bytes()[..self.written]
                .chunks(CHUNK_SIZE_COMPRESSED_MAX)
                .try_for_each(|chunk| out.write(chunk));
            if retention.allocated.load(Ordering::Relaxed) > retention.coders {
                self.mapped = None;
                retention.allocated.fetch_sub(1, Ordering::Relaxed);
            }
            self.written = 0;
            return result;
        }
        let had_allocation = self.data.capacity() != 0;
        let result = out.write_buffer(&mut self.data, self.written);
        if had_allocation && self.data.capacity() == 0 {
            // An ownership-taking sink already released this slot's storage.
            retention.allocated.fetch_sub(1, Ordering::Relaxed);
        } else if !had_allocation && self.data.capacity() != 0 {
            retention.allocated.fetch_add(1, Ordering::Relaxed);
        }
        // C: Lzma2Enc_MtCallback_Code reuses each outBuf until stream end.
        // Preserve that lifetime for small Darwin allocations: freeing and
        // calloc-ing them again retains dirty cached mappings and touches
        // unused output tails. Large surplus blocks still need reclamation.
        if self.data.capacity() != 0
            && retention.allocated.load(Ordering::Relaxed) > retention.coders
            && !(cfg!(target_os = "macos") && self.data.capacity() <= DARWIN_MEDIUM_MAX)
        {
            // MtCoder serializes ordered delivery; this slot is exclusively
            // held until Write returns. Other slots may still encode or wait
            // for order and are never reclaimed here. The relaxed count is a
            // reuse policy, not an admission or memory-safety bound.
            release_large(core::mem::take(&mut self.data));
            retention.allocated.fetch_sub(1, Ordering::Relaxed);
        }
        self.written = 0;
        result
    }
}

/// C: `Lzma2Enc_MtCallback_Code` and `Lzma2Enc_MtCallback_Write`.
#[cfg(feature = "std")]
struct Lzma2MtCallback<'o> {
    /// C: `me->coders[0]`.
    first: Mutex<&'o mut Lzma2EncInt>,
    /// C: `me->coders[1..]`; see [`Lzma2Encoder::block_coders`].
    rest: &'o [Mutex<Option<Lzma2EncInt>>],
    /// What a coder built during this stream is built with.
    props: LzmaEncProps,
    out_bufs: Vec<Mutex<BlockOutput>>,
    output_retention: OutputRetention,
    direct_ordered: bool,
    out: Mutex<&'o mut (dyn SeqOutStream + Send)>,
}

#[cfg(feature = "std")]
impl MtCoderCallback for Lzma2MtCallback<'_> {
    fn direct_output(&self) -> bool {
        self.direct_ordered
    }

    fn code_ordered(
        &self,
        coder_index: usize,
        out_buf_index: usize,
        src: &[u8],
        finished: bool,
    ) -> Result<bool, Error> {
        if !self.direct_ordered {
            return self
                .code(coder_index, out_buf_index, src, finished)
                .map(|()| false);
        }
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        self.with_coder(coder_index, |coder| {
            coder.encode_mt1_mem(src, &mut **out, finished)
        })?;
        Ok(true)
    }

    fn code_owned_ordered(
        &self,
        coder_index: usize,
        out_buf_index: usize,
        src: &mut super::lz_find::MatchWindow,
        finished: bool,
    ) -> Result<bool, Error> {
        if !self.direct_ordered {
            return self
                .code_owned(coder_index, out_buf_index, src, finished)
                .map(|()| false);
        }
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        self.with_coder(coder_index, |coder| {
            coder.encode_mt1_owned(src, &mut **out, finished)
        })?;
        Ok(true)
    }

    /// C: `Lzma2Enc_MtCallback_Code`.
    fn code(
        &self,
        coder_index: usize,
        out_buf_index: usize,
        src: &[u8],
        finished: bool,
    ) -> Result<(), Error> {
        let mut dest = self.out_bufs[out_buf_index]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        dest.encode(src.len(), &self.output_retention, |out| {
            self.with_coder(coder_index, |coder| {
                coder.encode_mt1_mem(src, out, finished)
            })
        })
    }

    fn code_owned(
        &self,
        coder_index: usize,
        out_buf_index: usize,
        src: &mut super::lz_find::MatchWindow,
        finished: bool,
    ) -> Result<(), Error> {
        let mut dest = self.out_bufs[out_buf_index]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        dest.encode(src.len(), &self.output_retention, |out| {
            self.with_coder(coder_index, |coder| {
                coder.encode_mt1_owned(src, out, finished)
            })
        })
    }

    fn code_at(
        &self,
        coder_index: usize,
        out_buf_index: usize,
        src: &mut AtStream<'_>,
        finished: bool,
        ordered: bool,
    ) -> Result<bool, Error> {
        if ordered && self.direct_ordered {
            let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
            self.with_coder(coder_index, |coder| {
                coder.encode_mt1_at(src, &mut **out, finished)
            })?;
            return Ok(true);
        }
        let len = usize::try_from(src.left).map_err(|_| Error::Alloc)?;
        let mut dest = self.out_bufs[out_buf_index]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        dest.encode(len, &self.output_retention, |out| {
            self.with_coder(coder_index, |coder| coder.encode_mt1_at(src, out, finished))
        })?;
        Ok(false)
    }

    /// C: `Lzma2Enc_MtCallback_Write`.
    fn write(&self, out_buf_index: usize) -> Result<(), Error> {
        let mut data = self.out_bufs[out_buf_index]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The whole block, in a buffer nothing else needs until the next
        // block that draws this index: the sink may keep it.
        data.write(
            &self.output_retention,
            &mut **self.out.lock().unwrap_or_else(|e| e.into_inner()),
        )
    }
}

#[cfg(feature = "std")]
impl Lzma2MtCallback<'_> {
    /// C: the lazy coder selection shared by both output forms of
    /// `Lzma2Enc_MtCallback_Code`.
    fn with_coder(
        &self,
        coder_index: usize,
        code: impl FnOnce(&mut Lzma2EncInt) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if coder_index == 0 {
            let mut coder = self.first.lock().unwrap_or_else(|e| e.into_inner());
            return code(&mut coder);
        }
        let mut slot = self.rest[coder_index - 1]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let coder = match &mut *slot {
            Some(coder) => coder,
            // C: `if (!p->enc) p->enc = LzmaEnc_Create(...)`, at the head
            // of `Lzma2Enc_EncodeMt1`.
            None => slot.insert(Lzma2EncInt::new(&self.props)?),
        };
        code(coder)
    }
}

/// Encode `src` as a raw LZMA2 stream, returning it with its property byte.
///
/// # Errors
///
/// [`Error::Param`] if a setting is out of range, [`Error::Alloc`] on
/// allocation failure.
pub fn encode_lzma2(src: &[u8], props: &LzmaEncProps) -> Result<(u8, Vec<u8>), Error> {
    let mut enc = Lzma2Encoder::new(props)?;
    let out = enc.encode_to_vec(src)?;
    Ok((enc.properties(), out))
}

/// Encode `src` as a raw LZMA2 stream with block threads.
///
/// `block_size` is how much input one block may cover ([`BLOCK_SIZE_AUTO`] to
/// take it from the dictionary), `threads` how many blocks may be compressed at
/// once. The bytes do not depend on `threads`.
///
/// # Errors
///
/// As [`encode_lzma2`].
pub fn encode_lzma2_mt(
    src: &[u8],
    props: &LzmaEncProps,
    block_size: u64,
    threads: usize,
) -> Result<(u8, Vec<u8>), Error> {
    let mut enc = Lzma2Encoder::new(props)?;
    enc.set_block_size(block_size);
    enc.set_threads(threads);
    let out = enc.encode_to_vec(src)?;
    Ok((enc.properties(), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The choice the xz writer makes. A binary tree reads a copied block in
    /// place, so a block the window is shorter than is read by position and
    /// any other copied. The hash chains of the low levels have a window
    /// either way, and a copy only adds to it.
    #[cfg(all(feature = "std", feature = "xz"))]
    #[test]
    fn a_block_is_read_by_position_where_that_is_smaller() {
        for (level, dict, finder_threads, short) in [
            (1, 1 << 20, 1, true),
            (3, 4 << 20, 1, true),
            (5, 1 << 16, 1, false),
            (5, 1 << 16, 2, false),
            (6, 8 << 20, 1, false),
            (6, 8 << 20, 2, false),
        ] {
            let props = LzmaEncProps::xz_preset(level, false)
                .unwrap()
                .with_dict_size(dict)
                .with_num_threads(finder_threads);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            let what = format!("level {level} dict {dict} finder threads {finder_threads}");
            let long = (8 * u64::from(dict)).max(6 << 20);
            assert!(enc.solid_at_is_smaller(long), "{what}");
            assert_eq!(enc.solid_at_is_smaller(100_000), short, "{what}");
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn ordered_direct_blocks_match_buffered_across_wraps_and_write_errors() {
        struct Refuse;
        impl SeqOutStream for Refuse {
            fn write(&mut self, _: &[u8]) -> Result<(), Error> {
                Err(Error::Write)
            }
        }
        let source: Vec<u8> = (0..(20 * 32768 + 17))
            .map(|i| ((i * 29) ^ (i >> 7)) as u8)
            .collect();
        for (level, num_threads) in [(1, 1), (1, 2), (5, 1), (5, 2)] {
            let props = LzmaEncProps {
                level,
                dict_size: 1 << 15,
                num_threads,
                ..LzmaEncProps::default()
            };
            let mut expected = None;
            for owned in [false, true] {
                for direct in [false, true] {
                    let mut encoder = Lzma2Encoder::new(&props).unwrap();
                    let mut bytes = Vec::new();
                    {
                        let mut callback = encoder.mt_callback(&mut bytes, 2).unwrap();
                        callback.direct_ordered = direct;
                        let mut input = SliceStream::new(&source);
                        MtCoder {
                            block_size: 32768,
                            num_threads_max: 2,
                            expected_data_size: source.len() as u64,
                            input: if owned {
                                MtInput::Stream(Mutex::new(&mut input))
                            } else {
                                MtInput::Data(&source)
                            },
                            callback: &callback,
                        }
                        .code()
                        .unwrap();
                    }
                    if let Some(want) = &expected {
                        assert_eq!(&bytes, want);
                    } else {
                        expected = Some(bytes);
                    }
                }
                let mut encoder = Lzma2Encoder::new(&props).unwrap();
                let mut sink = Refuse;
                let mut callback = encoder.mt_callback(&mut sink, 2).unwrap();
                callback.direct_ordered = true;
                let mut input = SliceStream::new(&source);
                assert_eq!(
                    MtCoder {
                        block_size: 32768,
                        num_threads_max: 2,
                        expected_data_size: source.len() as u64,
                        input: if owned {
                            MtInput::Stream(Mutex::new(&mut input))
                        } else {
                            MtInput::Data(&source)
                        },
                        callback: &callback
                    }
                    .code(),
                    Err(Error::Write)
                );
            }
        }
    }

    #[cfg(all(feature = "std", target_os = "macos", not(miri)))]
    #[test]
    fn reclaiming_surplus_output_preserves_live_allocations() {
        let retention = OutputRetention::new(1);
        let mut delivered = BlockOutput::default();
        let mut pending = BlockOutput::default();
        let bytes = vec![0x5a; 32 << 20];
        delivered
            .encode(bytes.len(), &retention, |out| out.write(&bytes))
            .unwrap();
        pending
            .encode(bytes.len(), &retention, |out| out.write(&bytes))
            .unwrap();
        let address = pending.data.as_ptr();
        let mut sink = Vec::new();
        delivered.write(&retention, &mut sink).unwrap();
        assert_eq!(sink, bytes);
        assert_eq!(delivered.data.capacity(), 0);
        assert_eq!(pending.data.as_ptr(), address);
        assert_eq!(&pending.data[..pending.written], bytes);
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 1);
        pending.write(&retention, &mut sink).unwrap();
        assert_eq!(&sink[bytes.len()..], bytes);
    }

    #[cfg(all(feature = "std", target_os = "macos", not(miri)))]
    #[test]
    fn mapped_output_matches_owned_blocks_and_preserves_pending_storage() {
        let mut retention = OutputRetention::new(1);
        retention.mapped_output = true;
        let mut blocks: [BlockOutput; 2] = core::array::from_fn(|_| BlockOutput::default());
        let bytes = vec![0x5a; 9 << 20];
        for block in &mut blocks {
            block
                .encode(bytes.len(), &retention, |out| out.write(&bytes))
                .unwrap();
            assert!(block.data.is_empty());
            assert!(block.mapped.is_some());
        }
        let mut output = Vec::new();
        blocks[0].write(&retention, &mut output).unwrap();
        assert!(blocks[0].mapped.is_none());
        assert_eq!(output, bytes);
        assert_eq!(
            &blocks[1].mapped.as_ref().unwrap().bytes()[..bytes.len()],
            bytes
        );
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 1);
        blocks[1].write(&retention, &mut output).unwrap();
        assert!(blocks[1].mapped.is_some());
        assert_eq!(&output[bytes.len()..], bytes);
        struct Refuse;
        impl SeqOutStream for Refuse {
            fn write(&mut self, _: &[u8]) -> Result<(), Error> {
                Err(Error::Write)
            }
        }
        blocks[1]
            .encode(bytes.len(), &retention, |out| out.write(&bytes))
            .unwrap();
        assert_eq!(blocks[1].write(&retention, &mut Refuse), Err(Error::Write));
        assert_eq!(
            blocks[0].encode(usize::MAX, &retention, |_| unreachable!()),
            Err(Error::Alloc)
        );

        struct Sink(Vec<u8>, bool);
        impl SeqOutStream for Sink {
            fn supports_streamed_blocks(&self) -> bool {
                self.1
            }
            fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
                self.0.extend_from_slice(bytes);
                Ok(())
            }
        }
        let source: Vec<_> = (0..(19 << 20))
            .map(|i| ((i % 251) ^ (i / 997)) as u8)
            .collect();
        let props = LzmaEncProps::new()
            .with_level(1)
            .with_dict_size(1 << 16)
            .with_num_threads(1);
        let mut results = Vec::new();
        for streamed in [false, true] {
            let mut encoder = Lzma2Encoder::new(&props).unwrap();
            encoder.set_block_size(9 << 20);
            encoder.set_threads(2);
            let mut sink = Sink(Vec::new(), streamed);
            encoder
                .encode_mt(&mut SliceStream::new(&source), &mut sink)
                .unwrap();
            results.push(sink.0);
        }
        assert_eq!(results[0], results[1]);
    }

    #[cfg(all(feature = "std", target_os = "macos"))]
    #[test]
    fn small_output_slots_reuse_storage_without_touching_pending_bytes() {
        let retention = OutputRetention::new(1);
        let mut blocks: [BlockOutput; 2] = core::array::from_fn(|_| BlockOutput::default());
        let bytes = vec![0x5a; 4 << 20];
        for block in &mut blocks {
            block
                .encode(bytes.len(), &retention, |out| out.write(&bytes))
                .unwrap();
        }
        let addresses = [blocks[0].data.as_ptr(), blocks[1].data.as_ptr()];
        let mut sink = Vec::new();
        blocks[0].write(&retention, &mut sink).unwrap();
        assert_eq!(sink, bytes);
        assert_eq!(blocks[0].data.as_ptr(), addresses[0]);
        assert_eq!(blocks[1].data.as_ptr(), addresses[1]);
        assert_eq!(&blocks[1].data[..blocks[1].written], bytes);
        blocks[0]
            .encode(bytes.len(), &retention, |out| out.write(&[7; 31]))
            .unwrap();
        assert_eq!(blocks[0].data.as_ptr(), addresses[0]);
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 2);
        blocks[1].write(&retention, &mut sink).unwrap();
        blocks[0].write(&retention, &mut sink).unwrap();
        assert_eq!(&sink[bytes.len()..2 * bytes.len()], bytes);
        assert_eq!(&sink[2 * bytes.len()..], &[7; 31]);
    }

    #[cfg(feature = "std")]
    #[test]
    fn completed_surplus_output_is_released_without_touching_queued_blocks() {
        let retention = OutputRetention::new(2);
        let mut blocks: [BlockOutput; 3] = core::array::from_fn(|_| BlockOutput::default());
        for (i, block) in blocks.iter_mut().enumerate() {
            block
                .encode(9 << 20, &retention, |out| out.write(&[i as u8; 4096]))
                .unwrap();
        }
        let queued = [blocks[1].data.as_ptr(), blocks[2].data.as_ptr()];
        let mut sink = Vec::new();
        blocks[0].write(&retention, &mut sink).unwrap();
        assert_eq!(sink, [0; 4096]);
        assert_eq!(blocks[0].data.capacity(), 0);
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 2);
        for (index, address) in [1, 2].into_iter().zip(queued) {
            assert_eq!(blocks[index].data.as_ptr(), address);
            assert_eq!(&blocks[index].data[..4096], &[index as u8; 4096]);
        }
        blocks[1].write(&retention, &mut sink).unwrap();
        assert_eq!(blocks[1].data.as_ptr(), queued[0]);
        // Ownership transfer must remove the allocation from the retained
        // count; subsequent reuse must add it exactly once.
        let mut taking = VecOutput(Vec::new());
        blocks[2].write(&retention, &mut taking).unwrap();
        assert_eq!(taking.0, [2; 4096]);
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 1);
        blocks[2]
            .encode(17, &retention, |out| out.write(&[9; 17]))
            .unwrap();
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 2);
        assert_eq!(
            blocks[0].encode(usize::MAX, &retention, |_| unreachable!()),
            Err(Error::Alloc)
        );
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 2);
        struct Refuse;
        impl SeqOutStream for Refuse {
            fn write(&mut self, _: &[u8]) -> Result<(), Error> {
                Err(Error::Write)
            }
        }
        assert_eq!(blocks[2].write(&retention, &mut Refuse), Err(Error::Write));
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 2);
        assert_eq!(&blocks[2].data[..17], &[9; 17]);
        struct TakeThenFail(Vec<u8>);
        impl SeqOutStream for TakeThenFail {
            fn write(&mut self, _: &[u8]) -> Result<(), Error> {
                unreachable!()
            }
            fn write_buffer(&mut self, data: &mut Vec<u8>, written: usize) -> Result<(), Error> {
                self.0 = core::mem::take(data);
                self.0.truncate(written);
                Err(Error::Write)
            }
        }
        blocks[2]
            .encode(17, &retention, |out| out.write(&[7; 17]))
            .unwrap();
        let mut failed = TakeThenFail(Vec::new());
        assert_eq!(blocks[2].write(&retention, &mut failed), Err(Error::Write));
        assert_eq!(failed.0, [7; 17]);
        assert_eq!(retention.allocated.load(Ordering::Relaxed), 1);
    }

    #[cfg(feature = "std")]
    #[test]
    fn owned_blocks_match_copied_windows_and_return_their_allocation() {
        for level in [1, 3, 5] {
            let props = LzmaEncProps {
                level,
                dict_size: 1 << 15,
                num_threads: 1,
                ..LzmaEncProps::default()
            };
            let mut copied = Lzma2EncInt::new(&props).unwrap();
            let lengths: &[usize] = if cfg!(miri) {
                &[0, 1, 17, 513]
            } else {
                &[0, 1, 17, 65_537, 262_159]
            };
            for &len in lengths {
                let mut owned = Lzma2EncInt::new(&props).unwrap();
                let mut input = super::super::lz_find::MatchWindow::new(len).unwrap();
                for (i, byte) in input.iter_mut().enumerate() {
                    *byte = ((i * 29) ^ (i >> 7)) as u8;
                }
                let original = input.to_vec();
                let address = input.as_ptr();
                let mut expected = Vec::new();
                copied.encode_mt1_mem(&input, &mut expected, true).unwrap();
                let mut actual = BlockOutput::default();
                let retention = OutputRetention::new(1);
                actual
                    .encode(len, &retention, |out| {
                        owned.encode_mt1_owned(&mut input, out, true)
                    })
                    .unwrap();
                assert_eq!(
                    &actual.data[..actual.written],
                    expected,
                    "level {level}, length {len}"
                );
                let output_address = actual.data.as_ptr();
                assert!(
                    owned.temp.is_empty(),
                    "direct output must not allocate chunk staging"
                );
                assert_eq!(&input[..], original);
                assert_eq!(input.as_ptr(), address);
                assert_eq!(
                    owned.encode_mt1_owned(
                        &mut input,
                        &mut MemoryOutput {
                            data: &mut [],
                            written: 0
                        },
                        true
                    ),
                    Err(Error::Write)
                );
                assert_eq!(&input[..], original);
                assert_eq!(input.as_ptr(), address);
                actual
                    .encode(len, &retention, |out| {
                        owned.encode_mt1_owned(&mut input, out, true)
                    })
                    .unwrap();
                assert_eq!(
                    &actual.data[..actual.written],
                    expected,
                    "reused after refused output"
                );
                assert_eq!(actual.data.as_ptr(), output_address);
                let mut streamed = Vec::new();
                owned.encode_mt1_mem(&input, &mut streamed, true).unwrap();
                assert_eq!(streamed, expected, "reused through the copied window");
            }
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn shrinking_a_result_preserves_bytes_and_releases_capacity() {
        for len in [0, 1, 17, 128] {
            let mut bytes = Vec::with_capacity(128);
            bytes.extend((0..len).map(|i| i as u8));
            let result = shrink_result(bytes);
            assert_eq!(result, (0..len).map(|i| i as u8).collect::<Vec<_>>());
            assert_eq!(result.capacity(), len);
        }
        assert_eq!(shrink_result(Vec::new()).capacity(), 0);
    }

    #[test]
    fn property_byte_rounds_the_dictionary_up() {
        // C: `LZMA2_DIC_SIZE_FROM_PROP(0)` is 1 << 12 and each step is the
        // next 2 or 3 times a power of two.
        assert_eq!(dic_size_from_prop(0), 1 << 12);
        assert_eq!(dic_size_from_prop(1), 3 << 11);
        assert_eq!(dic_size_from_prop(40 - 1), 3 << 30);
        for prop in 0..40u32 {
            let size = dic_size_from_prop(prop);
            let enc = Lzma2Encoder::new(&LzmaEncProps::new().with_dict_size(size)).unwrap();
            assert_eq!(u32::from(enc.properties()), prop, "dict size {size}");
        }
    }

    #[test]
    fn short_match_periods_cross_dictionary_and_output_boundaries() {
        let props = LzmaEncProps::new().with_dict_size(4096).with_num_threads(1);
        for distance in 1..=17 {
            let src: Vec<u8> = (0..(8192 + distance))
                .map(|i| (i % distance) as u8)
                .collect();
            let (prop, packed) = encode_lzma2(&src, &props).unwrap();
            for chunk in [31, 32, 33, 47, 48, 49, 273, 4096] {
                let mut reader = crate::Lzma2Reader::new(packed.as_slice(), prop).unwrap();
                let mut actual = vec![0; src.len()];
                for part in actual.chunks_mut(chunk) {
                    std::io::Read::read_exact(&mut reader, part).unwrap();
                }
                assert_eq!(actual, src, "distance {distance}, chunk {chunk}");
            }
        }
    }

    /// Distances within a word of the dictionary's size, where a wrapped
    /// source and its copy share the last bytes of the window.
    #[test]
    fn match_distances_near_the_dictionary_size_cross_its_end() {
        let props = LzmaEncProps::new().with_dict_size(4096).with_num_threads(1);
        for distance in 4084..=4096 {
            let period = pseudo_random(distance);
            let src: Vec<u8> = period.iter().copied().cycle().take(5 * distance).collect();
            let (prop, packed) = encode_lzma2(&src, &props).unwrap();
            assert!(packed.len() < 2 * distance, "distance {distance} matched");
            for chunk in [7, 273, 4093, 8192] {
                let mut reader = crate::Lzma2Reader::new(packed.as_slice(), prop).unwrap();
                let mut actual = vec![0; src.len()];
                for part in actual.chunks_mut(chunk) {
                    std::io::Read::read_exact(&mut reader, part).unwrap();
                }
                assert_eq!(actual, src, "distance {distance}, chunk {chunk}");
            }
        }
    }

    #[test]
    fn a_vec_of_zeros_becomes_one_lzma_chunk_and_an_end_marker() {
        let (_prop, out) = encode_lzma2(&[0u8; 4096], &LzmaEncProps::new()).unwrap();
        assert_eq!(out[0] & CONTROL_LZMA, CONTROL_LZMA, "an LZMA chunk");
        assert_eq!(out[0] >> 5 & 3, 3, "the first chunk resets the dictionary");
        assert_eq!(*out.last().unwrap(), CONTROL_EOF);
    }

    #[test]
    fn incompressible_input_falls_back_to_stored_chunks() {
        // A stored chunk is what the C writes when the packed size did not beat
        // the unpacked one; random bytes are the case that forces it.
        let src = pseudo_random(200_000);
        let (_prop, out) = encode_lzma2(&src, &LzmaEncProps::new()).unwrap();
        assert!(
            out.contains(&CONTROL_COPY_NO_RESET) || out[0] == CONTROL_COPY_RESET_DIC,
            "expected at least one stored chunk"
        );
        assert!(out.len() > src.len() / 2);
    }

    /// Reusing one encoder for several independent streams must not carry
    /// state across, whatever the sizes are.
    #[test]
    fn reuse_across_streams_of_different_sizes() {
        let props = LzmaEncProps::new().with_dict_size(1 << 16);
        let mut enc = Lzma2Encoder::new(&props).expect("new");
        let src: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let _ = enc.encode_to_vec(&src).expect("whole");
        for chunk in src.chunks(16 * 1024) {
            let _ = enc.encode_to_vec(chunk).expect("encode");
        }
    }

    /// A solid block is what a fresh encoder writes, as it did before block
    /// threads existed.
    #[test]
    fn solid_is_still_the_default() {
        let mut enc = Lzma2Encoder::new(&LzmaEncProps::new()).unwrap();
        assert_eq!(enc.block_size(), BLOCK_SIZE_SOLID);
        assert_eq!(enc.threads_reduced(), 1);
    }

    /// Blocking the input is the same work whether one thread or several did
    /// it: same block size, same bytes.
    #[test]
    #[cfg(feature = "std")]
    fn threads_do_not_change_the_bytes() {
        let props = LzmaEncProps::new().with_dict_size(1 << 16);
        let src = pseudo_random(300_000);
        for block_size in [1u64 << 14, 1 << 16, 1 << 20, 400_000, 100_000] {
            let mut one = Lzma2Encoder::new(&props).unwrap();
            one.set_block_size(block_size);
            let want = one.encode_to_vec(&src).unwrap();
            for threads in [2usize, 3, 8] {
                let mut enc = Lzma2Encoder::new(&props).unwrap();
                enc.set_block_size(block_size);
                enc.set_threads(threads);
                let got = enc.encode_to_vec(&src).unwrap();
                assert_eq!(got, want, "block {block_size}, {threads} threads");
            }
        }
    }

    /// An exact multiple of the block size has no trailing partial block, and
    /// an empty input is still a well-formed stream.
    #[test]
    #[cfg(feature = "std")]
    fn block_boundaries_and_empty_input() {
        let props = LzmaEncProps::new().with_dict_size(1 << 16);
        for len in [0usize, 1, 65_536, 131_072] {
            let src = pseudo_random(len);
            let mut one = Lzma2Encoder::new(&props).unwrap();
            one.set_block_size(1 << 16);
            let want = one.encode_to_vec(&src).unwrap();
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.set_block_size(1 << 16);
            enc.set_threads(4);
            assert_eq!(enc.encode_to_vec(&src).unwrap(), want, "len {len}");
            assert_eq!(*want.last().unwrap(), CONTROL_EOF, "len {len}");
        }
    }

    /// A source that hands out a few bytes at a time, with interruptions, and
    /// counts how often each byte was read.
    #[cfg(feature = "std")]
    struct Counted<'a> {
        data: &'a [u8],
        reads: Vec<std::sync::atomic::AtomicU8>,
        calls: AtomicUsize,
    }

    #[cfg(feature = "std")]
    impl crate::mt::ReadAt for Counted<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            if call % 5 == 3 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            let most = buf.len().min(1 + (call * 7919) % 40_000);
            let n = self.data.read_at(&mut buf[..most], offset)?;
            for count in &self.reads[offset as usize..][..n] {
                count.fetch_add(1, Ordering::Relaxed);
            }
            Ok(n)
        }
    }

    /// Input read by position codes to the bytes the same input in memory
    /// does, whatever the finder, the block size, the thread count, the way
    /// the source splits its reads and the way the sink takes blocks; and
    /// every byte of the range is read once.
    #[test]
    #[cfg(all(feature = "std", not(miri)))]
    fn a_positional_source_codes_to_the_bytes_of_the_slice() {
        let mut data = pseudo_random(90_000);
        data.extend((0..250_000u32).map(|i| ((i / 7) ^ (i >> 9)) as u8));
        data.extend(pseudo_random(60_000));
        let base = LzmaEncProps::new().with_dict_size(1 << 16);
        let kinds = [
            base.with_level(1),
            base.with_level(3),
            base.with_level(3)
                .with_min_chunk_saving(50)
                .with_flat_chunk_skip(true),
            base.with_level(5),
            base.with_level(5).with_num_threads(2),
            base.with_level(5)
                .with_match_finder(crate::enc::MatchFinderKind::Bt3),
        ];
        let start = 1234usize;
        for (kind, props) in kinds.iter().enumerate() {
            for (block_size, len) in [
                (BLOCK_SIZE_SOLID, 300_000usize),
                (1 << 16, 300_000),
                (1 << 17, 2 << 17),
                (250_000, 390_000),
                (1 << 16, 0),
                (1 << 16, 1),
            ] {
                let src = &data[start..start + len];
                let mut one = Lzma2Encoder::new(props).unwrap();
                one.set_block_size(block_size);
                let want = one.encode_to_vec(src).unwrap();
                for threads in [1usize, 2, 5] {
                    let what = format!("{kind}: block {block_size}, {len} bytes, {threads}");
                    let mut enc = Lzma2Encoder::new(props).unwrap();
                    enc.set_block_size(block_size);
                    enc.set_threads(threads);
                    let source = Counted {
                        data: &data,
                        reads: data.iter().map(|_| Default::default()).collect(),
                        calls: AtomicUsize::new(0),
                    };
                    let mut got = Vec::new();
                    enc.encode_at(&source, start as u64, len as u64, &mut got)
                        .unwrap();
                    assert_eq!(got, want, "{what}");
                    for (i, count) in source.reads.iter().enumerate() {
                        let in_range = (start..start + len).contains(&i);
                        let count = count.load(Ordering::Relaxed);
                        assert_eq!(count, u8::from(in_range), "{what}: byte {i}");
                    }
                    // The same coders again, for a sink given whole blocks,
                    // and then from memory.
                    let mut whole = VecOutput(Vec::new());
                    enc.encode_at(&data[..], start as u64, len as u64, &mut whole)
                        .unwrap();
                    assert_eq!(whole.0, want, "{what}");
                    assert_eq!(enc.encode_to_vec(src).unwrap(), want, "{what}");
                }
            }
        }
    }

    /// A source that fails or ends early fails the encode with its own error,
    /// on the calling thread or a block thread, and the encoder works after.
    #[test]
    #[cfg(all(feature = "std", not(miri)))]
    fn a_positional_source_that_fails_is_reported() {
        struct Failing<'a>(&'a [u8], u64);
        impl crate::mt::ReadAt for Failing<'_> {
            fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
                if offset >= self.1 {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                let n = buf.len().min((self.1 - offset) as usize);
                self.0.read_at(&mut buf[..n], offset)
            }
        }
        let src = pseudo_random(300_000);
        let len = src.len() as u64;
        for (level, finder_threads) in [(1, 1), (5, 1), (5, 2)] {
            let props = LzmaEncProps::new()
                .with_level(level)
                .with_dict_size(1 << 16)
                .with_num_threads(finder_threads);
            for threads in [1usize, 3] {
                let mut enc = Lzma2Encoder::new(&props).unwrap();
                enc.set_block_size(1 << 16);
                enc.set_threads(threads);
                let want = enc.encode_to_vec(&src).unwrap();
                let mut out = Vec::new();
                for good in [0, 200_000] {
                    let res = enc.encode_at(&Failing(&src, good), 0, len, &mut out);
                    assert_eq!(res, Err(Error::Read));
                    let err = enc.take_read_error().expect("the source's error");
                    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
                    assert!(enc.take_read_error().is_none());
                }
                let res = enc.encode_at(&src[..], 1, len, &mut out);
                assert_eq!(res, Err(Error::Truncated));
                assert!(enc.take_read_error().is_none());
                let res = enc.encode_at(&src[..], u64::MAX, 1, &mut out);
                assert_eq!(res, Err(Error::Param));
                out.clear();
                enc.encode_at(&src[..], 0, len, &mut out).unwrap();
                assert_eq!(out, want);
            }
        }
    }

    /// A block thread reading by position holds a window shorter than its
    /// block, and what every coder holds is inside the estimate the memory
    /// limit is held against.
    #[test]
    #[cfg(all(feature = "std", not(miri)))]
    fn a_positional_block_coder_holds_less_than_its_block() {
        use crate::enc::finder::Finder;
        let window = |coder: &Lzma2EncInt| match &coder.enc.mf {
            Finder::St(mf) => mf.buf_base.allocated_words(),
            Finder::Mt(mt) => mt.windows().0,
        };
        let src = vec![0u8; 12 << 20];
        for (level, finder_threads) in [(3, 1), (5, 1), (5, 2)] {
            let props = LzmaEncProps::new()
                .with_level(level)
                .with_dict_size(1 << 16)
                .with_num_threads(finder_threads);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.set_block_size(6 << 20);
            enc.set_threads(8);
            assert!(enc.mem_usage_per_thread_at() < enc.mem_usage_per_thread());
            let per = enc.mem_usage_per_thread_at();
            enc.set_data_size(src.len() as u64);
            enc.set_mem_limit(per * 2);
            assert_eq!(enc.threads_reduced_for(BlockInput::At), 2);

            let mut out = Vec::new();
            enc.encode_at(&src[..], 0, src.len() as u64, &mut out)
                .unwrap();
            let estimate = enc.coder.enc.mem_usage_for(false);
            let mut coders = 1;
            assert!(enc.coder.enc.allocated() <= estimate);
            assert!(window(&enc.coder) < 6 << 20);
            for slot in &mut enc.block_coders {
                if let Some(coder) = slot.get_mut().unwrap() {
                    coders += 1;
                    assert!(coder.enc.allocated() <= estimate);
                    assert!(window(coder) < 6 << 20);
                }
            }
            assert!(coders <= 2);
        }
    }

    /// Told the real data size, the threaded stream path agrees with the
    /// single-threaded one byte for byte.
    #[test]
    #[cfg(feature = "std")]
    fn the_threaded_stream_path_matches_the_single_threaded_one() {
        let props = LzmaEncProps::new().with_dict_size(1 << 16);
        let src = pseudo_random(250_000);
        for block_size in [1u64 << 15, 1 << 16, 120_000] {
            let mut one = Lzma2Encoder::new(&props).unwrap();
            one.set_block_size(block_size);
            one.set_data_size(src.len() as u64);
            let mut want = Vec::new();
            one.encode(&mut SliceStream::new(&src), &mut want).unwrap();

            for threads in [2usize, 5] {
                let mut enc = Lzma2Encoder::new(&props).unwrap();
                enc.set_block_size(block_size);
                enc.set_threads(threads);
                enc.set_data_size(src.len() as u64);
                let mut got = Vec::new();
                enc.encode_mt(&mut SliceStream::new(&src), &mut got)
                    .unwrap();
                assert_eq!(got, want, "block {block_size}, {threads} threads");
            }
        }
    }

    /// A block size whose output buffer would pass `u64::MAX` costs all of
    /// memory, and leaves one thread under any limit.
    #[test]
    fn a_block_size_near_u64_max_costs_all_of_memory() {
        let props = LzmaEncProps::new().with_dict_size(1 << 20);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(u64::MAX - 1);
        enc.set_threads(4);
        assert_eq!(enc.block_thread_mem(BlockInput::Slice), u64::MAX);
        assert_eq!(enc.mem_usage_per_thread(), u64::MAX);
        enc.set_mem_limit(u64::MAX - 1);
        assert_eq!(enc.threads_reduced_for(BlockInput::Slice), 1);
    }

    /// An encoder whose match finder cannot be built costs all of memory,
    /// not the finder's share of nothing: under a limit it runs one thread.
    #[test]
    fn a_finder_that_cannot_be_built_costs_all_of_memory() {
        let props = LzmaEncProps::new().with_dict_size(u32::MAX);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(1 << 33);
        enc.set_threads(4);
        enc.set_mem_limit(u64::MAX - 1);
        // The largest dictionary the coder takes has tables past a 32-bit
        // address space.
        let per = enc.mem_usage_per_thread();
        if usize::BITS < 64 {
            assert_eq!(per, u64::MAX);
            assert_eq!(enc.threads_reduced_for(BlockInput::Slice), 1);
        } else {
            assert!(per < u64::MAX);
            assert_eq!(enc.threads_reduced_for(BlockInput::Slice), 4);
        }
        // A window whose kept bytes pass `u32::MAX` is past any target.
        enc.coder.enc.dict_size = u32::MAX - crate::enc::consts::K_NUM_OPTS as u32;
        assert_eq!(enc.coder.enc.mem_usage_for(false), u64::MAX);
        assert_eq!(enc.coder.enc.mem_usage_for(true), u64::MAX);
    }

    /// The memory limit brings the thread count down, and never below one.
    #[test]
    fn the_memory_limit_reduces_the_thread_count() {
        let props = LzmaEncProps::new().with_dict_size(1 << 20);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(1 << 22);
        enc.set_threads(16);
        enc.set_data_size(1 << 30);
        let per = enc.mem_usage_per_thread();
        assert!(per > 0);
        enc.set_mem_limit(per * 4);
        assert_eq!(enc.threads_reduced(), 4);
        enc.set_mem_limit(1);
        assert_eq!(enc.threads_reduced(), 1);
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_streamed_window_is_counted_when_reusing_a_block_coder() {
        let block = 1 << 16;
        let src = mixed(block * 4);
        for mf_threads in [1, 2] {
            let props = LzmaEncProps::new()
                .with_dict_size(1 << 15)
                .with_num_threads(mf_threads);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.set_block_size(block as u64);
            enc.set_threads(2);
            enc.set_data_size(src.len() as u64);
            // Configure under a finite cap before allocating the streamed
            // window, so entering the block path reuses the same coder.
            enc.set_mem_limit(128 << 20);
            let fresh_per = enc.mem_usage_per_thread();
            let mut want = Vec::new();
            enc.encode_send(&mut SliceStream::new(&src), &mut want)
                .unwrap();
            let retained = match &enc.coder.enc.mf {
                crate::enc::finder::Finder::Mt(mt) => mt.windows().0 as u64,
                _ => panic!("expected an inline or threaded finder"),
            };
            assert!(retained > 0);
            let reused_per = enc.mem_usage_per_thread();
            assert_eq!(reused_per, fresh_per + retained);
            enc.set_mem_limit(2 * fresh_per);
            assert_eq!(enc.threads_reduced(), 1, "retained window was omitted");

            enc.set_mem_limit(2 * reused_per);
            assert_eq!(enc.threads_reduced(), 2);
            let mut got = Vec::new();
            enc.encode_mt(&mut SliceStream::new(&src), &mut got)
                .unwrap();
            assert!(got == want, "finder threads {mf_threads}");
            assert!(enc.coder.enc.allocated() <= reused_per);
            assert_eq!(enc.mem_usage_per_thread(), reused_per);
        }
    }

    /// The estimate covers what a block's coder really allocates, with and
    /// without the threaded match finder: the coder is prepared as a block
    /// thread prepares it, reading its block in place, so the threaded finder
    /// has its `hashBuf` and `btBuf` and no window, and the single-threaded
    /// one its window. The allocation is read off the buffers the coder holds
    /// once prepared.
    #[test]
    fn the_estimate_bounds_what_a_block_coder_allocates() {
        for dict_size in [1u32 << 16, 1 << 20, 1 << 23] {
            for mf_threads in [1u32, 2] {
                let props = LzmaEncProps::new()
                    .with_dict_size(dict_size)
                    .with_num_threads(mf_threads);
                let mut enc = Lzma2Encoder::new(&props).unwrap();
                enc.set_block_size(u64::from(dict_size) * 4);
                enc.set_threads(4);
                let what = format!("dict {dict_size}, {mf_threads} finder threads");

                let block = enc.block_size();
                let direct = cfg!(feature = "std");
                let estimate = enc.coder.enc.mem_usage_for(direct);
                let out = block + (block >> 10) + 16;
                let input = super::super::lz_find::MatchWindow::padded_len(block as usize).unwrap();
                assert_eq!(
                    enc.mem_usage_per_thread(),
                    estimate + out + input as u64,
                    "{what}"
                );
                assert_eq!(
                    enc.block_thread_mem(BlockInput::Slice),
                    estimate + out,
                    "{what}"
                );

                #[cfg(feature = "std")]
                enc.coder
                    .enc
                    .mem_prepare_direct(block, UNPACK_SIZE_MAX)
                    .unwrap();
                #[cfg(not(feature = "std"))]
                enc.coder.enc.prepare(UNPACK_SIZE_MAX).unwrap();
                let allocated = enc.coder.enc.allocated();
                assert_eq!(
                    enc.coder.enc.mf.is_mt(),
                    cfg!(feature = "std") && mf_threads == 2,
                    "{what}"
                );
                assert!(
                    estimate >= allocated,
                    "{what}: estimated {estimate}, allocated {allocated}"
                );
                // A bound, and a close one: nothing but rounding is spare.
                assert!(
                    estimate - allocated < 1 << 12,
                    "{what}: estimated {estimate}, allocated {allocated}"
                );
            }
        }
    }

    /// A limit that pays for `n` block coders reading their blocks in place
    /// gives `n` threads, where counting the threaded finder's window and a
    /// copy of each block gave fewer; the inline finder at one thread counts
    /// no window either; and the single-threaded finder's estimate, window
    /// and input copy included, is what it always was.
    #[cfg(feature = "std")]
    #[test]
    fn a_limit_that_fits_n_direct_block_coders_gives_n_threads() {
        let dict_size = 1u32 << 20;
        let block = u64::from(dict_size) * 4;
        let out = block + (block >> 10) + 16;
        for n in [2usize, 3, 5] {
            let props = LzmaEncProps::new()
                .with_dict_size(dict_size)
                .with_num_threads(2);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.set_block_size(block);
            enc.set_threads(8);
            enc.set_data_size(block * 16);

            // What one block coder holds once it has coded a block in place.
            let held = {
                let mut probe = Lzma2Encoder::new(&props).unwrap();
                probe.set_block_size(block);
                probe.sync_coder().unwrap();
                probe
                    .coder
                    .enc
                    .mem_prepare_direct(block, UNPACK_SIZE_MAX)
                    .unwrap();
                assert!(probe.coder.enc.mf.is_mt());
                probe.coder.enc.allocated()
            };
            let per_slice = enc.block_thread_mem(BlockInput::Slice);
            assert!(per_slice >= held + out, "{per_slice} for {held} + {out}");
            assert!(per_slice - (held + out) < 1 << 12, "{per_slice} for {held}");

            enc.set_mem_limit(per_slice * n as u64);
            assert_eq!(
                enc.threads_reduced_for(BlockInput::Slice),
                n,
                "{n} slice coders"
            );
            // The stream path also holds each block's copy, so the same
            // limit fits fewer of its coders.
            assert!(enc.threads_reduced() < n, "{n} stream coders");
            let per_stream = enc.mem_usage_per_thread();
            enc.set_mem_limit(per_stream * n as u64);
            assert_eq!(enc.threads_reduced(), n, "{n} stream coders");

            // The old figure, the window as well and a copy of the block,
            // fits fewer than `n` under the limit that pays for `n`.
            let old = enc.coder.enc.mem_usage() + out + block;
            assert!(
                per_slice * (n as u64) / old < n as u64,
                "{n}: {old} against {per_slice}"
            );
        }

        // One finder thread is the inline finder, which reads a block in
        // place as the threads do, so its estimate counts no window either.
        let props = LzmaEncProps::new()
            .with_dict_size(dict_size)
            .with_num_threads(1);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(block);
        enc.set_threads(8);
        let inline = enc.coder.enc.mem_usage_for(true);
        assert!(inline < enc.coder.enc.mem_usage());
        let input = super::super::lz_find::MatchWindow::padded_len(block as usize).unwrap() as u64;
        assert_eq!(enc.mem_usage_per_thread(), inline + out + input);

        // The single-threaded finder reads through a window, and the
        // estimate is the one it always had.
        enc.coder.set_inline_finder(false);
        let old = enc.coder.enc.mem_usage() + out + input;
        assert_eq!(enc.mem_usage_per_thread(), old);
        assert_eq!(enc.coder.enc.mem_usage_for(true), enc.coder.enc.mem_usage());
    }

    /// The thread count also comes down to the number of blocks there are.
    #[test]
    fn fewer_blocks_than_threads_reduces_the_thread_count() {
        let props = LzmaEncProps::new().with_dict_size(1 << 16);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(1 << 16);
        enc.set_threads(16);
        enc.set_data_size(3 * (1 << 16));
        assert_eq!(enc.threads_reduced(), 3);
    }

    /// A total and nothing else leaves the split to the encoder: half the
    /// total in block coders where the finder takes a thread of its own, the
    /// whole total where it cannot. Naming block threads, or no thread count
    /// at all, still gets the one finder thread this port defaults to.
    #[test]
    fn a_total_alone_is_split_by_what_the_finder_can_use() {
        use crate::enc::MatchFinderKind;

        let blocks = |n: usize| n.min(THREADS_LIMIT);
        let tree = LzmaEncProps::new().with_level(5);
        let chain = tree.with_match_finder(MatchFinderKind::Hc4);
        let fast = LzmaEncProps::new().with_level(1);
        // Fast mode defaults to a hash chain; this names the tree back.
        let fast_tree = tree
            .with_fast_mode(true)
            .with_match_finder(MatchFinderKind::Bt4);

        // (settings, total) -> (match finder threads, block threads)
        let by_total: [(&str, LzmaEncProps, usize, (usize, usize)); 21] = [
            ("tree", tree, 1, (1, 1)),
            ("tree", tree, 2, (2, 1)),
            ("tree", tree, 3, (2, 1)),
            ("tree", tree, 4, (2, 2)),
            ("tree", tree, 8, (2, 4)),
            ("tree", tree, 18, (2, 9)),
            ("tree, two named", tree.with_num_threads(2), 1, (1, 1)),
            ("tree, two named", tree.with_num_threads(2), 8, (2, 4)),
            ("tree, eight named", tree.with_num_threads(8), 8, (2, 4)),
            ("tree, one named", tree.with_num_threads(1), 1, (1, 1)),
            ("tree, one named", tree.with_num_threads(1), 8, (1, 8)),
            ("chain", chain, 1, (1, 1)),
            ("chain", chain, 2, (1, 2)),
            ("chain", chain, 8, (1, 8)),
            ("chain, two named", chain.with_num_threads(2), 8, (1, 8)),
            ("fast", fast, 1, (1, 1)),
            ("fast", fast, 4, (1, 4)),
            ("fast", fast, 18, (1, 18)),
            ("fast tree", fast_tree, 2, (1, 2)),
            ("fast tree", fast_tree, 8, (1, 8)),
            (
                "fast tree, two named",
                fast_tree.with_num_threads(2),
                8,
                (1, 8),
            ),
        ];
        for (name, props, total, (finder, block)) in by_total {
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.set_total_threads(total);
            assert_eq!(
                enc.split_threads(),
                (finder, blocks(block)),
                "{name}, a total of {total}"
            );
            // The coder is given the finder's share.
            assert_eq!(enc.effective_props().num_threads, finder as i32, "{name}");
            // C: "if there is no block multi-threading, we use SOLID block".
            enc.set_block_size(BLOCK_SIZE_AUTO);
            assert_eq!(
                enc.block_size() == BLOCK_SIZE_SOLID,
                blocks(block) <= 1,
                "{name}, a total of {total}"
            );
        }

        // No total: the finder's default is one thread, whatever the kind.
        for (props, finder) in [
            (tree, 1),
            (tree.with_num_threads(2), 2),
            (chain, 1),
            (fast, 1),
        ] {
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            assert_eq!(enc.split_threads(), (finder, 1));
            enc.set_threads(6);
            assert_eq!(enc.split_threads(), (finder, blocks(6)));
        }

        // A total with the block threads named: what is left over goes to the
        // finder, as it always did.
        for (total, threads, finder) in [(4usize, 2usize, 2usize), (4, 4, 1), (2, 4, 1)] {
            let mut enc = Lzma2Encoder::new(&tree).unwrap();
            enc.set_total_threads(total);
            enc.set_threads(threads);
            assert_eq!(enc.split_threads(), (finder, blocks(threads)));
        }

        // Clearing a total goes back to the block threads named before it,
        // or to one where none were.
        for named in [None, Some(4usize)] {
            let mut enc = Lzma2Encoder::new(&tree).unwrap();
            if let Some(threads) = named {
                enc.set_threads(threads);
            }
            let before = enc.split_threads();
            enc.set_total_threads(8);
            assert_eq!(enc.split_threads(), (2, blocks(4)));
            enc.set_total_threads(0);
            assert_eq!(enc.split_threads(), before);
            assert_eq!(before, (1, blocks(named.unwrap_or(1))));
        }
    }

    /// A bare total is split as the SDK's own code splits it, at 1, 2, 3, 4,
    /// 8 and 18 threads, for every kind of finder and for the finder counts
    /// that a finder can use (none, one and two named).
    ///
    /// `reference` is a transcription of the C, not of `split_threads`: the
    /// `t1` / `t2` / `t3` head of `Lzma2EncProps_Normalize` (`Lzma2Enc.c`,
    /// `t1n` from a normalize of a copy, then the `t3 > 0 && t2 <= 0` arm),
    /// the `numThreads` default of `LzmaEncProps_Normalize` (`LzmaEnc.c`,
    /// `(btMode && algo) ? 2 : 1`) that the second normalize applies to a `t1`
    /// still unset, and `LzmaEnc_SetProps`' `multiThread = numThreads > 1`,
    /// which is what the finder thread count means to the coder.
    #[test]
    fn a_bare_total_is_split_by_the_reference_rule() {
        use crate::enc::MatchFinderKind;

        fn reference(props: &LzmaEncProps, total: usize) -> (usize, usize) {
            let mut normal = *props;
            normal.normalize();
            let t1n = if props.num_threads >= 0 {
                props.num_threads
            } else if normal.bt_mode != 0 && normal.algo != 0 {
                2
            } else {
                1
            };
            let mut t1 = props.num_threads;
            let t3 = total as i32;
            let mut t2 = t3 / t1n;
            if t2 == 0 {
                t1 = 1;
                t2 = t3;
            }
            let t2 = (t2 as usize).min(THREADS_LIMIT);
            let t1 = if t1 < 0 { t1n } else { t1 };
            let finder = if t1 > 1 && normal.bt_mode != 0 && normal.algo != 0 {
                2
            } else {
                1
            };
            (finder, t2)
        }

        let tree = LzmaEncProps::new().with_level(5);
        let chain = tree.with_match_finder(MatchFinderKind::Hc4);
        let fast = LzmaEncProps::new().with_level(1);
        let fast_tree = fast.with_match_finder(MatchFinderKind::Bt4);
        let cases = [
            ("tree", tree),
            ("tree, one named", tree.with_num_threads(1)),
            ("tree, two named", tree.with_num_threads(2)),
            ("chain", chain),
            ("chain, one named", chain.with_num_threads(1)),
            ("fast", fast),
            ("fast, one named", fast.with_num_threads(1)),
            ("fast tree", fast_tree),
        ];
        for (name, props) in cases {
            for total in [1usize, 2, 3, 4, 8, 18] {
                let mut enc = Lzma2Encoder::new(&props).unwrap();
                enc.set_total_threads(total);
                assert_eq!(
                    enc.split_threads(),
                    reference(&props, total),
                    "{name}, a total of {total}"
                );
            }
        }
    }

    /// A total alone writes what its split writes when the caller names it:
    /// one solid block where one block coder is all it comes to, the automatic
    /// block size where it comes to more.
    #[test]
    #[cfg(feature = "std")]
    fn a_total_alone_writes_what_its_split_writes_when_named() {
        use std::io::Read as _;

        // Three blocks at the automatic size for this dictionary.
        let src = mixed((2 << 20) + 5);
        let tree = LzmaEncProps::new().with_level(5).with_dict_size(1 << 16);
        let fast = LzmaEncProps::new().with_level(1).with_dict_size(1 << 16);
        for (props, total) in [(tree, 1usize), (tree, 2), (tree, 4), (fast, 1), (fast, 2)] {
            let mut by_total = Lzma2Encoder::new(&props).unwrap();
            by_total.set_block_size(BLOCK_SIZE_AUTO);
            by_total.set_total_threads(total);
            let (finder, block) = by_total.split_threads();

            let mut named = Lzma2Encoder::new(&props.with_num_threads(finder as u32)).unwrap();
            named.set_block_size(BLOCK_SIZE_AUTO);
            named.set_threads(block);

            assert_eq!(by_total.block_size(), named.block_size(), "{total}");
            assert_eq!(by_total.block_size() == BLOCK_SIZE_SOLID, block == 1);
            let got = by_total.encode_to_vec(&src).unwrap();
            assert_eq!(by_total.properties(), named.properties(), "{total}");
            assert!(got == named.encode_to_vec(&src).unwrap(), "{total}");

            let mut back = Vec::new();
            crate::Lzma2Reader::new(&got[..], by_total.properties())
                .unwrap()
                .read_to_end(&mut back)
                .unwrap();
            assert!(back == src, "{total}");
        }
    }

    /// `sync_coder` gives the encoder `new` built its new settings; it does
    /// not build another.
    #[test]
    fn a_change_of_settings_keeps_the_encoder() {
        let props = LzmaEncProps::new().with_dict_size(1 << 20);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        let built: *const LzmaEnc = &*enc.coder.enc;
        // Not what `new` was given: the block size shrinks the dictionary and
        // the split names a thread count.
        enc.set_block_size(1 << 16);
        enc.sync_coder().unwrap();
        assert!(core::ptr::eq(built, &*enc.coder.enc));
        assert_eq!(enc.coder.dict_size, 1 << 16);
        assert_eq!(enc.dict_size(), 1 << 16);
        let _ = enc.encode_to_vec(&mixed(100_000)).unwrap();
        assert!(core::ptr::eq(built, &*enc.coder.enc));
    }

    /// An encoder that has already run with other settings writes what a
    /// fresh one writes: nothing of the earlier dictionary, match finder or
    /// thread split is left behind.
    #[test]
    fn an_encoder_given_new_settings_writes_what_a_fresh_one_writes() {
        let src = mixed(300_000);
        let base = LzmaEncProps::new().with_level(5).with_dict_size(1 << 20);
        // (block size, total threads, block threads): each step changes the
        // dictionary, the finder's thread count, or both.
        let steps: [(u64, usize, usize); 7] = [
            (BLOCK_SIZE_SOLID, 0, 1),
            (1 << 16, 0, 1),
            (1 << 18, 2, 1),
            (1 << 16, 4, 2),
            (1 << 14, 0, 1),
            (1 << 18, 2, 1),
            (BLOCK_SIZE_SOLID, 0, 1),
        ];
        let set = |enc: &mut Lzma2Encoder, (block, total, threads): (u64, usize, usize)| {
            enc.set_block_size(block);
            enc.set_total_threads(total);
            enc.set_threads(threads);
        };
        let mut reused = Lzma2Encoder::new(&base).unwrap();
        for step in steps {
            set(&mut reused, step);
            let got = reused.encode_to_vec(&src).unwrap();
            let mut fresh = Lzma2Encoder::new(&base).unwrap();
            set(&mut fresh, step);
            assert_eq!(fresh.properties(), reused.properties(), "{step:?}");
            assert!(got == fresh.encode_to_vec(&src).unwrap(), "{step:?}");
        }
    }

    /// A slice is all the input there will be, so the window is cut to it;
    /// what is written is what the window the C would have allocated writes.
    #[test]
    fn a_known_input_length_shortens_the_window_and_not_the_stream() {
        let whole = mixed((3 << 20) + 5);
        let lens = [
            0usize,
            1,
            2,
            100,
            4095,
            4096,
            65_535,
            65_536,
            65_537,
            200_000,
            (2 << 20) - 1,
            2 << 20,
            (2 << 20) + 1,
            whole.len(),
        ];
        for dict_size in [1u32 << 12, 1 << 16, 1 << 22] {
            for mf_threads in [1u32, 2] {
                let props = LzmaEncProps::new()
                    .with_level(5)
                    .with_dict_size(dict_size)
                    .with_num_threads(mf_threads);
                for len in lens {
                    let src = &whole[..len];
                    let what =
                        format!("dict {dict_size}, {mf_threads} finder threads, {len} bytes");

                    // The stream entry is told the length as a hint, which is
                    // what sizes the hash table, and nothing about a limit.
                    let mut full = Lzma2Encoder::new(&props).unwrap();
                    full.set_data_size(len as u64);
                    let mut want = Vec::new();
                    full.encode_send(&mut SliceStream::new(src), &mut want)
                        .unwrap();
                    let full_window = u64::from(full.coder.enc.mf.cfg().block_size);

                    let mut cut = Lzma2Encoder::new(&props).unwrap();
                    cut.set_data_size(len as u64);
                    let mut got = Vec::new();
                    cut.encode_slice(src, &mut got).unwrap();
                    assert!(got == want, "{what}");

                    let window = u64::from(cut.coder.enc.mf.cfg().block_size);
                    assert!(window <= full_window, "{what}");
                    // The input, the look-ahead (which for the threaded finder
                    // includes a block of hash heads) and the alignment.
                    assert!(
                        window <= len as u64 + (1 << 18),
                        "{what}: a window of {window}"
                    );
                }
            }
        }
    }

    /// The promise is what keeps the short window from ever being moved. A
    /// stream that breaks it ends in an error, not in an index out of the
    /// window.
    #[test]
    fn a_stream_longer_than_promised_is_an_error() {
        let src = mixed(1 << 20);
        for mf_threads in [1u32, 2] {
            let props = LzmaEncProps::new()
                .with_dict_size(1 << 16)
                .with_num_threads(mf_threads);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.sync_coder().unwrap();
            let mut stream = SliceStream::new(&src);
            let input: &mut (dyn SeqInStream + Send) = &mut stream;
            let mut out = Vec::new();
            let res =
                enc.coder
                    .encode_mt1_stream(input, &mut out, BLOCK_SIZE_SOLID, u64::MAX, 10, true);
            assert!(res.is_err(), "{mf_threads} finder threads");
        }
    }

    /// One block after another and one stream after another on the threaded
    /// finder: the window, the tables and the hand-off buffers are allocated
    /// for the first block and for no other, and what is written is what an
    /// encoder that has never run writes.
    #[cfg(feature = "std")]
    #[test]
    fn the_threaded_finder_allocates_for_its_first_block_only() {
        let whole = mixed(900_000);
        let props = LzmaEncProps::new()
            .with_level(5)
            .with_dict_size(1 << 18)
            .with_num_threads(2);
        // (block size, input): six blocks, then a smaller dictionary over
        // other bytes, then the first dictionary again. Every later window
        // and table fits inside the first.
        let streams: [(u64, &[u8]); 4] = [
            (1 << 17, &whole[..700_000]),
            (1 << 16, &whole[300_000..750_000]),
            (1 << 17, &whole[100_000..900_000]),
            (1 << 17, &whole[..1]),
        ];
        let mut reused = Lzma2Encoder::new(&props).unwrap();
        for (i, (block, src)) in streams.into_iter().enumerate() {
            reused.set_block_size(block);
            let mut got = Vec::new();
            reused
                .encode_send(&mut SliceStream::new(src), &mut got)
                .unwrap();
            assert!(reused.coder.enc.mf.is_mt(), "stream {i}");
            assert_eq!(reused.coder.enc.mf.cfg().allocs, 3, "stream {i}");

            let mut fresh = Lzma2Encoder::new(&props).unwrap();
            fresh.set_block_size(block);
            let mut want = Vec::new();
            fresh
                .encode_send(&mut SliceStream::new(src), &mut want)
                .unwrap();
            assert!(got == want, "stream {i}");
        }
    }

    /// One LZMA2 encoder given new settings before each stream, as 7-Zip's
    /// 7z writer gives its one coder each folder's: every stream is what a
    /// new encoder with those settings writes, and once the first, largest
    /// setting has allocated, none after it allocates again.
    #[cfg(feature = "std")]
    #[test]
    fn new_settings_on_a_used_encoder_write_what_a_new_encoder_writes() {
        let whole = mixed(600_000);
        // (level, reduce size, lc, lp, pb, input length): the first sets the
        // largest window and table; the rest vary everything the props carry.
        type Step = (u32, u64, u8, u8, u8, usize);
        let inline: [Step; 6] = [
            (9, 1 << 19, 3, 0, 2, 500_000),
            (5, 100_000, 3, 0, 2, 100_000),
            (7, 70_000, 0, 2, 0, 70_000),
            (6, 1 << 18, 4, 0, 4, 250_000),
            (9, 60_000, 1, 1, 1, 60_000),
            (5, 1, 3, 0, 2, 1),
        ];
        let st: [Step; 5] = [
            (4, 1 << 19, 3, 0, 2, 500_000),
            (1, 90_000, 3, 0, 2, 90_000),
            (3, 50_000, 0, 4, 1, 50_000),
            (2, 200_000, 2, 2, 3, 200_000),
            (4, 0, 3, 0, 2, 0),
        ];
        for (name, steps) in [("inline", &inline[..]), ("st", &st[..])] {
            let props_of = |&(level, reduce, lc, lp, pb, _): &Step| {
                LzmaEncProps::new()
                    .with_level(level)
                    .with_reduce_size(reduce)
                    .with_lclppb(lc, lp, pb)
            };
            let mut reused = Lzma2Encoder::new(&props_of(&steps[0])).unwrap();
            let mut first_allocs = None;
            for (i, step) in steps.iter().enumerate() {
                let props = props_of(step);
                let src = &whole[600_000 - step.5..];
                reused.set_props(&props).unwrap();
                let mut got = Vec::new();
                reused
                    .encode_send(&mut SliceStream::new(src), &mut got)
                    .unwrap();
                assert_eq!(
                    reused.coder.enc.mf.is_inline(),
                    name == "inline",
                    "{name} {i}"
                );
                let allocs = reused.coder.enc.mf.cfg().allocs;
                assert_eq!(*first_allocs.get_or_insert(allocs), allocs, "{name} {i}");

                let mut fresh = Lzma2Encoder::new(&props).unwrap();
                let mut want = Vec::new();
                fresh
                    .encode_send(&mut SliceStream::new(src), &mut want)
                    .unwrap();
                assert!(got == want, "{name} {i}");
                assert_eq!(reused.properties(), fresh.properties(), "{name} {i}");
            }
            assert!(first_allocs.unwrap() > 0, "{name}");
        }
    }

    /// A setting that does not fit what the encoder holds is allocated for,
    /// and the stream is still what a new encoder writes.
    #[cfg(feature = "std")]
    #[test]
    fn a_larger_setting_on_a_used_encoder_allocates_for_it() {
        let src = mixed(400_000);
        let small = LzmaEncProps::new().with_level(5).with_reduce_size(50_000);
        let large = LzmaEncProps::new().with_level(5).with_reduce_size(400_000);
        let mut reused = Lzma2Encoder::new(&small).unwrap();
        let mut got = Vec::new();
        reused
            .encode_send(&mut SliceStream::new(&src[..50_000]), &mut got)
            .unwrap();
        let before = reused.coder.enc.mf.cfg().allocs;
        reused.set_props(&large).unwrap();
        got.clear();
        reused
            .encode_send(&mut SliceStream::new(&src), &mut got)
            .unwrap();
        assert!(reused.coder.enc.mf.cfg().allocs > before);
        let mut want = Vec::new();
        Lzma2Encoder::new(&large)
            .unwrap()
            .encode_send(&mut SliceStream::new(&src), &mut want)
            .unwrap();
        assert!(got == want);
    }

    /// A setting out of range is refused and leaves the encoder writing what
    /// it wrote before.
    #[test]
    fn a_refused_setting_leaves_the_encoder_as_it_was() {
        let src = mixed(80_000);
        let props = LzmaEncProps::new().with_level(5).with_reduce_size(80_000);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        let mut want = Vec::new();
        enc.encode(&mut SliceStream::new(&src), &mut want).unwrap();
        assert!(enc.set_props(&props.with_lclppb(4, 1, 2)).is_err());
        assert!(enc.set_props(&props.with_lclppb(9, 0, 2)).is_err());
        let mut got = Vec::new();
        enc.encode(&mut SliceStream::new(&src), &mut got).unwrap();
        assert!(got == want);
    }

    #[cfg(feature = "std")]
    #[test]
    fn unsized_lzma_streams_forget_previous_size_hints() {
        use crate::enc::MatchFinderKind;

        let src = mixed(300_000);
        for kind in [MatchFinderKind::Hc4, MatchFinderKind::Bt4] {
            for send in [false, true] {
                for reconfigure in [false, true] {
                    let props = LzmaEncProps::new()
                        .with_dict_size(1 << 18)
                        .with_match_finder(kind)
                        .with_num_threads(2);
                    let mut reused = crate::enc::LzmaEncoder::new(&props).unwrap();
                    reused.encode_to_vec(&src[..100]).unwrap();
                    let props = if reconfigure {
                        props.with_level(9)
                    } else {
                        props
                    };
                    if reconfigure {
                        reused.set_props(&props).unwrap();
                    }
                    let mut fresh = crate::enc::LzmaEncoder::new(&props).unwrap();
                    let mut got = Vec::new();
                    let mut want = Vec::new();
                    if send {
                        reused
                            .encode_send(&mut SliceStream::new(&src), &mut got)
                            .unwrap();
                        fresh
                            .encode_send(&mut SliceStream::new(&src), &mut want)
                            .unwrap();
                    } else {
                        reused
                            .encode(&mut SliceStream::new(&src), &mut got)
                            .unwrap();
                        fresh
                            .encode(&mut SliceStream::new(&src), &mut want)
                            .unwrap();
                    }
                    assert_eq!(reused.inner.mf.cfg().expected_data_size, u64::MAX);
                    assert!(
                        got == want,
                        "{kind:?}, send {send}, reconfigure {reconfigure}"
                    );
                }
            }
        }
    }

    /// The same for the LZMA1 encoder.
    #[test]
    fn new_settings_on_a_used_lzma_encoder_write_what_a_new_encoder_writes() {
        let whole = mixed(300_000);
        let steps: [(u32, u64, u8, u8, u8, usize); 4] = [
            (9, 1 << 18, 3, 0, 2, 250_000),
            (6, 70_000, 8, 0, 2, 70_000),
            (5, 100_000, 0, 4, 0, 100_000),
            (7, 60_000, 1, 2, 3, 60_000),
        ];
        let props_of = |&(level, reduce, lc, lp, pb, _): &(u32, u64, u8, u8, u8, usize)| {
            LzmaEncProps::new()
                .with_level(level)
                .with_reduce_size(reduce)
                .with_lclppb(lc, lp, pb)
        };
        let mut reused = crate::enc::LzmaEncoder::new(&props_of(&steps[0])).unwrap();
        let mut first_allocs = None;
        for (i, step) in steps.iter().enumerate() {
            let props = props_of(step);
            let src = &whole[300_000 - step.5..];
            reused.set_props(&props).unwrap();
            let got = reused.encode_to_vec(src).unwrap();
            let allocs = reused.inner.mf.cfg().allocs;
            assert_eq!(*first_allocs.get_or_insert(allocs), allocs, "{i}");
            let mut fresh = crate::enc::LzmaEncoder::new(&props).unwrap();
            assert!(got == fresh.encode_to_vec(src).unwrap(), "{i}");
            assert_eq!(reused.properties(), fresh.properties(), "{i}");
        }
        assert!(first_allocs.unwrap() > 0);
    }

    /// A data limit sizes the window to the input and changes no byte; an
    /// input longer than the limit is refused.
    #[cfg(feature = "std")]
    #[test]
    fn a_data_limit_shortens_the_window_and_changes_no_byte() {
        let src = mixed(300_000);
        for mf_threads in [1u32, 2] {
            for level in [3u32, 5, 9] {
                let props = LzmaEncProps::new()
                    .with_level(level)
                    .with_num_threads(mf_threads);
                let mut plain = Lzma2Encoder::new(&props).unwrap();
                let mut want = Vec::new();
                plain
                    .encode_send(&mut SliceStream::new(&src), &mut want)
                    .unwrap();

                let mut limited = Lzma2Encoder::new(&props).unwrap();
                limited.set_data_limit(src.len() as u64);
                let mut got = Vec::new();
                limited
                    .encode_send(&mut SliceStream::new(&src), &mut got)
                    .unwrap();
                assert!(got == want, "{mf_threads} {level} send");
                assert!(
                    limited.coder.enc.mf.allocated() < plain.coder.enc.mf.allocated(),
                    "{mf_threads} {level}"
                );
                // `encode` codes with the finder one thread drives whatever
                // was asked, so its bytes are compared on one thread.
                if mf_threads == 1 {
                    got.clear();
                    limited
                        .encode(&mut SliceStream::new(&src), &mut got)
                        .unwrap();
                    assert!(got == want, "{mf_threads} {level} encode");
                }

                limited.set_data_limit(src.len() as u64 - 1);
                got.clear();
                let res = limited.encode_send(&mut SliceStream::new(&src), &mut got);
                assert!(res.is_err(), "{mf_threads} {level}");
                got.clear();
                let res = limited.encode(&mut SliceStream::new(&src), &mut got);
                assert!(res.is_err(), "{mf_threads} {level}");
            }
        }
    }

    /// One encoder moving between the inline and the single-threaded finder,
    /// as it does when its settings move between the two: the window, the
    /// tables and the hand-off buffers are allocated once, as the C's one
    /// `MFB` and its `hashBuf` are, and every stream is what a new encoder
    /// writes.
    #[cfg(feature = "std")]
    #[test]
    fn switching_finders_keeps_what_either_allocated() {
        let whole = mixed(500_000);
        let props = LzmaEncProps::new().with_level(6).with_reduce_size(1 << 19);
        let steps: [(bool, usize); 6] = [
            (true, 500_000),
            (false, 400_000),
            (true, 90_000),
            (false, 1),
            (true, 300_000),
            (false, 500_000),
        ];
        let mut reused = Lzma2Encoder::new(&props).unwrap();
        for (i, &(inline, len)) in steps.iter().enumerate() {
            let src = &whole[..len];
            reused.coder.set_inline_finder(inline);
            let mut got = Vec::new();
            reused
                .encode_send(&mut SliceStream::new(src), &mut got)
                .unwrap();
            assert_eq!(reused.coder.enc.mf.is_inline(), inline, "{i}");
            assert_eq!(reused.coder.enc.mf.cfg().allocs, 3, "{i}");

            let mut fresh = Lzma2Encoder::new(&props).unwrap();
            fresh.coder.set_inline_finder(inline);
            let mut want = Vec::new();
            fresh
                .encode_send(&mut SliceStream::new(src), &mut want)
                .unwrap();
            assert!(got == want, "{i}");
        }
    }

    /// `encode` takes a stream the threaded finder's threads cannot be
    /// given. With two finder threads asked for it codes with the finder one
    /// thread drives, and writes what one finder thread writes, on a new
    /// encoder and on one whose last stream used the threads.
    #[cfg(feature = "std")]
    #[test]
    fn encode_with_two_finder_threads_writes_the_one_thread_bytes() {
        let src = mixed(400_000);
        for level in [5u32, 9] {
            let one = LzmaEncProps::new().with_level(level);
            let two = one.with_num_threads(2);
            let mut want = Vec::new();
            Lzma2Encoder::new(&one)
                .unwrap()
                .encode_send(&mut SliceStream::new(&src), &mut want)
                .unwrap();

            let mut enc = Lzma2Encoder::new(&two).unwrap();
            let mut got = Vec::new();
            enc.encode(&mut SliceStream::new(&src), &mut got).unwrap();
            assert!(got == want, "lzma2 {level} new");
            let mut threaded = Vec::new();
            enc.encode_send(&mut SliceStream::new(&src), &mut threaded)
                .unwrap();
            got.clear();
            enc.encode(&mut SliceStream::new(&src), &mut got).unwrap();
            assert!(got == want, "lzma2 {level} after threads");

            let mut lzma_one = crate::enc::LzmaEncoder::new(&one).unwrap();
            let mut lzma_two = crate::enc::LzmaEncoder::new(&two).unwrap();
            let mut want = Vec::new();
            lzma_one
                .encode(&mut SliceStream::new(&src), &mut want)
                .unwrap();
            let mut got = Vec::new();
            lzma_two
                .encode(&mut SliceStream::new(&src), &mut got)
                .unwrap();
            assert!(got == want, "lzma {level}");
            let mut want = Vec::new();
            lzma_one
                .encode_sized(&mut SliceStream::new(&src), &mut want, src.len() as u64)
                .unwrap();
            let mut got = Vec::new();
            lzma_two
                .encode_sized(&mut SliceStream::new(&src), &mut got, src.len() as u64)
                .unwrap();
            assert!(got == want, "lzma sized {level}");
        }
    }

    /// The paths that cannot hand the finder's threads their input never
    /// pick the threaded finder, and the path that can still does.
    #[cfg(feature = "std")]
    #[test]
    fn a_stream_that_is_not_send_never_gets_the_threaded_finder() {
        let src = mixed(200_000);
        let two = LzmaEncProps::new().with_level(5).with_num_threads(2);

        let mut enc = Lzma2Encoder::new(&two).unwrap();
        let mut out = Vec::new();
        enc.encode(&mut SliceStream::new(&src), &mut out).unwrap();
        assert!(!enc.coder.enc.mf.is_mt());
        assert!(enc.coder.enc.mf.is_inline());
        out.clear();
        enc.encode_send(&mut SliceStream::new(&src), &mut out)
            .unwrap();
        assert!(enc.coder.enc.mf.is_mt());
        out.clear();
        enc.encode(&mut SliceStream::new(&src), &mut out).unwrap();
        assert!(!enc.coder.enc.mf.is_mt());

        let mut lzma = crate::enc::LzmaEncoder::new(&two).unwrap();
        out.clear();
        lzma.encode(&mut SliceStream::new(&src), &mut out).unwrap();
        assert!(!lzma.inner.mf.is_mt());
        out.clear();
        lzma.encode_sized(&mut SliceStream::new(&src), &mut out, src.len() as u64)
            .unwrap();
        assert!(!lzma.inner.mf.is_mt());
        out.clear();
        lzma.encode_send(&mut SliceStream::new(&src), &mut out)
            .unwrap();
        assert!(lzma.inner.mf.is_mt());
    }

    /// A block thread's coder is built when that thread first has a block,
    /// and is the same coder for every stream after: with new settings it
    /// writes what a coder built with them writes.
    #[cfg(feature = "std")]
    #[test]
    fn a_block_threads_coder_is_built_once_and_when_it_is_needed() {
        fn built(enc: &mut Lzma2Encoder) -> Vec<Option<*const LzmaEnc>> {
            enc.block_coders
                .iter_mut()
                .map(|slot| {
                    slot.get_mut()
                        .unwrap()
                        .as_ref()
                        .map(|coder| core::ptr::from_ref::<LzmaEnc>(&coder.enc))
                })
                .collect()
        }

        let src = mixed(200_000);
        for mf_threads in [1u32, 2] {
            let props = LzmaEncProps::new()
                .with_level(5)
                .with_dict_size(1 << 20)
                .with_num_threads(mf_threads);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            let first: *const LzmaEnc = &*enc.coder.enc;
            let mut kept = None;
            // The second stream has a smaller dictionary, so the coder the
            // first one built is given other settings.
            for block in [1usize << 16, 1 << 15, 1 << 16] {
                enc.set_block_size(block as u64);
                enc.set_threads(4);
                enc.sync_coder().unwrap();
                let (head, tail) = src.split_at(block);
                let tail = &tail[..block / 2];

                let mut got = Vec::new();
                {
                    let cb = enc.mt_callback(&mut got, 4).unwrap();
                    // The third block thread takes the first block, the
                    // first thread the last; the other two never run.
                    cb.code(2, 5, head, false).unwrap();
                    cb.code(0, 1, tail, true).unwrap();
                    cb.write(5).unwrap();
                    cb.write(1).unwrap();
                }
                assert!(core::ptr::eq(first, &*enc.coder.enc));
                let now = built(&mut enc);
                assert_eq!(now.len(), 3);
                assert!(now[0].is_none() && now[2].is_none());
                assert!(now[1].is_some());
                assert_eq!(*kept.get_or_insert(now[1]), now[1]);

                let mut fresh = Lzma2Encoder::new(&props).unwrap();
                fresh.set_block_size(block as u64);
                let want = fresh.encode_to_vec(&src[..block + block / 2]).unwrap();
                assert!(got == want, "{mf_threads} finder threads, block {block}");
            }
        }
    }

    /// A block coder starts its finder's hash and bt threads for its first
    /// block and keeps them for every block after, as the C keeps the threads
    /// `MatchFinderMt_Create` started - and a block it codes with the threads
    /// it kept is byte for byte the block a coder with fresh threads codes.
    #[cfg(feature = "std")]
    #[test]
    fn a_block_coder_keeps_its_finder_threads_from_block_to_block() {
        let src = mixed(1 << 18);
        let props = LzmaEncProps::new()
            .with_level(5)
            .with_dict_size(1 << 14)
            .with_num_threads(2);
        let block = 1usize << 15;
        let pieces: Vec<&[u8]> = src.chunks(block).collect();
        assert!(pieces.len() >= 8);

        // One coder, every block, and a second stream after the first.
        let mut kept = Lzma2Encoder::new(&props).unwrap();
        kept.set_block_size(block as u64);
        kept.set_total_threads(2);
        kept.sync_coder().unwrap();
        let mut got = Vec::new();
        for _stream in 0..2 {
            let cb = kept.mt_callback(&mut got, 1).unwrap();
            for (i, piece) in pieces.iter().enumerate() {
                cb.code(0, 0, piece, i + 1 == pieces.len()).unwrap();
                cb.write(0).unwrap();
            }
        }
        assert!(kept.coder.enc.mf.is_mt());
        assert_eq!(kept.coder.enc.mt_spawns(), 1, "one pair for every block");

        // A fresh coder, so fresh threads, for each block.
        let mut want = Vec::new();
        for _stream in 0..2 {
            for (i, piece) in pieces.iter().enumerate() {
                let mut fresh = Lzma2Encoder::new(&props).unwrap();
                fresh.set_block_size(block as u64);
                fresh.set_total_threads(2);
                fresh.sync_coder().unwrap();
                let cb = fresh.mt_callback(&mut want, 1).unwrap();
                cb.code(0, 0, piece, i + 1 == pieces.len()).unwrap();
                cb.write(0).unwrap();
                drop(cb);
                assert_eq!(fresh.coder.enc.mt_spawns(), 1);
            }
        }
        assert!(got == want, "the kept threads changed the output");

        // And the block threads' coders keep theirs the same way.
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(block as u64);
        enc.set_total_threads(4);
        let out = enc.encode_to_vec(&src).unwrap();
        let mut spawns = enc.coder.enc.mt_spawns();
        for slot in &mut enc.block_coders {
            if let Some(coder) = slot.get_mut().unwrap().as_ref() {
                spawns += coder.enc.mt_spawns();
            }
        }
        assert!(
            (1..=2).contains(&spawns),
            "{spawns} pairs for {} blocks",
            pieces.len()
        );
        let mut fresh = Lzma2Encoder::new(&props).unwrap();
        fresh.set_block_size(block as u64);
        fresh.set_total_threads(4);
        assert!(out == fresh.encode_to_vec(&src).unwrap());
    }

    /// A block coder with the threaded finder reads its block in place, as
    /// the C's `directInput` has it: it allocates no window, holds no pointer
    /// to the block once the block is coded, and codes the bytes the
    /// single-threaded finder codes through its window.
    #[cfg(feature = "std")]
    #[test]
    fn a_threaded_block_coder_reads_its_block_in_place() {
        let src = mixed(1 << 18);
        let block = 1usize << 15;
        let pieces: Vec<&[u8]> = src.chunks(block).collect();
        let code = |threads: u32| {
            let props = LzmaEncProps::new()
                .with_level(5)
                .with_dict_size(1 << 14)
                .with_num_threads(threads);
            let mut enc = Lzma2Encoder::new(&props).unwrap();
            enc.set_block_size(block as u64);
            enc.set_total_threads(threads as usize);
            enc.sync_coder().unwrap();
            let mut out = Vec::new();
            let cb = enc.mt_callback(&mut out, 1).unwrap();
            for (i, piece) in pieces.iter().enumerate() {
                cb.code(0, 0, piece, i + 1 == pieces.len()).unwrap();
                cb.write(0).unwrap();
            }
            drop(cb);
            (enc, out)
        };

        let (direct, got) = code(2);
        let crate::enc::finder::Finder::Mt(mt) = &direct.coder.enc.mf else {
            panic!("two threads give the threaded finder");
        };
        assert_eq!(mt.windows(), (0, 0), "no window, and no block held");

        let (windowed, want) = code(1);
        assert!(!windowed.coder.enc.mf.is_mt());
        assert!(got == want, "reading in place changed the output");
    }

    /// Under a memory limit, an encoder that was used with more block threads
    /// or a larger dictionary keeps no more than the limit pays for: the
    /// coders of threads a later stream does not run are released, and a
    /// coder given smaller settings does not keep the window and tables of
    /// the larger ones.
    #[cfg(feature = "std")]
    #[test]
    fn a_memory_limit_releases_what_earlier_streams_built() {
        /// The window each coder holds, the first thread's first; `None` for
        /// a block thread whose coder has not been built.
        fn windows(enc: &mut Lzma2Encoder) -> Vec<Option<u64>> {
            let mut held = vec![Some(enc.coder.enc.mf.allocated())];
            for slot in &mut enc.block_coders {
                held.push(
                    slot.get_mut()
                        .unwrap()
                        .as_mut()
                        .map(|coder| coder.enc.mf.allocated()),
                );
            }
            held
        }

        let src = mixed(1 << 17);
        let big = LzmaEncProps::new().with_level(5).with_dict_size(1 << 20);
        let small = big.with_dict_size(1 << 12);
        let block = 1usize << 15;

        let mut enc = Lzma2Encoder::new(&big).unwrap();
        enc.set_block_size(block as u64);
        enc.set_threads(4);
        enc.sync_coder().unwrap();
        // Every one of the four block threads codes a block, so every coder
        // is built at the large dictionary.
        {
            let mut out = Vec::new();
            let cb = enc.mt_callback(&mut out, 4).unwrap();
            for (t, piece) in src.chunks(block).enumerate() {
                cb.code(t, t, piece, t == 3).unwrap();
            }
        }
        let large = windows(&mut enc);
        assert_eq!(large.len(), 4);
        assert!(large.iter().all(Option::is_some));

        // What a coder built for the small dictionary holds.
        let want = {
            let mut fresh = Lzma2Encoder::new(&small).unwrap();
            fresh.set_block_size(block as u64);
            fresh.sync_coder().unwrap();
            let mut out = Vec::new();
            let cb = fresh.mt_callback(&mut out, 1).unwrap();
            cb.code(0, 0, &src[..block], true).unwrap();
            drop(cb);
            fresh.coder.enc.mf.allocated()
        };
        assert!(want < large[0].unwrap(), "{want} {large:?}");

        // The small dictionary, and a limit that pays for two of its coders.
        enc.set_props(&small).unwrap();
        let per = enc.mem_usage_per_thread();
        enc.set_mem_limit(2 * per);
        let threads = enc.threads_reduced();
        assert_eq!(threads, 2);
        {
            let mut out = Vec::new();
            let cb = enc.mt_callback(&mut out, threads).unwrap();
            cb.code(0, 0, &src[..block], false).unwrap();
            cb.code(1, 1, &src[block..2 * block], true).unwrap();
        }
        let now = windows(&mut enc);
        assert!(now.len() <= threads, "{now:?}: coders kept past {threads}");
        for (i, held) in now.into_iter().enumerate() {
            let held = held.unwrap_or(0);
            assert!(
                held <= want,
                "coder {i} holds {held}, the settings need {want}"
            );
        }
    }

    /// A block's output buffer is as long as a block of that length can come
    /// to before the first byte goes into it, and stays that long.
    #[cfg(feature = "std")]
    #[test]
    fn a_blocks_output_buffer_is_sized_once() {
        // Nothing here compresses, so the block comes out longer than it
        // went in.
        let src = pseudo_random(100_000);
        let room = src.len() + (src.len() >> 10) + 16;
        let mut enc = Lzma2Encoder::new(&LzmaEncProps::new().with_dict_size(1 << 16)).unwrap();
        enc.set_block_size(1 << 17);
        enc.sync_coder().unwrap();
        let mut out = Vec::new();
        let cb = enc.mt_callback(&mut out, 2).unwrap();
        cb.code(0, 0, &src, true).unwrap();
        let (len, cap, allocation) = {
            let buf = cb.out_bufs[0].lock().unwrap();
            assert_eq!(buf.data.len(), room);
            (buf.written, buf.data.capacity(), buf.data.as_ptr())
        };
        assert!(len > src.len() && len <= room);
        // What was reserved, not the next power of two above the length.
        assert!((room..room + room / 8).contains(&cap), "{cap} for {room}");

        // The same buffer takes a second, shorter block as it is.
        cb.write(0).unwrap();
        {
            let buf = cb.out_bufs[0].lock().unwrap();
            assert_eq!(buf.data.len(), room);
            assert_eq!(buf.data.as_ptr(), allocation);
        }
        cb.code(0, 0, &src[..1000], true).unwrap();
        let buf = cb.out_bufs[0].lock().unwrap();
        assert_eq!(buf.data.capacity(), cap);
        assert_eq!(buf.data.as_ptr(), allocation);
    }

    /// A sink that keeps what it is handed is handed every block whole, once,
    /// and in order; one that does not is written the same bytes.
    #[cfg(feature = "std")]
    #[test]
    fn a_finished_block_is_handed_to_the_sink_whole() {
        #[derive(Default)]
        struct Keeps {
            blocks: Vec<Vec<u8>>,
            writes: usize,
        }
        impl SeqOutStream for Keeps {
            fn write(&mut self, data: &[u8]) -> Result<(), Error> {
                self.writes += 1;
                self.blocks.push(data.to_vec());
                Ok(())
            }
            fn write_vec(&mut self, data: &mut Vec<u8>) -> Result<(), Error> {
                self.blocks.push(core::mem::take(data));
                Ok(())
            }
        }

        // A pre-existing sink implements only write_vec. The compatibility
        // default must transfer the original allocation, without its tail.
        let mut legacy = Keeps::default();
        let mut prefix = b"blockunused tail".to_vec();
        let allocation = prefix.as_ptr();
        assert_eq!(legacy.write_buffer(&mut prefix, 17), Err(Error::Param));
        assert_eq!(prefix, b"blockunused tail");
        assert!(legacy.blocks.is_empty());
        legacy.write_buffer(&mut prefix, 5).unwrap();
        assert_eq!(legacy.blocks[0], b"block");
        assert_eq!(legacy.blocks[0].as_ptr(), allocation);
        assert_eq!(legacy.writes, 0);
        assert_eq!(prefix.capacity(), 0);

        let src = mixed(300_000);
        let props = LzmaEncProps::new().with_level(5).with_dict_size(1 << 16);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        enc.set_block_size(1 << 16);
        enc.set_threads(3);

        let mut copied = Vec::new();
        enc.set_data_size(src.len() as u64);
        enc.encode_slice(&src, &mut copied).unwrap();

        let mut kept = Keeps::default();
        enc.encode_slice(&src, &mut kept).unwrap();
        assert_eq!(kept.writes, 0);
        assert_eq!(kept.blocks.len(), src.len().div_ceil(1 << 16));
        assert!(kept.blocks.concat() == copied);
        assert_eq!(enc.encode_to_vec(&src).unwrap(), copied);

        // The owned API reuses the first allocation, then appends blocks in
        // order without retaining a duplicate of that first block.
        let mut owned = VecOutput(Vec::new());
        let mut first = Vec::with_capacity(64);
        first.extend_from_slice(b"first");
        let allocation = first.as_ptr();
        let capacity = first.capacity();
        owned.write_vec(&mut first).unwrap();
        assert_eq!(owned.0.as_ptr(), allocation);
        assert_eq!(owned.0.capacity(), capacity);
        assert_eq!(first.capacity(), 0);
        assert!(first.is_empty());
        let mut second = b" second".to_vec();
        owned.write_vec(&mut second).unwrap();
        assert_eq!(owned.0, b"first second");
        assert!(second.is_empty());

        // The default leaves the caller its buffer, emptied.
        let mut sink = Vec::new();
        let mut block = Vec::with_capacity(64);
        block.extend_from_slice(b"one block");
        SeqOutStream::write_vec(&mut sink, &mut block).unwrap();
        assert_eq!(sink, b"one block");
        assert!(block.is_empty() && block.capacity() >= 64);
    }

    /// The owned solid-block API uses the same bytes as the copying stream
    /// path, including empty input, chunk boundaries and dictionary wrap.
    #[cfg(feature = "std")]
    #[test]
    fn a_buffered_solid_block_matches_the_copying_stream() {
        for (level, threads) in [(0, 1), (0, 2), (5, 1), (5, 2)] {
            let props = LzmaEncProps::new()
                .with_level(level)
                .with_dict_size(1 << 16)
                .with_num_threads(threads);
            let mut owned = Lzma2Encoder::new(&props).unwrap();
            owned.set_total_threads(threads as usize);
            owned.set_block_size(BLOCK_SIZE_SOLID);
            for data in [
                mixed(3 * (1 << 16) + 37),
                pseudo_random(3 * (1 << 16) + 37),
                vec![0; 3 * (1 << 16) + 37],
            ] {
                for len in [0, 1, 31, 65535, 65536, 65537, data.len()] {
                    let src = &data[..len];
                    let mut stream = Lzma2Encoder::new(&props).unwrap();
                    stream.set_total_threads(threads as usize);
                    stream.set_block_size(BLOCK_SIZE_SOLID);
                    stream.set_data_size(src.len() as u64);
                    let mut expected = Vec::new();
                    stream.encode_slice(src, &mut expected).unwrap();
                    assert_eq!(owned.encode_to_vec(src).unwrap(), expected);
                    // Reusing the same finder across direct input and its
                    // owned stream window must preserve bytes in both modes.
                    let mut copied = Vec::new();
                    owned.encode_slice(src, &mut copied).unwrap();
                    assert_eq!(copied, expected);
                }
            }
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_solid_memory_destination_avoids_staging_and_checks_its_bound() {
        let props = LzmaEncProps::new()
            .with_level(5)
            .with_dict_size(1 << 16)
            .with_num_threads(2);
        let src = pseudo_random(3 * (1 << 16) + 37);
        let mut enc = Lzma2Encoder::new(&props).unwrap();
        let output = enc.encode_to_vec(&src).unwrap();
        assert!(!output.is_empty());
        assert_eq!(enc.coder.temp.capacity(), 0);
        match &enc.coder.enc.mf {
            crate::enc::finder::Finder::Mt(mt) => assert_eq!(mt.windows().0, 0),
            _ => panic!("expected a threaded finder"),
        }
        let mut guarded = [0xa5; 34];
        let mut out = MemoryOutput {
            data: &mut guarded[1..33],
            written: 0,
        };
        assert_eq!(
            enc.coder.encode_mt1_mem(&src, &mut out, true),
            Err(Error::Write)
        );
        assert_eq!(guarded[0], 0xa5);
        assert_eq!(guarded[33], 0xa5);
        assert_eq!(enc.encode_to_vec(&src).unwrap(), output);
    }

    /// Disjoint block destinations compact to the copying stream's bytes,
    /// including partial final blocks, sparse output and reused coders.
    #[cfg(feature = "std")]
    #[test]
    fn a_buffered_block_layout_matches_the_copying_stream() {
        const BLOCK: usize = 1 << 16;
        for finder_threads in [1, 2] {
            let props = LzmaEncProps::new()
                .with_level(5)
                .with_dict_size(BLOCK as u32)
                .with_num_threads(finder_threads);
            let mut owned = Lzma2Encoder::new(&props).unwrap();
            owned.set_threads(3);
            owned.set_block_size(BLOCK as u64);
            for data in [
                vec![0; 5 * BLOCK + 37],
                mixed(5 * BLOCK + 37),
                pseudo_random(5 * BLOCK + 37),
            ] {
                for len in [
                    0,
                    1,
                    BLOCK - 1,
                    BLOCK,
                    BLOCK + 1,
                    2 * BLOCK,
                    3 * BLOCK + 1,
                    data.len(),
                ] {
                    let src = &data[..len];
                    let mut stream = Lzma2Encoder::new(&props).unwrap();
                    stream.set_threads(3);
                    stream.set_block_size(BLOCK as u64);
                    stream.set_data_size(src.len() as u64);
                    let mut expected = Vec::new();
                    stream.encode_slice(src, &mut expected).unwrap();
                    assert_eq!(owned.encode_to_vec(src).unwrap(), expected);
                    for slot in &owned.block_coders {
                        if let Some(coder) = &*slot.lock().unwrap() {
                            assert!(coder.temp.is_empty());
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_memory_output_rejects_writes_past_its_region() {
        let mut data = [0xcc; 8];
        let mut out = MemoryOutput {
            data: &mut data[2..6],
            written: 0,
        };
        out.write(b"ab").unwrap();
        assert_eq!(out.write(b"cde"), Err(Error::Write));
        assert_eq!(out.written, 2);
        out.write(b"cd").unwrap();
        out.write(b"").unwrap();
        assert_eq!(out.write(b"e"), Err(Error::Write));
        assert_eq!(out.written, 4);
        assert_eq!(data, [0xcc, 0xcc, b'a', b'b', b'c', b'd', 0xcc, 0xcc]);
    }

    /// Runs that compress and runs that do not, so that long matches, short
    /// ones and stored chunks all turn up.
    fn mixed(len: usize) -> Vec<u8> {
        let noise = pseudo_random(len);
        (0..len)
            .map(|i| {
                if (i / 5000) % 5 == 4 {
                    noise[i]
                } else {
                    ((i % 251) as u8).wrapping_add((i / 4093) as u8) ^ noise[i / 97]
                }
            })
            .collect()
    }

    /// Bytes that do not compress, so the stored-chunk path and the block
    /// boundaries both get exercised.
    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut x = 0x1234_5678u32;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }
}
