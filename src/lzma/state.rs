//! Decoder state and properties.
//!
//! C: `CLzmaProps` and `CLzmaDec` in `C/LzmaDec.h`, plus `LzmaProps_Decode`,
//! `LzmaDec_AllocateProbs2` and `LzmaDec_Allocate` from `C/LzmaDec.c`.

use alloc::vec::Vec;

use crate::buffer::DicBuf;
use crate::error::Error;
use crate::lzma::consts::*;

/// Parsed LZMA properties: the literal-context, literal-position and position
/// bit counts, and the dictionary size.
///
/// C: `CLzmaProps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LzmaProps {
    lc: u8,
    lp: u8,
    pb: u8,
    dict_size: u32,
}

impl LzmaProps {
    /// C: `LzmaProps_Decode`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedProps`] if the first byte encodes an
    /// `lc`/`lp`/`pb` triple outside the format's range.
    pub fn parse(props: &[u8; LZMA_PROPS_SIZE]) -> Result<Self, Error> {
        let mut dict_size = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);

        if dict_size < LZMA_DIC_MIN {
            dict_size = LZMA_DIC_MIN;
        }

        let mut d = props[0];
        if d >= (9 * 5 * 5) {
            return Err(Error::UnsupportedProps);
        }

        let lc = d % 9;
        d /= 9;
        let pb = d / 5;
        let lp = d % 5;

        Ok(LzmaProps {
            lc,
            lp,
            pb,
            dict_size,
        })
    }

    /// Builds properties directly. Used by the LZMA2 decoder, which derives
    /// them from its single property byte rather than a 5-byte block.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedProps`] if any field is out of range.
    pub fn new(lc: u8, lp: u8, pb: u8, dict_size: u32) -> Result<Self, Error> {
        if lc > 8 || lp > 4 || pb > 4 {
            return Err(Error::UnsupportedProps);
        }
        Ok(LzmaProps {
            lc,
            lp,
            pb,
            dict_size: dict_size.max(LZMA_DIC_MIN),
        })
    }

    /// Literal context bits.
    #[must_use]
    pub const fn lc(&self) -> u8 {
        self.lc
    }
    /// Literal position bits.
    #[must_use]
    pub const fn lp(&self) -> u8 {
        self.lp
    }
    /// Position bits.
    #[must_use]
    pub const fn pb(&self) -> u8 {
        self.pb
    }
    /// Dictionary size in bytes, as recorded in the stream header.
    #[must_use]
    pub const fn dict_size(&self) -> u32 {
        self.dict_size
    }

    /// The bytes of the dictionary buffer a decoder with these properties
    /// allocates: [`LzmaProps::dict_size`] rounded up as the LZMA SDK rounds
    /// it, to a multiple of 4 KiB, 1 MiB or 4 MiB depending on its size. It
    /// is the length a [`crate::WindowBacking`] compares with its in-RAM
    /// limit and asks its allocator for.
    #[must_use]
    pub fn window_len(&self) -> usize {
        self.dic_buf_size()
    }

    /// C: the `LZMA2_STATE_PROP` case of `Lzma2Dec_UpdateState`, which writes
    /// `lc`/`lp`/`pb` straight into `p->decoder.prop`.
    pub(crate) fn set_lclppb(&mut self, lc: u8, lp: u8, pb: u8) {
        self.lc = lc;
        self.lp = lp;
        self.pb = pb;
    }

    /// C: the `dicBufSize` rounding in `LzmaDec_Allocate`.
    pub(crate) fn dic_buf_size(&self) -> usize {
        let dict_size = self.dict_size;
        let mask: usize = if dict_size >= (1 << 30) {
            (1 << 22) - 1
        } else if dict_size >= (1 << 22) {
            (1 << 20) - 1
        } else {
            (1 << 12) - 1
        };
        let dic_buf_size = (dict_size as usize).wrapping_add(mask) & !mask;
        if dic_buf_size < dict_size as usize {
            dict_size as usize
        } else {
            dic_buf_size
        }
    }
}

/// C: `CLzmaDec`.
///
/// `p->buf` is absent: the reference keeps the current input pointer in the
/// struct only so the fast loop can hand it back, and the port passes it in
/// and out of [`crate::lzma::decode::lzma_dec_decode_real`] instead.
pub(crate) struct LzmaDec {
    pub(crate) prop: LzmaProps,
    pub(crate) probs: Vec<u16>,
    pub(crate) dic: DicBuf,
    pub(crate) dic_buf_size: usize,
    pub(crate) dic_pos: usize,
    pub(crate) range: u32,
    pub(crate) code: u32,
    pub(crate) processed_pos: u32,
    pub(crate) check_dic_size: u32,
    pub(crate) reps: [u32; 4],
    pub(crate) state: u32,
    pub(crate) remain_len: u32,
    pub(crate) temp_buf_size: usize,
    pub(crate) temp_buf: [u8; LZMA_REQUIRED_INPUT_MAX],
    /// Forces the portable decode loop even on a target that has an assembly
    /// one. Only [`crate::LzmaDecoder::new_portable`] sets it, so that the two
    /// loops can be run against each other in tests.
    pub(crate) force_portable: bool,
}

impl LzmaDec {
    /// C: `LzmaDec_Allocate` (which is `LzmaProps_Decode` +
    /// `LzmaDec_AllocateProbs2` + the dictionary allocation).
    pub(crate) fn new(prop: LzmaProps) -> Result<Self, Error> {
        let dic_buf_size = prop.dic_buf_size();
        Self::alloc(prop, dic_buf_size)
    }

    /// C: `LzmaDec_AllocateProbs`, which allocates the probability table and
    /// records the properties but leaves `dic` null. The multi-threaded
    /// decoder uses it because each worker's dictionary *is* its output block,
    /// handed to it per block rather than owned by the decoder.
    #[cfg(feature = "std")]
    pub(crate) fn new_probs_only(prop: LzmaProps) -> Result<Self, Error> {
        Self::alloc(prop, 0)
    }

    /// As [`LzmaDec::new`], with the dictionary on memory the caller lent
    /// through a [`crate::WindowAllocator`] instead of a zeroed allocation.
    /// `dic` holds exactly `prop.dic_buf_size()` bytes, in any state: no byte
    /// of it is read before the decoder has written it.
    #[cfg(feature = "std")]
    pub(crate) fn with_caller_dic(
        prop: LzmaProps,
        dic: crate::window::CallerWindow,
    ) -> Result<Self, Error> {
        Self::with_caller_dic_and_probs(prop, dic, Vec::new())
    }

    /// As [`LzmaDec::with_caller_dic`], on a probability table an earlier
    /// decoder may have written: see [`LzmaDec::with_used_buffers`].
    #[cfg(feature = "std")]
    pub(crate) fn with_caller_dic_and_probs(
        prop: LzmaProps,
        dic: crate::window::CallerWindow,
        probs: Vec<u16>,
    ) -> Result<Self, Error> {
        let dic_buf_size = prop.dic_buf_size();
        debug_assert_eq!(dic.as_slice().len(), dic_buf_size);
        let dic_buf_size = dic_buf_size.min(dic.as_slice().len());
        Self::with_buffers(prop, DicBuf::Caller(dic), dic_buf_size, probs)
    }

    /// As [`LzmaDec::new_probs_only`], on a probability table an earlier
    /// decoder may have written: see [`LzmaDec::with_used_buffers`].
    #[cfg(all(feature = "std", feature = "xz"))]
    pub(crate) fn used_probs_only(prop: LzmaProps, probs: Vec<u16>) -> Result<Self, Error> {
        Self::with_buffers(prop, DicBuf::Owned(Vec::new()), 0, probs)
    }

    fn alloc(prop: LzmaProps, dic_buf_size: usize) -> Result<Self, Error> {
        let dic = DicBuf::Owned(crate::buffer::zeroed_dic(dic_buf_size)?);
        Self::with_dic(prop, dic)
    }

    fn with_dic(prop: LzmaProps, dic: DicBuf) -> Result<Self, Error> {
        let dic_buf_size = dic.len();
        Self::with_buffers(prop, dic, dic_buf_size, Vec::new())
    }

    /// As [`LzmaDec::new`], on a dictionary and a probability table that an
    /// earlier decoder may have written. A buffer too short for `prop` is
    /// released before its replacement is allocated; a longer one is used up
    /// to what `prop` needs, so output is cut where a new decoder cuts it.
    ///
    /// Neither buffer is cleared. No dictionary byte is read before this
    /// stream has written it, as for caller memory above, and
    /// [`LzmaDec::reset_state`] writes every probability the stream's
    /// `lc`/`lp` can reach before the first symbol is decoded, whatever the
    /// table held.
    #[cfg(feature = "std")]
    pub(crate) fn with_used_buffers(
        prop: LzmaProps,
        mut dic: Vec<u8>,
        probs: Vec<u16>,
    ) -> Result<Self, Error> {
        let dic_buf_size = prop.dic_buf_size();
        if dic.len() < dic_buf_size {
            drop(dic);
            dic = crate::buffer::zeroed_dic(dic_buf_size)?;
        }
        Self::with_buffers(prop, DicBuf::Owned(dic), dic_buf_size, probs)
    }

    /// `dic_buf_size` is at most `dic.len()`.
    fn with_buffers(
        prop: LzmaProps,
        dic: DicBuf,
        dic_buf_size: usize,
        mut probs: Vec<u16>,
    ) -> Result<Self, Error> {
        debug_assert!(dic_buf_size <= dic.len());
        let num_probs = lzma_props_get_num_probs(prop.lc, prop.lp);
        if probs.len() < num_probs {
            probs = Vec::new();
            probs
                .try_reserve_exact(num_probs)
                .map_err(|_| Error::Alloc)?;
            probs.resize(num_probs, 0);
        }

        let mut p = LzmaDec {
            prop,
            probs,
            dic,
            dic_buf_size,
            dic_pos: 0,
            range: 0,
            code: 0,
            processed_pos: 0,
            check_dic_size: 0,
            reps: [0; 4],
            state: 0,
            remain_len: 0,
            temp_buf_size: 0,
            temp_buf: [0; LZMA_REQUIRED_INPUT_MAX],
            force_portable: false,
        };
        p.init();
        Ok(p)
    }

    /// The dictionary and the probability table, for
    /// [`LzmaDec::with_used_buffers`]. Caller memory goes back to its
    /// allocator and leaves no dictionary.
    #[cfg(feature = "std")]
    pub(crate) fn into_buffers(mut self) -> (Vec<u8>, Vec<u16>) {
        (self.dic.take_vec(), self.probs)
    }

    /// C: `LzmaDec_Init`.
    pub(crate) fn init(&mut self) {
        self.dic_pos = 0;
        self.init_dic_and_state(true, true);
    }

    /// C: `LzmaDec_InitDicAndState`.
    pub(crate) fn init_dic_and_state(&mut self, init_dic: bool, init_state: bool) {
        self.remain_len = K_MATCH_SPEC_LEN_START + 1;
        self.temp_buf_size = 0;

        if init_dic {
            self.processed_pos = 0;
            self.check_dic_size = 0;
            self.remain_len = K_MATCH_SPEC_LEN_START + 2;
        }
        if init_state {
            self.remain_len = K_MATCH_SPEC_LEN_START + 2;
        }
    }

    /// C: the `for (i = 0; i < numProbs; i++) probs[i] = kBitModelTotal >> 1;`
    /// block plus the rep/state reset in `LzmaDec_DecodeToDic`.
    pub(crate) fn reset_state(&mut self) {
        let num_probs = lzma_props_get_num_probs(self.prop.lc, self.prop.lp);
        debug_assert!(num_probs <= self.probs.len());
        self.probs[..num_probs].fill((K_BIT_MODEL_TOTAL >> 1) as u16);
        self.reps = [1, 1, 1, 1];
        self.state = 0;
    }
}
